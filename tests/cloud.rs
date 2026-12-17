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
fn status_text_has_an_opt_in_cloud_hint_and_json_does_not() {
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
fn help_discovers_optional_cloud_and_its_subcommands() {
    let fixture = Fixture::new();
    let home = fixture.dir("home");
    let cwd = fixture.dir("cwd");

    let help = output(&mut bin(&home, &cwd).arg("--help"), "top-level help");
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).expect("UTF-8 help");
    assert!(text.contains("cloud"), "{text}");
    assert!(text.contains("noesora cloud connect"), "{text}");
    assert!(
        text.contains("Only Cloud commands use the network"),
        "{text}"
    );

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

    let text_status = output(
        &mut bin(&home, &cwd).args(["cloud", "status"]),
        "cloud status text without an account",
    );
    assert!(text_status.status.success());
    assert!(text_status.stderr.is_empty());
    assert!(String::from_utf8_lossy(&text_status.stdout).contains("Cloud: not connected"));

    let text_sync = output(
        &mut bin(&home, &cwd).args(["cloud", "sync"]),
        "cloud sync text without an account",
    );
    assert_eq!(text_sync.status.code(), Some(2), "{text_sync:?}");
    assert!(text_sync.stdout.is_empty(), "{text_sync:?}");
    assert!(String::from_utf8_lossy(&text_sync.stderr).contains("noesora:"));

    let mcp = output(
        &mut bin(&home, &cwd).args(["cloud", "mcp"]),
        "cloud mcp without an account",
    );
    assert_eq!(mcp.status.code(), Some(2), "{mcp:?}");
    assert!(
        mcp.stdout.is_empty(),
        "MCP stdout must stay protocol-only: {mcp:?}"
    );
    assert!(String::from_utf8_lossy(&mcp.stderr).contains("Cloud is not connected"));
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
