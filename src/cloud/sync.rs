//! One-way sync of local note/handoff records to the personal Cloud KB.
//!
//! The pinned Engine revision has no record revision history: its `records`
//! table contains one current row for each canonical note or handoff, so no
//! `record_current` filter applies. The full canonical record Markdown file,
//! including front matter, is sent unchanged. The document ID is derived from
//! the record ID, so re-running sync cannot create duplicate documents.

use std::collections::BTreeMap;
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

pub(crate) fn sync(store: &Store, json_output: bool) -> Result<CloudOutput, CloudError> {
    let (account, token) = auth::authenticated_token(store)?;
    sync_with_credentials(store, &account, &token, !json_output)
}

fn sync_with_credentials(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
    show_progress: bool,
) -> Result<CloudOutput, CloudError> {
    sync_with_credentials_and_brain(store, account, token, show_progress, |store, api, token| {
        super::brain_sync::sync_brain(store, api, token)
    })
}

fn sync_with_credentials_and_brain<B>(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
    show_progress: bool,
    run_brain: B,
) -> Result<CloudOutput, CloudError>
where
    B: FnOnce(&Store, &CloudApi, &str) -> Result<super::brain_sync::BrainSyncSummary, CloudError>,
{
    let mut pacer = Pacer::new(super::pacing::configured_pause());
    let mut summary = sync_with_token_with(store, account, token, &mut pacer, show_progress)?;
    let mut state_diagnostics = Vec::new();
    if let Err(error) = write_sync_state(store, &summary) {
        state_diagnostics.push(state_write_diagnostic(&error));
    }
    let api = CloudApi::new(&account.api_origin)?;
    let brain = match run_brain(store, &api, token) {
        Ok(brain) => brain,
        Err(error) => return Err(error),
    };
    let brain_changed = brain.nodes_created
        + brain.nodes_updated
        + brain.nodes_unchanged
        + brain.edges_created
        + brain.edges_updated
        + brain.edges_unchanged
        + brain.failed_batches
        > 0;
    summary.nodes_created = brain.nodes_created;
    summary.nodes_updated = brain.nodes_updated;
    summary.nodes_unchanged = brain.nodes_unchanged;
    summary.edges_created = brain.edges_created;
    summary.edges_updated = brain.edges_updated;
    summary.edges_unchanged = brain.edges_unchanged;
    summary.failed_batches = brain.failed_batches;
    summary.brain_errors = brain.errors;
    if brain_changed {
        if let Err(error) = write_sync_state(store, &summary) {
            state_diagnostics.push(state_write_diagnostic(&error));
        }
    }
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
    sync_with_token_with(store, account, token, &mut pacer, true)
}

/// Sync records to the Cloud KB, pacing between record PUT requests.
pub(crate) fn sync_with_token_with<S>(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
    pacer: &mut Pacer<S>,
    show_progress: bool,
) -> Result<SyncSummary, CloudError>
where
    S: FnMut(Duration),
{
    let api = CloudApi::new(&account.api_origin)?;
    let records = enumerate_records(store)?;
    let mut summary = SyncSummary {
        created: 0,
        updated: 0,
        unchanged: 0,
        failed: 0,
        records: records.len(),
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
    };
    let total = records.len();
    if show_progress {
        eprintln!("cloud sync: syncing records... 0/{total}");
    }
    for (index, record) in records.into_iter().enumerate() {
        pacer.step();
        let doc_id = doc_id_for_record(&record.id);
        match sync_record(store, &api, token, &record, &doc_id) {
            Ok(SyncedRecord::Created) => {
                summary.created += 1;
                summary.synced_hashes.insert(record.id, record.hash);
            }
            Ok(SyncedRecord::Updated) => {
                summary.updated += 1;
                summary.synced_hashes.insert(record.id, record.hash);
            }
            Ok(SyncedRecord::Unchanged) => {
                summary.unchanged += 1;
                summary.synced_hashes.insert(record.id, record.hash);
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
        if show_progress {
            eprintln!("cloud sync: syncing records... {}/{total}", index + 1);
        }
    }
    Ok(summary)
}

/// Enumerate only current note and handoff records through the Engine query API.
fn enumerate_records(store: &Store) -> Result<Vec<RecordRow>, CloudError> {
    let mut records = Vec::new();
    let mut offset = 0usize;
    loop {
        let sql = format!(
            "SELECT id, kind, title, path, hash FROM records \
             WHERE kind IN ('note', 'handoff') ORDER BY id LIMIT {PAGE_SIZE} OFFSET {offset}"
        );
        let page = store.query(&sql).map_err(|error| {
            CloudError::new(
                "CLOUD_LOCAL_STORE",
                format!("Could not list local records: {error}"),
            )
        })?;
        if page.columns != ["id", "kind", "title", "path", "hash"] {
            return Err(CloudError::new(
                "CLOUD_LOCAL_STORE",
                "Local record listing returned unexpected columns.",
            ));
        }
        let count = page.rows.len();
        for row in page.rows {
            if row.len() != 5 {
                return Err(CloudError::new(
                    "CLOUD_LOCAL_STORE",
                    "Local record listing returned an unexpected row.",
                ));
            }
            let [id, kind, title, path, hash] = <[String; 5]>::try_from(row).map_err(|_| {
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
            });
        }
        if count < PAGE_SIZE {
            break;
        }
        offset += count;
    }
    Ok(records)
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
    validate_document(&cloud_title, markdown)?;
    match api.put_document(token, doc_id, &cloud_title, markdown)? {
        PutOutcome::Created(_) => Ok(SyncedRecord::Created),
        PutOutcome::Unchanged(_) => Ok(SyncedRecord::Unchanged),
        PutOutcome::Conflict(error) if error.code == "DOCUMENT_REVISION_MISMATCH" => {
            update_existing_document(api, token, doc_id, &cloud_title, markdown)
        }
        PutOutcome::Conflict(error) => Err(error),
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
    api.update_document(token, doc_id, title, markdown, base_revision)?;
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

const SYNC_STATE_SCHEMA: &str = "noesora.cloud-sync-state/v1";

/// Last confirmed Cloud sync: when it ran and which record hashes reached
/// the Cloud KB. Lives beside the non-secret account sidecar.
#[derive(Serialize, Deserialize)]
pub(crate) struct SyncStateV1 {
    pub schema: String,
    pub last_sync: String,
    pub records: BTreeMap<String, String>,
}

/// Sync-state view for `cloud status`: last sync time and how many local
/// records are not yet confirmed in the Cloud KB.
pub(crate) struct SyncStateInfo {
    pub last_sync: Option<String>,
    pub pending_records: Option<usize>,
}

fn sync_state_path(store: &Store) -> PathBuf {
    store.root().join("cloud").join("sync-state.json")
}

fn load_sync_state(store: &Store) -> Option<SyncStateV1> {
    let bytes = fs::read(sync_state_path(store)).ok()?;
    let state: SyncStateV1 = serde_json::from_slice(&bytes).ok()?;
    (state.schema == SYNC_STATE_SCHEMA).then_some(state)
}

/// Persist the confirmed-sync ledger after a sync run. Only records that
/// reached the Cloud KB (created, updated, or unchanged) are listed, so anything
/// missing or changed since counts as pending.
pub(crate) fn write_sync_state(store: &Store, summary: &SyncSummary) -> Result<(), CloudError> {
    let state = SyncStateV1 {
        schema: SYNC_STATE_SCHEMA.to_owned(),
        last_sync: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        records: summary.synced_hashes.clone(),
    };
    let bytes = serde_json::to_vec(&state)
        .map_err(|_| CloudError::new("CLOUD_LOCAL_IO", "Could not encode the Cloud sync state."))?;
    super::local::write_private_bytes(&sync_state_path(store), &bytes, ".sync-state.json")
}

/// Offline sync-state summary for `cloud status`; never touches the network.
pub(crate) fn sync_state_info(store: &Store) -> SyncStateInfo {
    let state = load_sync_state(store);
    let last_sync = state.as_ref().map(|state| state.last_sync.clone());
    let pending_records = match enumerate_records(store) {
        Ok(records) => {
            let empty = BTreeMap::new();
            let synced = state.as_ref().map(|state| &state.records).unwrap_or(&empty);
            Some(
                records
                    .iter()
                    .filter(|record| synced.get(&record.id) != Some(&record.hash))
                    .count(),
            )
        }
        Err(_) => None,
    };
    SyncStateInfo {
        last_sync,
        pending_records,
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
    use std::collections::{BTreeMap, BTreeSet};
    use std::process::ExitCode;

    fn note(store: &Store, title: &str, body: &str, kind: &str) -> noesora_engine::WrittenRecord {
        store
            .write_record(&RecordInput {
                title: title.to_owned(),
                body: body.to_owned(),
                kind: kind.to_owned(),
                status: "open".to_owned(),
                project: "local".to_owned(),
                files: Vec::new(),
            })
            .expect("write fixture record")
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
            assert_eq!(object.len(), 3);
            assert_eq!(body["schema"], "noesora.cloud-kb.document-write/v1");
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
        assert_eq!(update_object.len(), 4);
        assert_eq!(update_body["schema"], "noesora.cloud-kb.document-update/v1");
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
        write_sync_state(&temp.store, &summary).expect("write sync state");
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
        assert_eq!(write_object.len(), 3);
        assert_eq!(write_body["schema"], "noesora.cloud-kb.document-write/v1");
        assert_eq!(write_body["title"], "Changed note");
        let expected_markdown = fs::read_to_string(&written.path).expect("canonical markdown");
        assert_eq!(write_body["markdown"], expected_markdown);

        assert!(requests[1].body.is_empty());

        let update_body: Value =
            serde_json::from_slice(&requests[2].body).expect("update body JSON");
        let update_object = update_body.as_object().expect("update object");
        assert_eq!(update_object.len(), 4);
        assert_eq!(update_body["schema"], "noesora.cloud-kb.document-update/v1");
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
        assert_eq!(write_object.len(), 3);
        assert_eq!(write_body["schema"], "noesora.cloud-kb.document-write/v1");
        assert_eq!(write_body["title"], "Fresh note");
        let expected_markdown = fs::read_to_string(&written.path).expect("canonical markdown");
        assert_eq!(write_body["markdown"], expected_markdown);
    }

    #[test]
    fn sync_is_idempotent_with_stable_doc_id_and_exact_request_shape() {
        let temp = TempStore::new();
        let written = note(&temp.store, "Repeatable note", "Repeatable body", "note");
        let server = TestServer::start(vec![
            TestReply::status_json(201, json!({})),
            TestReply::status_json(200, json!({})),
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
        assert_eq!(second.unchanged, 1);
        assert_eq!(second.failed, 0);
        assert_eq!(second.records, 1);
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, requests[1].path);
        assert_eq!(
            requests[0].path,
            format!("/v1/me/kb/documents/{}", doc_id_for_record(&written.id))
        );
        assert_eq!(requests[0].body, requests[1].body);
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
            |store, _api, _token| {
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
            |_store, _api, _token| Err(CloudError::new("BRAIN_FAILED", "brain failed")),
        )
        .expect_err("brain error is returned");
        assert_eq!(error.code, "BRAIN_FAILED");
        assert_eq!(server.finish().len(), 1);
        let state = load_sync_state(&temp.store).expect("state survives brain error");
        assert!(state.records.contains_key(&written.id));
        assert_eq!(sync_state_info(&temp.store).pending_records, Some(0));
    }

    fn run_sync_child(show_progress: bool) {
        let temp = TempStore::new();
        note(&temp.store, "Json sync note", "Json sync body", "note");
        let server = TestServer::start(vec![doc_response(), TestReply::json(json!({}))]);
        let account = test_account(&server.origin);
        let output =
            sync_with_credentials(&temp.store, &account, "fixture-access-token", show_progress)
                .expect("sync succeeds");
        assert_eq!(output.exit, ExitCode::SUCCESS, "{}", output.payload);
        assert_eq!(server.finish().len(), 2);
    }

    #[test]
    fn json_sync_has_empty_stderr_on_success() {
        let test_name = "cloud::sync::tests::json_sync_has_empty_stderr_on_success";
        match std::env::var("NOESORA_SYNC_STDERR_CHILD").as_deref() {
            Ok("quiet") => {
                run_sync_child(false);
                return;
            }
            Ok("progress") => {
                run_sync_child(true);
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
            String::from_utf8_lossy(&progress.stderr).contains("cloud sync: syncing records"),
            "text sync progress missing: {}",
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
