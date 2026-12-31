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

    let setup_help = output(
        &mut setup_command(&store_home, &user_home, &cwd, &empty_bin).args(["setup", "--help"]),
        "setup help",
    );
    assert_success(&setup_help, "setup help");
    let setup_help_text = String::from_utf8(setup_help.stdout).expect("UTF-8 setup help");
    assert!(setup_help_text.contains("--project"), "{setup_help_text}");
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
