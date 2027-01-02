//! Cloud CLI text, JSON, and help contracts that do not require live network or keyring access.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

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
            "noesora-cloud-cli-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create unique fixture root");
        Self(fs::canonicalize(path).expect("canonical fixture root"))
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
        .env_remove("NOESORA_CLOUD_API_ORIGIN")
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

fn init(home: &Path, cwd: &Path) -> PathBuf {
    let out = bin(home, cwd).arg("init").output().expect("run init");
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    home.join("store")
}

#[test]
fn memory_harness_cli_discovers_commands_and_reports_auth_errors_as_json() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    for (group, subcommands) in [
        ("agent", &["register", "list", "revoke"][..]),
        (
            "task",
            &[
                "list",
                "show",
                "create",
                "claim",
                "renew",
                "complete",
                "approve-request",
            ][..],
        ),
    ] {
        let help = output(bin(&home, &cwd).args([group, "--help"]), group);
        assert!(help.status.success());
        let help = String::from_utf8(help.stdout).unwrap();
        for command in subcommands {
            assert!(help.contains(command), "{group} help missing {command}");
        }
    }
    let (out, error) = json_output(
        bin(&home, &cwd).args(["agent", "list", "--json"]),
        "agent list",
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(error["code"], "CLOUD_LOGIN_REQUIRED");
    let (out, error) = json_output(
        bin(&home, &cwd).args(["task", "list", "--auth", "human", "--json"]),
        "task list",
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(error["code"], "CLOUD_LOGIN_REQUIRED");
    let (out, error) = json_output(
        bin(&home, &cwd).args(["task", "claim", "task-id", "--auth", "human", "--json"]),
        "task claim",
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(error["code"], "AGENT_AUTH_REQUIRED");
    let invalid = output(
        bin(&home, &cwd).args([
            "task",
            "complete",
            "task-id",
            "--epoch",
            "1",
            "--summary",
            "test",
            "--citations-json",
            "[1]",
        ]),
        "invalid citations",
    );
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr)
        .contains("expected a JSON array of citation objects"));
}

#[test]
fn status_text_has_a_cloud_connect_hint_and_json_does_not() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    let store = init(&home, &cwd);
    let hint = "Cloud: not connected. Run `noesora cloud connect` to sync this knowledge base.";

    let (json_status, value) = json_output(
        &mut bin(&home, &cwd).args(["status", "--json"]),
        "status json",
    );
    assert!(json_status.status.success());
    assert!(json_status.stderr.is_empty());
    assert!(value.get("cloud").is_none(), "{value}");
    assert!(!String::from_utf8_lossy(&json_status.stdout).contains("not connected"));

    let status_text = output(&mut bin(&home, &cwd).arg("status"), "status text");
    assert!(status_text.status.success());
    let text = String::from_utf8(status_text.stdout).expect("UTF-8 status");
    assert!(text.contains(hint), "{text}");

    fs::create_dir_all(store.join("cloud")).expect("create cloud sidecar folder");
    fs::write(
        store.join("cloud/account.json"),
        r#"{"schema":"noesora.cloud-account/v1","api_origin":"https://api.noesora.xyz","issuer":"https://issuer.invalid","client_id":"public-client"}"#,
    )
    .expect("write only non-secret account metadata");
    let status_text = output(&mut bin(&home, &cwd).arg("status"), "status with metadata");
    assert!(status_text.status.success());
    let text = String::from_utf8(status_text.stdout).expect("UTF-8 status");
    assert!(!text.contains("Cloud: not connected"), "{text}");

    let (json_status, value) = json_output(
        &mut bin(&home, &cwd).args(["status", "--json"]),
        "status json with metadata",
    );
    assert!(json_status.status.success());
    assert!(value.get("cloud").is_none(), "{value}");
    assert!(!String::from_utf8_lossy(&json_status.stdout).contains("not connected"));
}

#[test]
fn help_discovers_free_tier_cloud_sync_and_subcommands() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");

    let help = output(&mut bin(&home, &cwd).arg("--help"), "top-level help");
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).expect("UTF-8 help");
    assert!(text.contains("cloud"), "{text}");
    assert!(text.contains("Cloud sync (free tier, 100 MiB)"), "{text}");
    assert!(!text.contains("Optional Cloud"), "{text}");
    assert!(!text.contains("Optional personal"), "{text}");
    assert!(text.contains("noesora cloud connect"), "{text}");
    assert!(text.contains("--progress"), "{text}");
    assert!(text.contains("--verbose"), "{text}");
    assert!(text.contains("model install"), "{text}");
    assert!(
        text.contains("Everything stays local-only until you connect"),
        "{text}"
    );
    assert!(
        text.contains(
            "Local writes, search, and local MCP stay offline by default. Only `search --mode semantic --cloud-fallback` permits sending a local search query to Cloud."
        ),
        "{text}"
    );
    assert!(text.contains("noesora brain --help"), "{text}");
    assert!(text.contains("noesora feedback --help"), "{text}");

    let search_help = output(bin(&home, &cwd).args(["search", "--help"]), "search help");
    assert!(search_help.status.success());
    assert!(String::from_utf8_lossy(&search_help.stdout).contains("--cloud-fallback"));

    let cloud_help = output(
        &mut bin(&home, &cwd).args(["cloud", "--help"]),
        "cloud help",
    );
    assert!(cloud_help.status.success());
    let text = String::from_utf8(cloud_help.stdout).expect("UTF-8 cloud help");
    for command in ["connect", "status", "sync", "logout", "mcp"] {
        assert!(text.contains(command), "missing {command}: {text}");
    }
    let connect_help = output(
        &mut bin(&home, &cwd).args(["cloud", "connect", "--help"]),
        "cloud connect help",
    );
    assert!(connect_help.status.success());
    assert!(String::from_utf8_lossy(&connect_help.stdout).contains("--api-origin"));
    assert!(String::from_utf8_lossy(&connect_help.stdout).contains("--progress"));
}

#[test]
fn team_commands_are_discoverable_and_require_login() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let top_help = output(&mut bin(&home, &cwd).arg("--help"), "top-level help");
    assert!(top_help.status.success());
    let text = String::from_utf8(top_help.stdout).expect("UTF-8 help");
    assert!(text.contains("team"), "{text}");
    assert!(text.contains("noesora team --help"), "{text}");

    let team_help = output(&mut bin(&home, &cwd).args(["team", "--help"]), "team help");
    assert!(team_help.status.success());
    let text = String::from_utf8(team_help.stdout).expect("UTF-8 team help");
    for command in ["status", "search"] {
        assert!(text.contains(command), "missing {command}: {text}");
    }

    let search_help = output(
        &mut bin(&home, &cwd).args(["team", "search", "--help"]),
        "team search help",
    );
    assert!(search_help.status.success());
    let text = String::from_utf8(search_help.stdout).expect("UTF-8 team search help");
    for flag in ["--org", "--mode"] {
        assert!(text.contains(flag), "missing {flag}: {text}");
    }

    for args in [
        vec!["team", "status", "--json"],
        vec!["team", "search", "needle", "--json"],
    ] {
        let (out, value) = json_output(&mut bin(&home, &cwd).args(&args), "team login required");
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED", "{args:?}");
    }

    for args in [
        vec!["team", "search", "", "--json"],
        vec!["team", "search", "needle", "--mode", "bogus", "--json"],
    ] {
        let (out, value) = json_output(&mut bin(&home, &cwd).args(&args), "team invalid argument");
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["code"], "INVALID_ARGUMENT", "{args:?}");
    }
}

#[test]
fn brain_commands_are_discoverable_require_login_and_reject_bad_arguments() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let top_help = output(&mut bin(&home, &cwd).arg("--help"), "top-level help");
    assert!(top_help.status.success());
    let text = String::from_utf8(top_help.stdout).expect("UTF-8 help");
    assert!(text.contains("brain"), "{text}");
    assert!(text.contains("noesora brain --help"), "{text}");

    let brain_help = output(
        &mut bin(&home, &cwd).args(["brain", "--help"]),
        "brain help",
    );
    assert!(brain_help.status.success());
    let text = String::from_utf8(brain_help.stdout).expect("UTF-8 brain help");
    for command in ["status", "graph", "node"] {
        assert!(text.contains(command), "missing {command}: {text}");
    }
    let graph_help = output(
        &mut bin(&home, &cwd).args(["brain", "graph", "--help"]),
        "brain graph help",
    );
    assert!(graph_help.status.success());
    let text = String::from_utf8(graph_help.stdout).expect("UTF-8 graph help");
    for flag in [
        "--limit",
        "--kind",
        "--session-id",
        "--focus",
        "--semantic",
        "--project",
    ] {
        assert!(text.contains(flag), "missing {flag}: {text}");
    }
    assert!(
        text.contains("client") || text.contains("client-side"),
        "project filter must be described as client-side: {text}"
    );

    for args in [
        vec!["brain", "status", "--json"],
        vec!["brain", "graph", "--json"],
        vec!["brain", "node", "passage:p1", "--json"],
    ] {
        let (out, value) = json_output(&mut bin(&home, &cwd).args(&args), "brain login required");
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED", "{args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
    }

    let cases: [(&[&str], &str); 5] = [
        (
            &["brain", "graph", "--limit", "0", "--json"],
            "INVALID_ARGUMENT",
        ),
        (
            &["brain", "graph", "--limit", "401", "--json"],
            "INVALID_ARGUMENT",
        ),
        (
            &["brain", "graph", "--kind", "bogus", "--json"],
            "INVALID_ARGUMENT",
        ),
        (
            &["brain", "graph", "--project", "", "--json"],
            "INVALID_ARGUMENT",
        ),
        (&["brain", "node", "", "--json"], "INVALID_ARGUMENT"),
    ];
    for (args, expected) in cases {
        let (out, value) = json_output(&mut bin(&home, &cwd).args(args), "brain invalid argument");
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["code"], expected, "{args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
    }
}

#[test]
fn cloud_json_failures_are_single_parseable_objects_and_exit_2() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let (sync, value) = json_output(
        &mut bin(&home, &cwd).args(["cloud", "sync", "--json"]),
        "cloud sync JSON without an account",
    );
    assert_eq!(sync.status.code(), Some(2), "{sync:?}");
    assert!(sync.stderr.is_empty(), "{sync:?}");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED");
    assert!(value["error"]
        .as_str()
        .is_some_and(|error| !error.is_empty()));
    assert_eq!(String::from_utf8_lossy(&sync.stdout).lines().count(), 1);

    let (status, value) = json_output(
        &mut bin(&home, &cwd).args(["cloud", "status", "--json"]),
        "cloud status JSON without an account",
    );
    assert!(status.status.success());
    assert!(status.stderr.is_empty());
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "cloud status");
    assert_eq!(value["connected"], false);
    assert_eq!(value["api_origin"], Value::Null);
    assert_eq!(value["last_sync"], Value::Null);
    assert_eq!(value["pending_records"], Value::from(0));

    let text_status = output(
        &mut bin(&home, &cwd).args(["cloud", "status"]),
        "cloud status text without an account",
    );
    assert!(text_status.status.success());
    assert!(text_status.stderr.is_empty());
    let text_status_stdout = String::from_utf8_lossy(&text_status.stdout);
    assert!(
        text_status_stdout.contains("Cloud: not connected"),
        "{text_status_stdout}"
    );
    assert!(
        text_status_stdout.contains("Last sync: never"),
        "{text_status_stdout}"
    );
    assert!(
        text_status_stdout.contains("Pending records: 0"),
        "{text_status_stdout}"
    );

    let text_sync = output(
        &mut bin(&home, &cwd).args(["cloud", "sync"]),
        "cloud sync text without an account",
    );
    assert_eq!(text_sync.status.code(), Some(2), "{text_sync:?}");
    assert!(text_sync.stdout.is_empty(), "{text_sync:?}");
    assert!(String::from_utf8_lossy(&text_sync.stderr).contains("noesora:"));
}

#[test]
fn cloud_mcp_starts_unauthenticated_and_exposes_two_step_connect() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;

    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let mut child = bin(&home, &cwd)
        .args(["cloud", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn noesora cloud mcp");
    struct Pipe {
        stdin: std::process::ChildStdin,
        reader: BufReader<std::process::ChildStdout>,
        next_id: u64,
    }

    impl Pipe {
        fn send(&mut self, message: &Value) {
            writeln!(self.stdin, "{message}").expect("write MCP request");
            self.stdin.flush().expect("flush MCP request");
        }

        fn request(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let id = self.next_id;
            self.send(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }));
            let mut line = String::new();
            loop {
                line.clear();
                let read = self.reader.read_line(&mut line).expect("read MCP response");
                assert!(read > 0, "cloud MCP stdout closed before responding");
                let frame: Value =
                    serde_json::from_str(line.trim()).expect("MCP stdout is protocol JSON");
                if frame["id"] == serde_json::json!(id) {
                    return frame;
                }
            }
        }
    }

    let mut pipe = Pipe {
        stdin: child.stdin.take().expect("child stdin"),
        reader: BufReader::new(child.stdout.take().expect("child stdout")),
        next_id: 0,
    };

    let initialized = pipe.request(
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "noesora-cloud-test", "version": "1"},
        }),
    );
    assert!(
        initialized["result"]["capabilities"]["tools"].is_object(),
        "{initialized}"
    );
    let instructions = initialized["result"]["instructions"]
        .as_str()
        .unwrap_or_default();
    assert!(instructions.contains("connect_status"), "{instructions}");
    assert!(instructions.contains("read-only"), "{instructions}");

    pipe.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
    }));

    let tools = pipe.request("tools/list", serde_json::json!({}));
    let mut names: Vec<String> = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "brain_graph",
            "brain_status",
            "connect",
            "connect_status",
            "kb_get_document",
            "kb_list_documents",
            "kb_search"
        ]
    );

    let connect = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["name"] == "connect")
        .expect("connect tool");
    let connect_schema = connect
        .get("inputSchema")
        .or_else(|| connect.get("input_schema"))
        .expect("connect input schema");
    assert!(connect_schema.is_object(), "{connect}");
    assert!(
        !connect_schema.to_string().contains("api_origin"),
        "connect tool schema must not expose api_origin: {connect_schema}"
    );

    // The kb tools are gated until connect/connect_status complete, without
    // any network call.
    let gated = pipe.request(
        "tools/call",
        serde_json::json!({"name": "kb_search", "arguments": {"query": "needle"}}),
    );
    assert_eq!(gated["result"]["isError"], true, "{gated}");
    let text = gated["result"]["content"][0]["text"]
        .as_str()
        .expect("error text");
    assert!(text.contains("CLOUD_LOGIN_REQUIRED"), "{text}");
    assert!(text.contains("connect"), "{text}");

    drop(pipe);
    let status = child.wait().expect("wait for cloud mcp");
    assert!(status.success(), "cloud mcp exited with {status}");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("child stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(stderr.is_empty(), "cloud mcp stderr: {stderr}");
}

#[test]
fn invalid_cloud_origin_fails_as_json_without_network() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let (out, value) = json_output(
        &mut bin(&home, &cwd).args([
            "cloud",
            "connect",
            "--api-origin",
            "http://example.invalid",
            "--json",
        ]),
        "cloud connect with insecure origin",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "INVALID_CLOUD_ORIGIN");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
}

#[test]
fn progress_always_keeps_json_stdout_clean_and_reports_connect_stage_without_urls() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let out = output(
        &mut bin(&home, &cwd).args([
            "--json",
            "--progress",
            "always",
            "cloud",
            "connect",
            "--api-origin",
            "http://example.invalid",
        ]),
        "cloud connect with progress always",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).expect("stdout JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "INVALID_CLOUD_ORIGIN");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("• auth:"),
        "progress must not go to stdout: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("• auth:"), "missing auth stage: {stderr}");
    assert!(
        !stderr.contains("example.invalid"),
        "progress leaked the origin URL: {stderr}"
    );
}

#[test]
fn app_commands_are_in_help_and_open_print_needs_no_account() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");

    let help = output(&mut bin(&home, &cwd).arg("--help"), "top-level help");
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).expect("UTF-8 help");
    assert!(text.contains("app"), "{text}");
    assert!(text.contains("noesora app --help"), "{text}");

    let app_help = output(&mut bin(&home, &cwd).args(["app", "--help"]), "app help");
    assert!(app_help.status.success());
    let text = String::from_utf8(app_help.stdout).expect("UTF-8 app help");
    for command in [
        "open", "status", "list", "get", "search", "create", "billing", "mcp",
    ] {
        assert!(text.contains(command), "missing {command}: {text}");
    }
    let create_help = output(
        &mut bin(&home, &cwd).args(["app", "create", "--help"]),
        "app create help",
    );
    assert!(create_help.status.success());
    let text = String::from_utf8(create_help.stdout).expect("UTF-8 create help");
    for flag in ["--title", "--file", "--stdin"] {
        assert!(text.contains(flag), "missing {flag}: {text}");
    }
    let list_help = output(
        &mut bin(&home, &cwd).args(["app", "list", "--help"]),
        "app list help",
    );
    assert!(list_help.status.success());
    let text = String::from_utf8(list_help.stdout).expect("UTF-8 list help");
    for flag in ["--project", "--offset", "--limit"] {
        assert!(text.contains(flag), "missing {flag}: {text}");
    }
    let open_help = output(
        &mut bin(&home, &cwd).args(["app", "open", "--help"]),
        "app open help",
    );
    assert!(open_help.status.success());
    assert!(String::from_utf8_lossy(&open_help.stdout).contains("--print"));

    let printed = output(
        &mut bin(&home, &cwd).args(["app", "open", "--print"]),
        "app open print",
    );
    assert!(printed.status.success(), "{printed:?}");
    assert_eq!(
        String::from_utf8(printed.stdout).expect("UTF-8 open print"),
        "https://app.noesora.xyz\n"
    );
    assert!(printed.stderr.is_empty());

    let (json, value) = json_output(
        &mut bin(&home, &cwd).args(["app", "open", "--print", "--json"]),
        "app open print JSON",
    );
    assert!(json.status.success(), "{json:?}");
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "app open");
    assert_eq!(value["url"], "https://app.noesora.xyz");
    assert_eq!(value["opened"], false);
}

#[test]
fn app_commands_require_login_and_reject_bad_arguments() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let (status, value) = json_output(
        &mut bin(&home, &cwd).args(["app", "status", "--json"]),
        "app status JSON without an account",
    );
    assert!(status.status.success());
    assert!(status.stderr.is_empty());
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "app status");
    assert_eq!(value["connected"], false);
    assert_eq!(value["app_origin"], "https://app.noesora.xyz");
    let text_status = output(
        &mut bin(&home, &cwd).args(["app", "status"]),
        "app status text without an account",
    );
    assert!(text_status.status.success());
    let text = String::from_utf8(text_status.stdout).expect("UTF-8 app status");
    assert!(text.contains("Cloud: not connected"), "{text}");
    assert!(text.contains("App: https://app.noesora.xyz"), "{text}");

    let (billing, value) = json_output(
        &mut bin(&home, &cwd).args(["app", "billing", "--json"]),
        "app billing JSON without an account",
    );
    assert_eq!(billing.status.code(), Some(2), "{billing:?}");
    assert!(billing.stderr.is_empty(), "{billing:?}");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED");
    assert_eq!(String::from_utf8_lossy(&billing.stdout).lines().count(), 1);

    let (list, value) = json_output(
        &mut bin(&home, &cwd).args(["app", "list", "--json"]),
        "app list JSON without an account",
    );
    assert_eq!(list.status.code(), Some(2), "{list:?}");
    assert!(list.stderr.is_empty(), "{list:?}");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED");
    assert_eq!(String::from_utf8_lossy(&list.stdout).lines().count(), 1);

    let (project_list, value) = json_output(
        &mut bin(&home, &cwd).args(["app", "list", "--project", "demo", "--json"]),
        "app list JSON with project without an account",
    );
    assert_eq!(project_list.status.code(), Some(2), "{project_list:?}");
    assert!(project_list.stderr.is_empty(), "{project_list:?}");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED");
    assert_eq!(
        String::from_utf8_lossy(&project_list.stdout)
            .lines()
            .count(),
        1
    );

    let cases: [(&[&str], &str); 7] = [
        (
            &["app", "list", "--limit", "0", "--json"],
            "INVALID_ARGUMENT",
        ),
        (
            &["app", "list", "--limit", "101", "--json"],
            "INVALID_ARGUMENT",
        ),
        (
            &["app", "list", "--project", "  ", "--json"],
            "INVALID_ARGUMENT",
        ),
        (
            &["app", "get", "../not-a-doc", "--json"],
            "INVALID_CLOUD_DOCUMENT_ID",
        ),
        (&["app", "search", "", "--json"], "INVALID_ARGUMENT"),
        (
            &["app", "search", "needle", "--mode", "bogus", "--json"],
            "INVALID_ARGUMENT",
        ),
        (
            &["app", "create", "--title", "Title", "--json"],
            "INVALID_ARGUMENT",
        ),
    ];
    for (args, expected) in cases {
        let (out, value) = json_output(&mut bin(&home, &cwd).args(args), "app invalid argument");
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["code"], expected, "{args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
        if expected == "INVALID_CLOUD_DOCUMENT_ID" {
            assert!(
                value["error"]
                    .as_str()
                    .is_some_and(|message| message.contains("noesora app list")),
                "{args:?}: {value:?}"
            );
        }
    }

    let (blank_title, value) = json_output(
        &mut bin(&home, &cwd).args(["app", "create", "--title", "  ", "Body", "--json"]),
        "app create blank title",
    );
    assert_eq!(blank_title.status.code(), Some(2));
    assert_eq!(value["code"], "INVALID_ARGUMENT");

    let missing = fixture.dir("cwd").join("missing.md");
    let (out, value) = json_output(
        &mut bin(&home, &cwd).args([
            "app",
            "create",
            "--title",
            "Title",
            "--file",
            missing.to_str().expect("UTF-8 path"),
            "--json",
        ]),
        "app create missing file",
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(value["code"], "CLOUD_LOCAL_IO");

    let mcp = output(
        &mut bin(&home, &cwd).args(["app", "mcp"]),
        "app mcp without an account",
    );
    assert_eq!(mcp.status.code(), Some(2), "{mcp:?}");
    assert!(
        mcp.stdout.is_empty(),
        "MCP stdout must stay protocol-only: {mcp:?}"
    );
    assert!(String::from_utf8_lossy(&mcp.stderr).contains("Cloud is not connected"));
}

#[test]
fn cloud_premium_skill_manifest_documents_commands_and_citations() {
    let skill = include_str!("../skills/noesora-cloud/SKILL.md");
    assert!(skill.starts_with("---\nname: noesora-cloud\n"));
    for needle in [
        "noesora app status",
        "noesora cloud connect",
        "noesora app list",
        "noesora app get",
        "noesora app search",
        "noesora app create",
        "noesora app billing",
        "noesora app mcp",
        "noesora feedback submit",
        "noesora feedback list",
        "feedback_submit",
        "consent_share_identity",
        "consent_share_context",
        "explicit user consent",
        "doc_sha256",
        "no_evidence",
        "never updates or deletes",
        "no payment write exists",
    ] {
        assert!(skill.contains(needle), "missing {needle}");
    }
    assert!(!skill.contains("noesora app delete"));
}

#[test]
fn shipped_cloud_skill_documents_failure_follow_up() {
    let skill = include_str!("../skills/noesora-cloud/SKILL.md");
    for needle in [
        "## Failures and follow-up",
        "CLOUD_LOGIN_REQUIRED",
        "CLOUD_OFFLINE",
        "INVALID_CLOUD_DOCUMENT_ID",
        "noesora app list",
        "kb_list_documents",
        "DOCUMENT_REVISION_MISMATCH",
        "noesora cloud connect",
    ] {
        assert!(skill.contains(needle), "skill missing: {needle}");
    }
}

#[test]
fn query_help_describes_query_and_mcp_help_lists_tools() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");

    let query_help = output(
        &mut bin(&home, &cwd).args(["query", "--help"]),
        "query help",
    );
    assert!(query_help.status.success());
    let query_text = String::from_utf8(query_help.stdout).expect("UTF-8 query help");
    assert!(
        query_text.contains("Run one read-only, row-capped SQL query and print CSV"),
        "{query_text}"
    );
    assert!(!query_text.contains("List stored records"), "{query_text}");

    let records_help = output(
        &mut bin(&home, &cwd).args(["records", "--help"]),
        "records help",
    );
    assert!(records_help.status.success());
    let records_text = String::from_utf8(records_help.stdout).expect("UTF-8 records help");
    assert!(
        records_text.contains("List stored records (notes and handoffs)"),
        "{records_text}"
    );
    assert!(
        !records_text.contains("Run one read-only"),
        "{records_text}"
    );

    let mcp_help = output(&mut bin(&home, &cwd).args(["mcp", "--help"]), "mcp help");
    assert!(mcp_help.status.success());
    let mcp_text = String::from_utf8(mcp_help.stdout).expect("UTF-8 mcp help");
    for tool in [
        "search",
        "query",
        "note",
        "remember",
        "handoff",
        "record_get",
        "session_list",
        "session_read",
    ] {
        assert!(mcp_text.contains(tool), "missing {tool}: {mcp_text}");
    }
}

#[test]
fn feedback_commands_are_in_help_and_validate_before_login_or_network() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");
    init(&home, &cwd);

    let help = output(&mut bin(&home, &cwd).arg("--help"), "top-level help");
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).expect("UTF-8 help");
    assert!(text.contains("feedback"), "{text}");

    let feedback_help = output(
        &mut bin(&home, &cwd).args(["feedback", "--help"]),
        "feedback help",
    );
    assert!(feedback_help.status.success());
    let text = String::from_utf8(feedback_help.stdout).expect("UTF-8 feedback help");
    for command in ["submit", "list"] {
        assert!(text.contains(command), "missing {command}: {text}");
    }

    let submit_help = output(
        &mut bin(&home, &cwd).args(["feedback", "submit", "--help"]),
        "feedback submit help",
    );
    assert!(submit_help.status.success());
    let text = String::from_utf8(submit_help.stdout).expect("UTF-8 submit help");
    for flag in [
        "--category",
        "--summary",
        "--body",
        "--file",
        "--stdin",
        "--consent-share-identity",
        "--consent-share-context",
        "--reference-sha256",
        "--span-start",
        "--span-end",
    ] {
        assert!(text.contains(flag), "missing {flag}: {text}");
    }

    let (list, value) = json_output(
        &mut bin(&home, &cwd).args(["feedback", "list", "--json"]),
        "feedback list JSON without an account",
    );
    assert_eq!(list.status.code(), Some(2), "{list:?}");
    assert!(list.stderr.is_empty(), "{list:?}");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED");
    assert_eq!(String::from_utf8_lossy(&list.stdout).lines().count(), 1);

    let base = [
        "feedback",
        "submit",
        "feedback",
        "--category",
        "bug",
        "--summary",
        "Summary",
    ];
    let mut args = base.to_vec();
    args.extend(["--body", "Details", "--json"]);
    let (submit, value) = json_output(
        &mut bin(&home, &cwd).args(args),
        "feedback submit JSON without an account",
    );
    assert_eq!(submit.status.code(), Some(2), "{submit:?}");
    assert!(submit.stderr.is_empty(), "{submit:?}");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED");
    assert_eq!(String::from_utf8_lossy(&submit.stdout).lines().count(), 1);

    let dir = fixture.dir("files");
    let details_file = dir.join("details.txt");
    fs::write(&details_file, "Details from file").expect("write details file");
    let mut args = base.to_vec();
    args.extend([
        "--file",
        details_file.to_str().expect("UTF-8 path"),
        "--consent-share-identity",
        "--consent-share-context",
        "--json",
    ]);
    let (submit, value) = json_output(
        &mut bin(&home, &cwd).args(args),
        "feedback submit file details without an account",
    );
    assert_eq!(submit.status.code(), Some(2), "{submit:?}");
    assert_eq!(value["code"], "CLOUD_LOGIN_REQUIRED");

    let reference_sha = format!("sha256:{}", "a".repeat(64));
    let partial_reference = [
        "feedback",
        "submit",
        "dispute",
        "--category",
        "bug",
        "--summary",
        "Summary",
        "--body",
        "Details",
        "--reference-sha256",
        &reference_sha,
        "--json",
    ];
    let (out, value) = json_output(
        &mut bin(&home, &cwd).args(partial_reference),
        "feedback submit partial reference",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(value["code"], "INVALID_ARGUMENT");

    let bad_reference = [
        "feedback",
        "submit",
        "dispute",
        "--category",
        "bug",
        "--summary",
        "Summary",
        "--body",
        "Details",
        "--reference-sha256",
        "sha256:NOTHEX",
        "--span-start",
        "0",
        "--span-end",
        "1",
        "--json",
    ];
    let (out, value) = json_output(
        &mut bin(&home, &cwd).args(bad_reference),
        "feedback submit bad reference",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(value["code"], "INVALID_ARGUMENT");

    let mut too_many = base.to_vec();
    too_many.extend(["Details", "--body", "Body", "--json"]);
    let (out, value) = json_output(
        &mut bin(&home, &cwd).args(too_many),
        "feedback submit multiple details sources",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(value["code"], "INVALID_ARGUMENT");

    let missing = dir.join("missing.txt");
    let mut missing_args = base.to_vec();
    missing_args.extend(["--file", missing.to_str().expect("UTF-8 path"), "--json"]);
    let (out, value) = json_output(
        &mut bin(&home, &cwd).args(missing_args),
        "feedback submit missing file",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(value["code"], "CLOUD_LOCAL_IO");

    let long_category = "c".repeat(65);
    let bad_category = [
        "feedback",
        "submit",
        "feedback",
        "--category",
        long_category.as_str(),
        "--summary",
        "Summary",
        "--body",
        "Details",
        "--json",
    ];
    let (out, value) = json_output(
        &mut bin(&home, &cwd).args(bad_category),
        "feedback submit long category",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(value["code"], "INVALID_ARGUMENT");
}
