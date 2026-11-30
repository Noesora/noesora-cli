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
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .current_dir(cwd);
    command
}
fn discovery_bin(noesora_home: &Path, native_home: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_noesora"));
    command
        .env("NOESORA_HOME", noesora_home)
        .env("HOME", native_home)
        .env_remove("USERPROFILE")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("OMP_PROFILE")
        .env_remove("PI_PROFILE")
        .env_remove("PI_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .args(["--json", "source", "discover"])
        .env("PATH", cwd)
        .current_dir(cwd);
    command
}

fn assert_discovery_failure(out: &Output, report: &Value, label: &str) {
    assert_eq!(out.status.code(), Some(2), "{label}: {out:?}");
    assert_eq!(report["ok"], false, "{label}: {report}");
    assert_eq!(report["command"], "source discover", "{label}: {report}");
    assert_eq!(report["complete"], false, "{label}: {report}");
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

fn assert_sync_counts(
    report: &Value,
    scanned_files: u64,
    unchanged_files: u64,
    deferred_files: u64,
    deferred_bytes: u64,
    complete: bool,
) {
    assert_eq!(report["scanned_files"], scanned_files, "{report}");
    assert_eq!(report["unchanged_files"], unchanged_files, "{report}");
    assert_eq!(report["deferred_files"], deferred_files, "{report}");
    assert_eq!(report["deferred_bytes"], deferred_bytes, "{report}");
    assert_eq!(report["complete"], complete, "{report}");
}

fn add_omp_source(home: &Path, cwd: &Path, source_root: &Path) {
    let (add, source) = json_output(
        &mut bin(home, cwd)
            .args(["source", "add", "--client", "omp"])
            .arg(source_root)
            .arg("--json"),
        "source add",
    );
    assert_success(&add, "source add");
    assert_eq!(source["ok"], true);
    assert_eq!(source["enabled"], true);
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

fn neutral_fixture(
    path: &Path,
    namespace: &str,
    external_id: &str,
    project: &str,
    content: &str,
) -> Vec<u8> {
    let records = [
        json!({
            "type": "session",
            "schema": "noesora.session/v1",
            "source_namespace": namespace,
            "external_id": external_id,
            "project": project,
            "title": format!("Résumé {namespace}"),
            "created_at": null,
            "updated_at": null
        }),
        json!({
            "type": "message",
            "external_id": "opaque-message/β",
            "role": "assistant",
            "kind": "message",
            "timestamp": null,
            "payload": { "content": { "text": content } },
            "parts": [{ "field": "/content/text", "scope": "conversation" }]
        }),
    ];
    let bytes = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    fs::write(path, &bytes).expect("write neutral session fixture");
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
    assert_eq!(listing["sessions"][0]["source_namespace"], "legacy:omp");
    assert_eq!(listing["sessions"][0]["external_id"], "session-omp-a");
    assert!(listing["sessions"][0]["created_at"].is_string());
    assert!(listing["sessions"][0]["updated_at"].is_string());

    let (show, page) = json_output(
        &mut bin(&home, &read_cwd).args([
            "session", "show", session_id, "--offset", "1", "--limit", "1", "--json",
        ]),
        "session show",
    );
    assert_success(&show, "session show page");
    assert_eq!(page["ok"], true);
    assert_eq!(page["session"]["id"], session_id);
    assert_eq!(page["session"]["source_namespace"], "legacy:omp");
    assert_eq!(page["session"]["external_id"], "session-omp-a");
    assert_eq!(page["session"]["client"], "omp");
    assert!(page["session"]["created_at"].is_string());
    assert!(page["session"]["updated_at"].is_string());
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
        "id",
        "type",
        "title",
        "project",
        "client",
        "session_id",
        "message_id",
        "source_namespace",
        "external_id",
        "path",
        "span",
        "hash",
        "text",
    ] {
        assert!(!hit[field].is_null(), "missing cited field {field}: {hit}");
    }
    assert_eq!(hit["project"], "/projects/harbor");
    assert_eq!(hit["client"], "omp");
    assert_eq!(hit["session_id"], session_id);
    assert_eq!(hit["source_namespace"], "legacy:omp");
    assert_eq!(hit["external_id"], "session-omp-a");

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
fn neutral_ingest_preserves_namespaced_identity_and_independent_search_filters() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let namespace_a = "fictional.alpha";
    let namespace_b = "fictional.beta";
    let external_id = "opaque/session:Ω";
    let project = "repo/harbor-λ";
    let content = "Résumé — shared phrase Ω";
    let alpha_path = fixture.path().join("alpha.jsonl");
    let beta_path = fixture.path().join("beta.jsonl");
    let alpha_bytes = neutral_fixture(&alpha_path, namespace_a, external_id, project, content);
    let beta_bytes = neutral_fixture(&beta_path, namespace_b, external_id, project, content);

    let (init, _) = json_output(&mut bin(&home, &cwd).args(["init", "--json"]), "init");
    assert_success(&init, "initialize neutral CLI fixture");
    let (ingest, alpha_report) = json_output(
        &mut bin(&home, &cwd)
            .args(["--json", "session", "ingest"])
            .arg(&alpha_path),
        "ingest neutral alpha session",
    );
    assert_success(&ingest, "ingest neutral alpha session");
    assert_eq!(alpha_report["ok"], true);
    assert_eq!(alpha_report["command"], "session ingest");
    assert_eq!(alpha_report["source_namespace"], namespace_a);
    assert_eq!(alpha_report["external_id"], external_id);
    assert_eq!(alpha_report["project"], project);
    assert_eq!(alpha_report["messages"], 1);
    assert_eq!(alpha_report["duplicate"], false);
    let alpha_id = alpha_report["session_id"]
        .as_str()
        .expect("Engine-generated neutral session ID")
        .to_owned();
    assert!(alpha_id.starts_with("mem:"));

    let (duplicate, duplicate_report) = json_output(
        &mut bin(&home, &cwd)
            .args(["--json", "session", "ingest"])
            .arg(&alpha_path),
        "retry neutral alpha ingestion",
    );
    assert_success(&duplicate, "retry neutral alpha ingestion");
    assert_eq!(duplicate_report["duplicate"], true);
    assert_eq!(duplicate_report["session_id"], alpha_id.as_str());
    assert_eq!(fs::read(&alpha_path).unwrap(), alpha_bytes);

    let (ingest_beta, beta_report) = json_output(
        &mut bin(&home, &cwd)
            .args(["--json", "session", "ingest"])
            .arg(&beta_path),
        "ingest neutral beta session",
    );
    assert_success(&ingest_beta, "ingest neutral beta session");
    assert_eq!(beta_report["source_namespace"], namespace_b);
    assert_eq!(beta_report["external_id"], external_id);
    assert_eq!(beta_report["duplicate"], false);
    let beta_id = beta_report["session_id"]
        .as_str()
        .expect("Engine-generated neutral session ID");
    assert!(beta_id.starts_with("mem:"));
    assert_ne!(alpha_id.as_str(), beta_id);
    assert_eq!(fs::read(&beta_path).unwrap(), beta_bytes);

    let (list, listing) = json_output(
        &mut bin(&home, &cwd).args(["--json", "session", "list"]),
        "list neutral sessions",
    );
    assert_success(&list, "list neutral sessions");
    let sessions = listing["sessions"].as_array().expect("session array");
    assert_eq!(sessions.len(), 2);
    let alpha = sessions
        .iter()
        .find(|session| session["source_namespace"] == namespace_a)
        .expect("alpha namespace summary");
    let beta = sessions
        .iter()
        .find(|session| session["source_namespace"] == namespace_b)
        .expect("beta namespace summary");
    for summary in [alpha, beta] {
        assert_eq!(summary["external_id"], external_id);
        assert_eq!(summary["project"], project);
        assert_eq!(summary["client"], Value::Null);
        assert_eq!(summary["created_at"], Value::Null);
        assert_eq!(summary["updated_at"], Value::Null);
        assert_eq!(summary["messages"], 1);
    }

    let (show, page) = json_output(
        &mut bin(&home, &cwd).args(["--json", "session", "show", alpha_id.as_str()]),
        "read neutral transcript",
    );
    assert_success(&show, "read neutral transcript");
    assert_eq!(page["session"]["id"], alpha_id.as_str());
    assert_eq!(page["session"]["source_namespace"], namespace_a);
    assert_eq!(page["session"]["external_id"], external_id);
    assert_eq!(page["session"]["client"], Value::Null);
    assert_eq!(page["session"]["created_at"], Value::Null);
    assert_eq!(page["session"]["updated_at"], Value::Null);
    let message = &page["messages"][0];
    assert!(message["id"].as_str().unwrap().starts_with("mem:"));
    assert_ne!(message["id"], "opaque-message/β");
    assert_eq!(message["timestamp"], Value::Null);
    assert_eq!(message["text"], content);

    for (namespace, expected_session) in [(namespace_a, alpha_id.as_str()), (namespace_b, beta_id)]
    {
        let (search, response) = json_output(
            &mut bin(&home, &cwd).args([
                "--json",
                "search",
                "shared phrase",
                "--project",
                project,
                "--source-namespace",
                namespace,
            ]),
            "search one namespace",
        );
        assert_success(&search, "search one namespace");
        let hits = response["hits"].as_array().expect("search hit array");
        assert_eq!(hits.len(), 1);
        let hit = &hits[0];
        assert_eq!(hit["session_id"], expected_session);
        assert_eq!(hit["source_namespace"], namespace);
        assert_eq!(hit["external_id"], external_id);
        assert_eq!(hit["client"], Value::Null);
        assert!(hit["message_id"].as_str().unwrap().starts_with("mem:"));
        assert_eq!(hit["text"], content);
        for field in ["path", "span", "hash", "field", "text_span"] {
            assert!(
                !hit[field].is_null(),
                "missing citation field {field}: {hit}"
            );
        }
        assert!(!search.stdout.contains(&0x1b));
    }

    let (filtered, no_evidence) = json_output(
        &mut bin(&home, &cwd).args([
            "--json",
            "search",
            "shared phrase",
            "--source-namespace",
            namespace_a,
            "--client",
            "omp",
        ]),
        "combine native-client and namespace search filters",
    );
    assert_success(&filtered, "combine native-client and namespace filters");
    assert_eq!(no_evidence["refused"], true);
    assert_eq!(no_evidence["reason"], "no_evidence");
    assert_eq!(no_evidence["hits"], json!([]));

    let text = output(
        &mut bin(&home, &cwd).args(["session", "list"]),
        "format neutral session summaries",
    );
    assert_success(&text, "format neutral session summaries");
    let text = String::from_utf8(text.stdout).expect("UTF-8 session list");
    assert!(text.contains("source namespace fictional.alpha"));
    assert!(text.contains("external ID opaque/session:Ω"));
    assert!(text.contains("native client none"));
    assert!(text.contains("unknown source time"));
}

#[test]
fn invalid_neutral_ingest_returns_generic_error_without_publishing_a_manifest() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let path = fixture.path().join("missing-namespace.jsonl");
    let invalid = json!({
        "type": "session",
        "schema": "noesora.session/v1",
        "external_id": "opaque-session",
        "project": "repo/example",
        "title": "Missing namespace",
        "created_at": null,
        "updated_at": null,
    });
    fs::write(&path, format!("{invalid}\n")).expect("write invalid neutral session");
    let (init, _) = json_output(&mut bin(&home, &cwd).args(["--json", "init"]), "init");
    assert_success(&init, "initialize invalid neutral fixture");

    let (ingest, error) = json_output(
        &mut bin(&home, &cwd)
            .args(["--json", "session", "ingest"])
            .arg(&path),
        "invalid neutral ingest",
    );
    assert_json_error(&ingest, &error, "invalid neutral ingest");
    assert!(error.get("code").is_none());
    let manifests = home.join("store/sessions/manifests/normalized/v1");
    assert!(
        !manifests.exists()
            || fs::read_dir(&manifests)
                .expect("read normalized manifest directory")
                .next()
                .is_none(),
        "invalid input must not publish a normalized session manifest"
    );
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
    assert_sync_counts(&empty_report, 0, 0, 0, 0, true);
    assert_eq!(empty_report.as_object().unwrap().len(), 8);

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
    assert_sync_counts(&result, 1, 0, 0, 0, true);
    assert_eq!(result.as_object().unwrap().len(), 8);
    assert_eq!(fs::read(&source_file).unwrap(), original);

    let (second_sync, second_result) = json_output(
        &mut bin(&home, &cwd).args(["sync", "--json"]),
        "second sync with unchanged source",
    );
    assert_success(&second_sync, "second sync with unchanged source");
    assert_eq!(second_result["ok"], true);
    assert_eq!(second_result["imports"], json!([]));
    assert_eq!(second_result["errors"], json!([]));
    assert_sync_counts(&second_result, 1, 1, 0, 0, true);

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
    assert_eq!(fields.len(), 9);
    assert!(fields.contains_key("imports"));
    assert!(fields.contains_key("errors"));
    assert_sync_counts(&partial, 2, 0, 0, 0, false);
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
fn sync_max_files_cap_defers_files_and_reports_incomplete_text() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source_root = fixture.dir("source");
    let first_bytes = omp_fixture(&source_root.join("one.jsonl"), "cap-file-a");
    omp_fixture(&source_root.join("two.jsonl"), "cap-file-b");
    omp_fixture(&source_root.join("three.jsonl"), "cap-file-c");
    add_omp_source(&home, &cwd, &source_root);

    let (sync, report) = json_output(
        &mut bin(&home, &cwd).args(["sync", "--max-files", "1", "--json"]),
        "file-capped sync",
    );
    assert_success(&sync, "file-capped sync");
    assert_eq!(report["ok"], true);
    assert_eq!(report["imports"].as_array().unwrap().len(), 1);
    assert_eq!(report["errors"], json!([]));
    assert_sync_counts(&report, 3, 0, 2, 2 * first_bytes.len() as u64, false);
    assert_eq!(report.as_object().unwrap().len(), 8);

    let text = output(
        &mut bin(&home, &cwd).args(["sync", "--max-files", "1"]),
        "file-capped text sync",
    );
    assert_success(&text, "file-capped text sync");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 sync text");
    assert!(stdout.contains("Sync incomplete:"), "{stdout}");
    assert!(stdout.contains("scanned 3 files"), "{stdout}");
    assert!(stdout.contains("1 unchanged"), "{stdout}");
    assert!(stdout.contains("deferred 1 files"), "{stdout}");
}

#[test]
fn sync_max_bytes_cap_defers_files() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source_root = fixture.dir("source");
    let first_bytes = omp_fixture(&source_root.join("one.jsonl"), "byte-cap-a");
    omp_fixture(&source_root.join("two.jsonl"), "byte-cap-b");
    add_omp_source(&home, &cwd, &source_root);
    let byte_cap = first_bytes.len() as u64;

    let (sync, report) = json_output(
        &mut bin(&home, &cwd)
            .args(["sync", "--max-bytes"])
            .arg(byte_cap.to_string())
            .arg("--json"),
        "byte-capped sync",
    );
    assert_success(&sync, "byte-capped sync");
    assert_eq!(report["ok"], true);
    assert_eq!(report["imports"].as_array().unwrap().len(), 1);
    assert_eq!(report["errors"], json!([]));
    assert_sync_counts(&report, 2, 0, 1, byte_cap, false);
}

#[test]
fn sync_zero_caps_are_accepted_and_zero_file_cap_is_unlimited() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("workspace");
    let source_root = fixture.dir("source");
    for index in 0..101 {
        omp_fixture(
            &source_root.join(format!("{index:03}.jsonl")),
            &format!("zero-cap-file-{index:03}"),
        );
    }
    add_omp_source(&home, &cwd, &source_root);

    let (sync, report) = json_output(
        &mut bin(&home, &cwd).args(["sync", "--max-files", "0", "--max-bytes", "0", "--json"]),
        "zero-capped sync",
    );
    assert_success(&sync, "zero-capped sync");
    assert_eq!(report["ok"], true);
    assert_eq!(report["imports"].as_array().unwrap().len(), 101);
    assert_eq!(report["errors"], json!([]));
    assert_sync_counts(&report, 101, 0, 0, 0, true);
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

    for args in [
        ["--json", "sync", "--max-files", "1.5"],
        ["--json", "sync", "--max-bytes", "1.5"],
    ] {
        let (invalid_sync, error) =
            json_output(&mut bin(&home, &cwd).args(args), "invalid sync cap");
        assert_json_error(&invalid_sync, &error, "invalid sync cap");
        assert!(error.get("code").is_none());
    }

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

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod discovery {
    use super::*;

    #[test]
    fn v64_discovery_reports_candidates_without_creating_store() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");

        let omp_root = native_home.join(".omp/agent/sessions");
        let claude_root = native_home.join(".claude/projects");
        let codex_root = native_home.join(".codex/sessions");
        let archived_root = native_home.join(".codex/archived_sessions");
        for root in [&omp_root, &claude_root, &codex_root, &archived_root] {
            fs::create_dir_all(root).expect("create fixture session root");
        }

        let invalid_jsonl = b"\xffinvalid JSONL payload V64_DISCOVERY_PAYLOAD_SECRET\n";
        let omp_compressed = b"opaque compressed bytes";
        let claude_jsonl = b"metadata-only Claude candidate\n";
        let codex_jsonl = b"metadata-only Codex candidate\n";
        let archived_jsonl = b"metadata-only archived candidate\n";
        fs::write(
            omp_root.join("V64_DISCOVERY_CHILD_FILENAME_SECRET.jsonl"),
            invalid_jsonl,
        )
        .expect("write malformed OMP JSONL candidate");
        fs::write(
            omp_root.join("V64_DISCOVERY_COMPRESSED_FILENAME_SECRET.zst"),
            omp_compressed,
        )
        .expect("write opaque OMP compressed candidate");
        fs::write(
            omp_root.join("V64_DISCOVERY_IGNORED_FILENAME_SECRET.JSONL"),
            b"uppercase extension is not a candidate",
        )
        .expect("write ignored uppercase extension");
        fs::write(omp_root.join("unrelated.md"), b"not a session candidate")
            .expect("write unrelated file");
        fs::write(claude_root.join("claude.jsonl"), claude_jsonl).expect("write Claude candidate");
        fs::write(codex_root.join("codex.jsonl"), codex_jsonl).expect("write Codex candidate");
        fs::write(archived_root.join("archived.jsonl"), archived_jsonl)
            .expect("write archived Codex candidate");

        assert!(!noesora_home.exists());
        let (out, report) = json_output(
            &mut discovery_bin(&noesora_home, &native_home, &cwd),
            "source discover with isolated native roots",
        );
        assert_success(&out, "source discover with isolated native roots");
        assert!(out.stderr.is_empty(), "unexpected stderr: {out:?}");

        assert_eq!(
            report,
            json!({
                "ok": true,
                "command": "source discover",
                "complete": true,
                "max_entries": 100000,
                "visited_entries": 7,
                "max_depth": 16,
                "sources": [
                    {
                        "client": "omp",
                        "root_type": "sessions",
                        "path": omp_root.to_str().expect("UTF-8 OMP root"),
                        "status": "found",
                        "jsonl_files": 1,
                        "jsonl_bytes": invalid_jsonl.len() as u64,
                        "compressed_files": 1,
                        "compressed_bytes": omp_compressed.len() as u64,
                        "complete": true,
                        "errors": []
                    },
                    {
                        "client": "claude-code",
                        "root_type": "sessions",
                        "path": claude_root.to_str().expect("UTF-8 Claude root"),
                        "status": "found",
                        "jsonl_files": 1,
                        "jsonl_bytes": claude_jsonl.len() as u64,
                        "compressed_files": 0,
                        "compressed_bytes": 0,
                        "complete": true,
                        "errors": []
                    },
                    {
                        "client": "codex",
                        "root_type": "sessions",
                        "path": codex_root.to_str().expect("UTF-8 Codex root"),
                        "status": "found",
                        "jsonl_files": 1,
                        "jsonl_bytes": codex_jsonl.len() as u64,
                        "compressed_files": 0,
                        "compressed_bytes": 0,
                        "complete": true,
                        "errors": []
                    },
                    {
                        "client": "codex",
                        "root_type": "archived_sessions",
                        "path": archived_root.to_str().expect("UTF-8 archived Codex root"),
                        "status": "found",
                        "jsonl_files": 1,
                        "jsonl_bytes": archived_jsonl.len() as u64,
                        "compressed_files": 0,
                        "compressed_bytes": 0,
                        "complete": true,
                        "errors": []
                    }
                ],
                "unsupported_clients": ["opencode", "cursor-agent", "grok"]
            }),
            "discovery reports metadata for all roots in contract order"
        );

        let rendered = String::from_utf8_lossy(&out.stdout);
        for forbidden in [
            "V64_DISCOVERY_PAYLOAD_SECRET",
            "V64_DISCOVERY_CHILD_FILENAME_SECRET.jsonl",
            "V64_DISCOVERY_COMPRESSED_FILENAME_SECRET.zst",
            "V64_DISCOVERY_IGNORED_FILENAME_SECRET.JSONL",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "discovery leaked {forbidden}: {rendered}"
            );
        }

        assert!(!noesora_home.exists(), "discovery created NOESORA_HOME");
        assert!(
            !native_home.join("store").exists(),
            "discovery created a Store"
        );
        assert!(
            !native_home.join(".noesora").exists(),
            "discovery created a default Store"
        );
        assert!(!cwd.join("store").exists(), "discovery created a cwd Store");
        assert!(
            !cwd.join(".noesora").exists(),
            "discovery created a cwd manifest"
        );
    }

    #[test]
    fn v64_discovery_marks_entry_cap_incomplete_and_keeps_other_rows() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");

        let omp_root = native_home.join(".omp/agent/sessions");
        let claude_root = native_home.join(".claude/projects");
        let codex_root = native_home.join(".codex/sessions");
        let archived_root = native_home.join(".codex/archived_sessions");
        for root in [&omp_root, &claude_root, &codex_root, &archived_root] {
            fs::create_dir_all(root).expect("create fixture session root");
        }
        fs::write(omp_root.join("omp.jsonl"), b"omp").expect("write OMP candidate");
        fs::write(claude_root.join("claude.jsonl"), b"claude").expect("write Claude candidate");
        for name in ["one.jsonl", "two.jsonl", "three.jsonl"] {
            fs::write(codex_root.join(name), b"codex").expect("write Codex candidate");
        }
        fs::write(archived_root.join("archived.jsonl"), b"archived")
            .expect("write archived Codex candidate");

        let (out, report) = json_output(
            &mut discovery_bin(&noesora_home, &native_home, &cwd)
                .arg("--max-entries")
                .arg("3"),
            "source discover at entry cap",
        );
        assert_discovery_failure(&out, &report, "source discover at entry cap");
        assert_eq!(report["max_entries"], 3);
        assert_eq!(report["visited_entries"], 3);
        assert_eq!(report["max_depth"], 16);

        let sources = report["sources"].as_array().expect("discovery source rows");
        assert_eq!(sources.len(), 4, "cap discarded later root rows: {report}");
        assert_eq!(sources[0]["client"], "omp");
        assert_eq!(sources[0]["root_type"], "sessions");
        assert_eq!(sources[0]["status"], "found");
        assert_eq!(sources[0]["complete"], true);
        assert_eq!(sources[1]["client"], "claude-code");
        assert_eq!(sources[1]["status"], "found");
        assert_eq!(sources[1]["complete"], true);
        assert_eq!(sources[2]["client"], "codex");
        assert_eq!(sources[2]["root_type"], "sessions");
        assert_eq!(sources[2]["status"], "incomplete");
        assert_eq!(sources[2]["complete"], false);
        assert_eq!(sources[3]["client"], "codex");
        assert_eq!(sources[3]["root_type"], "archived_sessions");
        assert_eq!(sources[3]["status"], "incomplete");
        assert_eq!(sources[3]["complete"], false);
        assert!(
            !noesora_home.exists(),
            "entry-capped discovery created Store"
        );
    }

    #[test]
    fn v64_discovery_marks_depth_cap_incomplete_and_scans_other_roots() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");

        let omp_root = native_home.join(".omp/agent/sessions");
        fs::create_dir_all(&omp_root).expect("create OMP root");
        let mut nested = omp_root;
        for level in 0..17 {
            nested = nested.join(format!("level-{level}"));
            fs::create_dir(&nested).expect("create nested OMP directory");
            if level == 14 {
                fs::write(nested.join("at-depth-sixteen.jsonl"), b"depth boundary")
                    .expect("write included depth-boundary candidate");
            } else if level == 15 {
                fs::write(
                    nested.join("beyond-depth-sixteen.jsonl"),
                    b"excluded candidate",
                )
                .expect("write excluded depth-boundary candidate");
            }
        }
        let claude_root = native_home.join(".claude/projects");
        fs::create_dir_all(&claude_root).expect("create Claude root");
        fs::write(claude_root.join("claude.jsonl"), b"claude")
            .expect("write independent Claude candidate");

        let (out, report) = json_output(
            &mut discovery_bin(&noesora_home, &native_home, &cwd),
            "source discover beyond maximum depth",
        );
        assert_discovery_failure(&out, &report, "source discover beyond maximum depth");
        assert_eq!(report["max_depth"], 16);
        let sources = report["sources"].as_array().expect("discovery source rows");
        assert_eq!(
            sources.len(),
            4,
            "depth cap discarded other root rows: {report}"
        );
        assert_eq!(sources[0]["client"], "omp");
        assert_eq!(sources[0]["root_type"], "sessions");
        assert_eq!(sources[0]["status"], "incomplete");
        assert_eq!(sources[0]["complete"], false);
        assert_eq!(sources[0]["jsonl_files"], 1);
        assert_eq!(sources[0]["jsonl_bytes"], b"depth boundary".len() as u64);
        assert_eq!(report["visited_entries"], 18);
        assert_eq!(sources[1]["client"], "claude-code");
        assert_eq!(sources[1]["status"], "found");
        assert_eq!(sources[1]["complete"], true);
        assert_eq!(sources[1]["jsonl_files"], 1);
        assert!(
            !noesora_home.exists(),
            "depth-capped discovery created Store"
        );
    }

    #[test]
    fn v64_discovery_distinguishes_missing_and_unhandled_roots() {
        let fixture = Fixture::new();
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");
        let missing_home = fs::canonicalize(fixture.dir("native-missing"))
            .expect("canonical missing-root fixture home");
        let (missing_out, missing_report) = json_output(
            &mut discovery_bin(&noesora_home, &missing_home, &cwd),
            "source discover with missing roots",
        );
        assert_success(&missing_out, "source discover with missing roots");
        assert_eq!(missing_report["ok"], true);
        assert_eq!(missing_report["complete"], true);
        assert_eq!(missing_report["visited_entries"], 0);
        let missing_sources = missing_report["sources"]
            .as_array()
            .expect("missing discovery source rows");
        let expected_missing = [
            ("omp", "sessions", missing_home.join(".omp/agent/sessions")),
            (
                "claude-code",
                "sessions",
                missing_home.join(".claude/projects"),
            ),
            ("codex", "sessions", missing_home.join(".codex/sessions")),
            (
                "codex",
                "archived_sessions",
                missing_home.join(".codex/archived_sessions"),
            ),
        ];
        assert_eq!(missing_sources.len(), expected_missing.len());
        for (row, (client, root_type, path)) in missing_sources.iter().zip(expected_missing) {
            assert_eq!(row["client"], client);
            assert_eq!(row["root_type"], root_type);
            assert_eq!(row["path"], path.to_str().expect("UTF-8 missing root"));
            assert_eq!(row["status"], "missing");
            assert_eq!(row["jsonl_files"], 0);
            assert_eq!(row["jsonl_bytes"], 0);
            assert_eq!(row["compressed_files"], 0);
            assert_eq!(row["compressed_bytes"], 0);
            assert_eq!(row["complete"], true);
            assert_eq!(row["errors"], json!([]));
        }

        let invalid_home = fs::canonicalize(fixture.dir("native-invalid"))
            .expect("canonical invalid-root fixture home");
        let invalid_root = invalid_home.join(".omp/agent/sessions");
        fs::create_dir_all(invalid_root.parent().expect("OMP root parent"))
            .expect("create OMP root parent");
        fs::write(&invalid_root, b"not a directory").expect("create invalid OMP root type");
        let (invalid_out, invalid_report) = json_output(
            &mut discovery_bin(&noesora_home, &invalid_home, &cwd),
            "source discover with invalid root type",
        );
        assert_discovery_failure(
            &invalid_out,
            &invalid_report,
            "source discover with invalid root type",
        );
        assert_eq!(invalid_report["sources"][0]["status"], "incomplete");
        assert_eq!(
            invalid_report["sources"][0]["path"],
            invalid_root.to_str().unwrap()
        );
        assert_eq!(invalid_report["sources"][0]["complete"], false);
        assert!(
            invalid_report["sources"][0]["errors"]
                .as_array()
                .is_some_and(|errors| !errors.is_empty()),
            "invalid root type omitted root error: {invalid_report}"
        );
        assert_eq!(invalid_report["sources"][1]["status"], "missing");
        assert_eq!(invalid_report["sources"][1]["complete"], true);

        let override_home = fs::canonicalize(fixture.dir("native-relative-override"))
            .expect("canonical relative-override fixture home");
        let relative_omp = cwd.join("relative-omp/sessions");
        let relative_claude = cwd.join("relative-claude/projects");
        let relative_codex_sessions = cwd.join("relative-codex/sessions");
        let relative_codex_archived = cwd.join("relative-codex/archived_sessions");
        for root in [
            &relative_omp,
            &relative_claude,
            &relative_codex_sessions,
            &relative_codex_archived,
        ] {
            fs::create_dir_all(root).expect("create cwd-relative candidate root");
            fs::write(
                root.join("V64_RELATIVE_OVERRIDE_FILENAME_SECRET.jsonl"),
                b"must not scan",
            )
            .expect("write cwd-relative decoy candidate");
        }
        let mut command = discovery_bin(&noesora_home, &override_home, &cwd);
        command
            .env("PI_CODING_AGENT_DIR", "relative-omp")
            .env("CLAUDE_CONFIG_DIR", "relative-claude")
            .env("CODEX_HOME", "relative-codex");
        let (override_out, override_report) =
            json_output(&mut command, "source discover with relative overrides");
        assert_discovery_failure(
            &override_out,
            &override_report,
            "source discover with relative overrides",
        );
        assert_eq!(override_report["visited_entries"], 0);
        let override_sources = override_report["sources"]
            .as_array()
            .expect("relative-override discovery source rows");
        assert_eq!(override_sources.len(), 4);
        for (row, (client, root_type)) in override_sources.iter().zip([
            ("omp", "sessions"),
            ("claude-code", "sessions"),
            ("codex", "sessions"),
            ("codex", "archived_sessions"),
        ]) {
            assert_eq!(row["client"], client);
            assert_eq!(row["root_type"], root_type);
            assert_eq!(row["path"], Value::Null);
            assert_eq!(row["status"], "unsupported_config");
            assert_eq!(row["jsonl_files"], 0);
            assert_eq!(row["jsonl_bytes"], 0);
            assert_eq!(row["compressed_files"], 0);
            assert_eq!(row["compressed_bytes"], 0);
            assert_eq!(row["complete"], false);
            assert!(
                row["errors"]
                    .as_array()
                    .is_some_and(|errors| !errors.is_empty()),
                "relative override omitted config error: {row}"
            );
        }
        let override_output = format!(
            "{}{}",
            String::from_utf8_lossy(&override_out.stdout),
            String::from_utf8_lossy(&override_out.stderr)
        );
        assert!(
            !override_output.contains("V64_RELATIVE_OVERRIDE_FILENAME_SECRET.jsonl"),
            "relative override fell back to cwd: {override_output}"
        );
        assert!(!noesora_home.exists(), "root-error discovery created Store");
    }

    #[cfg(unix)]
    #[test]
    fn v64_discovery_skips_symlinks_without_following_them() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");
        let omp_root = native_home.join(".omp/agent/sessions");
        fs::create_dir_all(&omp_root).expect("create OMP root");
        let target = fixture.dir("outside-target");
        fs::write(
            target.join("V64_SYMLINK_TARGET_FILENAME_SECRET.jsonl"),
            b"V64_SYMLINK_TARGET_PAYLOAD_SECRET",
        )
        .expect("write symlink target candidate");
        symlink(&target, omp_root.join("V64_SYMLINK_ENTRY_SECRET")).expect("create symlink entry");

        let (out, report) = json_output(
            &mut discovery_bin(&noesora_home, &native_home, &cwd),
            "source discover with symlink entry",
        );
        assert_discovery_failure(&out, &report, "source discover with symlink entry");
        assert_eq!(report["sources"][0]["status"], "incomplete");
        assert_eq!(report["sources"][0]["jsonl_files"], 0);
        assert_eq!(report["sources"][0]["jsonl_bytes"], 0);
        assert_eq!(report["sources"][0]["compressed_files"], 0);
        assert_eq!(report["sources"][0]["compressed_bytes"], 0);
        assert_eq!(report["sources"][0]["complete"], false);
        assert!(
            report["sources"][0]["errors"]
                .as_array()
                .is_some_and(|errors| !errors.is_empty()),
            "symlink was not reported as incomplete: {report}"
        );
        assert_eq!(report["sources"].as_array().unwrap().len(), 4);
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        for forbidden in [
            "V64_SYMLINK_ENTRY_SECRET",
            "V64_SYMLINK_TARGET_FILENAME_SECRET.jsonl",
            "V64_SYMLINK_TARGET_PAYLOAD_SECRET",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "symlink discovery leaked {forbidden}: {rendered}"
            );
        }
        assert!(!noesora_home.exists(), "symlink discovery created Store");
    }
    #[test]
    fn v64_discovery_uses_absolute_client_root_overrides() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");

        let default_omp = native_home.join(".omp/agent/sessions");
        let default_claude = native_home.join(".claude/projects");
        let default_codex = native_home.join(".codex/sessions");
        let default_archived = native_home.join(".codex/archived_sessions");
        for root in [
            &default_omp,
            &default_claude,
            &default_codex,
            &default_archived,
        ] {
            fs::create_dir_all(root).expect("create default session root");
            for name in [
                "V64_DEFAULT_CANARY_ONE.jsonl",
                "V64_DEFAULT_CANARY_TWO.jsonl",
            ] {
                fs::write(root.join(name), b"default root canary")
                    .expect("write default-root decoy");
            }
        }

        let omp_agent_dir = fixture.dir("absolute-omp-agent");
        let omp_root = omp_agent_dir.join("sessions");
        let claude_config_dir = fixture.dir("absolute-claude-config");
        let claude_root = claude_config_dir.join("projects");
        let codex_home = fixture.dir("absolute-codex-home");
        let codex_root = codex_home.join("sessions");
        let archived_root = codex_home.join("archived_sessions");
        for root in [&omp_root, &claude_root, &codex_root, &archived_root] {
            fs::create_dir_all(root).expect("create override session root");
        }

        let omp_bytes = b"absolute OMP override";
        let claude_bytes = b"absolute Claude override";
        let codex_bytes = b"absolute Codex override";
        let archived_bytes = b"absolute archived override";
        fs::write(omp_root.join("omp-override.jsonl"), omp_bytes)
            .expect("write OMP override candidate");
        fs::write(claude_root.join("claude-override.jsonl"), claude_bytes)
            .expect("write Claude override candidate");
        fs::write(codex_root.join("codex-override.jsonl"), codex_bytes)
            .expect("write Codex override candidate");
        fs::write(
            archived_root.join("archived-override.jsonl"),
            archived_bytes,
        )
        .expect("write archived Codex override candidate");

        let mut command = discovery_bin(&noesora_home, &native_home, &cwd);
        command
            .env("PI_CODING_AGENT_DIR", &omp_agent_dir)
            .env("CLAUDE_CONFIG_DIR", &claude_config_dir)
            .env("CODEX_HOME", &codex_home);
        let (out, report) = json_output(&mut command, "source discover with absolute overrides");
        assert_success(&out, "source discover with absolute overrides");
        assert_eq!(report["ok"], true);
        assert_eq!(report["complete"], true);
        assert_eq!(report["visited_entries"], 4);
        assert_eq!(report["sources"].as_array().unwrap().len(), 4);

        for ((client, root_type, root, bytes), row) in [
            ("omp", "sessions", &omp_root, omp_bytes.as_slice()),
            (
                "claude-code",
                "sessions",
                &claude_root,
                claude_bytes.as_slice(),
            ),
            ("codex", "sessions", &codex_root, codex_bytes.as_slice()),
            (
                "codex",
                "archived_sessions",
                &archived_root,
                archived_bytes.as_slice(),
            ),
        ]
        .into_iter()
        .zip(report["sources"].as_array().unwrap())
        {
            assert_eq!(row["client"], client);
            assert_eq!(row["root_type"], root_type);
            assert_eq!(row["path"], root.to_str().expect("UTF-8 override root"));
            assert_eq!(row["status"], "found");
            assert_eq!(row["jsonl_files"], 1);
            assert_eq!(row["jsonl_bytes"], bytes.len() as u64);
            assert_eq!(row["complete"], true);
        }
        assert!(
            !noesora_home.exists(),
            "absolute-override discovery created Store"
        );
    }

    #[test]
    fn v64_discovery_honors_omp_profile_precedence_and_empty_default_override() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");

        let selected_profile_root = native_home.join(".omp/profiles/selected/agent/sessions");
        let pi_profile_root = native_home.join(".omp/profiles/ignored/agent/sessions");
        let default_root = native_home.join(".omp/agent/sessions");
        let agent_dir = fixture.dir("absolute-omp-agent");
        let agent_override_root = agent_dir.join("sessions");
        for root in [
            &selected_profile_root,
            &pi_profile_root,
            &default_root,
            &agent_override_root,
        ] {
            fs::create_dir_all(root).expect("create OMP profile candidate root");
        }
        let selected_profile_bytes = b"selected named profile";
        fs::write(
            selected_profile_root.join("selected-profile.jsonl"),
            selected_profile_bytes,
        )
        .expect("write selected-profile candidate");
        for name in ["ignored-one.jsonl", "ignored-two.jsonl"] {
            fs::write(pi_profile_root.join(name), b"ignored PI_PROFILE candidate")
                .expect("write ignored PI_PROFILE candidate");
            fs::write(default_root.join(name), b"default OMP candidate")
                .expect("write default OMP candidate");
        }
        let override_bytes: [&[u8]; 3] = [b"agent override one", b"two", b"three"];
        for (index, bytes) in override_bytes.iter().copied().enumerate() {
            fs::write(
                agent_override_root.join(format!("override-{index}.jsonl")),
                bytes,
            )
            .expect("write agent override candidate");
        }

        let mut named_profile = discovery_bin(&noesora_home, &native_home, &cwd);
        named_profile
            .env("OMP_PROFILE", "selected")
            .env("PI_PROFILE", "ignored")
            .env("PI_CODING_AGENT_DIR", &agent_dir);
        let (named_out, named_report) =
            json_output(&mut named_profile, "source discover with named OMP profile");
        assert_success(&named_out, "source discover with named OMP profile");
        assert_eq!(
            named_report["sources"][0]["path"],
            selected_profile_root.to_str().unwrap()
        );
        assert_eq!(named_report["sources"][0]["status"], "found");
        assert_eq!(named_report["sources"][0]["jsonl_files"], 1);
        assert_eq!(
            named_report["sources"][0]["jsonl_bytes"],
            selected_profile_bytes.len() as u64
        );
        assert_eq!(named_report["visited_entries"], 1);

        let mut explicitly_empty_profile = discovery_bin(&noesora_home, &native_home, &cwd);
        explicitly_empty_profile
            .env("OMP_PROFILE", "")
            .env("PI_PROFILE", "ignored")
            .env("PI_CODING_AGENT_DIR", &agent_dir);
        let (empty_out, empty_report) = json_output(
            &mut explicitly_empty_profile,
            "source discover with explicitly empty OMP profile",
        );
        assert_success(
            &empty_out,
            "source discover with explicitly empty OMP profile",
        );
        assert_eq!(
            empty_report["sources"][0]["path"],
            agent_override_root.to_str().unwrap()
        );
        assert_eq!(empty_report["sources"][0]["status"], "found");
        assert_eq!(empty_report["sources"][0]["jsonl_files"], 3);
        assert_eq!(
            empty_report["sources"][0]["jsonl_bytes"],
            override_bytes
                .iter()
                .map(|bytes| bytes.len() as u64)
                .sum::<u64>()
        );
        assert_eq!(empty_report["visited_entries"], 3);
        let mut pi_fallback = discovery_bin(&noesora_home, &native_home, &cwd);
        pi_fallback
            .env("PI_PROFILE", "ignored")
            .env("PI_CODING_AGENT_DIR", &agent_dir);
        let (fallback_out, fallback_report) =
            json_output(&mut pi_fallback, "source discover with PI_PROFILE fallback");
        assert_success(&fallback_out, "source discover with PI_PROFILE fallback");
        assert_eq!(
            fallback_report["sources"][0]["path"],
            pi_profile_root.to_str().unwrap()
        );
        assert_eq!(fallback_report["sources"][0]["jsonl_files"], 2);
        assert_eq!(fallback_report["visited_entries"], 2);
        assert!(
            !noesora_home.exists(),
            "OMP profile discovery created Store"
        );
    }

    #[cfg(unix)]
    #[test]
    fn v64_discovery_rejects_symlinked_home_ancestor_without_counting_target() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new();
        let real_home_parent = fixture.dir("real-home-parent");
        let real_home = real_home_parent.join("home");
        fs::create_dir(&real_home).expect("create symlink target HOME");
        let home_alias = fixture.path().join("home-ancestor-alias");
        symlink(&real_home_parent, &home_alias).expect("create HOME ancestor alias");
        let home_through_alias = home_alias.join("home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");

        let target_root = real_home.join(".omp/agent/sessions");
        fs::create_dir_all(&target_root).expect("create symlink target session root");
        fs::write(
            target_root.join("V64_HOME_ANCESTOR_TARGET_FILENAME_SECRET.jsonl"),
            b"V64_HOME_ANCESTOR_TARGET_PAYLOAD_SECRET",
        )
        .expect("write symlink-target candidate");

        let (out, report) = json_output(
            &mut discovery_bin(&noesora_home, &home_through_alias, &cwd),
            "source discover through symlinked HOME ancestor",
        );
        assert_discovery_failure(
            &out,
            &report,
            "source discover through symlinked HOME ancestor",
        );
        assert_eq!(report["sources"][0]["status"], "incomplete");
        assert_eq!(report["sources"][0]["complete"], false);
        assert_eq!(report["sources"][0]["jsonl_files"], 0);
        assert_eq!(report["sources"][0]["jsonl_bytes"], 0);
        assert_eq!(report["sources"][0]["compressed_files"], 0);
        assert_eq!(report["sources"][0]["compressed_bytes"], 0);
        assert_eq!(report["visited_entries"], 0);
        assert!(
            report["sources"][0]["errors"]
                .as_array()
                .is_some_and(|errors| !errors.is_empty()),
            "symlinked HOME ancestor was not reported: {report}"
        );
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!rendered.contains("V64_HOME_ANCESTOR_TARGET_FILENAME_SECRET.jsonl"));
        assert!(!rendered.contains("V64_HOME_ANCESTOR_TARGET_PAYLOAD_SECRET"));
        assert!(
            !noesora_home.exists(),
            "symlinked HOME discovery created Store"
        );
    }

    #[test]
    fn v64_discovery_completes_exact_global_entry_budget_but_reports_true_truncation() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");
        let roots = [
            native_home.join(".omp/agent/sessions"),
            native_home.join(".claude/projects"),
            native_home.join(".codex/sessions"),
            native_home.join(".codex/archived_sessions"),
        ];
        for root in &roots {
            fs::create_dir_all(root).expect("create exact-budget root");
            fs::write(root.join("candidate.jsonl"), b"candidate")
                .expect("write exact-budget candidate");
        }
        let (exact_out, exact) = json_output(
            discovery_bin(&noesora_home, &native_home, &cwd).args(["--max-entries", "4"]),
            "source discover at exact global budget",
        );
        assert_success(&exact_out, "source discover at exact global budget");
        assert_eq!(exact["complete"], true);
        assert_eq!(exact["visited_entries"], 4);
        for row in exact["sources"].as_array().expect("source rows") {
            assert_eq!(row["status"], "found");
            assert_eq!(row["complete"], true);
            assert_eq!(row["jsonl_files"], 1);
        }
        fs::write(roots[0].join("extra.jsonl"), b"extra")
            .expect("write one candidate beyond the global budget");
        let (capped_out, capped) = json_output(
            discovery_bin(&noesora_home, &native_home, &cwd).args(["--max-entries", "4"]),
            "source discover with one excess entry",
        );
        assert_discovery_failure(
            &capped_out,
            &capped,
            "source discover with one excess entry",
        );
        assert_eq!(capped["visited_entries"], 4);
        assert_eq!(capped["sources"].as_array().unwrap().len(), 4);
        assert!(
            !noesora_home.exists(),
            "entry-boundary discovery created Store"
        );
    }

    #[cfg(unix)]
    #[test]
    fn v64_discovery_rejects_ambiguous_unix_double_slash_prefix() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let agent_dir =
            fs::canonicalize(fixture.dir("agent-override")).expect("canonical fixture agent root");
        let sessions = agent_dir.join("sessions");
        fs::create_dir(&sessions).expect("create override sessions root");
        fs::write(
            sessions.join("canary.jsonl"),
            b"must not count ambiguous root",
        )
        .expect("write ambiguous-root candidate");
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");
        let double_slash = format!("/{}", agent_dir.to_str().unwrap());
        let (out, report) = json_output(
            discovery_bin(&noesora_home, &native_home, &cwd)
                .env("PI_CODING_AGENT_DIR", double_slash),
            "source discover with ambiguous Unix root prefix",
        );
        assert_discovery_failure(
            &out,
            &report,
            "source discover with ambiguous Unix root prefix",
        );
        assert_eq!(report["sources"][0]["status"], "unsupported_config");
        assert_eq!(report["sources"][0]["path"], Value::Null);
        assert_eq!(report["sources"][0]["jsonl_files"], 0);
        for row in report["sources"].as_array().unwrap().iter().skip(1) {
            assert_eq!(row["status"], "missing");
            assert_eq!(row["complete"], true);
        }
        assert!(
            !noesora_home.exists(),
            "ambiguous-prefix discovery created Store"
        );
    }

    #[test]
    fn v64_discovery_honors_userprofile_fallback_and_reports_unhandled_omp_modes() {
        let fixture = Fixture::new();
        let native_home =
            fs::canonicalize(fixture.dir("native-home")).expect("canonical fixture native home");
        let omp_root = native_home.join(".omp/agent/sessions");
        let claude_root = native_home.join(".claude/projects");
        for root in [&omp_root, &claude_root] {
            fs::create_dir_all(root).expect("create fallback candidate root");
            fs::write(root.join("candidate.jsonl"), b"candidate")
                .expect("write fallback candidate");
        }
        let cwd = fixture.dir("workspace");
        let noesora_home = fixture.path().join("noesora-home-not-created");
        let (fallback_out, fallback) = json_output(
            discovery_bin(&noesora_home, &native_home, &cwd)
                .env_remove("HOME")
                .env("USERPROFILE", &native_home),
            "source discover with USERPROFILE fallback",
        );
        assert_success(&fallback_out, "source discover with USERPROFILE fallback");
        assert_eq!(fallback["sources"][0]["path"], omp_root.to_str().unwrap());
        assert_eq!(fallback["sources"][0]["jsonl_files"], 1);
        assert_eq!(fallback["sources"][1]["jsonl_files"], 1);
        let (custom_out, custom) = json_output(
            discovery_bin(&noesora_home, &native_home, &cwd)
                .env_remove("HOME")
                .env("USERPROFILE", &native_home)
                .env("PI_CONFIG_DIR", "unsupported-config-mode"),
            "source discover with unhandled OMP config mode",
        );
        assert_discovery_failure(
            &custom_out,
            &custom,
            "source discover with unhandled OMP config mode",
        );
        assert_eq!(custom["sources"][0]["status"], "unsupported_config");
        assert_eq!(custom["sources"][1]["status"], "found");
        assert_eq!(custom["sources"][1]["jsonl_files"], 1);
        #[cfg(target_os = "linux")]
        {
            let (xdg_out, xdg) = json_output(
                discovery_bin(&noesora_home, &native_home, &cwd)
                    .env("XDG_CONFIG_HOME", fixture.dir("xdg-config")),
                "source discover with unhandled Linux XDG mode",
            );
            assert_discovery_failure(
                &xdg_out,
                &xdg,
                "source discover with unhandled Linux XDG mode",
            );
            assert_eq!(xdg["sources"][0]["status"], "unsupported_config");
            assert_eq!(xdg["sources"][1]["jsonl_files"], 1);
        }
        assert!(
            !noesora_home.exists(),
            "fallback/config discovery created Store"
        );
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn v64_discovery_reports_unsupported_platform_without_creating_store() {
    let fixture = Fixture::new();
    let native_home = fixture.dir("native-home");
    let cwd = fixture.dir("workspace");
    let noesora_home = fixture.path().join("noesora-home-not-created");
    let (out, report) = json_output(
        discovery_bin(&noesora_home, &native_home, &cwd).args(["--max-entries", "7"]),
        "source discover on an unsupported platform",
    );
    assert_discovery_failure(&out, &report, "source discover on an unsupported platform");
    assert_eq!(report["visited_entries"], 0);
    assert_eq!(report["max_entries"], 7);
    assert_eq!(report["max_depth"], 16);
    let rows = report["sources"].as_array().expect("source rows");
    assert_eq!(rows.len(), 4);
    let expected = [
        ("omp", "sessions"),
        ("claude-code", "sessions"),
        ("codex", "sessions"),
        ("codex", "archived_sessions"),
    ];
    for (row, (client, root_type)) in rows.iter().zip(expected) {
        assert_eq!(row["client"], client);
        assert_eq!(row["root_type"], root_type);
        assert_eq!(row["status"], "unsupported_config");
        assert_eq!(row["path"], Value::Null);
        assert_eq!(row["complete"], false);
        assert_eq!(row["jsonl_files"], 0);
        assert_eq!(row["jsonl_bytes"], 0);
        assert_eq!(row["compressed_files"], 0);
        assert_eq!(row["compressed_bytes"], 0);
        assert!(row["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty()));
    }
    assert!(
        !noesora_home.exists(),
        "unsupported discovery created Store"
    );
}
