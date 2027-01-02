use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use noesora_engine::{RecordInput, Store as EngineStore};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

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
            "noesora-setup-cli-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create fixture root");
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

fn write_fake_binary(dir: &Path, name: &str) {
    fs::create_dir_all(dir).expect("create fake bin dir");
    #[cfg(windows)]
    let path = dir.join(format!("{name}.exe"));
    #[cfg(not(windows))]
    let path = dir.join(name);
    fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write fake binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&path)
            .expect("fake binary metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("make fake binary executable");
    }
}

fn setup_command(noesora_home: &Path, user_home: &Path, cwd: &Path, path_env: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_noesora"));
    command
        .env("NOESORA_HOME", noesora_home)
        .env("HOME", user_home)
        .env("PATH", path_env)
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

#[test]
fn setup_detects_tools_attaches_project_and_is_idempotent() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let bin = fixture.dir("bin");
    let project = fixture.dir("workspace/harbor");
    fs::create_dir_all(user_home.join(".claude")).expect("claude config dir");
    write_fake_binary(&bin, "codex");
    write_fake_binary(&bin, "omp");
    // A non-executable file named like a binary must not count.
    fs::write(bin.join("cursor"), b"not executable").expect("write non-executable cursor");

    let (out, report) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &bin).args(["--json", "setup"]),
        "setup first",
    );
    assert_success(&out, "setup first");
    assert_eq!(report["ok"], true);
    assert_eq!(report["command"], "setup");
    assert_eq!(report["project"], "harbor");
    let tool_ids: Vec<&str> = report["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["id"].as_str().expect("tool id"))
        .collect();
    assert_eq!(tool_ids, vec!["claude-code", "codex", "omp"]);
    assert_eq!(report["agents_md"]["status"], "created");
    assert_eq!(
        report["agents_md"]["path"],
        project.join("AGENTS.md").display().to_string()
    );
    assert_eq!(report["record"]["revision"], 1);
    assert_eq!(report["record"]["updated"], true);
    assert_eq!(report["record"]["project"], "harbor");
    let hint = report["hint"].as_str().expect("setup hint");
    assert!(hint.contains("MCP"), "{hint}");
    assert!(hint.contains("docs/agent-guide.md"), "{hint}");
    assert!(!hint.contains("hook"), "{hint}");
    let record_id = report["record"]["id"]
        .as_str()
        .expect("record id")
        .to_owned();

    let agents = fs::read_to_string(project.join("AGENTS.md")).expect("read AGENTS.md");
    assert!(agents.starts_with("<!-- noesora:start -->"), "{agents}");
    assert!(agents.contains("<!-- noesora:end -->"), "{agents}");
    assert!(agents.contains("`harbor`"), "{agents}");
    for tool in [
        "search",
        "query",
        "record_get",
        "session_list",
        "session_read",
        "remember",
        "handoff",
    ] {
        assert!(agents.contains(tool), "AGENTS.md missing {tool}: {agents}");
    }
    assert!(agents.contains("noesora mcp"), "{agents}");
    assert!(agents.contains("https://mcp.noesora.xyz/v1"), "{agents}");

    // Repeat setup is a no-op on both AGENTS.md and the project record.
    let (repeat, again) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &bin).args(["--json", "setup"]),
        "setup repeat",
    );
    assert_success(&repeat, "setup repeat");
    assert_eq!(again["record"]["id"], record_id);
    assert_eq!(again["record"]["revision"], 1);
    assert_eq!(again["record"]["updated"], false);
    assert_eq!(again["agents_md"]["status"], "unchanged");
    assert_eq!(
        fs::read_to_string(project.join("AGENTS.md")).expect("read AGENTS.md"),
        agents
    );

    let (listed, payload) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &bin).args([
            "--json",
            "records",
            "--project",
            "harbor",
        ]),
        "records after setup",
    );
    assert_success(&listed, "records after setup");
    let records = payload["records"].as_array().expect("records array");
    assert_eq!(
        records.len(),
        1,
        "setup duplicated the project record: {payload}"
    );
    assert_eq!(records[0]["title"], "Project harbor");
    assert_eq!(records[0]["id"], record_id);
}

#[test]
fn setup_appends_to_existing_agents_and_honors_project_flag() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let project = fixture.dir("workspace");
    fs::write(
        project.join("AGENTS.md"),
        "# Existing guidance\n\nKeep this line.\n",
    )
    .expect("write existing AGENTS.md");

    let out = output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin).args([
            "setup",
            "--project",
            "atlas",
        ]),
        "setup text",
    );
    assert_success(&out, "setup text");
    let stdout = String::from_utf8(out.stdout).expect("UTF-8 setup output");
    assert!(stdout.contains("Project: atlas"), "{stdout}");
    assert!(stdout.contains("AGENTS.md:"), "{stdout}");
    assert!(stdout.contains("revision 1, created"), "{stdout}");

    let agents = fs::read_to_string(project.join("AGENTS.md")).expect("read AGENTS.md");
    assert!(
        agents.starts_with("# Existing guidance\n\nKeep this line.\n\n<!-- noesora:start -->"),
        "{agents}"
    );
    assert!(agents.contains("`atlas`"), "{agents}");

    let (out, error) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin).args([
            "--json",
            "setup",
            "--project",
            "../escape",
        ]),
        "setup invalid project",
    );
    assert_json_error(&out, &error, "setup invalid project");
}

#[test]
fn setup_uses_git_root_for_project_name_and_agents_path() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let bin = fixture.dir("bin");
    let repo = fixture.dir("harbor-repo");
    fs::create_dir_all(repo.join(".git")).expect("fake .git");
    let nested = repo.join("src").join("nested");
    fs::create_dir_all(&nested).expect("nested cwd");

    let (out, report) = json_output(
        &mut setup_command(&store_home, &user_home, &nested, &bin).args(["--json", "setup"]),
        "setup git root",
    );
    assert_success(&out, "setup git root");
    assert_eq!(report["project"], "harbor-repo");
    assert_eq!(
        report["agents_md"]["path"],
        repo.join("AGENTS.md").display().to_string()
    );
    assert!(repo.join("AGENTS.md").is_file());
    assert!(!nested.join("AGENTS.md").exists());
}

#[test]
fn setup_is_listed_in_help() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let cwd = fixture.dir("cwd");

    let help = output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).arg("--help"),
        "root help",
    );
    assert_success(&help, "root help");
    let help_text = String::from_utf8(help.stdout).expect("UTF-8 help");
    assert!(help_text.contains("setup"), "{help_text}");
    assert!(help_text.contains("context"), "{help_text}");

    let setup_help = output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).args(["setup", "--help"]),
        "setup help",
    );
    assert_success(&setup_help, "setup help");
    let setup_help_text = String::from_utf8(setup_help.stdout).expect("UTF-8 setup help");
    assert!(setup_help_text.contains("--project"), "{setup_help_text}");
    assert!(setup_help_text.contains("--no-agents"), "{setup_help_text}");
    assert!(setup_help_text.contains("AGENTS.md"), "{setup_help_text}");
}

fn write_omp_session(path: &Path, id: &str, cwd: &str) {
    let timestamp = "2026-10-21T08:00:00.000Z";
    let events = [
        json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": timestamp,
            "cwd": cwd
        }),
        json!({
            "type": "message",
            "id": "user-1",
            "timestamp": timestamp,
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": "Where should access secrets live?"}]
            }
        }),
        json!({
            "type": "message",
            "id": "assistant-1",
            "timestamp": timestamp,
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Use the operating system credential store."}]
            }
        }),
    ];
    let bytes = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, bytes).expect("write OMP session fixture");
}

#[test]
fn setup_prints_staged_sequence_with_next_steps() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let bin = fixture.dir("bin");
    let project = fixture.dir("harbor");
    fs::create_dir_all(user_home.join(".claude")).expect("claude config dir");
    write_fake_binary(&bin, "codex");

    let out = output(
        &mut setup_command(&store_home, &user_home, &project, &bin).args(["setup"]),
        "staged setup",
    );
    assert_success(&out, "staged setup");
    let stdout = String::from_utf8(out.stdout).expect("UTF-8 setup output");
    for line in [
        "[1/5] Coding tools: Claude Code, Codex",
        "[2/5] Store: ready at ",
        "[3/5] Project record: harbor (revision 1, created)",
        "[4/5] AGENTS.md: ",
        "[5/5] Next steps:",
        "Start or reload your coding agent session",
        "noesora mcp",
        "noesora cloud connect",
        "Project: harbor",
        "Hint:",
    ] {
        assert!(stdout.contains(line), "missing {line:?} in:\n{stdout}");
    }

    let repeat = output(
        &mut setup_command(&store_home, &user_home, &project, &bin).args(["setup"]),
        "repeat staged setup",
    );
    assert_success(&repeat, "repeat staged setup");
    let repeat_stdout = String::from_utf8(repeat.stdout).expect("UTF-8 repeat output");
    assert!(
        repeat_stdout.contains("[3/5] Project record: harbor (revision 1, unchanged)"),
        "{repeat_stdout}"
    );
    assert!(
        repeat_stdout.contains("[4/5] AGENTS.md: "),
        "{repeat_stdout}"
    );
}

#[test]
fn projects_command_handles_empty_and_populated_stores() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let cwd = fixture.dir("workspace");

    let empty_text = output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).args(["projects"]),
        "projects empty text",
    );
    assert_success(&empty_text, "projects empty text");
    let empty_text = String::from_utf8(empty_text.stdout).expect("UTF-8 projects output");
    assert!(empty_text.contains("No projects yet"), "{empty_text}");
    assert!(empty_text.contains("noesora setup"), "{empty_text}");

    let (empty_json_run, empty_json) = json_output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).args(["--json", "projects"]),
        "projects empty json",
    );
    assert_success(&empty_json_run, "projects empty json");
    assert_eq!(empty_json["ok"], true);
    assert_eq!(empty_json["command"], "projects");
    assert_eq!(empty_json["projects"].as_array().unwrap().len(), 0);

    let harbor = fixture.dir("workspace/harbor");
    let (setup_run, _) = json_output(
        &mut setup_command(&store_home, &user_home, &harbor, &empty_bin).args([
            "--json",
            "setup",
            "--project",
            "harbor",
        ]),
        "setup harbor",
    );
    assert_success(&setup_run, "setup harbor");

    let note = output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).args([
            "note",
            "--title",
            "Loose note",
            "--project",
            "ghosts",
            "A note without a project root record.",
        ]),
        "note ghosts",
    );
    assert_success(&note, "note ghosts");

    let session_file = fixture.dir("fixtures").join("session.jsonl");
    write_omp_session(&session_file, "session-omp-projects", "/projects/harbor");
    let import = output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin)
            .args(["session", "import", "--client", "omp"])
            .arg(&session_file),
        "session import",
    );
    assert_success(&import, "session import");

    let (projects_run, payload) = json_output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).args(["projects", "--json"]),
        "projects populated json",
    );
    assert_success(&projects_run, "projects populated json");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["command"], "projects");
    let projects = payload["projects"].as_array().expect("projects array");
    assert_eq!(projects.len(), 3, "{payload}");

    let find = |name: &str| {
        projects
            .iter()
            .find(|project| project["project"] == name)
            .unwrap_or_else(|| panic!("missing project {name}: {payload}"))
    };

    let harbor = find("harbor");
    assert_eq!(harbor["records"], 1);
    assert_eq!(harbor["sessions"], 0);
    assert_eq!(harbor["has_root"], true);
    assert!(
        harbor["last_activity"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "{harbor}"
    );

    let ghosts = find("ghosts");
    assert_eq!(ghosts["records"], 1);
    assert_eq!(ghosts["sessions"], 0);
    assert_eq!(ghosts["has_root"], false);

    let sessions_only = find("/projects/harbor");
    assert_eq!(sessions_only["records"], 0);
    assert_eq!(sessions_only["sessions"], 1);
    assert_eq!(sessions_only["has_root"], false);
    assert!(
        sessions_only["last_activity"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "{sessions_only}"
    );

    let text = output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).args(["projects"]),
        "projects populated text",
    );
    assert_success(&text, "projects populated text");
    let text = String::from_utf8(text.stdout).expect("UTF-8 projects text");
    assert!(
        text.contains("harbor · 1 records · 0 sessions · root record present"),
        "{text}"
    );
    assert!(
        text.contains("ghosts · 1 records · 0 sessions · no root record"),
        "{text}"
    );
    assert!(
        text.contains("/projects/harbor · 0 records · 1 sessions · no root record"),
        "{text}"
    );
}

fn snapshot_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .expect("read snapshot dir")
            .map(|entry| entry.expect("snapshot entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .expect("snapshot relative path")
                    .to_string_lossy()
                    .into_owned();
                out.push((relative, fs::read(&path).expect("read snapshot file")));
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, root, &mut out);
    }
    out
}

#[test]
fn setup_no_agents_skips_agents_md_and_reports_skipped() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let project = fixture.dir("workspace/harbor");
    let existing = "# Existing guidance\n\n<!-- noesora:start -->\nbroken marker stays\n";
    fs::write(project.join("AGENTS.md"), existing).expect("write AGENTS.md");

    let (out, report) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin).args([
            "--json",
            "setup",
            "--no-agents",
        ]),
        "setup no-agents json",
    );
    assert_success(&out, "setup no-agents json");
    assert_eq!(report["ok"], true);
    assert_eq!(report["command"], "setup");
    assert_eq!(report["project"], "harbor");
    assert_eq!(report["agents_md"]["status"], "skipped");
    assert_eq!(
        report["agents_md"]["path"],
        project.join("AGENTS.md").display().to_string()
    );
    assert_eq!(report["record"]["revision"], 1);
    assert_eq!(report["record"]["updated"], true);
    assert_eq!(report["record"]["project"], "harbor");
    assert!(
        report["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("--no-agents")),
        "{report}"
    );
    assert_eq!(
        fs::read_to_string(project.join("AGENTS.md")).unwrap(),
        existing
    );

    // A project without AGENTS.md must not get one created under --no-agents.
    let fresh = fixture.dir("workspace/atlas");
    let (fresh_out, fresh_report) = json_output(
        &mut setup_command(&store_home, &user_home, &fresh, &empty_bin).args([
            "--json",
            "setup",
            "--no-agents",
        ]),
        "setup no-agents fresh",
    );
    assert_success(&fresh_out, "setup no-agents fresh");
    assert_eq!(fresh_report["agents_md"]["status"], "skipped");
    assert!(!fresh.join("AGENTS.md").exists());

    let (listed, records) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin).args([
            "--json",
            "records",
            "--project",
            "harbor",
        ]),
        "records after no-agents setup",
    );
    assert_success(&listed, "records after no-agents setup");
    let records = records["records"].as_array().expect("records array");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["title"], "Project harbor");

    // Repeat --no-agents is idempotent on both record and AGENTS.md.
    let (repeat, again) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin).args([
            "--json",
            "setup",
            "--no-agents",
        ]),
        "setup no-agents repeat",
    );
    assert_success(&repeat, "setup no-agents repeat");
    assert_eq!(again["record"]["revision"], 1);
    assert_eq!(again["record"]["updated"], false);
    assert_eq!(again["agents_md"]["status"], "skipped");
    assert_eq!(
        fs::read_to_string(project.join("AGENTS.md")).unwrap(),
        existing
    );

    let text = output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin)
            .args(["setup", "--no-agents"]),
        "setup no-agents text",
    );
    assert_success(&text, "setup no-agents text");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 setup output");
    assert!(stdout.contains("[4/5] AGENTS.md:"), "{stdout}");
    assert!(stdout.contains("(skipped)"), "{stdout}");
    assert!(stdout.contains("Project-open protocol"), "{stdout}");
    assert!(stdout.contains("noesora context"), "{stdout}");
    assert!(
        stdout.contains("Cloud sync (free tier, 100 MiB)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("ask the user to confirm connecting"),
        "{stdout}"
    );
    assert!(stdout.contains("for browser approval"), "{stdout}");
    assert!(!stdout.contains("Optional Cloud"), "{stdout}");
    assert!(stdout.contains("noesora cloud connect"), "{stdout}");
    assert!(stdout.contains("noesora cloud autosync enable"), "{stdout}");
    assert!(stdout.contains("https://mcp.noesora.xyz/v1"), "{stdout}");
}

#[test]
fn context_reports_uninitialized_project_and_shared_records_read_only() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let project = fixture.dir("workspace/harbor");

    let remember = output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin).args([
            "remember",
            "--json",
            "--title",
            "Auth provider",
            "--project",
            "shared",
            "Use the existing auth provider.",
        ]),
        "remember shared",
    );
    assert_success(&remember, "remember shared");

    let before = snapshot_tree(&store_home);

    let (out, ctx) = json_output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin)
            .args(["--json", "context"]),
        "context uninitialized json",
    );
    assert_success(&out, "context uninitialized json");
    assert_eq!(ctx["ok"], true);
    assert_eq!(ctx["command"], "context");
    assert_eq!(ctx["project"], "harbor");
    assert_eq!(ctx["project_root"], project.display().to_string());
    assert_eq!(ctx["initialized"], false);
    assert!(ctx["root_record"].is_null(), "{ctx}");
    assert_eq!(
        ctx["project_records"]
            .as_array()
            .expect("project records")
            .len(),
        0,
        "{ctx}"
    );
    let shared = ctx["shared_records"].as_array().expect("shared records");
    assert_eq!(shared.len(), 1, "{ctx}");
    assert_eq!(shared[0]["title"], "Auth provider");
    assert_eq!(shared[0]["project"], "shared");
    assert!(
        ctx["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("noesora setup")),
        "{ctx}"
    );

    let text = output(
        &mut setup_command(&store_home, &user_home, &project, &empty_bin).args(["context"]),
        "context uninitialized text",
    );
    assert_success(&text, "context uninitialized text");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 context output");
    assert!(stdout.contains("Project: harbor"), "{stdout}");
    assert!(stdout.contains("Root record: missing"), "{stdout}");
    assert!(stdout.contains("noesora setup"), "{stdout}");
    assert!(stdout.contains("Auth provider"), "{stdout}");

    let after = snapshot_tree(&store_home);
    assert_eq!(before, after, "context must not mutate the store");
    assert!(!project.join("AGENTS.md").exists());
}

#[test]
fn context_lists_initialized_project_and_shared_records() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let repo = fixture.dir("workspace/harbor");
    fs::create_dir_all(repo.join(".git")).expect("fake .git");
    let nested = fixture.dir("workspace/harbor/src");

    let setup = output(
        &mut setup_command(&store_home, &user_home, &repo, &empty_bin)
            .args(["setup", "--no-agents"]),
        "setup harbor",
    );
    assert_success(&setup, "setup harbor");

    for (title, project) in [
        ("Retry policy", "harbor"),
        ("Status", "harbor"),
        ("Auth provider", "shared"),
        ("Cloud provider", "shared"),
        ("Unrelated decision", "other"),
    ] {
        let out = output(
            &mut setup_command(&store_home, &user_home, &repo, &empty_bin).args([
                "remember",
                "--json",
                "--title",
                title,
                "--project",
                project,
                "Decision body.",
            ]),
            title,
        );
        assert_success(&out, title);
    }

    let before = snapshot_tree(&store_home);
    let (out, ctx) = json_output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin)
            .args(["--json", "context"]),
        "context initialized json",
    );
    assert_success(&out, "context initialized json");
    assert_eq!(ctx["ok"], true);
    assert_eq!(ctx["command"], "context");
    assert_eq!(ctx["project"], "harbor");
    assert_eq!(ctx["project_root"], repo.display().to_string());
    assert_eq!(ctx["initialized"], true);
    assert_eq!(ctx["root_record"]["title"], "Project harbor");
    assert_eq!(ctx["root_record"]["project"], "harbor");
    assert_eq!(ctx["root_record"]["kind"], "note");

    let project_records = ctx["project_records"].as_array().expect("project records");
    assert!(
        project_records
            .iter()
            .all(|record| record["project"] == "harbor"),
        "{ctx}"
    );
    let titles: Vec<&str> = project_records
        .iter()
        .map(|record| record["title"].as_str().expect("record title"))
        .collect();
    assert!(titles.contains(&"Project harbor"), "{titles:?}");
    assert!(titles.contains(&"Retry policy"), "{titles:?}");
    assert!(titles.contains(&"Status"), "{titles:?}");
    assert!(!titles.contains(&"Auth provider"), "{titles:?}");
    assert!(!titles.contains(&"Unrelated decision"), "{titles:?}");
    let activity = |record: &Value| {
        record["updated_at"]
            .as_str()
            .or_else(|| record["created_at"].as_str())
            .unwrap_or("")
            .to_owned()
    };
    for pair in project_records.windows(2) {
        assert!(activity(&pair[0]) >= activity(&pair[1]), "{ctx}");
    }

    let shared_records = ctx["shared_records"].as_array().expect("shared records");
    assert_eq!(shared_records.len(), 2, "{ctx}");
    assert!(
        shared_records
            .iter()
            .all(|record| record["project"] == "shared"),
        "{ctx}"
    );
    let shared_titles: Vec<&str> = shared_records
        .iter()
        .map(|record| record["title"].as_str().expect("shared title"))
        .collect();
    assert!(
        shared_titles.contains(&"Auth provider"),
        "{shared_titles:?}"
    );
    assert!(
        shared_titles.contains(&"Cloud provider"),
        "{shared_titles:?}"
    );
    assert!(
        !shared_titles.contains(&"Unrelated decision"),
        "{shared_titles:?}"
    );
    assert!(
        ctx["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("shared")),
        "{ctx}"
    );

    let after = snapshot_tree(&store_home);
    assert_eq!(before, after, "context must not mutate the store");

    let (custom_out, custom) = json_output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin).args([
            "context",
            "--project",
            "ghosts",
            "--json",
        ]),
        "context explicit project",
    );
    assert_success(&custom_out, "context explicit project");
    assert_eq!(custom["project"], "ghosts");
    assert_eq!(custom["initialized"], false);
    assert_eq!(
        custom["project_records"]
            .as_array()
            .expect("ghosts records")
            .len(),
        0,
        "{custom}"
    );

    let text = output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin).args(["context"]),
        "context text",
    );
    assert_success(&text, "context text");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 context output");
    assert!(stdout.contains("Project: harbor"), "{stdout}");
    assert!(stdout.contains("Root record: present"), "{stdout}");
    assert!(stdout.contains("Retry policy"), "{stdout}");
    assert!(
        stdout.contains("Shared records (project `shared`"),
        "{stdout}"
    );
    assert!(stdout.contains("Auth provider"), "{stdout}");
    assert!(stdout.contains("Hint:"), "{stdout}");
    assert!(!stdout.contains("Unrelated decision"), "{stdout}");
}

fn file_sha256(path: &Path) -> String {
    let bytes = fs::read(path).expect("read canonical file for digest");
    format!("sha256:{:x}", Sha256::digest(bytes))
}

#[test]
fn context_facts_reports_profile_chain_provenance_and_is_read_only() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let repo = fixture.dir("workspace/harbor");
    fs::create_dir_all(repo.join(".git")).expect("fake .git");
    let nested = fixture.dir("workspace/harbor/src");

    let setup = output(
        &mut setup_command(&store_home, &user_home, &repo, &empty_bin)
            .args(["setup", "--no-agents"]),
        "setup harbor",
    );
    assert_success(&setup, "setup harbor");
    for (body, label) in [
        ("First retry body.", "remember first"),
        ("Use exponential backoff for retries.", "remember update"),
    ] {
        let out = output(
            &mut setup_command(&store_home, &user_home, &repo, &empty_bin).args([
                "remember",
                "--json",
                "--title",
                "Retry policy",
                "--project",
                "harbor",
                body,
            ]),
            label,
        );
        assert_success(&out, label);
    }

    let engine = EngineStore::open(&store_home).expect("open engine store");
    let listed = engine.list_records(Some("harbor")).expect("list records");
    let parent = listed
        .iter()
        .find(|record| record.title == "Retry policy")
        .expect("retry record listed");
    let parent_id = parent.id.clone();
    let parent_hash = file_sha256(&parent.path);
    let corrected = engine
        .correct_record(
            &parent_id,
            &parent_hash,
            &RecordInput {
                title: "Retry policy".to_owned(),
                body: "Use exponential backoff with jitter and cap.".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "harbor".to_owned(),
                files: vec!["src/retry.rs".to_owned()],
            },
        )
        .expect("correct retry record");

    let before = snapshot_tree(&store_home);
    let (out, facts) = json_output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin)
            .args(["--json", "context", "--facts"]),
        "context facts json",
    );
    assert_success(&out, "context facts json");
    assert_eq!(facts["ok"], true);
    assert_eq!(facts["command"], "context");
    assert_eq!(facts["project"], "harbor");
    assert_eq!(facts["initialized"], true);
    assert_eq!(facts["profile"]["title"], "Project harbor");
    assert_eq!(facts["profile"]["current"], true);
    assert_eq!(facts["profile"]["provenance_verified"], true);
    assert_eq!(facts["profile"]["passages_available"], true);
    let profile_sha = facts["profile"]["sha256"].as_str().expect("profile sha256");
    assert!(profile_sha.starts_with("sha256:"), "{profile_sha}");
    assert_eq!(profile_sha.len(), 71, "{profile_sha}");

    let current = facts["facts"].as_array().expect("current facts");
    assert_eq!(current.len(), 1, "{facts}");
    let fact = &current[0];
    assert_eq!(fact["id"], corrected.id.as_str());
    assert_eq!(fact["title"], "Retry policy");
    assert_eq!(fact["revision"], 3);
    assert_eq!(fact["current"], true);
    assert_eq!(fact["provenance_verified"], true);
    assert_eq!(
        fact["files"]
            .as_array()
            .expect("fact files")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>(),
        vec!["src/retry.rs"]
    );
    let fact_path = PathBuf::from(fact["path"].as_str().expect("fact path"));
    assert_eq!(
        fact["sha256"].as_str().expect("fact sha256"),
        file_sha256(&fact_path).as_str()
    );
    let supersedes = &fact["supersedes"];
    assert_eq!(supersedes["id"], parent_id.as_str());
    assert_eq!(supersedes["hash"], parent_hash.as_str());
    assert_eq!(supersedes["resolved"], true);
    assert!(supersedes["unresolved_reason"].is_null(), "{supersedes}");
    let history = fact["history"].as_array().expect("fact history");
    assert_eq!(history.len(), 1, "{fact}");
    assert_eq!(history[0]["id"], parent_id.as_str());
    assert_eq!(history[0]["revision"], 2);
    assert_eq!(history[0]["sha256"], parent_hash.as_str());
    let superseded = facts["superseded"].as_array().expect("superseded");
    assert_eq!(superseded.len(), 1, "{facts}");
    assert_eq!(superseded[0]["id"], parent_id.as_str());

    let passages = fact["passages"].as_array().expect("fact passages");
    assert!(fact["passages_available"].as_bool().expect("passages flag"));
    assert!(!passages.is_empty(), "{fact}");
    let source = fs::read(&fact_path).expect("read fact source");
    for passage in passages {
        let span = passage["span"].as_array().expect("passage span");
        let start = span[0].as_u64().expect("span start") as usize;
        let end = span[1].as_u64().expect("span end") as usize;
        let text = passage["text"].as_str().expect("passage text");
        assert_eq!(passage["sha256"], fact["sha256"]);
        assert_eq!(&source[start..end], text.as_bytes());
    }

    let after = snapshot_tree(&store_home);
    assert_eq!(before, after, "context --facts must not mutate the store");

    let text = output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin)
            .args(["context", "--facts"]),
        "context facts text",
    );
    assert_success(&text, "context facts text");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 facts output");
    assert!(
        stdout.contains("Profile (root note `Project harbor`):"),
        "{stdout}"
    );
    assert!(stdout.contains("Current facts (1):"), "{stdout}");
    assert!(stdout.contains("Retry policy"), "{stdout}");
    assert!(stdout.contains("Path: records/notes/"), "{stdout}");
    assert!(stdout.contains("SHA-256: sha256:"), "{stdout}");
    assert!(stdout.contains("Passage"), "{stdout}");
    assert!(stdout.contains("Supersedes: "), "{stdout}");
    assert!(stdout.contains("resolved"), "{stdout}");
    assert!(stdout.contains("Superseded chain records (1):"), "{stdout}");
    assert!(stdout.contains("Hint:"), "{stdout}");
}

#[test]
fn context_facts_marks_unresolved_parent_and_unavailable_provenance() {
    let fixture = Fixture::new();
    let store_home = fixture.dir("noesora-home");
    let user_home = fixture.dir("user-home");
    let empty_bin = fixture.dir("empty-bin");
    let repo = fixture.dir("workspace/harbor");
    fs::create_dir_all(repo.join(".git")).expect("fake .git");
    let nested = fixture.dir("workspace/harbor/src");
    let setup = output(
        &mut setup_command(&store_home, &user_home, &repo, &empty_bin)
            .args(["setup", "--no-agents"]),
        "setup harbor",
    );
    assert_success(&setup, "setup harbor");

    let engine = EngineStore::open(&store_home).expect("open engine store");
    let parent = engine
        .upsert_record(&RecordInput {
            title: "Deploy order".to_owned(),
            body: "Deploy workers first.".to_owned(),
            kind: "note".to_owned(),
            status: "open".to_owned(),
            project: "harbor".to_owned(),
            files: Vec::new(),
        })
        .expect("create parent record");
    let parent_id = parent.id.clone();
    let child = engine
        .correct_record(
            &parent_id,
            &file_sha256(&parent.path),
            &RecordInput {
                title: "Deploy order".to_owned(),
                body: "Deploy database before workers.".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "harbor".to_owned(),
                files: Vec::new(),
            },
        )
        .expect("correct parent record");
    fs::remove_file(&parent.path).expect("remove parent file");
    fs::remove_file(store_home.join("store").join("index.sqlite")).expect("remove derived index");

    let before = snapshot_tree(&store_home);
    let (out, facts) = json_output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin)
            .args(["--json", "context", "--facts"]),
        "context facts unresolved json",
    );
    assert_success(&out, "context facts unresolved json");
    let current = facts["facts"].as_array().expect("current facts");
    assert_eq!(current.len(), 1, "{facts}");
    let fact = &current[0];
    assert_eq!(fact["id"], child.id.as_str());
    assert_eq!(fact["supersedes"]["id"], parent_id.as_str());
    assert_eq!(fact["supersedes"]["resolved"], false);
    assert!(
        fact["supersedes"]["unresolved_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("missing")),
        "{fact}"
    );
    assert!(fact["history"].as_array().expect("history").is_empty());
    assert_eq!(fact["passages_available"], false);
    assert!(
        fact["passages_note"]
            .as_str()
            .is_some_and(|note| note.contains("derived index")),
        "{fact}"
    );

    let after = snapshot_tree(&store_home);
    assert_eq!(before, after, "context --facts must not rebuild the index");
    assert!(
        !store_home.join("store").join("index.sqlite").exists(),
        "derived index must stay absent"
    );

    let text = output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin)
            .args(["context", "--facts"]),
        "context facts unresolved text",
    );
    assert_success(&text, "context facts unresolved text");
    let stdout = String::from_utf8(text.stdout).expect("UTF-8 facts output");
    assert!(
        stdout.contains("UNRESOLVED — superseded parent"),
        "{stdout}"
    );
    assert!(stdout.contains("Passages: unavailable —"), "{stdout}");
    assert!(stdout.contains("Superseded chain records (0):"), "{stdout}");

    let (ghost_out, ghost) = json_output(
        &mut setup_command(&store_home, &user_home, &nested, &empty_bin).args([
            "--json",
            "context",
            "--facts",
            "--project",
            "ghosts",
        ]),
        "context facts ghosts",
    );
    assert_success(&ghost_out, "context facts ghosts");
    assert_eq!(ghost["initialized"], false);
    assert!(ghost["profile"].is_null(), "{ghost}");
    assert!(ghost["facts"].as_array().expect("ghost facts").is_empty());
}
