//! One-way sync of local note/handoff records to the personal Cloud KB.
//!
//! The pinned Engine revision has no record revision history: its `records`
//! table contains one current row for each canonical note or handoff, so no
//! `record_current` filter applies. The full canonical record Markdown file,
//! including front matter, is sent unchanged. The document ID is derived from
//! the record ID, so re-running sync cannot create duplicate documents.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use noesora_engine::Store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::api::{CloudApi, PutOutcome};
use super::auth::CloudAccountV1;
use super::pacing::Pacer;
use super::{auth, CloudError, CloudOutput};
use crate::progress;

const PAGE_SIZE: usize = 100;
const MAX_TITLE_UTF16_UNITS: usize = 200;
const MAX_MARKDOWN_BYTES: usize = 256 * 1024;
const DOCUMENT_ID_DOMAIN: &[u8] = b"noesora.cloud-kb.doc-id/v1\0";

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncSummary {
    pub(crate) created: usize,
    pub(crate) updated: usize,
    pub(crate) unchanged: usize,
    pub(crate) failed: usize,
    pub(crate) records: usize,
    pub(crate) errors: Vec<SyncRecordError>,
    pub(crate) nodes_created: usize,
    pub(crate) nodes_updated: usize,
    pub(crate) nodes_unchanged: usize,
    pub(crate) edges_created: usize,
    pub(crate) edges_updated: usize,
    pub(crate) edges_unchanged: usize,
    pub(crate) failed_batches: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) brain_errors: Vec<super::brain_sync::BrainSyncError>,
    /// Record id -> hash for every record confirmed in the Cloud KB during
    /// this run. Internal bookkeeping for the sync-state ledger; never part
    /// of the user-facing payload.
    #[serde(skip)]
    pub(crate) synced_hashes: BTreeMap<String, String>,
    /// Set when this run was skipped because another sync is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) skipped: Option<String>,
    /// Ledger write failure, surfaced as a non-fatal diagnostic.
    #[serde(skip)]
    pub(crate) state_error: Option<String>,
    /// Diagnostics from reading or probing the sync ledger.
    #[serde(skip)]
    pub(crate) ledger_diagnostics: Vec<String>,
}

impl SyncSummary {
    /// A summary with no counts, no errors, and an empty confirmed-record
    /// ledger, before any record has been synced.
    pub(crate) fn empty() -> Self {
        Self {
            created: 0,
            updated: 0,
            unchanged: 0,
            failed: 0,
            records: 0,
            errors: Vec::new(),
            nodes_created: 0,
            nodes_updated: 0,
            nodes_unchanged: 0,
            edges_created: 0,
            edges_updated: 0,
            edges_unchanged: 0,
            failed_batches: 0,
            brain_errors: Vec::new(),
            synced_hashes: BTreeMap::new(),
            skipped: None,
            state_error: None,
            ledger_diagnostics: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncRecordError {
    pub(crate) record_id: String,
    pub(crate) doc_id: String,
    pub(crate) code: String,
    pub(crate) error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) http_status: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordRow {
    id: String,
    kind: String,
    title: String,
    path: String,
    hash: String,
    project: String,
}

/// Outcome of syncing one local record to the Cloud KB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncedRecord {
    /// The record created its Cloud KB document.
    Created,
    /// The document already existed with different content and was rewritten.
    Updated,
    /// The document already held the same content.
    Unchanged,
}

pub(crate) fn sync(
    store: &Store,
    _json_output: bool,
    force_full: bool,
) -> Result<CloudOutput, CloudError> {
    let Some(_guard) = super::sync_lock::acquire(store)? else {
        return Ok(skipped_sync_output());
    };
    let (account, token) = auth::authenticated_token(store)?;
    sync_with_credentials(store, &account, &token, force_full)
}

fn sync_with_credentials(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
    force_full: bool,
) -> Result<CloudOutput, CloudError> {
    sync_with_credentials_and_brain(
        store,
        account,
        token,
        force_full,
        |store, api, token, account, force_full| {
            super::brain_sync::sync_brain(store, api, token, account, force_full)
        },
    )
}

fn sync_with_credentials_and_brain<B>(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
    force_full: bool,
    run_brain: B,
) -> Result<CloudOutput, CloudError>
where
    B: FnOnce(
        &Store,
        &CloudApi,
        &str,
        &CloudAccountV1,
        bool,
    ) -> Result<super::brain_sync::BrainSyncSummary, CloudError>,
{
    let mut pacer = Pacer::new(super::pacing::configured_pause());
    let mut summary = sync_with_token_with(store, account, token, &mut pacer, force_full)?;
    let mut state_diagnostics = Vec::new();
    if let Some(error) = summary.state_error.clone() {
        state_diagnostics.push(error);
    }
    state_diagnostics.append(&mut summary.ledger_diagnostics);
    let api = CloudApi::new(&account.api_origin)?;
    let brain = match run_brain(store, &api, token, account, force_full) {
        Ok(brain) => brain,
        Err(error) => return Err(error),
    };
    summary.nodes_created = brain.nodes_created;
    summary.nodes_updated = brain.nodes_updated;
    summary.nodes_unchanged = brain.nodes_unchanged;
    summary.edges_created = brain.edges_created;
    summary.edges_updated = brain.edges_updated;
    summary.edges_unchanged = brain.edges_unchanged;
    summary.failed_batches = brain.failed_batches;
    summary.brain_errors = brain.errors;
    state_diagnostics.extend(brain.diagnostics);
    let mut output = sync_output(summary);
    output.diagnostics.extend(state_diagnostics);
    Ok(output)
}

pub(crate) fn state_write_diagnostic(error: &CloudError) -> String {
    format!("could not record sync state: {}", error.message)
}

pub(crate) fn sync_with_token(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
) -> Result<SyncSummary, CloudError> {
    let mut pacer = Pacer::new(super::pacing::configured_pause());
    sync_with_token_with(store, account, token, &mut pacer, false)
}

/// Sync records to the Cloud KB, pacing between record PUT requests.
pub(crate) fn sync_with_token_with<S>(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
    pacer: &mut Pacer<S>,
    force_full: bool,
) -> Result<SyncSummary, CloudError>
where
    S: FnMut(Duration),
{
    let api = CloudApi::new(&account.api_origin)?;
    let records = enumerate_records(store)?;
    let mut summary = SyncSummary {
        records: records.len(),
        ..SyncSummary::empty()
    };
    let mut ledger = if force_full {
        BTreeMap::new()
    } else {
        let (records, diagnostics) = load_ledger_records(
            store,
            &super::account_fingerprint(&account.api_origin, &account.issuer, &account.client_id),
        );
        summary.ledger_diagnostics.extend(diagnostics);
        records
    };
    if !force_full && !ledger.is_empty() {
        if let Some(canary) = records
            .iter()
            .find(|record| ledger.get(&record.id) == Some(&record.hash))
        {
            if record_probe_invalidates_ledger(&api, token, canary) {
                ledger.clear();
                summary.ledger_diagnostics.push(
                    "Cloud KB records are missing or changed remotely; resending all records."
                        .to_owned(),
                );
            }
        }
    }
    let total = records.len();
    progress::stage("records", format!("syncing {total} record(s)"));
    progress::batch("records", 0, total);
    for (index, record) in records.into_iter().enumerate() {
        let skipped = !force_full && ledger.get(&record.id) == Some(&record.hash);
        if skipped {
            summary.unchanged += 1;
            summary
                .synced_hashes
                .insert(record.id.clone(), record.hash.clone());
        } else {
            pacer.step();
            let doc_id = doc_id_for_record(&record.id);
            match sync_record_refreshed(store, &api, token, &record, &doc_id) {
                Ok((SyncedRecord::Created, synced)) => {
                    summary.created += 1;
                    summary.synced_hashes.insert(synced.id, synced.hash);
                }
                Ok((SyncedRecord::Updated, synced)) => {
                    summary.updated += 1;
                    summary.synced_hashes.insert(synced.id, synced.hash);
                }
                Ok((SyncedRecord::Unchanged, synced)) => {
                    summary.unchanged += 1;
                    summary.synced_hashes.insert(synced.id, synced.hash);
                }
                Err(error) => {
                    summary.failed += 1;
                    summary.errors.push(SyncRecordError {
                        record_id: record.id,
                        doc_id,
                        code: error.code,
                        error: error.message,
                        http_status: error.http_status,
                    });
                }
            }
        }
        progress::batch("records", index + 1, total);
    }
    progress::finish(
        "records",
        format!(
            "{} created, {} updated, {} unchanged, {} failed",
            summary.created, summary.updated, summary.unchanged, summary.failed
        ),
    );
    if let Err(error) = write_sync_state(store, account, &summary, force_full) {
        summary.state_error = Some(state_write_diagnostic(&error));
    }
    Ok(summary)
}

/// Probe one ledger-confirmed record against the Cloud KB.
///
/// Returns `true` when the probe shows the ledger can no longer be trusted:
/// the Cloud KB document is missing, unreadable, or its content no longer
/// matches the local record hash. The caller then resends every record.
fn record_probe_invalidates_ledger(api: &CloudApi, token: &str, canary: &RecordRow) -> bool {
    let doc_id = doc_id_for_record(&canary.id);
    match api.get_document(token, &doc_id) {
        Ok(document) => match document.get("sha256").and_then(Value::as_str) {
            Some(remote) => !record_hash_matches(canary, remote),
            None => false,
        },
        // The control plane answers a missing Cloud KB document with
        // RESOURCE_NOT_FOUND (generic 404), so treat any 404 from this probe as
        // remote-missing and resend (idempotent). Older servers without the
        // document route also 404 and simply fall back to a full resend.
        Err(error) => error.http_status == Some(404),
    }
}

fn record_hash_matches(record: &RecordRow, remote_hash: &str) -> bool {
    let normalize = |value: &str| {
        value
            .strip_prefix("sha256:")
            .unwrap_or(value)
            .to_ascii_lowercase()
    };
    normalize(remote_hash) == normalize(&record.hash)
}

/// Enumerate only current note and handoff records through the Engine query API.
fn enumerate_records(store: &Store) -> Result<Vec<RecordRow>, CloudError> {
    let mut records = Vec::new();
    let mut offset = 0usize;
    loop {
        let sql = format!(
            "SELECT id, kind, title, path, hash, project FROM records \
             WHERE kind IN ('note', 'handoff') ORDER BY id LIMIT {PAGE_SIZE} OFFSET {offset}"
        );
        let page = store.query(&sql).map_err(|error| {
            CloudError::new(
                "CLOUD_LOCAL_STORE",
                format!("Could not list local records: {error}"),
            )
        })?;
        if page.columns != ["id", "kind", "title", "path", "hash", "project"] {
            return Err(CloudError::new(
                "CLOUD_LOCAL_STORE",
                "Local record listing returned unexpected columns.",
            ));
        }
        let count = page.rows.len();
        for row in page.rows {
            if row.len() != 6 {
                return Err(CloudError::new(
                    "CLOUD_LOCAL_STORE",
                    "Local record listing returned an unexpected row.",
                ));
            }
            let [id, kind, title, path, hash, project] =
                <[String; 6]>::try_from(row).map_err(|_| {
                    CloudError::new(
                        "CLOUD_LOCAL_STORE",
                        "Local record listing returned an unexpected row.",
                    )
                })?;
            records.push(RecordRow {
                id,
                kind,
                title,
                path,
                hash,
                project,
            });
        }
        if count < PAGE_SIZE {
            break;
        }
        offset += count;
    }
    Ok(records)
}

fn cloud_project(project: &str) -> Option<&str> {
    super::app::validate_project(Some(project))
        .ok()
        .map(|()| project)
}

fn sync_record(
    store: &Store,
    api: &CloudApi,
    token: &str,
    record: &RecordRow,
    doc_id: &str,
) -> Result<SyncedRecord, CloudError> {
    if !matches!(record.kind.as_str(), "note" | "handoff") {
        return Err(CloudError::new(
            "UNSUPPORTED_RECORD_KIND",
            "Only note and handoff records can sync to the Cloud KB.",
        ));
    }
    let bytes = read_canonical_bytes(store, record)?;
    let markdown = std::str::from_utf8(&bytes).map_err(|_| {
        CloudError::new(
            "INVALID_CLOUD_DOCUMENT",
            "Canonical record Markdown is not valid UTF-8.",
        )
    })?;
    let cloud_title = sanitize_cloud_title(&record.title);
    let project = cloud_project(&record.project);
    validate_document(&cloud_title, markdown)?;
    match api.put_document(token, doc_id, &cloud_title, markdown, project)? {
        PutOutcome::Created(_) => Ok(SyncedRecord::Created),
        PutOutcome::Unchanged(_) => Ok(SyncedRecord::Unchanged),
        PutOutcome::Conflict(error) if error.code == "DOCUMENT_REVISION_MISMATCH" => {
            update_existing_document(api, token, doc_id, &cloud_title, markdown, project)
        }
        PutOutcome::Conflict(error) => Err(error),
    }
}

/// Sync one record, refreshing the canonical record row once when the local
/// record hash changed after the record list was enumerated.
fn sync_record_refreshed(
    store: &Store,
    api: &CloudApi,
    token: &str,
    record: &RecordRow,
    doc_id: &str,
) -> Result<(SyncedRecord, RecordRow), CloudError> {
    let result = sync_record(store, api, token, record, doc_id);
    match result {
        Err(error) if error.code == "RECORD_HASH_MISMATCH" => {
            let refreshed = enumerate_records(store)
                .ok()
                .and_then(|rows| rows.into_iter().find(|row| row.id == record.id))
                .unwrap_or_else(|| record.clone());
            if refreshed.hash == record.hash {
                return Err(error);
            }
            progress::retry("records", "record changed mid-sync; refreshing once", None);
            sync_record(store, api, token, &refreshed, doc_id).map(|outcome| (outcome, refreshed))
        }
        result => result.map(|outcome| (outcome, record.clone())),
    }
}

/// Rewrite a Cloud KB document that exists with an outdated revision.
///
/// The document write endpoint only creates: an identical write is reported as
/// unchanged and differing content is reported as a conflict. When the conflict
/// reports a document revision mismatch, the existing document is read to
/// obtain its current revision, and the new canonical Markdown is written as an
/// update based on that revision.
fn update_existing_document(
    api: &CloudApi,
    token: &str,
    doc_id: &str,
    title: &str,
    markdown: &str,
    project: Option<&str>,
) -> Result<SyncedRecord, CloudError> {
    let existing = api.get_document(token, doc_id)?;
    let base_revision = existing
        .get("revision")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            CloudError::new(
                "CLOUD_INTEGRITY",
                "Existing Cloud KB document is missing its revision.",
            )
        })?;
    api.update_document(token, doc_id, title, markdown, base_revision, project)?;
    Ok(SyncedRecord::Updated)
}

fn read_canonical_bytes(store: &Store, record: &RecordRow) -> Result<Vec<u8>, CloudError> {
    let relative = Path::new(&record.path);
    let mut components = relative.components();
    let first = match components.next() {
        Some(Component::Normal(part)) if part == "records" => part,
        _ => return Err(unsafe_record_path()),
    };
    if first.is_empty() {
        return Err(unsafe_record_path());
    }
    let mut component_count = 1usize;
    for component in components {
        if !matches!(component, Component::Normal(_)) {
            return Err(unsafe_record_path());
        }
        component_count += 1;
    }
    if component_count < 2 {
        return Err(unsafe_record_path());
    }

    let store_root = fs::canonicalize(store.root()).map_err(|_| {
        CloudError::new(
            "RECORD_READ_FAILED",
            "The local store root could not be resolved for record reading.",
        )
    })?;
    let canonical = fs::canonicalize(store_root.join(relative)).map_err(|_| {
        CloudError::new(
            "RECORD_READ_FAILED",
            "The canonical record file is missing or cannot be resolved.",
        )
    })?;
    if !canonical.starts_with(&store_root) {
        return Err(unsafe_record_path());
    }
    let metadata = fs::metadata(&canonical).map_err(|_| {
        CloudError::new(
            "RECORD_READ_FAILED",
            "The canonical record file cannot be read.",
        )
    })?;
    if !metadata.is_file() {
        return Err(CloudError::new(
            "RECORD_READ_FAILED",
            "The canonical record path is not a regular file.",
        ));
    }
    let bytes = fs::read(&canonical).map_err(|_| {
        CloudError::new(
            "RECORD_READ_FAILED",
            "The canonical record file cannot be read.",
        )
    })?;
    let actual = format!("{:x}", Sha256::digest(&bytes));
    let expected = record
        .hash
        .strip_prefix("sha256:")
        .unwrap_or(&record.hash)
        .to_ascii_lowercase();
    if actual != expected {
        return Err(CloudError::new(
            "RECORD_HASH_MISMATCH",
            "Canonical record bytes do not match the indexed record hash; nothing was uploaded.",
        ));
    }
    Ok(bytes)
}

fn sanitize_cloud_title(title: &str) -> String {
    let cleaned = title.replace('\0', " ");
    let trimmed = cleaned.trim();
    let base = if trimmed.is_empty() {
        "Untitled record"
    } else {
        trimmed
    };
    if base.encode_utf16().count() <= MAX_TITLE_UTF16_UNITS {
        return base.to_owned();
    }
    let mut out = String::new();
    let mut units = 0usize;
    for ch in base.chars() {
        let next = units + ch.len_utf16();
        if next > MAX_TITLE_UTF16_UNITS {
            break;
        }
        out.push(ch);
        units = next;
    }
    out.trim_end().to_owned()
}

fn validate_document(title: &str, markdown: &str) -> Result<(), CloudError> {
    if title.trim().is_empty()
        || title.encode_utf16().count() > MAX_TITLE_UTF16_UNITS
        || title.contains('\0')
    {
        return Err(CloudError::new(
            "INVALID_CLOUD_DOCUMENT",
            "Cloud KB titles must be non-empty, at most 200 characters, and contain no NUL.",
        ));
    }
    if markdown.is_empty() || markdown.len() > MAX_MARKDOWN_BYTES || markdown.contains('\0') {
        return Err(CloudError::new(
            "INVALID_CLOUD_DOCUMENT",
            "Cloud KB Markdown must be non-empty, at most 256 KiB, and contain no NUL.",
        ));
    }
    Ok(())
}

/// Stable Cloud KB document ID derived from the local record ID.
pub(crate) fn doc_id_for_record(record_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DOCUMENT_ID_DOMAIN);
    hasher.update(record_id.as_bytes());
    let bytes: [u8; 32] = hasher.finalize().into();
    super::format_doc_uuid(&bytes)
}

const SYNC_STATE_SCHEMA_V1: &str = "noesora.cloud-sync-state/v1";
const SYNC_STATE_SCHEMA: &str = "noesora.cloud-sync-state/v2";

/// Last confirmed Cloud sync: when it ran, which account it belongs to, and
/// which record hashes reached the Cloud KB. Lives beside the non-secret
/// account sidecar. The account fingerprint binds the ledger so a different
/// connected account never reuses stale confirmation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SyncStateV2 {
    pub(crate) schema: String,
    pub(crate) last_sync: String,
    #[serde(default)]
    pub(crate) account: String,
    #[serde(default)]
    pub(crate) records: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct SyncStateV1 {
    #[allow(dead_code)]
    schema: String,
    last_sync: String,
    #[serde(default)]
    #[allow(dead_code)]
    records: BTreeMap<String, String>,
}

enum StateRead {
    Missing,
    Legacy(SyncStateV1),
    Current(SyncStateV2),
    Corrupt(String),
}

/// Sync-state view for `cloud status`: last sync time and how many local
/// records are not yet confirmed in the Cloud KB.
pub(crate) struct SyncStateInfo {
    pub last_sync: Option<String>,
    pub pending_records: Option<usize>,
    pub staged: Option<StagedChanges>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct StagedChanges {
    pub(crate) added: usize,
    pub(crate) modified: usize,
    pub(crate) deleted: usize,
    pub(crate) dirty: usize,
}

impl std::fmt::Display for StagedChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} dirty ({} added, {} modified, {} deleted locally)",
            self.dirty, self.added, self.modified, self.deleted
        )
    }
}

fn sync_state_path(store: &Store) -> PathBuf {
    store.root().join("cloud").join("sync-state.json")
}

fn read_state(store: &Store) -> StateRead {
    let bytes = match fs::read(sync_state_path(store)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return StateRead::Missing,
        Err(_) => {
            return StateRead::Corrupt("Cloud sync state could not be read.".to_owned());
        }
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return StateRead::Corrupt("Cloud sync state is not valid JSON.".to_owned()),
    };
    match value.get("schema").and_then(Value::as_str) {
        Some(SYNC_STATE_SCHEMA) => match serde_json::from_value::<SyncStateV2>(value) {
            Ok(state) => StateRead::Current(state),
            Err(_) => StateRead::Corrupt("Cloud sync state does not match its schema.".to_owned()),
        },
        Some(SYNC_STATE_SCHEMA_V1) => match serde_json::from_value::<SyncStateV1>(value) {
            Ok(state) => StateRead::Legacy(state),
            Err(_) => StateRead::Corrupt("Cloud sync state does not match its schema.".to_owned()),
        },
        Some(_) => StateRead::Corrupt("Cloud sync state has an unsupported schema.".to_owned()),
        None => StateRead::Corrupt("Cloud sync state has no schema.".to_owned()),
    }
}

#[cfg(test)]
fn load_sync_state(store: &Store) -> Option<SyncStateV2> {
    match read_state(store) {
        StateRead::Current(state) => Some(state),
        StateRead::Legacy(state) => Some(SyncStateV2 {
            schema: SYNC_STATE_SCHEMA_V1.to_owned(),
            last_sync: state.last_sync,
            account: String::new(),
            records: state.records,
        }),
        _ => None,
    }
}

fn load_ledger_records(store: &Store, account: &str) -> (BTreeMap<String, String>, Vec<String>) {
    match read_state(store) {
        StateRead::Missing => (BTreeMap::new(), Vec::new()),
        StateRead::Legacy(_) => (
            BTreeMap::new(),
            vec![
                "Cloud sync state uses the previous schema; resending all records once.".to_owned(),
            ],
        ),
        StateRead::Corrupt(message) => (
            BTreeMap::new(),
            vec![format!("{message} Resending all records.")],
        ),
        StateRead::Current(state) if state.account == account => (state.records, Vec::new()),
        StateRead::Current(_) => (
            BTreeMap::new(),
            vec![
                "Cloud sync state belongs to a different Cloud account; resending all records."
                    .to_owned(),
            ],
        ),
    }
}

/// Persist the confirmed-sync ledger after a sync run. Only records that
/// reached the Cloud KB (created, updated, or unchanged) are kept, merged with
/// still-local prior confirmations that were not retried and not failed.
/// Deleted records and failed writes are removed so the next run retries them.
pub(crate) fn write_sync_state(
    store: &Store,
    account: &CloudAccountV1,
    summary: &SyncSummary,
    force_full: bool,
) -> Result<(), CloudError> {
    let fingerprint =
        super::account_fingerprint(&account.api_origin, &account.issuer, &account.client_id);
    let local_ids: BTreeSet<String> = enumerate_records(store)?
        .into_iter()
        .map(|record| record.id)
        .collect();
    let failed: BTreeSet<&str> = summary
        .errors
        .iter()
        .map(|error| error.record_id.as_str())
        .collect();
    let mut records = BTreeMap::new();
    if !force_full {
        let prior = match read_state(store) {
            StateRead::Current(state) if state.account == fingerprint => state.records,
            _ => BTreeMap::new(),
        };
        for (id, hash) in prior {
            if local_ids.contains(&id)
                && !failed.contains(id.as_str())
                && !summary.synced_hashes.contains_key(&id)
            {
                records.insert(id, hash);
            }
        }
    }
    for (id, hash) in &summary.synced_hashes {
        if local_ids.contains(id) {
            records.insert(id.clone(), hash.clone());
        }
    }
    let state = SyncStateV2 {
        schema: SYNC_STATE_SCHEMA.to_owned(),
        last_sync: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        account: fingerprint,
        records,
    };
    let bytes = serde_json::to_vec(&state)
        .map_err(|_| CloudError::new("CLOUD_LOCAL_IO", "Could not encode the Cloud sync state."))?;
    super::local::write_private_bytes(&sync_state_path(store), &bytes, ".sync-state.json")
}

pub(crate) fn clear_sync_state(store: &Store) -> Result<(), CloudError> {
    match fs::remove_file(sync_state_path(store)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(CloudError::new(
            "CLOUD_LOCAL_IO",
            "Could not clear the Cloud sync state. Check permissions on the Noesora store and retry.",
        )),
    }
}

/// Offline sync-state summary for `cloud status`; never touches the network.
pub(crate) fn sync_state_info(store: &Store) -> SyncStateInfo {
    sync_state_info_with(store, || {
        enumerate_records(store)
            .ok()
            .map(|records| records.into_iter().map(|row| (row.id, row.hash)).collect())
    })
}

pub(crate) fn sync_state_info_with(
    store: &Store,
    local: impl FnOnce() -> Option<BTreeMap<String, String>>,
) -> SyncStateInfo {
    let read = read_state(store);
    let last_sync = match &read {
        StateRead::Current(state) => Some(state.last_sync.clone()),
        StateRead::Legacy(state) => Some(state.last_sync.clone()),
        _ => None,
    };
    let trusted = match &read {
        StateRead::Current(state) => match auth::load_account(store) {
            Ok(None) => state.records.clone(),
            Ok(Some(account)) => {
                let fingerprint = super::account_fingerprint(
                    &account.api_origin,
                    &account.issuer,
                    &account.client_id,
                );
                if state.account == fingerprint {
                    state.records.clone()
                } else {
                    BTreeMap::new()
                }
            }
            Err(_) => BTreeMap::new(),
        },
        _ => BTreeMap::new(),
    };
    let staged = local().map(|records| {
        let mut changes = StagedChanges::default();
        for (id, hash) in &records {
            match trusted.get(id) {
                None => changes.added += 1,
                Some(previous) if previous != hash => changes.modified += 1,
                Some(_) => {}
            }
        }
        changes.deleted = trusted
            .keys()
            .filter(|id| !records.contains_key(*id))
            .count();
        changes.dirty = changes.added + changes.modified + changes.deleted;
        changes
    });
    SyncStateInfo {
        last_sync,
        pending_records: staged
            .as_ref()
            .map(|changes| changes.added + changes.modified),
        staged,
    }
}

pub(crate) fn summary_text(summary: &SyncSummary) -> String {
    format!(
        "Cloud sync: {} records, {} created, {} updated, {} unchanged, {} failed; brain {} nodes, {} edges, {} failed batches.",
        summary.records,
        summary.created,
        summary.updated,
        summary.unchanged,
        summary.failed,
        summary.nodes_created + summary.nodes_updated + summary.nodes_unchanged,
        summary.edges_created + summary.edges_updated + summary.edges_unchanged,
        summary.failed_batches
    )
}

pub(crate) fn diagnostics(summary: &SyncSummary) -> Vec<String> {
    let mut lines = summary
        .errors
        .iter()
        .map(|error| {
            let status = error
                .http_status
                .map(|status| format!(" [HTTP {status}]"))
                .unwrap_or_default();
            format!(
                "{} ({}) failed: {}: {}{}",
                error.record_id, error.doc_id, error.code, error.error, status
            )
        })
        .collect::<Vec<_>>();
    for error in &summary.brain_errors {
        let status = error
            .http_status
            .map(|status| format!(" [HTTP {status}]"))
            .unwrap_or_default();
        lines.push(format!(
            "brain batch {} failed: {}: {}{}",
            error.batch, error.code, error.error, status
        ));
    }
    lines
}

fn unsafe_record_path() -> CloudError {
    CloudError::new(
        "UNSAFE_RECORD_PATH",
        "A local record path is not a safe store-relative records path; it was not uploaded.",
    )
}

fn skipped_sync_output() -> CloudOutput {
    let mut summary = SyncSummary::empty();
    summary.skipped = Some("another sync is running".to_owned());
    let mut output = sync_output(summary);
    output.text = "Cloud sync skipped: another sync is running.".to_owned();
    output
}

fn sync_output(summary: SyncSummary) -> CloudOutput {
    let failed = summary.failed > 0 || summary.failed_batches > 0;
    let text = summary_text(&summary);
    let diagnostics = diagnostics(&summary);
    let mut payload = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
    if let Some(object) = payload.as_object_mut() {
        object.insert("ok".to_owned(), Value::Bool(!failed));
        object.insert("command".to_owned(), Value::String("cloud sync".to_owned()));
        if failed {
            object.insert(
                "error".to_owned(),
                Value::String(format!(
                    "{} record(s), {} brain batch(es) failed to sync to the Cloud.",
                    summary.failed, summary.failed_batches
                )),
            );
            object.insert(
                "code".to_owned(),
                Value::String("CLOUD_SYNC_INCOMPLETE".to_owned()),
            );
        }
    }
    CloudOutput {
        payload,
        text,
        exit: if failed {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        },
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::auth::test_account;
    use crate::cloud::test_support::{TempStore, TestReply, TestServer};
    use noesora_engine::RecordInput;
    use std::cell::Cell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::process::ExitCode;
    use std::rc::Rc;

    fn note(store: &Store, title: &str, body: &str, kind: &str) -> noesora_engine::WrittenRecord {
        note_with_project(store, title, body, kind, "local")
    }

    fn note_with_project(
        store: &Store,
        title: &str,
        body: &str,
        kind: &str,
        project: &str,
    ) -> noesora_engine::WrittenRecord {
        store
            .write_record(&RecordInput {
                title: title.to_owned(),
                body: body.to_owned(),
                kind: kind.to_owned(),
                status: "open".to_owned(),
                project: project.to_owned(),
                files: Vec::new(),
            })
            .expect("write fixture record")
    }

    fn account_fp(account: &CloudAccountV1) -> String {
        super::super::account_fingerprint(&account.api_origin, &account.issuer, &account.client_id)
    }

    #[test]
    fn staged_changes_classify_current_records_against_the_ledger() {
        let temp = TempStore::new();
        let account = test_account("https://example.com");
        auth::save_account(&temp.store, &account).unwrap();
        assert_eq!(
            sync_state_info(&temp.store).staged,
            Some(StagedChanges::default())
        );
        let changed = note(&temp.store, "Modified", "original text", "note");
        let deleted = note(&temp.store, "Deleted", "previous handoff", "handoff");
        let records = enumerate_records(&temp.store).unwrap();
        write_records_ledger(
            &temp.store,
            &account,
            records.into_iter().map(|row| (row.id, row.hash)).collect(),
        );
        let source = fs::read_to_string(&changed.path).unwrap();
        fs::write(&changed.path, source.replace("original text", "new text")).unwrap();
        fs::remove_file(deleted.path).unwrap();
        note(&temp.store, "Added", "new handoff", "handoff");

        let info = sync_state_info(&temp.store);
        assert_eq!(
            info.staged,
            Some(StagedChanges {
                added: 1,
                modified: 1,
                deleted: 1,
                dirty: 3
            })
        );
        assert_eq!(info.pending_records, Some(2));
    }

    fn write_records_ledger(
        store: &Store,
        account: &CloudAccountV1,
        records: BTreeMap<String, String>,
    ) {
        let state = SyncStateV2 {
            schema: SYNC_STATE_SCHEMA.to_owned(),
            last_sync: "2026-12-28T00:00:00Z".to_owned(),
            account: account_fp(account),
            records,
        };
        fs::create_dir_all(store.root().join("cloud")).unwrap();
        fs::write(
            sync_state_path(store),
            serde_json::to_vec(&state).expect("encode test ledger"),
        )
        .expect("write test ledger");
    }

    fn doc_response() -> TestReply {
        TestReply::status_json(201, json!({}))
    }

    fn conflict_response() -> TestReply {
        TestReply::status_json(
            409,
            json!({
                "schema": "noesora.error/v1",
                "code": "DOCUMENT_REVISION_MISMATCH",
                "message": "The document already exists with different content.",
            }),
        )
    }

    fn existing_document_response(revision: u64) -> TestReply {
        TestReply::json(json!({
            "schema": "noesora.cloud-kb.document/v1",
            "revision": revision,
        }))
    }

    fn update_document_response(revision: u64) -> TestReply {
        TestReply::json(json!({
            "schema": "noesora.cloud-kb.document/v1",
            "revision": revision,
        }))
    }

    #[test]
    fn sync_reports_created_unchanged_and_conflict_then_continues() {
        let temp = TempStore::new();
        let inputs = [
            ("Alpha note", "Alpha body", "note"),
            ("Beta handoff", "Beta body", "handoff"),
            ("Gamma note", "Gamma body", "note"),
        ];
        let mut by_id: BTreeMap<String, (String, noesora_engine::WrittenRecord)> = BTreeMap::new();
        for (title, body, kind) in inputs {
            let write = note(&temp.store, title, body, kind);
            by_id.insert(write.id.clone(), (title.to_owned(), write));
        }
        let mut ids: Vec<String> = by_id.keys().cloned().collect();
        ids.sort();
        let server = TestServer::start(vec![
            doc_response(),
            TestReply::status_json(200, json!({})),
            conflict_response(),
            existing_document_response(4),
            conflict_response(),
        ]);
        let account = test_account(&server.origin);
        let summary = sync_with_token(&temp.store, &account, "fixture-access-token")
            .expect("complete sync with one conflict");
        assert_eq!(summary.records, 3);
        assert_eq!(summary.created, 1);
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.unchanged, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.errors.len(), 1);
        assert_eq!(summary.errors[0].record_id, ids[2]);
        assert_eq!(summary.errors[0].doc_id, doc_id_for_record(&ids[2]));
        assert_eq!(summary.errors[0].code, "DOCUMENT_REVISION_MISMATCH");
        assert_eq!(summary.errors[0].http_status, Some(409));

        let output = sync_output(summary);
        assert_eq!(output.payload["ok"], false);
        assert_eq!(output.payload["command"], "cloud sync");
        assert_eq!(output.payload["created"], 1);
        assert_eq!(output.payload["updated"], 0);
        assert_eq!(output.payload["unchanged"], 1);
        assert_eq!(output.payload["failed"], 1);
        assert_eq!(output.payload["records"], 3);
        assert!(output.payload["error"].is_string());
        assert_eq!(output.payload["code"], "CLOUD_SYNC_INCOMPLETE");
        assert_eq!(output.diagnostics.len(), 1);
        assert_eq!(output.exit, ExitCode::from(2));

        let requests = server.finish();
        assert_eq!(requests.len(), 5);
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, ["PUT", "PUT", "PUT", "GET", "PUT"]);
        let expected_indices = [0usize, 1, 2, 2, 2];
        for (index, request) in requests.iter().enumerate() {
            assert_eq!(
                request.path,
                format!(
                    "/v1/me/kb/documents/{}",
                    doc_id_for_record(&ids[expected_indices[index]])
                )
            );
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-access-token")
            );
        }

        for (index, request) in requests.iter().enumerate().take(3) {
            assert!(request
                .headers
                .get("content-type")
                .is_some_and(|value| value.starts_with("application/json")));
            let body: Value = serde_json::from_slice(&request.body).expect("PUT body JSON");
            let object = body.as_object().expect("PUT object");
            assert_eq!(object.len(), 4);
            assert_eq!(body["schema"], "noesora.cloud-kb.document-write/v1");
            assert_eq!(body["project"], "local");
            let (title, write) = by_id.get(&ids[index]).expect("write by id");
            assert_eq!(body["title"], title.as_str());
            let expected_markdown = fs::read_to_string(&write.path).expect("canonical markdown");
            assert_eq!(body["markdown"], expected_markdown);
            assert!(expected_markdown.starts_with("---\n"));
        }

        assert!(requests[3].body.is_empty());

        assert!(requests[4]
            .headers
            .get("content-type")
            .is_some_and(|value| value.starts_with("application/json")));
        let update_body: Value =
            serde_json::from_slice(&requests[4].body).expect("update body JSON");
        let update_object = update_body.as_object().expect("update object");
        assert_eq!(update_object.len(), 5);
        assert_eq!(update_body["schema"], "noesora.cloud-kb.document-update/v1");
        assert_eq!(update_body["project"], "local");
        let (title, write) = by_id.get(&ids[2]).expect("write by id");
        assert_eq!(update_body["title"], title.as_str());
        let expected_markdown = fs::read_to_string(&write.path).expect("canonical markdown");
        assert_eq!(update_body["markdown"], expected_markdown);
        assert_eq!(update_body["base_revision"], 4);
    }

    #[test]
    fn changed_record_is_updated_in_place_with_base_revision() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Changed note", "Changed body", "note");
        let server = TestServer::start(vec![
            conflict_response(),
            existing_document_response(7),
            update_document_response(8),
        ]);
        let account = test_account(&server.origin);
        let summary = sync_with_token(&temp.store, &account, "fixture-access-token")
            .expect("sync updates the existing document in place");
        assert_eq!(summary.records, 1);
        assert_eq!(summary.created, 0);
        assert_eq!(summary.updated, 1);
        assert_eq!(summary.unchanged, 0);
        assert_eq!(summary.failed, 0);
        assert!(summary.errors.is_empty());
        assert!(summary.synced_hashes.contains_key(&written.id));
        assert!(summary_text(&summary)
            .contains("1 records, 0 created, 1 updated, 0 unchanged, 0 failed"));
        let state = load_sync_state(&temp.store).expect("sync state written");
        assert_eq!(state.schema, SYNC_STATE_SCHEMA);
        assert_eq!(
            state.account,
            super::super::account_fingerprint(
                &account.api_origin,
                &account.issuer,
                &account.client_id
            )
        );
        assert!(state.records.contains_key(&written.id));
        assert_eq!(sync_state_info(&temp.store).pending_records, Some(0));

        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, ["PUT", "GET", "PUT"]);
        let expected_path = format!("/v1/me/kb/documents/{}", doc_id_for_record(&written.id));
        for request in &requests {
            assert_eq!(request.path, expected_path);
        }

        let write_body: Value = serde_json::from_slice(&requests[0].body).expect("write body JSON");
        let write_object = write_body.as_object().expect("write object");
        assert_eq!(write_object.len(), 4);
        assert_eq!(write_body["schema"], "noesora.cloud-kb.document-write/v1");
        assert_eq!(write_body["project"], "local");
        assert_eq!(write_body["title"], "Changed note");
        let expected_markdown = fs::read_to_string(&written.path).expect("canonical markdown");
        assert_eq!(write_body["markdown"], expected_markdown);

        assert!(requests[1].body.is_empty());

        let update_body: Value =
            serde_json::from_slice(&requests[2].body).expect("update body JSON");
        let update_object = update_body.as_object().expect("update object");
        assert_eq!(update_object.len(), 5);
        assert_eq!(update_body["schema"], "noesora.cloud-kb.document-update/v1");
        assert_eq!(update_body["project"], "local");
        assert_eq!(update_body["title"], write_body["title"]);
        assert_eq!(update_body["markdown"], write_body["markdown"]);
        assert_eq!(update_body["base_revision"], 7);
    }

    #[test]
    fn update_conflict_keeps_record_failed() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Conflicting note", "Conflicting body", "note");
        let server = TestServer::start(vec![
            conflict_response(),
            existing_document_response(3),
            conflict_response(),
        ]);
        let account = test_account(&server.origin);
        let summary = sync_with_token(&temp.store, &account, "fixture-access-token")
            .expect("update conflict is reported per record");
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.errors.len(), 1);
        assert_eq!(summary.errors[0].code, "DOCUMENT_REVISION_MISMATCH");
        assert_eq!(summary.errors[0].http_status, Some(409));
        assert!(!summary.synced_hashes.contains_key(&written.id));

        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, ["PUT", "GET", "PUT"]);

        let output = sync_output(summary);
        assert_eq!(output.payload["ok"], false);
        assert_eq!(output.exit, ExitCode::from(2));
    }

    #[test]
    fn missing_document_after_conflict_is_surfaced() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Missing note", "Missing body", "note");
        let server = TestServer::start(vec![
            conflict_response(),
            TestReply::status_json(
                404,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "RESOURCE_NOT_FOUND",
                    "message": "The requested resource was not found.",
                }),
            ),
        ]);
        let account = test_account(&server.origin);
        let summary = sync_with_token(&temp.store, &account, "fixture-access-token")
            .expect("missing document is reported per record");
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.errors.len(), 1);
        assert_eq!(summary.errors[0].code, "RESOURCE_NOT_FOUND");
        assert_eq!(summary.errors[0].http_status, Some(404));
        assert!(!summary.synced_hashes.contains_key(&written.id));

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, ["PUT", "GET"]);
    }

    #[test]
    fn create_path_sends_single_write_and_counts_created() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Fresh note", "Fresh body", "note");
        let server = TestServer::start(vec![doc_response()]);
        let account = test_account(&server.origin);
        let summary = sync_with_token(&temp.store, &account, "fixture-access-token")
            .expect("sync creates the document");
        assert_eq!(summary.records, 1);
        assert_eq!(summary.created, 1);
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.unchanged, 0);
        assert_eq!(summary.failed, 0);
        assert!(summary.synced_hashes.contains_key(&written.id));
        assert!(summary_text(&summary)
            .contains("1 records, 1 created, 0 updated, 0 unchanged, 0 failed"));

        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(
            requests[0].path,
            format!("/v1/me/kb/documents/{}", doc_id_for_record(&written.id))
        );
        let write_body: Value = serde_json::from_slice(&requests[0].body).expect("write body JSON");
        let write_object = write_body.as_object().expect("write object");
        assert_eq!(write_object.len(), 4);
        assert_eq!(write_body["schema"], "noesora.cloud-kb.document-write/v1");
        assert_eq!(write_body["project"], "local");
        assert_eq!(write_body["title"], "Fresh note");
        let expected_markdown = fs::read_to_string(&written.path).expect("canonical markdown");
        assert_eq!(write_body["markdown"], expected_markdown);
    }

    #[test]
    fn record_project_is_propagated_to_create_and_update_requests() {
        let temp = TempStore::new();
        let written =
            note_with_project(&temp.store, "Harbor note", "Harbor body", "note", "harbor");
        let original_markdown = fs::read_to_string(&written.path).expect("canonical markdown");
        let rows = enumerate_records(&temp.store).expect("list records");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].project, "harbor");

        let server = TestServer::start(vec![
            doc_response(),
            conflict_response(),
            existing_document_response(2),
            update_document_response(3),
        ]);
        let account = test_account(&server.origin);
        let first = sync_with_token(&temp.store, &account, "fixture-access-token")
            .expect("first sync creates the document");
        assert_eq!(first.created, 1);
        assert_eq!(first.failed, 0);

        let updated = temp
            .store
            .upsert_record(&RecordInput {
                title: "Harbor note".to_owned(),
                body: "Harbor body updated".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "harbor".to_owned(),
                files: Vec::new(),
            })
            .expect("upsert fixture record");
        assert_eq!(updated.id, written.id);

        let second = sync_with_token(&temp.store, &account, "fixture-access-token")
            .expect("second sync updates the document in place");
        assert_eq!(second.created, 0);
        assert_eq!(second.updated, 1);
        assert_eq!(second.unchanged, 0);
        assert_eq!(second.failed, 0);
        assert!(second.errors.is_empty());

        let requests = server.finish();
        assert_eq!(requests.len(), 4);
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, ["PUT", "PUT", "GET", "PUT"]);
        let expected_path = format!("/v1/me/kb/documents/{}", doc_id_for_record(&written.id));
        for request in &requests {
            assert_eq!(request.path, expected_path);
        }

        let create_body: Value =
            serde_json::from_slice(&requests[0].body).expect("create body JSON");
        let create_object = create_body.as_object().expect("create object");
        assert_eq!(create_object.len(), 4);
        assert_eq!(create_body["schema"], "noesora.cloud-kb.document-write/v1");
        assert_eq!(create_body["project"], "harbor");
        assert_eq!(create_body["title"], "Harbor note");
        assert_eq!(create_body["markdown"], original_markdown);

        let write_body: Value = serde_json::from_slice(&requests[1].body).expect("write body JSON");
        let write_object = write_body.as_object().expect("write object");
        assert_eq!(write_object.len(), 4);
        assert_eq!(write_body["schema"], "noesora.cloud-kb.document-write/v1");
        assert_eq!(write_body["project"], "harbor");
        assert_eq!(write_body["title"], "Harbor note");
        let changed_markdown = fs::read_to_string(&updated.path).expect("changed markdown");
        assert!(changed_markdown.contains("Harbor body updated"));
        assert_eq!(write_body["markdown"], changed_markdown);

        assert_eq!(requests[2].method, "GET");
        assert!(requests[2].body.is_empty());

        let update_body: Value =
            serde_json::from_slice(&requests[3].body).expect("update body JSON");
        let update_object = update_body.as_object().expect("update object");
        assert_eq!(update_object.len(), 5);
        assert_eq!(update_body["schema"], "noesora.cloud-kb.document-update/v1");
        assert_eq!(update_body["project"], "harbor");
        assert_eq!(update_body["base_revision"], 2);
        assert_eq!(update_body["title"], write_body["title"]);
        assert_eq!(update_body["markdown"], write_body["markdown"]);
    }

    #[test]
    fn invalid_record_project_is_omitted_from_write_request() {
        let temp = TempStore::new();
        let written = note(
            &temp.store,
            "Blank project note",
            "Blank project body",
            "note",
        );
        let relative = written
            .path
            .strip_prefix(temp.store.root())
            .expect("record path is under store root")
            .to_string_lossy()
            .into_owned();
        let row = RecordRow {
            id: written.id.clone(),
            kind: "note".to_owned(),
            title: "Blank project note".to_owned(),
            path: relative,
            hash: format!("{:x}", Sha256::digest(fs::read(&written.path).unwrap())),
            project: "   ".to_owned(),
        };
        let server = TestServer::start(vec![doc_response()]);
        let api = CloudApi::new(&server.origin).expect("fixture API client");
        let doc_id = doc_id_for_record(&written.id);
        let outcome = sync_record(&temp.store, &api, "token", &row, &doc_id)
            .expect("record with invalid project syncs without a project");
        assert!(matches!(outcome, SyncedRecord::Created));

        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).expect("write body JSON");
        let object = body.as_object().expect("write object");
        assert_eq!(object.len(), 3);
        assert!(!object.contains_key("project"));

        assert!(cloud_project("").is_none());
        assert!(cloud_project("   ").is_none());
        assert!(cloud_project("bad\0project").is_none());
        let oversized = "p".repeat(super::super::app::MAX_PROJECT_BYTES + 1);
        assert!(cloud_project(&oversized).is_none());
        assert_eq!(cloud_project("local"), Some("local"));
        assert_eq!(cloud_project("harbor"), Some("harbor"));
    }

    #[test]
    fn sync_is_idempotent_with_stable_doc_id_and_incremental_skip() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Repeatable note", "Repeatable body", "note");
        let markdown = fs::read_to_string(&written.path).expect("canonical markdown");
        let sha256 = format!("sha256:{:x}", Sha256::digest(markdown.as_bytes()));
        let server = TestServer::start(vec![
            TestReply::status_json(201, json!({})),
            TestReply::json(json!({
                "schema": "noesora.cloud-kb.document/v1",
                "sha256": sha256,
            })),
        ]);
        let account = test_account(&server.origin);
        let first =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("first sync");
        assert_eq!(first.created, 1);
        assert_eq!(first.unchanged, 0);
        assert_eq!(first.records, 1);
        let second =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("second sync");
        assert_eq!(second.created, 0);
        assert_eq!(second.updated, 0);
        assert_eq!(second.unchanged, 1);
        assert_eq!(second.failed, 0);
        assert_eq!(second.records, 1);
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.method.as_str())
            .collect();
        assert_eq!(methods, ["PUT", "GET"], "second sync must not PUT");
        let expected_path = format!("/v1/me/kb/documents/{}", doc_id_for_record(&written.id));
        assert_eq!(requests[0].path, expected_path);
        assert_eq!(requests[1].path, expected_path);
        let put_body: Value = serde_json::from_slice(&requests[0].body).expect("PUT body JSON");
        assert_eq!(put_body["title"], "Repeatable note");
        assert_eq!(put_body["markdown"], markdown);
        assert!(requests[1].body.is_empty());
    }

    #[test]
    fn unchanged_records_make_zero_puts_and_zero_pacer_steps() {
        let temp = TempStore::new();
        let first = note(&temp.store, "Skip one", "Body one", "note");
        let second = note(&temp.store, "Skip two", "Body two", "note");
        let server = TestServer::start_with(|_origin| {
            let records = enumerate_records(&temp.store).expect("list records");
            let canary = &records[0];
            let canary_sha = format!(
                "sha256:{}",
                canary.hash.strip_prefix("sha256:").unwrap_or(&canary.hash)
            );
            vec![
                doc_response(),
                doc_response(),
                TestReply::json(json!({
                    "schema": "noesora.cloud-kb.document/v1",
                    "sha256": canary_sha,
                })),
            ]
        });
        let account = test_account(&server.origin);
        let first_summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("first sync");
        assert_eq!(first_summary.created, 2);
        let records = enumerate_records(&temp.store).expect("list records");
        assert_eq!(records.len(), 2);
        let canary = &records[0];
        let sleeps = Rc::new(Cell::new(0usize));
        let observed = Rc::clone(&sleeps);
        let mut pacer = Pacer::with_sleeper(Duration::from_millis(1), move |_| {
            observed.set(observed.get() + 1);
        });
        let summary = sync_with_token_with(
            &temp.store,
            &account,
            "fixture-access-token",
            &mut pacer,
            false,
        )
        .expect("incremental sync");
        assert_eq!(summary.created, 0);
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.unchanged, 2);
        assert_eq!(summary.failed, 0);
        assert_eq!(sleeps.get(), 0, "unchanged skips must not pace");
        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].method, "GET");
        assert_eq!(
            requests[2].path,
            format!("/v1/me/kb/documents/{}", doc_id_for_record(&canary.id))
        );
        assert!(first.id != second.id);
    }

    #[test]
    fn full_sync_resends_records_and_ignores_ledger() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Full note", "Full body", "note");
        let server = TestServer::start(vec![doc_response(), doc_response()]);
        let account = test_account(&server.origin);
        sync_with_token(&temp.store, &account, "fixture-access-token").expect("first sync");
        let mut pacer = Pacer::with_sleeper(Duration::ZERO, |_| {});
        let summary = sync_with_token_with(
            &temp.store,
            &account,
            "fixture-access-token",
            &mut pacer,
            true,
        )
        .expect("full sync");
        assert_eq!(summary.created, 1);
        assert_eq!(summary.unchanged, 0);
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.method == "PUT"));
        assert!(written.id.starts_with("nte_"));
    }

    #[test]
    fn changed_record_puts_only_that_record() {
        let temp = TempStore::new();
        let _first = note(&temp.store, "Stable note", "Stable body", "note");
        let _second = note(&temp.store, "Changed note", "Changed body", "note");
        let server = TestServer::start_with(|_origin| {
            let records = enumerate_records(&temp.store).expect("list records");
            let canary_sha = format!(
                "sha256:{}",
                records[0]
                    .hash
                    .strip_prefix("sha256:")
                    .unwrap_or(&records[0].hash)
            );
            vec![
                doc_response(),
                doc_response(),
                TestReply::json(json!({
                    "schema": "noesora.cloud-kb.document/v1",
                    "sha256": canary_sha,
                })),
                doc_response(),
            ]
        });
        let account = test_account(&server.origin);
        sync_with_token(&temp.store, &account, "fixture-access-token").expect("first sync");
        let records = enumerate_records(&temp.store).expect("list records");
        let changed = &records[1];
        let mut state = load_sync_state(&temp.store).expect("ledger");
        state.records.insert(changed.id.clone(), "0".repeat(64));
        write_records_ledger(&temp.store, &account, state.records);
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("second sync");
        assert_eq!(summary.created, 1);
        assert_eq!(summary.unchanged, 1);
        assert_eq!(summary.failed, 0);
        let requests = server.finish();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[2].method, "GET");
        assert_eq!(requests[3].method, "PUT");
        assert_eq!(
            requests[3].path,
            format!("/v1/me/kb/documents/{}", doc_id_for_record(&changed.id))
        );
    }

    #[test]
    fn failed_record_is_not_ledgered_and_retries() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Retry note", "Retry body", "note");
        let server = TestServer::start(vec![
            TestReply::status_json(
                500,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "SERVICE_UNAVAILABLE",
                    "message": "temporary failure",
                }),
            ),
            doc_response(),
        ]);
        let account = test_account(&server.origin);
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("failed sync");
        assert_eq!(summary.failed, 1);
        assert!(!summary.synced_hashes.contains_key(&written.id));
        let state = load_sync_state(&temp.store).expect("ledger written");
        assert!(!state.records.contains_key(&written.id));
        assert_eq!(sync_state_info(&temp.store).pending_records, Some(1));

        let retry =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("retry sync");
        assert_eq!(retry.created, 1);
        assert_eq!(retry.failed, 0);
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.method == "PUT"));
        let state = load_sync_state(&temp.store).expect("ledger after retry");
        assert!(state.records.contains_key(&written.id));
        assert_eq!(sync_state_info(&temp.store).pending_records, Some(0));
    }

    #[test]
    fn ledger_merge_carries_local_prior_and_prunes_deleted_and_failed() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Ledger note", "Ledger body", "note");
        let account = test_account("https://api.noesora.xyz");
        let records = BTreeMap::from([
            (written.id.clone(), "prior-hash".to_owned()),
            ("nte_deleted".to_owned(), "dead-hash".to_owned()),
        ]);
        write_records_ledger(&temp.store, &account, records);
        let mut summary = SyncSummary::empty();
        summary.records = 1;
        write_sync_state(&temp.store, &account, &summary, false).expect("merge prior");
        let state = load_sync_state(&temp.store).expect("ledger");
        assert_eq!(
            state.records.get(&written.id).map(String::as_str),
            Some("prior-hash")
        );
        assert!(!state.records.contains_key("nte_deleted"));

        summary.errors.push(SyncRecordError {
            record_id: written.id.clone(),
            doc_id: doc_id_for_record(&written.id),
            code: "SERVICE_UNAVAILABLE".to_owned(),
            error: "failed".to_owned(),
            http_status: Some(500),
        });
        write_sync_state(&temp.store, &account, &summary, false).expect("drop failed");
        let state = load_sync_state(&temp.store).expect("ledger after failure");
        assert!(!state.records.contains_key(&written.id));
    }

    #[test]
    fn v1_corrupt_and_mismatched_ledgers_are_not_trusted() {
        // v1 ledger: readable for status, but records are never trusted for skip.
        let temp = TempStore::new();
        let written = note(&temp.store, "Legacy note", "Legacy body", "note");
        let local_hash = enumerate_records(&temp.store).unwrap()[0].hash.clone();
        let cloud_dir = temp.store.root().join("cloud");
        fs::create_dir_all(&cloud_dir).unwrap();
        fs::write(
            sync_state_path(&temp.store),
            format!(
                r#"{{"schema":"noesora.cloud-sync-state/v1","last_sync":"2026-12-01T00:00:00Z","records":{{"{}":"{}"}}}}"#,
                written.id, local_hash
            ),
        )
        .unwrap();
        let info = sync_state_info(&temp.store);
        assert_eq!(info.last_sync.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert_eq!(info.pending_records, Some(1));
        let server = TestServer::start(vec![doc_response()]);
        let account = test_account(&server.origin);
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("sync legacy");
        assert_eq!(summary.created, 1);
        assert!(summary
            .ledger_diagnostics
            .iter()
            .any(|line| line.contains("previous schema")));
        assert_eq!(server.finish().len(), 1, "legacy ledger must not skip");

        // Corrupt JSON is ignored and triggers a full sync.
        let temp = TempStore::new();
        let _written = note(&temp.store, "Corrupt note", "Corrupt body", "note");
        let cloud_dir = temp.store.root().join("cloud");
        fs::create_dir_all(&cloud_dir).unwrap();
        fs::write(sync_state_path(&temp.store), b"not json").unwrap();
        let server = TestServer::start(vec![doc_response()]);
        let account = test_account(&server.origin);
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("sync corrupt");
        assert_eq!(summary.created, 1);
        assert!(summary
            .ledger_diagnostics
            .iter()
            .any(|line| line.contains("not valid JSON")));
        assert_eq!(server.finish().len(), 1);

        // v2 ledger bound to another account is ignored and overwritten.
        let temp = TempStore::new();
        let _written = note(&temp.store, "Mismatch note", "Mismatch body", "note");
        let local_hash = enumerate_records(&temp.store).unwrap()[0].hash.clone();
        let server = TestServer::start(vec![doc_response()]);
        let account = test_account(&server.origin);
        let other = test_account("https://other.invalid");
        write_records_ledger(
            &temp.store,
            &other,
            BTreeMap::from([(
                enumerate_records(&temp.store).unwrap()[0].id.clone(),
                local_hash,
            )]),
        );
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("sync mismatch");
        assert_eq!(summary.created, 1);
        assert!(summary
            .ledger_diagnostics
            .iter()
            .any(|line| line.contains("different Cloud account")));
        assert_eq!(server.finish().len(), 1);
        let state = load_sync_state(&temp.store).expect("overwritten ledger");
        assert_eq!(state.account, account_fp(&account));
    }

    #[test]
    fn canary_probe_handles_404_variants_and_sha_mismatch() {
        // The real server answers a missing Cloud KB document with
        // RESOURCE_NOT_FOUND; the probe must invalidate the ledger and resend.
        let temp = TempStore::new();
        let _written = note(&temp.store, "Canary note", "Canary body", "note");
        let server = TestServer::start(vec![
            TestReply::status_json(
                404,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "RESOURCE_NOT_FOUND",
                    "message": "not found",
                }),
            ),
            doc_response(),
        ]);
        let account = test_account(&server.origin);
        let record = enumerate_records(&temp.store).unwrap()[0].clone();
        write_records_ledger(
            &temp.store,
            &account,
            BTreeMap::from([(record.id.clone(), record.hash.clone())]),
        );
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("missing 404");
        assert_eq!(summary.created, 1);
        let requests = server.finish();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            ["GET", "PUT"]
        );

        // A specific missing-document 404 invalidates the ledger and resends.
        let temp = TempStore::new();
        let _written = note(&temp.store, "Missing doc", "Missing body", "note");
        let server = TestServer::start(vec![
            TestReply::status_json(
                404,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "DOCUMENT_NOT_FOUND",
                    "message": "document missing",
                }),
            ),
            doc_response(),
        ]);
        let account = test_account(&server.origin);
        let record = enumerate_records(&temp.store).unwrap()[0].clone();
        write_records_ledger(
            &temp.store,
            &account,
            BTreeMap::from([(record.id.clone(), record.hash.clone())]),
        );
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("missing doc");
        assert_eq!(summary.created, 1);
        let requests = server.finish();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            ["GET", "PUT"]
        );

        // A 200 document with a different sha256 invalidates the ledger.
        let temp = TempStore::new();
        let _written = note(&temp.store, "Changed remote", "Changed remote body", "note");
        let server = TestServer::start(vec![
            TestReply::json(json!({
                "schema": "noesora.cloud-kb.document/v1",
                "sha256": format!("sha256:{}", "0".repeat(64)),
            })),
            doc_response(),
        ]);
        let account = test_account(&server.origin);
        let record = enumerate_records(&temp.store).unwrap()[0].clone();
        write_records_ledger(
            &temp.store,
            &account,
            BTreeMap::from([(record.id.clone(), record.hash.clone())]),
        );
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("remote sha");
        assert_eq!(summary.created, 1);
        let requests = server.finish();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            ["GET", "PUT"]
        );
    }

    #[test]
    fn cloud_sync_command_skips_when_lock_held() {
        let temp = TempStore::new();
        let guard = super::super::sync_lock::acquire(&temp.store)
            .expect("acquire lock")
            .expect("lock available");
        let output = sync(&temp.store, true, false).expect("skipped sync");
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "cloud sync");
        assert_eq!(output.payload["skipped"], "another sync is running");
        assert_eq!(output.exit, ExitCode::SUCCESS);
        assert!(output.text.contains("skipped"));
        drop(guard);
        assert!(!temp.store.root().join("cloud/sync.lock").exists());
    }

    #[test]
    fn cloud_sync_recovers_stale_lock_and_releases_on_error() {
        let temp = TempStore::new();
        let cloud_dir = temp.store.root().join("cloud");
        fs::create_dir_all(&cloud_dir).unwrap();
        let lock = cloud_dir.join("sync.lock");
        fs::write(&lock, "pid=4294967295\nstarted=1\n").unwrap();
        let error = sync(&temp.store, true, false).expect_err("login required after recovery");
        assert_eq!(error.code, "CLOUD_LOGIN_REQUIRED");
        assert!(!lock.exists(), "lock must be released on error paths");
    }

    #[test]
    fn sync_retries_once_with_refreshed_row_after_mid_sync_update() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Race note", "First body", "note");
        let mut rows = enumerate_records(&temp.store).expect("list records");
        let stale = rows.remove(0);
        let updated = temp
            .store
            .upsert_record(&RecordInput {
                title: "Race note".to_owned(),
                body: "Second body".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "local".to_owned(),
                files: Vec::new(),
            })
            .expect("upsert fixture record");
        assert_eq!(updated.id, written.id);

        let server = TestServer::start(vec![TestReply::status_json(201, json!({}))]);
        let api = CloudApi::new(&server.origin).expect("fixture API client");
        let doc_id = doc_id_for_record(&written.id);
        let retry_buffer = crate::progress::test_support::configure(
            crate::progress::ProgressMode::Always,
            false,
            false,
            true,
            false,
        );
        let (outcome, synced) = sync_record_refreshed(&temp.store, &api, "token", &stale, &doc_id)
            .expect("refreshed row is synced on retry");
        crate::progress::reset();
        let retry_log = retry_buffer.text();
        assert!(
            retry_log.contains("! retry records:"),
            "retry progress line missing: {retry_log}"
        );
        assert!(
            retry_log.contains("refreshing"),
            "retry progress message missing: {retry_log}"
        );
        assert!(
            !retry_log.contains("token"),
            "retry progress leaked the access token: {retry_log}"
        );
        assert!(matches!(outcome, SyncedRecord::Created));
        assert_eq!(synced.id, written.id);
        assert_ne!(synced.hash, stale.hash);

        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).expect("PUT body JSON");
        assert!(body["markdown"]
            .as_str()
            .expect("markdown")
            .contains("Second body"));
    }

    #[test]
    fn sync_hash_mismatch_retry_fails_when_file_stays_unindexed() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Unindexed note", "Indexed body", "note");
        let mut rows = enumerate_records(&temp.store).expect("list records");
        let row = rows.remove(0);
        fs::write(&written.path, "changed on disk without reindex").expect("rewrite record file");

        let server = TestServer::start(vec![TestReply::status_json(201, json!({}))]);
        let api = CloudApi::new(&server.origin).expect("fixture API client");
        let doc_id = doc_id_for_record(&written.id);
        let error = match sync_record_refreshed(&temp.store, &api, "token", &row, &doc_id) {
            Ok(_) => panic!("a record whose bytes stay unindexed must not upload"),
            Err(error) => error,
        };
        assert_eq!(error.code, "RECORD_HASH_MISMATCH");
        assert!(server.finish().is_empty());
    }

    #[test]
    fn document_ids_are_stable_uuid_like_and_domain_separated() {
        let first = doc_id_for_record("nte_fixture");
        assert_eq!(first, doc_id_for_record("nte_fixture"));
        assert_eq!(first, "doc_a152c8a2-a537-8656-b8d2-e292a664d990");
        assert_eq!(
            doc_id_for_record("nte_alpha"),
            "doc_09d92e0f-768e-8508-9855-8aa81f036da3"
        );
        assert_ne!(first, doc_id_for_record("nte_alpha"));
        assert!(super::super::api::is_doc_id(&first));
        let uuid = first.strip_prefix("doc_").unwrap();
        assert_eq!(uuid.as_bytes()[14], b'8');
        assert!(matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn unsafe_paths_missing_files_hash_mismatch_and_invalid_documents_never_upload() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Safe note", "Safe body", "note");
        let relative = written
            .path
            .strip_prefix(temp.store.root())
            .expect("record path is under store root")
            .to_string_lossy()
            .into_owned();
        let good_row = RecordRow {
            id: written.id.clone(),
            kind: "note".to_owned(),
            title: "Safe note".to_owned(),
            path: relative.clone(),
            hash: format!("{:x}", Sha256::digest(fs::read(&written.path).unwrap())),
            project: "local".to_owned(),
        };
        let server = TestServer::start(vec![TestReply::status_json(201, json!({}))]);
        let api = CloudApi::new(&server.origin).expect("fixture API client");
        let doc_id = doc_id_for_record(&written.id);

        let mut row = good_row.clone();
        row.hash = "0".repeat(64);
        let error = sync_record(&temp.store, &api, "token", &row, &doc_id)
            .expect_err("hash mismatch is rejected");
        assert_eq!(error.code, "RECORD_HASH_MISMATCH");

        for path in [
            "../escape.md",
            "/etc/passwd",
            "records/../escape.md",
            "other/notes/a.md",
        ] {
            let mut row = good_row.clone();
            row.path = path.to_owned();
            let error = sync_record(&temp.store, &api, "token", &row, &doc_id)
                .expect_err("unsafe path is rejected");
            assert_eq!(error.code, "UNSAFE_RECORD_PATH", "path {path}");
        }
        let mut row = good_row.clone();
        row.path = "records/notes/missing.md".to_owned();
        let error = sync_record(&temp.store, &api, "token", &row, &doc_id)
            .expect_err("missing file is rejected");
        assert_eq!(error.code, "RECORD_READ_FAILED");

        let mut row = good_row.clone();
        row.kind = "session".to_owned();
        let error = sync_record(&temp.store, &api, "token", &row, &doc_id)
            .expect_err("non record kind is rejected");
        assert_eq!(error.code, "UNSUPPORTED_RECORD_KIND");

        // An oversized title is clamped for the Cloud rather than poisoning sync;
        // every rejected record above must not have uploaded (only this one PUT).
        let mut row = good_row.clone();
        row.title = "x".repeat(201);
        sync_record(&temp.store, &api, "token", &row, &doc_id)
            .expect("oversized title is clamped and uploaded");
        let requests = server.finish();
        assert_eq!(requests.len(), 1, "rejected records must not upload");
        let body: Value = serde_json::from_slice(&requests[0].body).expect("PUT body JSON");
        assert_eq!(
            body["title"]
                .as_str()
                .expect("title")
                .encode_utf16()
                .count(),
            200
        );
    }

    #[test]
    fn sync_paginates_all_records_in_pages_of_100() {
        let temp = TempStore::new();
        for index in 0..101 {
            note(
                &temp.store,
                &format!("Paged note {index:03}"),
                &format!("Unique body {index:03}"),
                "note",
            );
        }
        let server = TestServer::start(
            (0..101)
                .map(|_| TestReply::status_json(201, json!({})))
                .collect(),
        );
        let account = test_account(&server.origin);
        let summary =
            sync_with_token(&temp.store, &account, "fixture-access-token").expect("sync all pages");
        assert_eq!(summary.records, 101);
        assert_eq!(summary.created, 101);
        assert_eq!(summary.failed, 0);
        let requests = server.finish();
        assert_eq!(requests.len(), 101);
        let paths: BTreeSet<&str> = requests
            .iter()
            .map(|request| request.path.as_str())
            .collect();
        assert_eq!(paths.len(), 101);
    }

    #[test]
    fn cloud_title_is_clamped_and_sanitized() {
        let long = format!("{{\"goal\":\"{}\"}}", "x".repeat(400));
        let clamped = sanitize_cloud_title(&long);
        assert!(clamped.encode_utf16().count() <= MAX_TITLE_UTF16_UNITS);
        assert!(!clamped.is_empty());

        assert_eq!(sanitize_cloud_title("  "), "Untitled record");
        assert_eq!(sanitize_cloud_title("a\0b"), "a b");
        assert_eq!(sanitize_cloud_title("Cache policy"), "Cache policy");
    }

    #[test]
    fn sanitized_long_title_passes_validation() {
        let raw = "y".repeat(300);
        let title = sanitize_cloud_title(&raw);
        assert_eq!(title.encode_utf16().count(), MAX_TITLE_UTF16_UNITS);
        assert!(validate_document(&title, "body").is_ok());
    }

    #[test]
    fn sync_writes_state_before_brain_and_keeps_it_on_brain_error() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Ordered note", "Ordered body", "note");
        let server = TestServer::start(vec![doc_response()]);
        let account = test_account(&server.origin);
        let output = sync_with_credentials_and_brain(
            &temp.store,
            &account,
            "fixture-access-token",
            false,
            |store, _api, _token, _account, _force_full| {
                let state = load_sync_state(store).expect("state written before brain");
                assert!(state.records.contains_key(&written.id));
                assert_eq!(sync_state_info(store).pending_records, Some(0));
                Ok(super::super::brain_sync::BrainSyncSummary::default())
            },
        )
        .expect("sync succeeds");
        assert_eq!(output.exit, ExitCode::SUCCESS);
        assert_eq!(server.finish().len(), 1);
        assert_eq!(sync_state_info(&temp.store).pending_records, Some(0));

        let temp = TempStore::new();
        let written = note(&temp.store, "Brain failure note", "Body", "note");
        let server = TestServer::start(vec![doc_response()]);
        let account = test_account(&server.origin);
        let error = sync_with_credentials_and_brain(
            &temp.store,
            &account,
            "fixture-access-token",
            false,
            |_store, _api, _token, _account, _force_full| {
                Err(CloudError::new("BRAIN_FAILED", "brain failed"))
            },
        )
        .expect_err("brain error is returned");
        assert_eq!(error.code, "BRAIN_FAILED");
        assert_eq!(server.finish().len(), 1);
        let state = load_sync_state(&temp.store).expect("state survives brain error");
        assert!(state.records.contains_key(&written.id));
        assert_eq!(sync_state_info(&temp.store).pending_records, Some(0));
    }

    fn run_sync_child() {
        let temp = TempStore::new();
        note(&temp.store, "Json sync note", "Json sync body", "note");
        let server = TestServer::start(vec![doc_response(), TestReply::json(json!({}))]);
        let account = test_account(&server.origin);
        let output = sync_with_credentials(&temp.store, &account, "fixture-access-token", false)
            .expect("sync succeeds");
        assert_eq!(output.exit, ExitCode::SUCCESS, "{}", output.payload);
        assert_eq!(server.finish().len(), 2);
    }

    #[test]
    fn cloud_sync_progress_reports_records_and_brain_batches_without_secrets() {
        let temp = TempStore::new();
        note(&temp.store, "Progress note", "Progress body", "note");
        let server = TestServer::start(vec![doc_response(), TestReply::json(json!({}))]);
        let account = test_account(&server.origin);
        let progress_buffer = crate::progress::test_support::configure(
            crate::progress::ProgressMode::Always,
            true,
            false,
            true,
            false,
        );
        let output = sync_with_credentials(&temp.store, &account, "fixture-access-token", false)
            .expect("sync succeeds");
        crate::progress::reset();
        assert_eq!(output.exit, ExitCode::SUCCESS, "{}", output.payload);
        let log = progress_buffer.text();
        assert!(log.contains("• records:"), "records stage missing: {log}");
        assert!(log.contains("1/1"), "records batch counter missing: {log}");
        assert!(log.contains("✓ records:"), "records finish missing: {log}");
        assert!(log.contains("• brain:"), "brain stage missing: {log}");
        assert!(log.contains("✓ brain:"), "brain finish missing: {log}");
        assert!(log.contains(" ["), "timing suffix missing: {log}");
        assert!(
            !log.contains("fixture-access-token"),
            "progress leaked the access token: {log}"
        );
    }

    #[test]
    fn json_sync_has_empty_stderr_on_success() {
        let test_name = "cloud::sync::tests::json_sync_has_empty_stderr_on_success";
        match std::env::var("NOESORA_SYNC_STDERR_CHILD").as_deref() {
            Ok("quiet") => {
                run_sync_child();
                return;
            }
            Ok("progress") => {
                crate::progress::configure_with_writer(
                    crate::progress::ProgressConfig {
                        mode: crate::progress::ProgressMode::Always,
                        verbose: false,
                        stderr_is_tty: false,
                        spinner_allowed: true,
                        quiet_by_default: false,
                    },
                    Box::new(std::io::stderr()),
                );
                run_sync_child();
                crate::progress::reset();
                return;
            }
            _ => {}
        }
        let exe = std::env::current_exe().expect("current test binary");
        let child = |mode: &str| {
            std::process::Command::new(&exe)
                .args([test_name, "--exact", "--nocapture"])
                .env("NOESORA_SYNC_STDERR_CHILD", mode)
                .output()
                .expect("run sync child")
        };
        let quiet = child("quiet");
        assert!(
            quiet.status.success(),
            "quiet child failed: {}",
            String::from_utf8_lossy(&quiet.stderr)
        );
        assert!(
            quiet.stderr.is_empty(),
            "JSON sync stderr not empty: {}",
            String::from_utf8_lossy(&quiet.stderr)
        );
        let progress = child("progress");
        assert!(
            progress.status.success(),
            "progress child failed: {}",
            String::from_utf8_lossy(&progress.stderr)
        );
        assert!(
            String::from_utf8_lossy(&progress.stderr).contains("records"),
            "text sync progress missing: {}",
            String::from_utf8_lossy(&progress.stderr)
        );
        assert!(
            String::from_utf8_lossy(&progress.stderr).contains("1/1"),
            "text sync progress missing record counter: {}",
            String::from_utf8_lossy(&progress.stderr)
        );
    }

    #[test]
    fn sanitize_cloud_title_respects_utf16_boundaries_for_astral_chars() {
        let emoji = "😀";
        assert_eq!(emoji.encode_utf16().count(), 2);

        // 199 ASCII + one astral character (2 units) = 201 > 200: emoji dropped.
        let dropped_input = format!("{}😀", "a".repeat(199));
        let dropped = sanitize_cloud_title(&dropped_input);
        assert_eq!(dropped, "a".repeat(199));
        assert_eq!(dropped.encode_utf16().count(), 199);
        assert!(std::str::from_utf8(dropped.as_bytes()).is_ok());
        assert!(validate_document(&dropped, "body").is_ok());

        // 198 ASCII + emoji (2 units) = 200: emoji kept, trailing ASCII dropped.
        let kept_input = format!("{}😀b", "a".repeat(198));
        let kept = sanitize_cloud_title(&kept_input);
        let expected = format!("{}😀", "a".repeat(198));
        assert_eq!(kept, expected);
        assert_eq!(kept.encode_utf16().count(), 200);
        assert!(kept.ends_with(emoji));
        assert!(std::str::from_utf8(kept.as_bytes()).is_ok());
        assert!(validate_document(&kept, "body").is_ok());
    }
}
