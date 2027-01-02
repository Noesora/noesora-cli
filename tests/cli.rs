use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "noesora-cli-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create unique fixture root");
        Self(fs::canonicalize(path).expect("canonical fixture root"))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(&path).expect("create fixture directory");
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bin(home: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_noesora"));
    command
        .env("NOESORA_HOME", home)
        .env_remove("NOESORA_PROGRESS")
        .env_remove("NOESORA_SPINNER")
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .current_dir(cwd);
    command
}

fn output(command: &mut Command, label: &str) -> Output {
    command
        .output()
        .unwrap_or_else(|err| panic!("{label}: {err}"))
}

fn json_output(command: &mut Command, label: &str) -> (Output, Value) {
    let out = output(command, label);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "{label} did not produce JSON: {err}; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out, value)
}

fn assert_success(out: &Output, label: &str) {
    assert!(
        out.status.success(),
        "{label} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn doctor_reports_and_safely_repairs_the_local_store() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let command = || {
        let mut command = bin(&home, &cwd);
        command.env("HOME", &home).env("USERPROFILE", &home);
        command
    };
    let (out, fresh) = json_output(
        command().args(["doctor", "--offline", "--json"]),
        "diagnose empty store",
    );
    assert_success(&out, "diagnose empty store");
    assert_eq!(fresh["store"]["sqlite"]["status"], "not yet built");
    assert_eq!(fresh["cloud"]["api"], "offline");

    let out = output(
        command().args(["note", "--title", "Doctor fixture", "shoreline recovery"]),
        "write healthy note",
    );
    assert_success(&out, "write healthy note");
    let (out, healthy) = json_output(
        command().args(["doctor", "--offline", "--json"]),
        "diagnose healthy store",
    );
    assert_success(&out, "diagnose healthy store");
    assert_eq!(healthy["command"], "doctor");
    assert_eq!(healthy["store"]["sqlite"]["status"], "ok");
    assert_eq!(healthy["store"]["corrupt_notes"], json!([]));
    assert!(healthy["store"]["size_bytes"].as_u64().unwrap() > 0);
    assert!(healthy["store"]["size_human"].is_string());
    assert_eq!(healthy["autosync"]["local"]["enabled"], false);
    assert_eq!(healthy["autosync"]["cloud"]["enabled"], false);
    assert_eq!(healthy["sync"]["staged"]["added"], 1);
    let (out, status) = json_output(
        command().args(["cloud", "status", "--json"]),
        "show Cloud staged changes",
    );
    assert_success(&out, "show Cloud staged changes");
    assert_eq!(
        status["staged"],
        json!({"added":1,"modified":0,"deleted":0,"dirty":1})
    );

    let store = home.join("store");
    let stale = store.join(".index-123-abc-def.sqlite");
    let retained = store.join(".index-keep.sqlite");
    fs::write(&stale, b"abandoned").unwrap();
    fs::write(&retained, b"not an engine temporary file").unwrap();
    let broken = store.join("records/notes/broken.md");
    fs::write(&broken, b"missing frontmatter").unwrap();
    fs::write(store.join("index.sqlite"), b"not a SQLite database").unwrap();
    let (out, findings) = json_output(
        command().args(["doctor", "--offline", "--json"]),
        "diagnose damaged store",
    );
    assert_success(&out, "diagnose damaged store");
    assert_eq!(
        findings["store"]["temporary_indexes"],
        json!([".index-123-abc-def.sqlite"])
    );
    assert_eq!(findings["store"]["corrupt_notes"][0]["name"], "broken.md");
    assert!(findings["store"]["sqlite"]["status"]
        .as_str()
        .unwrap()
        .starts_with("integrity check unavailable"));
    assert!(stale.exists());
    assert!(broken.exists());

    let (out, repaired) = json_output(
        command().args(["doctor", "--fix", "--offline", "--json"]),
        "repair damaged store",
    );
    assert_success(&out, "repair damaged store");
    assert_eq!(repaired["repair"]["rebuilt"], true);
    assert_eq!(repaired["repair"]["stale_indexes_removed"], 1);
    let saved = repaired["repair"]["quarantined"][0].as_str().unwrap();
    assert_eq!(fs::read(saved).unwrap(), b"missing frontmatter");
    assert!(!broken.exists());
    assert!(!stale.exists());
    assert!(retained.exists());
    assert!(store.join(".store.lock").exists());
    assert!(store.join(".maintenance.lock").exists());
    let (out, search) = json_output(
        command().args([
            "search",
            "shoreline",
            "--mode",
            "semantic",
            "--offline",
            "--json",
        ]),
        "offline semantic falls back to FTS",
    );
    assert_success(&out, "offline semantic falls back to FTS");
    assert_eq!(search["mode"], "text");
    assert_eq!(search["hits"][0]["title"], "Doctor fixture");
}

#[test]
fn doctor_fix_respects_a_busy_store_lock() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let (out, _) = json_output(
        bin(&home, &cwd).args(["doctor", "--fix", "--offline", "--json"]),
        "initialize index",
    );
    assert_success(&out, "initialize index");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.join("store/.store.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let (out, doctor) = json_output(
        bin(&home, &cwd).args(["doctor", "--fix", "--offline", "--json"]),
        "busy doctor fix",
    );
    assert!(!out.status.success());
    assert_eq!(doctor["ok"], false);
    assert_eq!(doctor["store"]["locks"][".store.lock"], "busy");
    assert_eq!(doctor["repair"]["rebuilt"], false);
    assert!(home.join("store/.store.lock").is_file());
}

fn assert_json_error(out: &Output, value: &Value, label: &str) {
    assert_eq!(out.status.code(), Some(2), "{label}: {out:?}");
    assert_eq!(value["ok"], false, "{label}: {value}");
    assert!(
        value["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{label}: {value}"
    );
}

fn assert_search_error(out: &Output, value: &Value, code: &str, label: &str) {
    assert_eq!(out.status.code(), Some(2), "{label}: {out:?}");
    assert!(out.stderr.is_empty(), "{label}: unexpected stderr: {out:?}");
    assert_eq!(
        value.as_object().map(|object| object.len()),
        Some(3),
        "{label}: {value}"
    );
    assert_eq!(value["ok"], false, "{label}: {value}");
    assert_eq!(value["code"], code, "{label}: {value}");
    assert!(
        value["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{label}: {value}"
    );
}

fn omp_fixture(path: &Path, id: &str) -> Vec<u8> {
    let timestamp = "2026-10-21T08:00:00.000Z";
    let events = [
        json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": timestamp,
            "cwd": "/projects/harbor"
        }),
        json!({
            "type": "message",
            "id": "user-1",
            "timestamp": timestamp,
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": "Where should application access secrets belong?"}]
            }
        }),
        json!({
            "type": "message",
            "id": "assistant-1",
            "timestamp": timestamp,
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Save access tokens in the operating system credential store."}]
            }
        }),
        json!({
            "type": "message",
            "id": "tool-1",
            "timestamp": timestamp,
            "message": {
                "role": "toolResult",
                "toolCallId": "call-1",
                "toolName": "bash",
                "content": [{"type": "text", "text": "local diagnostic output"}],
                "isError": false
            }
        }),
    ];
    let bytes = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    fs::write(path, &bytes).expect("write OMP session fixture");
    bytes
}

#[test]
fn store_resolution_is_global_across_working_directories() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let first = fixture.dir("projects/first");
    let second = fixture.dir("projects/second");

    let (init, initialized) = json_output(&mut bin(&home, &first).args(["--json", "init"]), "init");
    assert_success(&init, "init");
    assert_eq!(initialized["ok"], true);
    assert_eq!(
        initialized["root"],
        home.join("store").display().to_string()
    );

    let (status, payload) = json_output(
        &mut bin(&home, &second).args(["status", "--json"]),
        "status",
    );
    assert_success(&status, "status from another cwd");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["root"], home.join("store").display().to_string());
    assert_eq!(payload["sessions"], 0);
    assert!(!first.join(".noesora").exists());
    assert!(!second.join(".noesora").exists());
}

#[test]
fn session_import_preserves_source_and_list_show_search_share_global_store() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let import_cwd = fixture.dir("importer");
    let read_cwd = fixture.dir("elsewhere");
    let source = fixture.path().join("session.jsonl");
    let original = omp_fixture(&source, "session-omp-a");

    let (init, _) = json_output(
        &mut bin(&home, &import_cwd).args(["init", "--json"]),
        "init",
    );
    assert_success(&init, "init");
    let (import, report) = json_output(
        &mut bin(&home, &import_cwd)
            .args(["session", "import", "--client", "omp"])
            .arg(&source)
            .arg("--json"),
        "session import",
    );
    assert_success(&import, "session import");
    assert_eq!(report["ok"], true);
    assert_eq!(report["client"], "omp");
    assert_eq!(report["project"], "/projects/harbor");
    assert_eq!(report["messages"], 3);
    assert_eq!(report["duplicate"], false);
    assert_eq!(
        fs::read(&source).unwrap(),
        original,
        "import must preserve source bytes"
    );

    let session_id = report["session_id"].as_str().expect("stable session id");
    let (list, listing) = json_output(
        &mut bin(&home, &read_cwd).args(["session", "list", "--json"]),
        "session list",
    );
    assert_success(&list, "session list from another cwd");
    assert_eq!(listing["ok"], true);
    assert_eq!(listing["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listing["sessions"][0]["id"], session_id);
    assert_eq!(listing["sessions"][0]["client"], "omp");
    assert_eq!(listing["sessions"][0]["project"], "/projects/harbor");

    let (show, page) = json_output(
        &mut bin(&home, &read_cwd).args([
            "session", "show", session_id, "--offset", "1", "--limit", "1", "--json",
        ]),
        "session show",
    );
    assert_success(&show, "session show page");
    assert_eq!(page["ok"], true);
    assert_eq!(page["session"]["id"], session_id);
    assert_eq!(page["offset"], 1);
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert!(page["messages"][0]["role"].is_string());

    let (search, found) = json_output(
        &mut bin(&home, &read_cwd).args([
            "search",
            "access secrets",
            "--mode",
            "text",
            "--project",
            "/projects/harbor",
            "--client",
            "omp",
            "--json",
        ]),
        "search",
    );
    assert_success(&search, "global text search");
    assert_eq!(found["ok"], true);
    assert_eq!(found["refused"], false);
    assert_eq!(found["mode"], "text");
    let hit = &found["hits"][0];
    for field in [
        "id", "type", "title", "project", "client", "path", "span", "hash", "text",
    ] {
        assert!(!hit[field].is_null(), "missing cited field {field}: {hit}");
    }
    assert_eq!(hit["project"], "/projects/harbor");
    assert_eq!(hit["client"], "omp");
    assert_eq!(hit["session_id"], session_id);

    let (refusal, no_evidence) = json_output(
        &mut bin(&home, &read_cwd).args(["search", "unknown-unrelated-phrase", "--json"]),
        "no evidence search",
    );
    assert_success(&refusal, "no evidence search");
    assert_eq!(no_evidence["refused"], true);
    assert_eq!(no_evidence["reason"], "no_evidence");
    assert_eq!(no_evidence["truncated"], false);
}

#[test]
fn native_claude_and_codex_history_imports_keep_their_source_files() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");

    let claude_path = fixture.path().join("claude.jsonl");
    let claude_events = [
        json!({
            "type": "user",
            "sessionId": "cli-claude-session",
            "cwd": "/workspace/claude",
            "uuid": "claude-user",
            "timestamp": "2026-10-21T08:00:00Z",
            "message": {"role": "user", "content": "Claude native import marker"}
        }),
        json!({
            "type": "assistant",
            "sessionId": "cli-claude-session",
            "cwd": "/workspace/claude",
            "uuid": "claude-assistant",
            "timestamp": "2026-10-21T08:01:00Z",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Claude response marker"}]
            }
        }),
    ];
    let claude_bytes = claude_events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    fs::write(&claude_path, &claude_bytes).expect("write Claude transcript");

    let codex_path = fixture.path().join("codex.jsonl");
    let codex_events = [
        json!({
            "type": "session_meta",
            "payload": {
                "id": "cli-codex-session",
                "timestamp": "2026-10-21T08:00:00Z",
                "cwd": "/workspace/codex"
            }
        }),
        json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Codex native import marker"}]
            }
        }),
        json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Codex response marker"}]
            }
        }),
    ];
    let codex_bytes = codex_events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    fs::write(&codex_path, &codex_bytes).expect("write Codex transcript");

    for (client, path, original) in [
        ("claude-code", &claude_path, &claude_bytes),
        ("codex", &codex_path, &codex_bytes),
    ] {
        let (import, report) = json_output(
            &mut bin(&home, &cwd)
                .args(["--json", "session", "import", "--client", client])
                .arg(path),
            client,
        );
        assert_success(&import, client);
        assert_eq!(report["ok"], true);
        assert_eq!(report["client"], client);
        assert_eq!(report["messages"], 2);
        assert_eq!(fs::read(path).unwrap().as_slice(), original.as_slice());
    }
}

#[test]
fn configured_sources_sync_only_after_explicit_addition() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source_root = fixture.dir("source");
    let source_file = source_root.join("one.jsonl");
    let original = omp_fixture(&source_file, "source-session-1");

    let (init, _) = json_output(&mut bin(&home, &cwd).args(["init", "--json"]), "init");
    assert_success(&init, "init");
    let (before, status) = json_output(&mut bin(&home, &cwd).args(["status", "--json"]), "status");
    assert_success(&before, "initial status");
    assert_eq!(status["sessions"], 0);

    let (empty_sync, empty_report) =
        json_output(&mut bin(&home, &cwd).args(["sync", "--json"]), "empty sync");
    assert_success(&empty_sync, "sync with no configured sources");
    assert_eq!(empty_report["ok"], true);
    assert_eq!(empty_report["imports"], json!([]));
    assert_eq!(empty_report["errors"], json!([]));
    assert_eq!(empty_report.as_object().unwrap().len(), 3);

    let (add, source) = json_output(
        &mut bin(&home, &cwd)
            .args(["source", "add", "--client", "omp"])
            .arg(&source_root)
            .arg("--json"),
        "source add",
    );
    assert_success(&add, "source add");
    assert_eq!(source["ok"], true);
    assert_eq!(source["enabled"], true);

    let (list, sources) = json_output(
        &mut bin(&home, &cwd).args(["source", "list", "--json"]),
        "source list",
    );
    assert_success(&list, "source list");
    assert_eq!(sources["sources"].as_array().unwrap().len(), 1);
    assert_eq!(
        sources["sources"][0]["path"],
        source_root.display().to_string()
    );

    let (sync, result) = json_output(&mut bin(&home, &cwd).args(["sync", "--json"]), "sync");
    assert_success(&sync, "root sync");
    assert_eq!(result["ok"], true);
    assert_eq!(result["imports"].as_array().unwrap().len(), 1);
    assert_eq!(result["errors"], json!([]));
    assert_eq!(result.as_object().unwrap().len(), 3);
    assert_eq!(fs::read(&source_file).unwrap(), original);

    let (legacy_sync, error) = json_output(
        &mut bin(&home, &cwd).args(["source", "sync", "--json"]),
        "removed source sync command",
    );
    assert_json_error(&legacy_sync, &error, "source sync is no longer a command");

    let (after, status) = json_output(&mut bin(&home, &cwd).args(["status", "--json"]), "status");
    assert_success(&after, "status after source sync");
    assert_eq!(status["sessions"], 1);
}

#[test]
fn readding_disabled_source_preserves_state_and_skips_sync() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source_root = fixture.dir("source");
    omp_fixture(&source_root.join("one.jsonl"), "disabled-source-session");

    let (created, source) = json_output(
        &mut bin(&home, &cwd)
            .args(["source", "add", "--client", "omp"])
            .arg(&source_root)
            .arg("--json"),
        "create source before disabling",
    );
    assert_success(&created, "create source before disabling");
    let manifest = home
        .join("store/sources")
        .join(format!("{}.json", source["id"].as_str().unwrap()));
    let mut manifest_value: Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).expect("read source manifest");
    manifest_value["enabled"] = json!(false);
    fs::write(&manifest, serde_json::to_vec(&manifest_value).unwrap())
        .expect("disable source manifest");

    let (readd_json, readded) = json_output(
        &mut bin(&home, &cwd)
            .args(["source", "add", "--client", "omp"])
            .arg(&source_root)
            .arg("--json"),
        "re-add disabled source as JSON",
    );
    assert_success(&readd_json, "re-add disabled source as JSON");
    assert_eq!(readded["enabled"], false);

    let readd_text = output(
        &mut bin(&home, &cwd)
            .args(["source", "add", "--client", "omp"])
            .arg(&source_root),
        "re-add disabled source as text",
    );
    assert_success(&readd_text, "re-add disabled source as text");
    let readd_text = String::from_utf8(readd_text.stdout).expect("UTF-8 source output");
    assert!(
        readd_text.to_ascii_lowercase().starts_with("disabled "),
        "source add should report the stored disabled state: {readd_text}"
    );
    let persisted: Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).expect("read source manifest");
    assert_eq!(persisted["enabled"], false);

    let (sync, report) = json_output(&mut bin(&home, &cwd).args(["sync", "--json"]), "sync");
    assert_success(&sync, "sync disabled source");
    assert_eq!(report["ok"], true);
    assert_eq!(report["imports"], json!([]));
    assert_eq!(report["errors"], json!([]));

    let (status, store_status) =
        json_output(&mut bin(&home, &cwd).args(["status", "--json"]), "status");
    assert_success(&status, "status after disabled source sync");
    assert_eq!(store_status["sessions"], 0);
}

#[cfg(unix)]
#[test]
fn hostile_source_path_is_sanitized_in_text_and_preserved_in_json() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source_root = fixture.dir("source-Ω\n\t-\u{1b}]8;;https://example.invalid\u{7}");

    let text = output(
        &mut bin(&home, &cwd)
            .args(["source", "add", "--client", "omp"])
            .arg(&source_root),
        "source add with terminal controls",
    );
    assert_success(&text, "source add with terminal controls");
    assert!(
        !text.stdout.contains(&0x1b),
        "text output contains an active ESC sequence: {:?}",
        text.stdout
    );
    assert!(
        !text.stdout.contains(&0x07),
        "text output contains BEL: {:?}",
        text.stdout
    );
    let text_stdout = String::from_utf8(text.stdout).expect("UTF-8 text output");
    assert!(text_stdout.contains("example.invalid"));
    assert!(text_stdout.contains("Ω\n\t-"));

    let (json_out, source) = json_output(
        &mut bin(&home, &cwd)
            .args(["source", "add", "--client", "omp"])
            .arg(&source_root)
            .arg("--json"),
        "source add with terminal controls as JSON",
    );
    assert_success(&json_out, "source add with terminal controls as JSON");
    assert_eq!(
        source["path"],
        source_root.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(source["enabled"], true);
    assert!(!json_out.stdout.contains(&0x1b));
    assert!(!json_out.stdout.contains(&0x07));
}

#[test]
fn root_sync_reports_partial_failure_and_keeps_successful_imports_global() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let sync_cwd = fixture.dir("workspace/sync");
    let read_cwd = fixture.dir("workspace/reader");
    let valid_source = fixture.dir("sources/valid");
    let malformed_source = fixture.dir("sources/malformed");
    let valid_file = valid_source.join("valid.jsonl");
    let original = omp_fixture(&valid_file, "partial-session-1");
    let malformed_file = malformed_source.join("malformed.jsonl");
    fs::write(&malformed_file, b"{malformed json\n").expect("write malformed source");

    let (init, _) = json_output(&mut bin(&home, &sync_cwd).args(["init", "--json"]), "init");
    assert_success(&init, "init");

    for (source_root, label) in [
        (&valid_source, "valid source"),
        (&malformed_source, "malformed source"),
    ] {
        let (add, source) = json_output(
            &mut bin(&home, &sync_cwd)
                .args(["source", "add", "--client", "omp"])
                .arg(source_root)
                .arg("--json"),
            label,
        );
        assert_success(&add, label);
        assert_eq!(source["ok"], true);
        assert_eq!(source["enabled"], true);
    }

    let (sync, partial) = json_output(
        &mut bin(&home, &sync_cwd).args(["sync", "--json"]),
        "partial root sync",
    );
    assert_eq!(sync.status.code(), Some(2), "partial root sync: {sync:?}");
    assert_eq!(partial["ok"], false);
    assert!(partial["error"]
        .as_str()
        .is_some_and(|error| !error.is_empty()));
    let fields = partial.as_object().expect("flat sync response");
    assert_eq!(fields.len(), 4);
    assert!(fields.contains_key("imports"));
    assert!(fields.contains_key("errors"));
    assert_eq!(partial["imports"].as_array().unwrap().len(), 1);
    let session_id = partial["imports"][0]["session_id"]
        .as_str()
        .expect("successful import remains in partial report");
    assert_eq!(partial["errors"].as_array().unwrap().len(), 1);
    let source_error = partial["errors"][0]
        .as_str()
        .expect("source-specific sync error");
    assert!(
        source_error.contains("malformed"),
        "sync error should identify the malformed source: {source_error}"
    );

    let (list, sessions) = json_output(
        &mut bin(&home, &read_cwd).args(["session", "list", "--json"]),
        "sessions after partial sync from another cwd",
    );
    assert_success(&list, "list globally imported session from another cwd");
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(sessions["sessions"][0]["id"], session_id);

    let (show, transcript) = json_output(
        &mut bin(&home, &read_cwd).args(["session", "show", session_id, "--json"]),
        "show session imported by partial sync from another cwd",
    );
    assert_success(&show, "show globally imported session from another cwd");
    assert_eq!(transcript["session"]["id"], session_id);
    assert!(transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["text"]
                .as_str()
                .is_some_and(|text| text.contains("operating system credential store"))
        }));
    assert_eq!(fs::read(&valid_file).unwrap(), original);
}

#[test]
fn explicit_vault_import_preserves_original_records_and_rebuilds_search_data() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let legacy_project = fixture.path().join("legacy-project");
    let record_dir = fixture.dir("legacy-project/.noesora/records/notes");
    let source_record = record_dir.join("decision.md");
    let original = concat!(
        "---\n",
        "schema: noesora.record/v1\n",
        "id: legacy-decision\n",
        "type: note\n",
        "title: \"Legacy decision\"\n",
        "status: done\n",
        "created_at: 2026-10-21T08:00:00Z\n",
        "files: []\n",
        "---\n",
        "\n",
        "Legacy migration marker.\n",
    )
    .as_bytes()
    .to_vec();
    fs::write(&source_record, &original).expect("write legacy record");

    let (import, result) = json_output(
        &mut bin(&home, &cwd)
            .args(["--json", "import-vault"])
            .arg(&legacy_project),
        "explicit vault import",
    );
    assert_success(&import, "explicit vault import");
    assert_eq!(result["ok"], true);
    assert_eq!(result["command"], "import-vault");
    assert_eq!(result["imported"], 1);
    assert_eq!(fs::read(&source_record).unwrap(), original);

    let (rebuild, status) =
        json_output(&mut bin(&home, &cwd).args(["--json", "rebuild"]), "rebuild");
    assert_success(&rebuild, "rebuild migrated data");
    assert_eq!(status["ok"], true);
    assert_eq!(status["records"], 1);

    let (search, evidence) = json_output(
        &mut bin(&home, &cwd).args(["--json", "search", "legacy migration marker"]),
        "search rebuilt legacy record",
    );
    assert_success(&search, "search rebuilt legacy record");
    assert_eq!(evidence["refused"], false);
    assert_eq!(
        evidence["hits"][0]["project"],
        legacy_project.display().to_string()
    );
    assert_eq!(fs::read(&source_record).unwrap(), original);
}

#[test]
fn note_query_model_state_and_semantic_errors_use_engine_results() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("project");
    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");

    let (note, written) = json_output(
        &mut bin(&home, &cwd).args([
            "note",
            "--json",
            "--title",
            "Credential policy",
            "--status",
            "done",
            "--project",
            "design",
            "--file",
            "src/auth.rs",
            "Use the system credential store.",
        ]),
        "note",
    );
    assert_success(&note, "note");
    assert_eq!(written["ok"], true);
    assert_eq!(written["kind"], "note");
    assert_eq!(written["project"], "design");
    assert!(written["path"].is_string());

    let (search, result) = json_output(
        &mut bin(&home, &cwd).args([
            "search",
            "credential store",
            "--project",
            "design",
            "--json",
        ]),
        "note search",
    );
    assert_success(&search, "search note");
    assert_eq!(result["refused"], false);
    assert_eq!(result["hits"][0]["type"], "note");
    assert_eq!(result["hits"][0]["project"], "design");

    let (query, result) = json_output(
        &mut bin(&home, &cwd).args(["query", "SELECT 1 AS value", "--json"]),
        "query",
    );
    assert_success(&query, "read-only query");
    assert_eq!(result["columns"], json!(["value"]));
    assert_eq!(result["rows"], json!([["1"]]));

    let (rejected, error) = json_output(
        &mut bin(&home, &cwd).args(["query", "DELETE FROM records", "--json"]),
        "rejected query",
    );
    assert_json_error(&rejected, &error, "write query rejection");

    let (model, model_state) = json_output(
        &mut bin(&home, &cwd).args(["model", "status", "--json"]),
        "model status",
    );
    assert_success(&model, "model status");
    assert_eq!(model_state["ok"], true);
    assert!(model_state["installed"].is_boolean());

    let (index, error) = json_output(
        &mut bin(&home, &cwd).args(["--json", "index"]),
        "index without installed model",
    );
    assert_json_error(&index, &error, "index without installed model");
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("Run noesora model install && noesora index"));

    let (semantic, error) = json_output(
        &mut bin(&home, &cwd).args(["search", "credential", "--mode", "semantic", "--json"]),
        "semantic search without installed model",
    );
    assert_search_error(
        &semantic,
        &error,
        "MODEL_UNAVAILABLE",
        "semantic search without model",
    );
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("Run noesora model install && noesora index"));
}

#[test]
fn search_failure_codes_and_text_recovery_are_preserved_by_cli() {
    let fixture = Fixture::new();
    #[cfg(unix)]
    let home = fixture.dir("home\u{1b}search");
    #[cfg(not(unix))]
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source = fixture.path().join("search-session.jsonl");
    omp_fixture(&source, "search-session");

    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");
    let (import, report) = json_output(
        &mut bin(&home, &cwd)
            .args(["session", "import", "--client", "omp"])
            .arg(&source)
            .arg("--json"),
        "import search fixture",
    );
    assert_success(&import, "import search fixture");
    assert_eq!(report["ok"], true);

    let query = "access secrets";
    let (refusal, no_evidence) = json_output(
        &mut bin(&home, &cwd).args(["search", "unknown-unrelated-phrase", "--json"]),
        "unknown text search",
    );
    assert_success(
        &refusal,
        "unknown text search is a refusal, not an engine failure",
    );
    assert!(
        refusal.stderr.is_empty(),
        "unexpected refusal stderr: {refusal:?}"
    );
    assert_eq!(no_evidence["ok"], true);
    assert_eq!(no_evidence["refused"], true);
    assert!(no_evidence.get("code").is_none());
    assert!(no_evidence.get("error").is_none());

    let (unavailable, model_error) = json_output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "semantic", "--json"]),
        "semantic search without installed model",
    );
    assert_search_error(
        &unavailable,
        &model_error,
        "MODEL_UNAVAILABLE",
        "semantic search without installed model",
    );

    let (recovered, evidence) = json_output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "text", "--json"]),
        "text search after semantic model failure",
    );
    assert_success(&recovered, "text search after semantic model failure");
    assert!(
        recovered.stderr.is_empty(),
        "unexpected recovery stderr: {recovered:?}"
    );
    assert_eq!(evidence["ok"], true);
    assert_eq!(evidence["refused"], false);
    let hit = evidence["hits"][0].as_object().expect("cited text hit");
    assert!(hit.get("path").and_then(Value::as_str).is_some());
    assert!(hit.get("hash").and_then(Value::as_str).is_some());
    assert!(hit.get("span").and_then(Value::as_array).is_some());

    let (status, model_state) = json_output(
        &mut bin(&home, &cwd).args(["model", "status", "--json"]),
        "model status before corrupt-model search",
    );
    assert_success(&status, "model status before corrupt-model search");
    let model_dir = PathBuf::from(
        model_state["path"]
            .as_str()
            .expect("model status provides its asset directory"),
    );
    fs::create_dir_all(&model_dir).expect("create corrupt model directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&model_dir, fs::Permissions::from_mode(0o700))
            .expect("make corrupt model directory private");
    }
    let manifest = model_dir.join("manifest.json");
    fs::write(&manifest, b"corrupt model manifest").expect("write corrupt model manifest");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600))
            .expect("make corrupt model manifest private");
    }
    let (corrupt, corrupt_error) = json_output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "semantic", "--json"]),
        "semantic search with corrupt model manifest",
    );
    assert_search_error(
        &corrupt,
        &corrupt_error,
        "MODEL_UNAVAILABLE",
        "semantic search with corrupt model manifest",
    );

    let (recovered, evidence) = json_output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "text", "--json"]),
        "text search after corrupt semantic model",
    );
    assert_success(&recovered, "text search after corrupt semantic model");
    assert_eq!(evidence["ok"], true);
    assert_eq!(evidence["refused"], false);
    let source_path = evidence["hits"][0]["path"]
        .as_str()
        .expect("text hit has a canonical source path");
    fs::remove_file(home.join("store").join(source_path))
        .expect("remove canonical source to force an unrelated search failure");

    let (failed, search_error) = json_output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "text", "--json"]),
        "text search with unavailable canonical source",
    );
    assert_search_error(
        &failed,
        &search_error,
        "SEARCH_FAILED",
        "text search with unavailable canonical source",
    );

    let text_failure = output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "text"]),
        "text search diagnostic with terminal control in path",
    );
    assert_eq!(text_failure.status.code(), Some(2), "{text_failure:?}");
    assert!(text_failure.stdout.is_empty(), "{text_failure:?}");
    assert!(
        !text_failure.stderr.contains(&0x1b),
        "search diagnostic contains an active ESC sequence: {text_failure:?}"
    );
    let stderr = String::from_utf8(text_failure.stderr).expect("UTF-8 search diagnostic");
    assert!(stderr.contains("noesora: SEARCH_FAILED"), "{stderr:?}");
    #[cfg(unix)]
    assert!(stderr.contains("home�search"), "{stderr:?}");
}

#[test]
fn text_search_refusal_carries_semantic_fallback_hint_in_json_and_text() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source = fixture.path().join("hint-session.jsonl");
    omp_fixture(&source, "hint-session");

    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");
    let (import, report) = json_output(
        &mut bin(&home, &cwd)
            .args(["session", "import", "--client", "omp"])
            .arg(&source)
            .arg("--json"),
        "import hint fixture",
    );
    assert_success(&import, "import hint fixture");
    assert_eq!(report["ok"], true);

    let query = "unknown-unrelated-phrase";
    let (refusal, no_evidence) = json_output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "text", "--json"]),
        "text search refusal with semantic fallback hint",
    );
    assert_success(
        &refusal,
        "text search refusal is a refusal, not an engine failure",
    );
    assert!(
        refusal.stderr.is_empty(),
        "unexpected refusal stderr: {refusal:?}"
    );
    assert_eq!(no_evidence["ok"], true);
    assert_eq!(no_evidence["refused"], true);
    assert_eq!(no_evidence["reason"], "no_evidence");
    assert_eq!(no_evidence["mode"], "text");
    let hint = no_evidence["hint"]
        .as_str()
        .expect("text search refusal carries a semantic fallback hint");
    assert!(!hint.trim().is_empty(), "{no_evidence}");
    let hint_lower = hint.to_lowercase();
    assert!(hint_lower.contains("semantic"), "{hint}");
    assert!(hint_lower.contains("model"), "{hint}");
    assert!(hint_lower.contains("install"), "{hint}");
    assert!(hint_lower.contains("index"), "{hint}");

    let text = output(
        &mut bin(&home, &cwd).args(["search", query, "--mode", "text"]),
        "text search refusal with trailing hint line",
    );
    assert_success(&text, "text search refusal with trailing hint line");
    assert!(text.stderr.is_empty(), "{text:?}");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 refusal output");
    let trailing = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| panic!("text search refusal prints guidance: {stdout:?}"));
    let trailing_lower = trailing.trim_start().to_lowercase();
    assert!(
        trailing_lower.starts_with("hint:"),
        "refusal output must end with a hint line: {stdout:?}"
    );
    assert!(trailing_lower.contains("semantic"), "{trailing:?}");
    assert!(trailing_lower.contains("model"), "{trailing:?}");
    assert!(trailing_lower.contains("install"), "{trailing:?}");
    assert!(trailing_lower.contains("index"), "{trailing:?}");
}

#[test]
fn optional_note_project_uses_the_engine_local_default() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");

    let (note, written) = json_output(
        &mut bin(&home, &cwd).args([
            "--json",
            "note",
            "--title",
            "Unscoped note",
            "Project metadata was omitted.",
        ]),
        "note without an explicit project",
    );
    assert_success(&note, "note without an explicit project");
    assert_eq!(written["ok"], true);
    assert_eq!(written["project"], "local");
}

// macOS rejects this byte-path fixture before the CLI can serialize it.
#[cfg(target_os = "linux")]
#[test]
fn json_note_with_non_utf8_root_fails_before_persisting_or_indexing() {
    use std::os::unix::ffi::OsStringExt;

    let fixture = Fixture::new();
    let home = fixture
        .path()
        .join(std::ffi::OsString::from_vec(b"home-\xFF".to_vec()));
    fs::create_dir(&home).expect("create non-UTF-8 store home");
    let cwd = fixture.dir("workspace");

    let (note, error) = json_output(
        &mut bin(&home, &cwd).args([
            "--json",
            "note",
            "--title",
            "Non-UTF-8 store note",
            "This must not persist.",
        ]),
        "note with non-UTF-8 store root",
    );
    assert_json_error(&note, &error, "reject note with non-UTF-8 store root");

    let store_root = home.join("store");
    let notes = store_root.join("records/notes");
    assert_eq!(
        fs::read_dir(&notes).expect("read note records").count(),
        0,
        "the failed JSON command must not persist a note"
    );
    assert!(
        !store_root.join("index.sqlite").exists(),
        "the failed JSON command must not build an index"
    );

    let status = output(&mut bin(&home, &cwd).args(["status"]), "text status");
    assert_success(&status, "text status after rejected note");
    let status_text = String::from_utf8(status.stdout).expect("UTF-8 text status");
    assert!(status_text.contains("0 records"), "{status_text}");
    assert!(status_text.contains("0 text chunks"), "{status_text}");
}

#[cfg(target_os = "linux")]
#[test]
fn json_source_add_with_non_utf8_path_does_not_register_source() {
    use std::os::unix::ffi::OsStringExt;

    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source_root = fixture
        .path()
        .join(std::ffi::OsString::from_vec(b"source-\xFF".to_vec()));
    fs::create_dir(&source_root).expect("create non-UTF-8 source root");
    let source_file = source_root.join("one.jsonl");
    let original = omp_fixture(&source_file, "non-utf8-source");

    let (add, error) = json_output(
        &mut bin(&home, &cwd)
            .args(["--json", "source", "add", "--client", "omp"])
            .arg(&source_root),
        "source add with non-UTF-8 path",
    );
    assert_json_error(&add, &error, "reject non-UTF-8 source path");
    assert_eq!(
        fs::read_dir(home.join("store/sources"))
            .expect("read configured sources")
            .count(),
        0,
        "failed source serialization must not publish a manifest"
    );

    let (list, sources) = json_output(
        &mut bin(&home, &cwd).args(["source", "list", "--json"]),
        "source list",
    );
    assert_success(&list, "source list after rejected add");
    assert_eq!(sources["sources"], json!([]));

    let (sync, report) = json_output(&mut bin(&home, &cwd).args(["sync", "--json"]), "sync");
    assert_success(&sync, "sync after rejected source add");
    assert_eq!(report["imports"], json!([]));
    assert_eq!(fs::read(&source_file).unwrap(), original);

    let (status, store_status) =
        json_output(&mut bin(&home, &cwd).args(["status", "--json"]), "status");
    assert_success(&status, "status after rejected source add");
    assert_eq!(store_status["sessions"], 0);
}

#[cfg(unix)]
#[test]
fn parser_diagnostics_sanitize_terminal_controls() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let hostile_argument = "not-a-command-λ\u{1b}]8;;https://example.invalid\u{7}";

    let diagnostic = output(
        &mut bin(&home, &cwd).arg(hostile_argument),
        "parser diagnostic with terminal controls",
    );
    assert_eq!(diagnostic.status.code(), Some(2));
    assert!(
        !diagnostic.stderr.contains(&0x1b),
        "diagnostic contains an active ESC sequence: {:?}",
        diagnostic.stderr
    );
    assert!(
        !diagnostic.stderr.contains(&0x07),
        "diagnostic contains BEL: {:?}",
        diagnostic.stderr
    );
    let stderr = String::from_utf8(diagnostic.stderr).expect("UTF-8 parser diagnostic");
    assert!(
        stderr.contains("not-a-command-λ"),
        "visible argument data was not preserved: {stderr:?}"
    );
}

#[test]
fn json_clap_and_runtime_failures_are_parseable_and_nonzero() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");

    let (parse, error) = json_output(
        &mut bin(&home, &cwd).args(["--json", "not-a-command"]),
        "clap error",
    );
    assert_json_error(&parse, &error, "clap parse error");
    assert!(error.get("code").is_none());

    let (invalid_search, error) = json_output(
        &mut bin(&home, &cwd).args(["search", "access secrets", "--limit", "0", "--json"]),
        "invalid search limit",
    );
    assert_json_error(&invalid_search, &error, "invalid search limit");
    assert!(error.get("code").is_none());

    let missing = cwd.join("missing.jsonl");
    let (runtime, error) = json_output(
        &mut bin(&home, &cwd)
            .args(["session", "import", "--client", "omp"])
            .arg(missing)
            .arg("--json"),
        "missing session import",
    );
    assert_json_error(&runtime, &error, "session import runtime error");
    assert!(error.get("code").is_none());
}

#[test]
fn managed_mcp_requires_one_valid_explicit_scope() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let invalid = [
        (
            &["--json", "mcp", "--managed"][..],
            "managed scope required",
        ),
        (
            &["--json", "mcp", "--managed", "--project", " "],
            "empty managed project",
        ),
        (
            &["--json", "mcp", "--project", "project-a"],
            "project requires managed mode",
        ),
        (
            &["--json", "mcp", "--all-projects"],
            "all-projects requires managed mode",
        ),
        (
            &[
                "--json",
                "mcp",
                "--managed",
                "--project",
                "project-a",
                "--all-projects",
            ],
            "conflicting managed scopes",
        ),
    ];
    for (args, label) in invalid {
        let (out, error) = json_output(&mut bin(&home, &cwd).args(args), label);
        assert_json_error(&out, &error, label);
    }
}

#[test]
fn search_client_filters_cover_six_clients_but_intake_remains_three_client_only() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let initialized = output(&mut bin(&home, &cwd).args(["init"]), "init");
    assert_success(&initialized, "init");
    let seed = fixture.path().join("filter-session.jsonl");
    omp_fixture(&seed, "cli-filter-seed");
    let (imported, report) = json_output(
        &mut bin(&home, &cwd)
            .args(["--json", "session", "import", "--client", "omp"])
            .arg(&seed),
        "client filter seed import",
    );
    assert_success(&imported, "client filter seed import");
    let expected_session = report["session_id"].as_str().expect("seed session id");

    for client in [
        "omp",
        "claude-code",
        "codex",
        "grok",
        "opencode",
        "cursor-agent",
    ] {
        let (out, response) = json_output(
            &mut bin(&home, &cwd).args([
                "--json",
                "search",
                "credential store",
                "--client",
                client,
            ]),
            client,
        );
        assert_success(&out, client);
        assert_eq!(response["ok"], true, "{client}: {response}");
        if client == "omp" {
            assert_eq!(response["refused"], false, "{client}: {response}");
            assert!(
                response["hits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|hit| hit["session_id"] == expected_session),
                "known matching client hit missing: {response}"
            );
        } else {
            assert_eq!(
                response["refused"], true,
                "foreign client leaked the OMP session: {response}"
            );
            assert_eq!(
                response["hits"],
                json!([]),
                "foreign client leaked hits: {response}"
            );
        }
    }

    let source = fixture.path().join("unsupported-native-history.jsonl");
    let source_root = fixture.dir("source");
    for client in ["grok", "opencode", "cursor-agent"] {
        let (import, error) = json_output(
            &mut bin(&home, &cwd)
                .args(["--json", "session", "import", "--client", client])
                .arg(&source),
            "unsupported session import client",
        );
        assert_json_error(&import, &error, "unsupported session import client");

        let (add, error) = json_output(
            &mut bin(&home, &cwd)
                .args(["--json", "source", "add", "--client", client])
                .arg(&source_root),
            "unsupported source client",
        );
        assert_json_error(&add, &error, "unsupported source client");
    }
}

fn claude_fixture(path: &Path, session: &str) -> Vec<u8> {
    let events = [
        json!({
            "type": "user",
            "sessionId": session,
            "cwd": "/workspace/claude",
            "uuid": format!("{session}-user"),
            "timestamp": "2026-10-21T08:00:00Z",
            "message": {"role": "user", "content": "Claude discovery marker"}
        }),
        json!({
            "type": "assistant",
            "sessionId": session,
            "cwd": "/workspace/claude",
            "uuid": format!("{session}-assistant"),
            "timestamp": "2026-10-21T08:01:00Z",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Claude discovery response"}]
            }
        }),
    ];
    let bytes = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    fs::write(path, &bytes).expect("write Claude transcript fixture");
    bytes
}

fn source_id_for(listing: &Value, client: &str) -> String {
    listing["sources"]
        .as_array()
        .unwrap_or_else(|| panic!("source list payload: {listing}"))
        .iter()
        .find(|source| source["client"] == client)
        .unwrap_or_else(|| panic!("no {client} source in {listing}"))["id"]
        .as_str()
        .expect("source id")
        .to_owned()
}

struct DiscoveryLayout {
    user_home: PathBuf,
    omp_bytes: Vec<u8>,
    claude_bytes: Vec<u8>,
    grok_bytes: Vec<u8>,
}

fn discovery_layout(fixture: &Fixture) -> DiscoveryLayout {
    let user_home = fixture.dir("user");
    let omp_root = user_home.join(".omp/agent/sessions/-projects-harbor");
    fs::create_dir_all(&omp_root).expect("create omp session root");
    let omp_bytes = omp_fixture(&omp_root.join("session.jsonl"), "discovered-omp");

    let claude_root = user_home.join(".claude/projects/-workspace-claude");
    fs::create_dir_all(&claude_root).expect("create claude session root");
    let claude_bytes = claude_fixture(&claude_root.join("cli-claude.jsonl"), "discovered-claude");

    // A client whose native format the engine cannot parse: discovery must
    // report it but never enable or import it.
    let grok_root = user_home.join(".grok/sessions/project");
    fs::create_dir_all(&grok_root).expect("create grok session root");
    let grok_path = grok_root.join("chat_history.jsonl");
    fs::write(&grok_path, b"{}\n").expect("write grok fixture");
    let grok_bytes = fs::read(&grok_path).expect("read grok fixture");

    DiscoveryLayout {
        user_home,
        omp_bytes,
        claude_bytes,
        grok_bytes,
    }
}

#[test]
fn discovery_finds_fixture_omp_and_claude_session_dirs() {
    let fixture = Fixture::new();
    let home = fixture.dir("store-home");
    let cwd = fixture.dir("workspace");
    let layout = discovery_layout(&fixture);

    let discovered_state = |listing: &Value, client: &str| -> String {
        listing["discovered"]
            .as_array()
            .unwrap_or_else(|| panic!("discover payload: {listing}"))
            .iter()
            .find(|source| source["client"] == client)
            .unwrap_or_else(|| panic!("no {client} entry in {listing}"))["state"]
            .as_str()
            .expect("state")
            .to_owned()
    };

    // Dry run reports the fixture roots but changes nothing.
    let (dry, dry_report) = json_output(
        &mut bin(&home, &cwd).env("HOME", &layout.user_home).args([
            "--json",
            "source",
            "discover",
            "--dry-run",
        ]),
        "source discover dry run",
    );
    assert_success(&dry, "source discover dry run");
    assert_eq!(dry_report["ok"], true);
    assert_eq!(dry_report["dry_run"], true);
    assert_eq!(dry_report["enabled"], json!([]));
    assert_eq!(discovered_state(&dry_report, "omp"), "new");
    assert_eq!(discovered_state(&dry_report, "claude-code"), "new");
    assert_eq!(discovered_state(&dry_report, "grok"), "unsupported");
    let omp_entry = dry_report["discovered"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["client"] == "omp")
        .expect("omp entry");
    assert_eq!(omp_entry["session_files"], 1);
    assert_eq!(omp_entry["native_format"], true);

    let (empty_list, empty_sources) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "list"]),
        "source list after dry run",
    );
    assert_success(&empty_list, "source list after dry run");
    assert_eq!(
        empty_sources["sources"],
        json!([]),
        "dry run must not enable"
    );

    // Real discovery enables the native roots, never the unsupported one.
    let (discover, report) = json_output(
        &mut bin(&home, &cwd)
            .env("HOME", &layout.user_home)
            .args(["--json", "source", "discover"]),
        "source discover",
    );
    assert_success(&discover, "source discover");
    assert_eq!(report["ok"], true);
    let enabled_clients: Vec<&str> = report["enabled"]
        .as_array()
        .expect("enabled sources")
        .iter()
        .map(|source| source["client"].as_str().unwrap())
        .collect();
    assert_eq!(enabled_clients, vec!["omp", "claude-code"]);

    let (list, sources) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "list"]),
        "source list after discover",
    );
    assert_success(&list, "source list after discover");
    assert_eq!(sources["sources"].as_array().unwrap().len(), 2);
    let claude_id = source_id_for(&sources, "claude-code");

    // A user-disabled root stays disabled: sync skips it and re-discovery
    // never re-enables it.
    let (disable, disabled) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "disable", &claude_id]),
        "source disable",
    );
    assert_success(&disable, "source disable");
    assert_eq!(disabled["ok"], true);
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["id"], claude_id);

    let (rediscover, rerun) = json_output(
        &mut bin(&home, &cwd)
            .env("HOME", &layout.user_home)
            .args(["--json", "source", "discover"]),
        "source discover rerun",
    );
    assert_success(&rediscover, "source discover rerun");
    assert_eq!(rerun["enabled"], json!([]), "rerun must not re-enable");
    assert_eq!(discovered_state(&rerun, "claude-code"), "disabled");
    assert_eq!(discovered_state(&rerun, "omp"), "enabled");

    let (sync, sync_report) = json_output(
        &mut bin(&home, &cwd).args(["--json", "sync"]),
        "sync with disabled claude root",
    );
    assert_success(&sync, "sync with disabled claude root");
    assert_eq!(sync_report["ok"], true);
    assert_eq!(sync_report["imports"].as_array().unwrap().len(), 1);
    assert_eq!(sync_report["imports"][0]["client"], "omp");
    assert_eq!(sync_report["errors"], json!([]));

    // Re-enabling makes the root importable again.
    let (enable, enabled_source) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "enable", &claude_id]),
        "source enable",
    );
    assert_success(&enable, "source enable");
    assert_eq!(enabled_source["enabled"], true);

    let (resync, _) = json_output(&mut bin(&home, &cwd).args(["--json", "sync"]), "resync");
    assert_success(&resync, "resync");
    let (sessions, listing) = json_output(
        &mut bin(&home, &cwd).args(["--json", "session", "list"]),
        "session list",
    );
    assert_success(&sessions, "session list");
    let mut clients: Vec<&str> = listing["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["client"].as_str().unwrap())
        .collect();
    clients.sort_unstable();
    assert_eq!(clients, vec!["claude-code", "omp"]);

    // Discovery is read-only: the coding tools' own files never change.
    let omp_file = layout
        .user_home
        .join(".omp/agent/sessions/-projects-harbor/session.jsonl");
    let claude_file = layout
        .user_home
        .join(".claude/projects/-workspace-claude/cli-claude.jsonl");
    let grok_file = layout
        .user_home
        .join(".grok/sessions/project/chat_history.jsonl");
    assert_eq!(fs::read(&omp_file).unwrap(), layout.omp_bytes);
    assert_eq!(fs::read(&claude_file).unwrap(), layout.claude_bytes);
    assert_eq!(fs::read(&grok_file).unwrap(), layout.grok_bytes);

    // An unknown id is rejected, and id arguments cannot escape the store.
    let (missing, error) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "disable", "source-omp-nope"]),
        "disable unknown id",
    );
    assert_json_error(&missing, &error, "disable unknown id");
    let (traversal, error) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "disable", "../records/notes/x"]),
        "disable traversal id",
    );
    assert_json_error(&traversal, &error, "disable traversal id");
}

#[test]
fn maintenance_backs_off_and_cleans_stale_indexes_only_when_engine_is_idle() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    let (init, _) = json_output(
        bin(&home, &cwd).args(["--json", "init", "--no-autosync"]),
        "init",
    );
    assert_success(&init, "init");
    let store = home.join("store");
    let stale = store.join(".index-123-abcd-2.sqlite");
    let journal = store.join(".index-123-abcd-2.sqlite-journal");
    let unrelated = store.join(".index-user-backup.sqlite");
    for path in [&stale, &journal, &unrelated] {
        fs::write(path, b"unused").unwrap();
    }
    let engine_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(store.join(".store.lock"))
        .unwrap();
    engine_lock.try_lock().unwrap();
    let (tick, skipped) = json_output(
        bin(&home, &cwd).args(["--json", "autosync", "tick"]),
        "busy tick",
    );
    assert_success(&tick, "busy tick");
    assert_eq!(skipped["skipped"], "busy");
    assert!(stale.exists());
    assert!(journal.exists());
    drop(engine_lock);

    let maintenance_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(store.join(".maintenance.lock"))
        .unwrap();
    maintenance_lock.try_lock().unwrap();
    for command in ["sync", "rebuild"] {
        let (busy, error) = json_output(
            bin(&home, &cwd).args(["--json", command]),
            "busy maintenance command",
        );
        assert_json_error(&busy, &error, "busy maintenance command");
        assert!(error["error"].as_str().unwrap().contains("busy"));
    }
    assert!(!stale.exists());
    assert!(!journal.exists());
    assert!(unrelated.exists());
    drop(maintenance_lock);
    let (rebuild, _) = json_output(
        bin(&home, &cwd).args(["--json", "rebuild"]),
        "rebuild after lock release",
    );
    assert_success(&rebuild, "rebuild after lock release");
}

#[cfg(unix)]
#[test]
fn repair_quarantines_malformed_and_non_private_notes_without_losing_bytes() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    let (note, _) = json_output(
        bin(&home, &cwd).args([
            "--json",
            "note",
            "--title",
            "Healthy note",
            "Durable content",
        ]),
        "create healthy note",
    );
    assert_success(&note, "create healthy note");
    let store = home.join("store");
    let database = store.join("index.sqlite");
    for (name, mode, content) in [
        ("malformed.md", 0o600, &b"not UTF-8\xff"[..]),
        ("world-readable.md", 0o644, &b"# World-readable note\n"[..]),
    ] {
        let latest_index = fs::read(&database).unwrap();
        let bad_note = store.join("records/notes").join(name);
        fs::write(&bad_note, content).unwrap();
        fs::set_permissions(&bad_note, fs::Permissions::from_mode(mode)).unwrap();
        let (rebuild, error) = json_output(
            bin(&home, &cwd).args(["--json", "rebuild"]),
            "rebuild with bad canonical note",
        );
        assert_json_error(&rebuild, &error, "rebuild with bad canonical note");
        assert_eq!(fs::read(&database).unwrap(), latest_index);
        let (repair, report) = json_output(
            bin(&home, &cwd).args(["--json", "repair", "--quarantine", name]),
            "quarantine and rebuild",
        );
        assert_success(&repair, "quarantine and rebuild");
        assert_eq!(report["status"]["records"], 1);
        let moved = PathBuf::from(report["quarantined"].as_str().unwrap());
        assert!(moved.starts_with(&store));
        assert!(!bad_note.exists());
        assert_eq!(fs::read(moved).unwrap(), content);
    }
}

#[test]
fn sync_defers_files_beyond_its_count_and_byte_budgets() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    let sources = fixture.dir("transcripts");
    for index in 0..21 {
        let id = format!("transcript-{index}");
        omp_fixture(&sources.join(format!("{id}.jsonl")), &id);
    }
    let oversized = fs::File::create(sources.join("oversized.jsonl")).unwrap();
    oversized.set_len(5 * 1024 * 1024).unwrap();
    drop(oversized);
    let (add, _) = json_output(
        bin(&home, &cwd)
            .args(["--json", "source", "add", "--client", "omp"])
            .arg(&sources),
        "add transcript root",
    );
    assert_success(&add, "add transcript root");
    for (expected_imports, expected_deferred) in [(20, 2), (1, 1)] {
        let (sync, report) = json_output(bin(&home, &cwd).args(["--json", "sync"]), "bounded sync");
        assert_success(&sync, "bounded sync");
        assert_eq!(
            report["imports"].as_array().unwrap().len(),
            expected_imports
        );
        assert_eq!(report["deferred_files"], expected_deferred);
        assert!(report["deferred_bytes"].as_u64().unwrap() >= 5 * 1024 * 1024);
        assert_eq!(report["complete"], false);
    }
}

#[test]
fn autosync_tick_imports_enabled_sources_and_skips_disabled() {
    let fixture = Fixture::new();
    let home = fixture.dir("store-home");
    let cwd = fixture.dir("workspace");
    let user_home = fixture.dir("user");

    let enabled_root = fixture.dir("enabled-root");
    omp_fixture(&enabled_root.join("a.jsonl"), "autosync-enabled");
    let disabled_root = fixture.dir("disabled-root");
    omp_fixture(&disabled_root.join("b.jsonl"), "autosync-disabled");

    for root in [&enabled_root, &disabled_root] {
        let (add, _) = json_output(
            &mut bin(&home, &cwd)
                .args(["--json", "source", "add", "--client", "omp"])
                .arg(root),
            "source add",
        );
        assert_success(&add, "source add");
    }
    let (list, sources) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "list"]),
        "source list",
    );
    assert_success(&list, "source list");
    let disabled_id = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["path"] == disabled_root.display().to_string())
        .expect("disabled root source")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (disable, _) = json_output(
        &mut bin(&home, &cwd).args(["--json", "source", "disable", &disabled_id]),
        "source disable",
    );
    assert_success(&disable, "source disable");

    // One autosync pass imports the enabled root only.
    let (tick, report) = json_output(
        &mut bin(&home, &cwd)
            .env("HOME", &user_home)
            .args(["--json", "autosync", "tick"]),
        "autosync tick",
    );
    assert_json_error(&tick, &report, "autosync tick without an embedding model");
    assert!(report["embedding_error"]
        .as_str()
        .unwrap()
        .contains("Run noesora model install && noesora index"));
    assert_eq!(report["imports"].as_array().unwrap().len(), 1);
    assert_eq!(report["errors"], json!([]));
    let imported = report["imports"][0]["session_id"].as_str().unwrap();

    let (sessions, listing) = json_output(
        &mut bin(&home, &cwd).args(["--json", "session", "list"]),
        "session list after tick",
    );
    assert_success(&sessions, "session list after tick");
    assert_eq!(listing["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listing["sessions"][0]["id"], imported);

    // The next pass keeps the store stable: no duplicate sessions.
    let (second, second_report) = json_output(
        &mut bin(&home, &cwd)
            .env("HOME", &user_home)
            .args(["--json", "autosync", "tick"]),
        "autosync tick rerun",
    );
    assert_json_error(
        &second,
        &second_report,
        "autosync tick rerun without an embedding model",
    );
    let (after, listing) = json_output(
        &mut bin(&home, &cwd).args(["--json", "session", "list"]),
        "session list after rerun",
    );
    assert_success(&after, "session list after rerun");
    assert_eq!(listing["sessions"].as_array().unwrap().len(), 1);

    // Status reports the job as not enabled until the LaunchAgent exists.
    let (status, state) = json_output(
        &mut bin(&home, &cwd)
            .env("HOME", &user_home)
            .args(["--json", "autosync", "status"]),
        "autosync status",
    );
    assert_success(&status, "autosync status");
    assert_eq!(state["ok"], true);
    assert_eq!(state["enabled"], false);
    assert!(state["label"]
        .as_str()
        .unwrap()
        .starts_with("xyz.noesora.autosync."));
    let other_home = fixture.dir("another-store");
    let (status, other) = json_output(
        bin(&other_home, &cwd)
            .env("HOME", &user_home)
            .args(["--json", "autosync", "status"]),
        "status for another store",
    );
    assert_success(&status, "status for another store");
    for field in ["label", "plist_path", "log_path"] {
        assert_ne!(
            state[field], other[field],
            "{field} must be isolated by store"
        );
    }

    let plist = Path::new(state["plist_path"].as_str().unwrap());
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    fs::write(plist, "<key>StartInterval</key><integer>60</integer>").unwrap();
    let (status, mismatched) = json_output(
        bin(&home, &cwd)
            .env("HOME", &user_home)
            .args(["--json", "autosync", "status"]),
        "status of mismatched plist",
    );
    assert_success(&status, "status of mismatched plist");
    assert_eq!(mismatched["enabled"], false);
    assert_eq!(mismatched["loaded"], false);
    assert!(mismatched["configuration_error"].is_string());

    let other_plist = Path::new(other["plist_path"].as_str().unwrap());
    fs::write(other_plist, "other store").unwrap();
    let (disable, disabled) = json_output(
        bin(&home, &cwd)
            .env("HOME", &user_home)
            .args(["--json", "autosync", "disable"]),
        "disable one store's autosync",
    );
    assert_success(&disable, "disable one store's autosync");
    assert_eq!(disabled["removed"], true);
    assert!(!plist.exists());
    assert_eq!(fs::read_to_string(other_plist).unwrap(), "other store");
}

#[test]
fn init_discovery_is_opt_in_and_only_previews_in_custom_homes() {
    let fixture = Fixture::new();
    let home = fixture.dir("store-home");
    let cwd = fixture.dir("workspace");
    let layout = discovery_layout(&fixture);

    let (init, report) = json_output(
        bin(&home, &cwd)
            .env("HOME", &layout.user_home)
            .args(["--json", "init", "--no-autosync"]),
        "init without discovery",
    );
    assert_success(&init, "init without discovery");
    assert_eq!(report["ok"], true);
    assert_eq!(report["root"], home.join("store").display().to_string());
    assert_eq!(
        report["autosync"],
        json!({"enabled": false, "skipped": true})
    );
    assert_eq!(report["discovered"], json!([]));
    assert_eq!(report["enabled"], json!([]));

    let (init, report) = json_output(
        &mut bin(&home, &cwd).env("HOME", &layout.user_home).args([
            "--json",
            "init",
            "--no-autosync",
            "--discover",
        ]),
        "init discovery in custom store",
    );
    assert_success(&init, "init discovery in custom store");
    assert!(!report["discovered"].as_array().unwrap().is_empty());
    assert_eq!(report["enabled"], json!([]));

    let (init, report) = json_output(
        bin(&home, &cwd)
            .env("HOME", &layout.user_home)
            .env_remove("NOESORA_HOME")
            .args(["--json", "init", "--no-autosync", "--discover"]),
        "opt-in discovery in default store",
    );
    assert_success(&init, "opt-in discovery in default store");
    let enabled_clients: Vec<&str> = report["enabled"]
        .as_array()
        .expect("enabled sources")
        .iter()
        .map(|source| source["client"].as_str().unwrap())
        .collect();
    assert_eq!(enabled_clients, vec!["omp", "claude-code"]);

    // Without HOME the autosync install degrades to a soft error, never a
    // failed init and never a launchctl side effect.
    let other_store = fixture.dir("store-home-2");
    let (init, report) = json_output(
        &mut bin(&other_store, &cwd).args(["--json", "init"]),
        "init without home",
    );
    assert_success(&init, "init without home");
    assert_eq!(report["ok"], true);
    assert_eq!(report["autosync"]["enabled"], false);
    assert!(report["autosync"]["error"]
        .as_str()
        .is_some_and(|error| error.contains("HOME")));
    assert_eq!(report["discovered"], json!([]));
}

#[test]
fn note_upserts_same_identity_in_place_with_bumped_revision() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("project");
    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");

    let (first_run, first) = json_output(
        &mut bin(&home, &cwd).args([
            "note",
            "--json",
            "--title",
            "Cache policy",
            "--project",
            "infra",
            "Use Redis for the shared cache.",
        ]),
        "first note",
    );
    assert_success(&first_run, "first note");
    assert_eq!(first["ok"], true);
    assert_eq!(first["revision"], 1);
    assert_eq!(first["updated"], true);

    // A case/whitespace title variant with new content updates the same record in place.
    let (second_run, second) = json_output(
        &mut bin(&home, &cwd).args([
            "note",
            "--json",
            "--title",
            "cache  POLICY",
            "--project",
            "infra",
            "Use an in-process LRU cache.",
        ]),
        "second note",
    );
    assert_success(&second_run, "second note");
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["path"], first["path"]);
    assert_eq!(second["revision"], 2);
    assert_eq!(second["updated"], true);

    let (count_run, count) = json_output(
        &mut bin(&home, &cwd).args(["query", "SELECT COUNT(*) AS count FROM records", "--json"]),
        "record count",
    );
    assert_success(&count_run, "record count");
    assert_eq!(count["rows"], json!([["1"]]));

    // An identical rewrite is a dedup no-op: same revision, no new bytes.
    let (replay_run, replay) = json_output(
        &mut bin(&home, &cwd).args([
            "note",
            "--json",
            "--title",
            "cache  POLICY",
            "--project",
            "infra",
            "Use an in-process LRU cache.",
        ]),
        "replay note",
    );
    assert_success(&replay_run, "replay note");
    assert_eq!(replay["id"], first["id"]);
    assert_eq!(replay["revision"], 2);
    assert_eq!(replay["updated"], false);
}

#[test]
fn records_ls_lists_stored_records_by_project() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("project");
    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");

    let note = bin(&home, &cwd)
        .args([
            "note",
            "--title",
            "Cache policy",
            "--project",
            "infra",
            "Use LRU.",
        ])
        .output()
        .unwrap();
    assert_success(&note, "note");
    let other = bin(&home, &cwd)
        .args([
            "note",
            "--title",
            "Queue policy",
            "--project",
            "billing",
            "Use SQS.",
        ])
        .output()
        .unwrap();
    assert_success(&other, "other note");

    let (all_run, all) = json_output(
        &mut bin(&home, &cwd).args(["records", "ls", "--json"]),
        "records ls",
    );
    assert_success(&all_run, "records ls");
    assert_eq!(all["ok"], true);
    assert_eq!(all["records"].as_array().unwrap().len(), 2);

    let (infra_run, infra) = json_output(
        &mut bin(&home, &cwd).args(["records", "ls", "--project", "infra", "--json"]),
        "records ls project",
    );
    assert_success(&infra_run, "records ls project");
    let records = infra["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["title"], "Cache policy");
    assert_eq!(records[0]["kind"], "note");
    assert_eq!(records[0]["revision"], 1);
}

#[test]
fn cli_remember_upserts_by_identity() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("project");
    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");

    let (first_run, first) = json_output(
        &mut bin(&home, &cwd).args([
            "remember",
            "--json",
            "--title",
            "Deploy policy",
            "--project",
            "infra",
            "Deployments follow the green path.",
        ]),
        "first remember",
    );
    assert_success(&first_run, "first remember");
    assert_eq!(first["ok"], true);
    assert_eq!(first["revision"], 1);
    assert_eq!(first["updated"], true);

    // A case/whitespace variant of the title updates the same record in place.
    let (second_run, second) = json_output(
        &mut bin(&home, &cwd).args([
            "remember",
            "--json",
            "--title",
            " deploy  POLICY ",
            "--project",
            "infra",
            "Deployments follow the blue path.",
        ]),
        "second remember",
    );
    assert_success(&second_run, "second remember");
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["path"], first["path"]);
    assert_eq!(second["revision"], 2);
    assert_eq!(second["updated"], true);

    // Replaying identical content is a dedup no-op.
    let (replay_run, replay) = json_output(
        &mut bin(&home, &cwd).args([
            "remember",
            "--json",
            "--title",
            " deploy  POLICY ",
            "--project",
            "infra",
            "Deployments follow the blue path.",
        ]),
        "replay remember",
    );
    assert_success(&replay_run, "replay remember");
    assert_eq!(replay["id"], first["id"]);
    assert_eq!(replay["revision"], 2);
    assert_eq!(replay["updated"], false);

    let (count_run, count) = json_output(
        &mut bin(&home, &cwd).args(["query", "SELECT COUNT(*) AS count FROM records", "--json"]),
        "remember record count",
    );
    assert_success(&count_run, "remember record count");
    assert_eq!(count["rows"], json!([["1"]]));

    // Omitted project/status default to local/open; text output says Wrote note.
    let text = output(
        &mut bin(&home, &cwd).args([
            "remember",
            "--title",
            "Default decision",
            "Use the local default.",
        ]),
        "text remember",
    );
    assert_success(&text, "text remember");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 remember text");
    assert!(stdout.contains("Wrote note "), "{stdout}");
    let (records_run, records) = json_output(
        &mut bin(&home, &cwd).args(["records", "ls", "--project", "local", "--json"]),
        "local remember records",
    );
    assert_success(&records_run, "local remember records");
    let local = records["records"].as_array().unwrap();
    assert_eq!(local.len(), 1, "{records}");
    assert_eq!(local[0]["kind"], "note");
    assert_eq!(local[0]["status"], "open");
}

#[test]
fn cli_handoff_writes_sections_and_replays_idempotently() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("project");
    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");

    let args = [
        "handoff",
        "--json",
        "--title",
        "Nightly handoff",
        "--goal",
        "Import the store",
        "--outcome",
        "Sessions imported",
        "--file",
        "src/sync.rs",
        "--file",
        "src/autosync.rs",
        "--dead-end",
        "Polling every file",
        "--next",
        "Verify autosync",
        "--project",
        "infra",
    ];

    let (first_run, first) = json_output(&mut bin(&home, &cwd).args(args), "first handoff");
    assert_success(&first_run, "first handoff");
    assert_eq!(first["ok"], true);
    assert_eq!(first["command"], "handoff");
    assert_eq!(first["kind"], "handoff");
    assert_eq!(first["project"], "infra");
    assert_eq!(first["revision"], 1);
    assert_eq!(first["updated"], true);

    let raw_path = first["path"]
        .as_str()
        .expect("handoff report provides a stored path");
    let path = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        home.join("store").join(raw_path)
    };
    let written = fs::read_to_string(&path).expect("read stored handoff record");
    assert!(written.contains("## Goal\n\nImport the store"), "{written}");
    assert!(
        written.contains("## Outcome\n\nSessions imported"),
        "{written}"
    );
    assert!(
        written.contains("## Files\n\n- src/sync.rs\n- src/autosync.rs"),
        "{written}"
    );
    assert!(
        written.contains("## Dead ends\n\n- Polling every file"),
        "{written}"
    );
    assert!(
        written.contains("## Next\n\n- Verify autosync"),
        "{written}"
    );

    // Replaying the same handoff is idempotent: same identity, no new bytes.
    let bytes = fs::read(&path).expect("read handoff bytes");
    let (replay_run, replay) = json_output(&mut bin(&home, &cwd).args(args), "replay handoff");
    assert_success(&replay_run, "replay handoff");
    assert_eq!(replay["id"], first["id"]);
    assert_eq!(replay["path"], first["path"]);
    assert_eq!(replay["revision"], 1);
    assert_eq!(replay["updated"], false);
    assert_eq!(
        fs::read(&path).expect("reread handoff bytes"),
        bytes,
        "idempotent handoff replay must not rewrite bytes"
    );

    // Omitted status/project default to done/local; text output says Wrote handoff.
    let text = output(
        &mut bin(&home, &cwd).args([
            "handoff",
            "--title",
            "Default handoff",
            "--goal",
            "Check defaults",
        ]),
        "text handoff",
    );
    assert_success(&text, "text handoff");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 handoff text");
    assert!(stdout.contains("Wrote handoff "), "{stdout}");
    let (records_run, records) = json_output(
        &mut bin(&home, &cwd).args(["records", "--project", "local", "--json"]),
        "local handoff records",
    );
    assert_success(&records_run, "local handoff records");
    let local = records["records"].as_array().unwrap();
    assert_eq!(local.len(), 1, "{records}");
    assert_eq!(local[0]["kind"], "handoff");
    assert_eq!(local[0]["status"], "done");
}

#[test]
fn records_without_subcommand_and_search_status_display() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("project");
    let init = bin(&home, &cwd).args(["init"]).output().unwrap();
    assert_success(&init, "init");

    let remember = bin(&home, &cwd)
        .args([
            "remember",
            "--title",
            "Cache policy",
            "--status",
            "done",
            "--project",
            "infra",
            "Cache entries expire after an hour.",
        ])
        .output()
        .unwrap();
    assert_success(&remember, "remember");

    let other = bin(&home, &cwd)
        .args([
            "remember",
            "--title",
            "Queue policy",
            "--status",
            "blocked",
            "--project",
            "billing",
            "Queue retries use a dead-letter topic.",
        ])
        .output()
        .unwrap();
    assert_success(&other, "other remember");

    // `records` with no subcommand displays the same listing as `records ls`.
    let (bare_run, bare) = json_output(
        &mut bin(&home, &cwd).args(["records", "--json"]),
        "records without subcommand",
    );
    assert_success(&bare_run, "records without subcommand");
    assert_eq!(bare["ok"], true);
    assert_eq!(bare["records"].as_array().unwrap().len(), 2);

    let (ls_run, listed) = json_output(
        &mut bin(&home, &cwd).args(["--json", "records", "ls"]),
        "records ls",
    );
    assert_success(&ls_run, "records ls");
    assert_eq!(bare["records"], listed["records"]);

    // `records --project P` matches `records ls --project P`.
    let (alias_run, alias) = json_output(
        &mut bin(&home, &cwd).args(["records", "--project", "infra", "--json"]),
        "records alias project",
    );
    assert_success(&alias_run, "records alias project");
    let (ls_project_run, ls_project) = json_output(
        &mut bin(&home, &cwd).args(["records", "ls", "--project", "infra", "--json"]),
        "records ls project",
    );
    assert_success(&ls_project_run, "records ls project");
    assert_eq!(alias["records"], ls_project["records"]);
    let records = alias["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["title"], "Cache policy");

    let bare_text = output(&mut bin(&home, &cwd).args(["records"]), "records text");
    assert_success(&bare_text, "records text");
    let rendered = String::from_utf8(bare_text.stdout).expect("UTF-8 records output");
    assert!(rendered.contains("Cache policy"), "{rendered}");

    // Search JSON and text carry the stored status on record hits.
    let (search_json_run, search_json) = json_output(
        &mut bin(&home, &cwd).args([
            "search",
            "cache entries expire",
            "--project",
            "infra",
            "--json",
        ]),
        "search note status json",
    );
    assert_success(&search_json_run, "search note status json");
    assert_eq!(search_json["hits"][0]["type"], "note");
    assert_eq!(search_json["hits"][0]["status"], "done");

    let search_text = output(
        &mut bin(&home, &cwd).args(["search", "cache entries expire", "--project", "infra"]),
        "search note status text",
    );
    assert_success(&search_text, "search note status text");
    let search_stdout = String::from_utf8(search_text.stdout).expect("UTF-8 search output");
    assert!(search_stdout.contains("Status: done"), "{search_stdout}");

    // Session hits stay status-free and do not crash.
    let source = fixture.path().join("session.jsonl");
    omp_fixture(&source, "cli-status-session");
    let imported = bin(&home, &cwd)
        .args(["session", "import", "--client", "omp"])
        .arg(&source)
        .arg("--json")
        .output()
        .expect("import session fixture");
    assert_success(&imported, "import session fixture");
    let (session_json_run, session_json) = json_output(
        &mut bin(&home, &cwd).args(["search", "application access secrets", "--json"]),
        "search session status json",
    );
    assert_success(&session_json_run, "search session status json");
    assert_eq!(session_json["hits"][0]["type"], "session");
    assert!(session_json["hits"][0].get("status").is_none());
    let session_text = output(
        &mut bin(&home, &cwd).args(["search", "application access secrets"]),
        "search session status text",
    );
    assert_success(&session_text, "search session status text");
    let session_stdout = String::from_utf8(session_text.stdout).expect("UTF-8 session search");
    assert!(!session_stdout.contains("Status:"), "{session_stdout}");
}

#[test]
fn progress_flags_env_and_non_tty_silence_preserve_stdout_contracts() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    let (init_out, _) = json_output(
        &mut bin(&home, &cwd).args(["init", "--no-autosync", "--json"]),
        "init for progress tests",
    );
    assert_success(&init_out, "init for progress tests");

    let quiet = output(
        &mut bin(&home, &cwd).args(["--json", "sync"]),
        "default non-TTY sync",
    );
    assert_success(&quiet, "default non-TTY sync");
    let quiet_json: Value = serde_json::from_slice(&quiet.stdout).expect("quiet JSON stdout");
    assert_eq!(quiet_json["ok"], true);
    assert!(
        quiet.stderr.is_empty(),
        "default non-TTY progress must be silent: {}",
        String::from_utf8_lossy(&quiet.stderr)
    );

    let always = output(
        &mut bin(&home, &cwd).args(["--json", "--progress", "always", "sync"]),
        "sync progress always",
    );
    assert_success(&always, "sync progress always");
    let always_json: Value = serde_json::from_slice(&always.stdout).expect("always JSON stdout");
    assert_eq!(always_json["ok"], true);
    let always_stderr = String::from_utf8_lossy(&always.stderr);
    assert!(always_stderr.contains("• sync:"), "{always_stderr}");
    assert!(always_stderr.contains("✓ sync:"), "{always_stderr}");
    assert!(
        !always_stderr.contains('\r'),
        "non-TTY fallback must use plain lines: {always_stderr:?}"
    );
    assert!(
        !always_stderr.contains('\u{1b}'),
        "non-TTY fallback must not emit ANSI: {always_stderr:?}"
    );
    assert!(
        !String::from_utf8_lossy(&always.stdout).contains("• sync:"),
        "progress must never go to stdout"
    );

    let verbose = output(
        &mut bin(&home, &cwd).args(["--json", "--verbose", "sync"]),
        "sync verbose",
    );
    assert_success(&verbose, "sync verbose");
    let verbose_stderr = String::from_utf8_lossy(&verbose.stderr);
    assert!(verbose_stderr.contains("• sync:"), "{verbose_stderr}");
    assert!(
        verbose_stderr.contains("ms]") || verbose_stderr.contains("s]"),
        "verbose timing suffix missing: {verbose_stderr}"
    );

    let from_env = output(
        bin(&home, &cwd)
            .env("NOESORA_PROGRESS", "always")
            .args(["--json", "sync"]),
        "sync progress env always",
    );
    assert_success(&from_env, "sync progress env always");
    assert!(
        String::from_utf8_lossy(&from_env.stderr).contains("• sync:"),
        "NOESORA_PROGRESS=always missing stage: {}",
        String::from_utf8_lossy(&from_env.stderr)
    );
    let from_env_json: Value = serde_json::from_slice(&from_env.stdout).expect("env JSON stdout");
    assert_eq!(from_env_json["ok"], true);

    let never = output(
        bin(&home, &cwd).env("NOESORA_PROGRESS", "always").args([
            "--json",
            "--progress",
            "never",
            "--verbose",
            "sync",
        ]),
        "sync progress never",
    );
    assert_success(&never, "sync progress never");
    assert!(
        never.stderr.is_empty(),
        "--progress never must silence progress: {}",
        String::from_utf8_lossy(&never.stderr)
    );

    let spinner_off = output(
        bin(&home, &cwd).env("NOESORA_SPINNER", "0").args([
            "--json",
            "--progress",
            "always",
            "sync",
        ]),
        "sync spinner off",
    );
    assert_success(&spinner_off, "sync spinner off");
    let spinner_stderr = String::from_utf8_lossy(&spinner_off.stderr);
    assert!(spinner_stderr.contains("• sync:"), "{spinner_stderr}");
    assert!(!spinner_stderr.contains('\r'), "{spinner_stderr:?}");
    assert!(!spinner_stderr.contains('\u{1b}'), "{spinner_stderr:?}");
}

#[test]
fn autosync_tick_is_silent_by_default_and_verbose_exposes_stages() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    let (init_out, _) = json_output(
        &mut bin(&home, &cwd).args(["init", "--no-autosync", "--json"]),
        "init for autosync progress",
    );
    assert_success(&init_out, "init for autosync progress");

    let quiet = output(
        &mut bin(&home, &cwd).args(["--json", "autosync", "tick"]),
        "autosync tick quiet",
    );
    let quiet_json: Value = serde_json::from_slice(&quiet.stdout).expect("autosync JSON stdout");
    assert_json_error(&quiet, &quiet_json, "autosync tick quiet without a model");
    assert!(
        quiet.stderr.is_empty(),
        "autosync tick must stay silent by default: {}",
        String::from_utf8_lossy(&quiet.stderr)
    );

    let verbose = output(
        &mut bin(&home, &cwd).args(["--json", "--verbose", "autosync", "tick"]),
        "autosync tick verbose",
    );
    let verbose_json: Value = serde_json::from_slice(&verbose.stdout).expect("verbose JSON stdout");
    assert_json_error(
        &verbose,
        &verbose_json,
        "autosync tick verbose without a model",
    );
    let stderr = String::from_utf8_lossy(&verbose.stderr);
    assert!(stderr.contains("• sync:"), "{stderr}");
    assert!(stderr.contains("• autosync:"), "{stderr}");
    assert!(stderr.contains("• index:"), "{stderr}");
    assert!(
        !String::from_utf8_lossy(&verbose.stdout).contains("• index:"),
        "progress must never go to stdout"
    );
}
