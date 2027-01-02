use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use noesora_engine::Store;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cloud::api::CloudApi;
use crate::cloud::auth::{self, CredentialStore, OsCredentialStore};
use crate::cloud::{recovery, sync, sync_lock};
use crate::maintenance;

#[derive(Serialize)]
struct FileCheck {
    present: bool,
    bytes: Option<u64>,
    error: Option<String>,
}

#[derive(Serialize)]
struct CorruptNote {
    name: PathBuf,
    reason: String,
}

#[derive(Default, Serialize)]
struct Repair {
    stale_indexes_removed: usize,
    quarantined: Vec<PathBuf>,
    rebuilt: bool,
    recovery: Option<recovery::Recovery>,
    errors: Vec<String>,
}

pub(crate) fn run(store: &Store, fix: bool, offline: bool) -> (Value, String, bool) {
    run_with(store, fix, offline, &OsCredentialStore)
}

fn run_with(
    store: &Store,
    fix: bool,
    offline: bool,
    credentials: &dyn CredentialStore,
) -> (Value, String, bool) {
    let root = store.root();
    let mut errors = Vec::new();
    let index = file_check(&root.join("index.sqlite"));
    let wal = file_check(&root.join("index.sqlite-wal"));
    let shm = file_check(&root.join("index.sqlite-shm"));
    let journal = file_check(&root.join("index.sqlite-journal"));
    let safe_index = [&index, &wal, &shm, &journal]
        .iter()
        .all(|file| file.error.is_none());
    let mut text = String::from("Noesora doctor\n");
    let sqlite = sqlite_check(root, &index, &wal, safe_index);
    let _ = writeln!(text, "SQLite: {sqlite}. WAL: {}.", file_description(&wal));
    let locks: BTreeMap<_, _> = [".store.lock", ".maintenance.lock"]
        .into_iter()
        .map(|name| {
            let status = maintenance::lock_status(store, name).map_or_else(
                |error| {
                    errors.push(format!("{name}: {error}"));
                    "error"
                },
                |status| status,
            );
            let _ = writeln!(text, "{name}: {status}");
            (name, status)
        })
        .collect();
    let busy = locks
        .values()
        .any(|status| matches!(*status, "busy" | "error"));
    let stale = record_error(stale_indexes(root), "Temporary indexes", &mut errors);
    let notes = record_error(corrupt_notes(store), "Note scan", &mut errors);
    if let Some(stale) = &stale {
        let _ = writeln!(text, "Temporary indexes: {}", stale.len());
        for path in stale {
            let _ = writeln!(text, "  {}", path.display());
        }
    }
    if let Some(notes) = &notes {
        let _ = writeln!(text, "Corrupt notes: {}", notes.len());
        for note in notes {
            let _ = writeln!(text, "  {}: {}", note.name.display(), note.reason);
        }
    }
    let bytes = record_error(directory_size(root), "Store size", &mut errors);
    let size = bytes.map(human_size);
    if let (Some(bytes), Some(size)) = (bytes, &size) {
        let _ = writeln!(text, "Store size: {size} ({bytes} bytes)");
    }

    let mut repair =
        fix.then(|| repair_local(store, notes.as_deref(), stale.as_deref(), safe_index));
    let local = if !safe_index || (busy && !repair.as_ref().is_some_and(|report| report.rebuilt)) {
        None
    } else {
        record_error(local_hashes(store), "Local records", &mut errors)
    };
    let cloud = inspect_cloud(store, offline, credentials, local.as_ref(), &mut repair);
    let local = if repair
        .as_ref()
        .and_then(|report| report.recovery.as_ref())
        .is_some_and(|report| report.restored > 0)
    {
        record_error(
            local_hashes(store),
            "Local records after restore",
            &mut errors,
        )
    } else {
        local
    };
    let sync = sync::sync_state_info_with(store, || local);
    let staged = sync
        .staged
        .as_ref()
        .map_or_else(|| "unavailable".to_owned(), ToString::to_string);
    let _ = writeln!(text, "Cloud: {}. API: {}.", cloud.connection, cloud.api);
    let scope_text = cloud.scopes.as_ref().map_or_else(
        || "unknown".to_owned(),
        |scopes| {
            if scopes.is_empty() {
                "none".to_owned()
            } else {
                scopes.join(" ")
            }
        },
    );
    let _ = writeln!(text, "Granted OAuth scopes: {scope_text}");
    for message in &cloud.messages {
        let _ = writeln!(text, "  {message}");
    }
    let _ = writeln!(
        text,
        "Last Cloud sync: {}",
        sync.last_sync.as_deref().unwrap_or("never")
    );
    let _ = writeln!(text, "Staged changes: {staged}");
    if let Some(drift) = &cloud.drift {
        let _ = writeln!(
            text,
            "Cloud drift: {} local-only, {} Cloud-only, {} with different content.",
            drift.local_only, drift.remote_only, drift.different
        );
    }

    let local_autosync = match crate::autosync::state(store) {
        Ok(status) => autosync_summary(status.enabled, status.loaded, status.configuration_error),
        Err(error) => json!({ "status": "unavailable", "error": error }),
    };
    let cloud_autosync = match crate::cloud::autosync::status(store) {
        Ok(status) => autosync_summary(
            status.payload["enabled"].as_bool().unwrap_or(false),
            status.payload["loaded"].as_bool().unwrap_or(false),
            None,
        ),
        Err(error) => json!({ "status": "unavailable", "error": error.message }),
    };
    for (label, status) in [("Local", &local_autosync), ("Cloud", &cloud_autosync)] {
        let _ = writeln!(
            text,
            "{label} autosync: {}",
            status["status"].as_str().unwrap_or("unknown")
        );
        if let Some(error) = status["error"].as_str() {
            let _ = writeln!(text, "  {error}");
        }
    }
    for error in &errors {
        let _ = writeln!(text, "  {error}");
    }
    if let Some(repair) = &repair {
        let _ = writeln!(
            text,
            "Repair: {} stale index file(s) removed, {} note(s) quarantined, index {}.",
            repair.stale_indexes_removed,
            repair.quarantined.len(),
            if repair.rebuilt {
                "rebuilt"
            } else {
                "not rebuilt"
            }
        );
        for path in &repair.quarantined {
            let _ = writeln!(text, "  Quarantined: {}", path.display());
        }
        for error in &repair.errors {
            let _ = writeln!(text, "  {error}");
        }
        if let Some(recovery) = &repair.recovery {
            let _ = writeln!(
                text,
                "Cloud restore: {} restored, {} skipped.",
                recovery.restored, recovery.skipped
            );
            for error in &recovery.errors {
                let _ = writeln!(text, "  {error}");
            }
        }
    }
    let fix_failed = repair.as_ref().is_some_and(|repair| {
        !repair.errors.is_empty()
            || repair
                .recovery
                .as_ref()
                .is_some_and(|r| !r.errors.is_empty())
    });
    (
        json!({
            "ok": !fix_failed,
            "command": "doctor",
            "store": {
                "root": root,
                "size_bytes": bytes,
                "size_human": size,
                "sqlite": {"status": sqlite, "index": index, "wal": wal},
                "locks": locks,
                "temporary_indexes": stale,
                "corrupt_notes": notes,
                "errors": errors,
            },
            "cloud": cloud,
            "sync": {
                "last_sync": sync.last_sync,
                "pending_records": sync.pending_records,
                "staged": sync.staged,
            },
            "autosync": { "local": local_autosync, "cloud": cloud_autosync },
            "repair": repair,
        }),
        text.trim_end().to_owned(),
        fix_failed,
    )
}

fn autosync_summary(enabled: bool, loaded: bool, error: Option<String>) -> Value {
    let status = match (enabled, loaded, error.is_some()) {
        (_, _, true) => "configuration error",
        (_, true, _) => "loaded",
        (true, false, _) => "enabled but not loaded",
        _ => "disabled",
    };
    json!({ "enabled": enabled, "loaded": loaded, "status": status, "error": error })
}

fn record_error<T, E: std::fmt::Display>(
    result: Result<T, E>,
    subject: &str,
    errors: &mut Vec<String>,
) -> Option<T> {
    result
        .map_err(|error| errors.push(format!("{subject}: {error}")))
        .ok()
}

fn file_check(path: &Path) -> FileCheck {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => FileCheck {
            present: true,
            bytes: Some(metadata.len()),
            error: None,
        },
        Ok(_) => FileCheck {
            present: true,
            bytes: None,
            error: Some("not a regular file".to_owned()),
        },
        Err(error) => FileCheck {
            present: false,
            bytes: None,
            error: (error.kind() != io::ErrorKind::NotFound).then(|| error.to_string()),
        },
    }
}

fn file_description(file: &FileCheck) -> String {
    if let Some(error) = &file.error {
        format!("unavailable ({error})")
    } else if let Some(bytes) = file.bytes {
        format!("present ({bytes} bytes)")
    } else {
        "absent".to_owned()
    }
}

fn sqlite_check(root: &Path, index: &FileCheck, wal: &FileCheck, safe_index: bool) -> String {
    if !safe_index {
        return "unsafe or unreadable index files".to_owned();
    }
    if !index.present {
        return if wal.present {
            "WAL exists without an index"
        } else {
            "not yet built"
        }
        .to_owned();
    }
    if index.bytes == Some(0) {
        return "index is empty".to_owned();
    }
    let check = || -> rusqlite::Result<bool> {
        let db = Connection::open_with_flags(
            root.join("index.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_millis(250))?;
        let mut statement = db.prepare("PRAGMA quick_check(1)")?;
        let result: String = statement.query_row([], |row| row.get(0))?;
        Ok(result == "ok")
    };
    match check() {
        Ok(true) => "ok".to_owned(),
        Ok(false) => "integrity check failed".to_owned(),
        Err(error) => format!("integrity check unavailable: {error}"),
    }
}

fn stale_indexes(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(maintenance::is_temporary_index)
        {
            paths.push(entry.file_name().into());
        }
    }
    paths.sort();
    Ok(paths)
}

fn corrupt_notes(store: &Store) -> io::Result<Vec<CorruptNote>> {
    let mut notes = Vec::new();
    for entry in fs::read_dir(store.root().join("records/notes"))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file() && path.extension().is_some_and(|value| value == "md") {
            if let Some(reason) = note_error(store, &path)? {
                notes.push(CorruptNote {
                    name: entry.file_name().into(),
                    reason,
                });
            }
        }
    }
    notes.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(notes)
}

fn note_error(store: &Store, path: &Path) -> io::Result<Option<String>> {
    let prepared = match maintenance::prepare_markdown(fs::read(path)?) {
        Ok(prepared) => prepared,
        Err(reason) => return Ok(Some(reason.to_owned())),
    };
    match store.manifest_prepared_record(&prepared, &[]) {
        Ok(_) => Ok(None),
        // The Engine accepts legacy records with non-canonical IDs in the local
        // store; a transport locator restriction is not evidence of corruption.
        Err(error)
            if error
                .to_string()
                .contains("not safe for a canonical locator") =>
        {
            Ok(None)
        }
        Err(error) => Ok(Some(error.to_string())),
    }
}

fn directory_size(root: &Path) -> io::Result<u64> {
    let mut bytes = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_dir() {
            bytes = bytes.saturating_add(directory_size(&entry.path())?);
        } else if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok(bytes)
}

fn human_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if size < 1024.0 || unit == "TiB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{size:.1} {unit}")
            };
        }
        size /= 1024.0;
    }
    unreachable!()
}

fn repair_local(
    store: &Store,
    notes: Option<&[CorruptNote]>,
    stale: Option<&[PathBuf]>,
    safe_index: bool,
) -> Repair {
    let mut report = Repair::default();
    if !safe_index {
        report
            .errors
            .push("Unsafe or unreadable SQLite files; doctor did not modify the store.".to_owned());
        return report;
    }
    let _guard = match maintenance::try_begin(store) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            report
                .errors
                .push("Store is busy; retry doctor --fix later.".to_owned());
            return report;
        }
        Err(error) => {
            report
                .errors
                .push(format!("Could not lock the store: {error}"));
            return report;
        }
    };
    match maintenance::clean_stale_indexes(store) {
        Ok(()) => {
            report.stale_indexes_removed = stale
                .into_iter()
                .flatten()
                .filter(|name| !store.root().join(name).exists())
                .count();
        }
        Err(error) => report
            .errors
            .push(format!("Could not clean temporary indexes: {error}")),
    }
    for note in notes.into_iter().flatten() {
        match maintenance::quarantine_note_if(store, &note.name, |path| {
            note_error(store, path).map(|error| error.is_some())
        }) {
            Ok(Some(path)) => report.quarantined.push(path),
            Ok(None) => {}
            Err(error) => report.errors.push(format!(
                "Could not quarantine {}: {error}",
                note.name.display()
            )),
        }
    }
    match store.rebuild() {
        Ok(_) => report.rebuilt = true,
        Err(error) => report
            .errors
            .push(format!("Could not rebuild the index: {error}")),
    }
    report
}

fn local_hashes(store: &Store) -> noesora_engine::EngineResult<BTreeMap<String, String>> {
    let mut hashes = BTreeMap::new();
    let corrections = store.root().join("records/corrections");
    for record in store.list_records(None)? {
        let bytes = fs::read(&record.path)?;
        hashes.insert(record.id.clone(), format!("{:x}", Sha256::digest(&bytes)));
        // Cloud backs up historical records as well as the current correction.
        if record.path.starts_with(&corrections) {
            if let Some(detail) = store.record_detail(&record.id)? {
                for ancestor in detail.history {
                    let hash = ancestor
                        .sha256
                        .strip_prefix("sha256:")
                        .unwrap_or(&ancestor.sha256);
                    hashes.insert(ancestor.id, hash.to_owned());
                }
            }
        }
    }
    Ok(hashes)
}

#[derive(Serialize)]
struct CloudCheck {
    connection: &'static str,
    token_present: bool,
    token_valid: Option<bool>,
    scopes: Option<Vec<String>>,
    kb_write: Option<bool>,
    api: &'static str,
    drift: Option<recovery::Drift>,
    messages: Vec<String>,
}

fn inspect_cloud(
    store: &Store,
    offline: bool,
    credentials: &dyn CredentialStore,
    local: Option<&BTreeMap<String, String>>,
    repair: &mut Option<Repair>,
) -> CloudCheck {
    let mut check = CloudCheck {
        connection: "disconnected",
        token_present: false,
        token_valid: None,
        scopes: None,
        kb_write: None,
        api: if offline { "offline" } else { "not checked" },
        drift: None,
        messages: Vec::new(),
    };
    let account = match auth::load_account(store) {
        Ok(Some(account)) => account,
        Ok(None) => {
            check
                .messages
                .push("Run `noesora cloud connect` to enable Cloud sync.".to_owned());
            return check;
        }
        Err(error) => {
            check.connection = "credential error";
            check.messages.push(error.message);
            return check;
        }
    };
    let tokens = match auth::stored_credentials(credentials, &account) {
        Ok(Some(tokens)) => tokens,
        Ok(None) => {
            check
                .messages
                .push("No Cloud token stored. Run `noesora cloud connect`.".to_owned());
            return check;
        }
        Err(error) => {
            check.connection = "credential error";
            check.messages.push(error.message);
            return check;
        }
    };
    check.connection = "connected";
    check.token_present = true;
    check.token_valid = Some(!auth::access_token_expired(&tokens));
    check.scopes = tokens.granted_scopes;
    check.kb_write = check.scopes.as_deref().map(auth::has_kb_write);
    if check.kb_write != Some(true) {
        check
            .messages
            .push(auth::kb_write_warning(check.scopes.is_some()));
    }
    if check.token_valid == Some(false) {
        check.messages.push("Cloud access token has expired. Run `noesora cloud sync` to refresh it. If that fails, run `noesora cloud logout` then `noesora cloud connect`.".to_owned());
        return check;
    }
    if offline {
        return check;
    }
    let api = CloudApi::new_with_timeouts(
        &account.api_origin,
        Duration::from_secs(2),
        Duration::from_secs(3),
    );
    let remote = api.and_then(|api| {
        recovery::inventory(&api, &tokens.access_token).map(|remote| (api, remote))
    });
    let (api, remote) = match remote {
        Ok(result) => result,
        Err(error) => {
            check.api = if error.http_status.is_some() || error.code == "CLOUD_RECOVERY_INTEGRITY" {
                "reachable (KB check failed)"
            } else {
                "unreachable"
            };
            if error.http_status == Some(401) {
                check.token_valid = Some(false);
                check.messages.push(
                    "Cloud rejected the access token. Run `noesora cloud logout` then `noesora cloud connect`."
                        .to_owned(),
                );
            }
            check
                .messages
                .push(error.http_status.map_or(error.message, |status| {
                    format!("Cloud KB request failed with HTTP {status}.")
                }));
            return check;
        }
    };
    check.api = "reachable";
    if let Some(local) = local {
        let local = recovery::document_hashes(local);
        let drift = recovery::drift(&local, &remote);
        if drift.remote_only > 0 {
            if let Some(report) = repair.as_mut().filter(|report| report.rebuilt) {
                match sync_lock::acquire(store) {
                    Ok(Some(_guard)) => {
                        report.recovery = Some(recovery::restore_missing(
                            store,
                            &api,
                            &tokens.access_token,
                            &local,
                            &remote,
                        ));
                    }
                    Ok(None) => report
                        .errors
                        .push("Cloud sync is busy; retry doctor --fix later.".to_owned()),
                    Err(error) => report.errors.push(error.message),
                }
            } else {
                check.messages.push("Run `noesora doctor --fix` to attempt recovery of missing canonical Cloud backups.".to_owned());
            }
        }
        if drift.different > 0 {
            check.messages.push(
                "Cloud and local versions differ; doctor will not overwrite an existing record."
                    .to_owned(),
            );
        }
        check.drift = Some(drift);
    }
    check
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::auth::{test_account, test_tokens, MemoryCredentialStore};
    use crate::cloud::test_support::{TempStore, TestReply, TestServer};
    use noesora_engine::RecordInput;

    #[test]
    fn doctor_reports_scope_and_drift_then_recovers_canonical_backup() {
        let backup = TempStore::new();
        let saved = backup
            .store
            .write_record(&RecordInput {
                title: "Backup note".to_owned(),
                body: "Restore these exact bytes.".to_owned(),
                project: "demo".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                files: Vec::new(),
            })
            .unwrap();
        let bytes = fs::read(saved.path).unwrap();
        let sha256 = format!("sha256:{:x}", Sha256::digest(&bytes));
        let id = sync::doc_id_for_record(&saved.id);
        let list = json!({
            "schema": "noesora.cloud-kb.document-list/v1",
            "documents": [{"doc_id": id, "sha256": sha256}],
            "next_offset": null,
        });
        let server = TestServer::start(vec![
            TestReply::json(list.clone()),
            TestReply::json(list),
            TestReply::json(json!({
                "doc_id": id, "sha256": sha256, "markdown": std::str::from_utf8(&bytes).unwrap(),
            })),
        ]);
        let temp = TempStore::new();
        let account = test_account(&server.origin);
        auth::save_account(&temp.store, &account).unwrap();
        let credentials = MemoryCredentialStore::default();
        let mut tokens = test_tokens(&account, "fixture-access-token", u64::MAX, None);
        tokens.granted_scopes = Some(vec!["user:org:read".to_owned()]);
        credentials.save(&account.api_origin, &tokens).unwrap();

        let (offline, _, _) = run_with(&temp.store, false, true, &credentials);
        assert_eq!(offline["cloud"]["api"], "offline");
        let (report, text, failed) = run_with(&temp.store, false, false, &credentials);
        assert!(!failed);
        assert_eq!(report["cloud"]["kb_write"], false);
        assert_eq!(report["cloud"]["api"], "reachable");
        assert_eq!(report["cloud"]["drift"]["remote_only"], 1);
        assert!(text.contains("Missing OAuth scope kb:write"));
        assert!(text.contains("noesora cloud connect"));
        assert!(!text.contains("fixture-access-token"));
        assert!(temp.store.list_records(None).unwrap().is_empty());

        let (report, _, failed) = run_with(&temp.store, true, false, &credentials);
        assert!(!failed, "{report}");
        assert_eq!(report["repair"]["recovery"]["restored"], 1);
        let records = temp.store.list_records(None).unwrap();
        assert_eq!(records[0].id, saved.id);
        assert_eq!(fs::read(&records[0].path).unwrap(), bytes);
        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].path, format!("/v1/me/kb/documents/{id}"));
        assert!(requests.iter().all(|request| request.method == "GET"));
    }

    #[test]
    fn doctor_recognizes_granular_and_legacy_kb_write_scopes() {
        let temp = TempStore::new();
        let account = test_account("https://api.noesora.xyz");
        auth::save_account(&temp.store, &account).unwrap();
        let credentials = MemoryCredentialStore::default();
        for scope in ["kb:write", "user:kb:write"] {
            let mut tokens = test_tokens(&account, "access", u64::MAX, None);
            tokens.granted_scopes = Some(vec!["kb:read".to_owned(), scope.to_owned()]);
            credentials.save(&account.api_origin, &tokens).unwrap();
            let (report, text, failed) = run_with(&temp.store, false, true, &credentials);
            assert!(!failed);
            assert_eq!(report["cloud"]["kb_write"], true);
            assert!(text.contains(&format!("Granted OAuth scopes: kb:read {scope}")));
            assert!(!text.contains("Missing OAuth scope"));
        }
    }

    #[test]
    fn doctor_reports_rejected_token_without_attempting_a_repair() {
        let server = TestServer::start(vec![TestReply::status_json(
            401,
            json!({
                "code": "UNAUTHORIZED", "message": "Token rejected",
            }),
        )]);
        let temp = TempStore::new();
        let account = test_account(&server.origin);
        auth::save_account(&temp.store, &account).unwrap();
        let credentials = MemoryCredentialStore::default();
        credentials
            .save(
                &account.api_origin,
                &test_tokens(&account, "fixture-access-token", u64::MAX, None),
            )
            .unwrap();
        let (report, _, failed) = run_with(&temp.store, false, false, &credentials);
        assert!(!failed);
        assert_eq!(report["cloud"]["api"], "reachable (KB check failed)");
        assert_eq!(report["cloud"]["token_valid"], false);
        assert_eq!(report["repair"], Value::Null);
        assert_eq!(server.finish().len(), 1);
    }
}
