//! Project setup: detect installed coding tools, attach the current project
//! to the local store, and maintain agent guidance in `AGENTS.md`.
//!
//! Detection is read-only and never edits a coding tool's own configuration.
//! The only writes are one idempotent project record in the Noesora store and
//! the managed `<!-- noesora:start -->` block in `AGENTS.md`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

use noesora_engine::{RecordInput, Store, UpsertedRecord};
use serde::Serialize;

pub(crate) const BLOCK_START: &str = "<!-- noesora:start -->";
pub(crate) const BLOCK_END: &str = "<!-- noesora:end -->";

const CLOUD_MCP_URL: &str = "https://mcp.noesora.xyz/v1";

struct ToolSpec {
    id: &'static str,
    name: &'static str,
    /// Config directories relative to the user home.
    config_dirs: &'static [&'static str],
    /// Executables looked up on `PATH`.
    binaries: &'static [&'static str],
}

const TOOL_SPECS: &[ToolSpec] = &[
    ToolSpec {
        id: "claude-code",
        name: "Claude Code",
        config_dirs: &[".claude"],
        binaries: &["claude"],
    },
    ToolSpec {
        id: "codex",
        name: "Codex",
        config_dirs: &[".codex"],
        binaries: &["codex"],
    },
    ToolSpec {
        id: "opencode",
        name: "OpenCode",
        config_dirs: &[".config/opencode", ".opencode"],
        binaries: &["opencode"],
    },
    ToolSpec {
        id: "omp",
        name: "OMP",
        config_dirs: &[".omp"],
        binaries: &["omp"],
    },
    ToolSpec {
        id: "cursor",
        name: "Cursor",
        config_dirs: &[".cursor"],
        binaries: &["cursor"],
    },
];

/// One coding tool found through its home config directory or `PATH` binary.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DetectedTool {
    pub id: &'static str,
    pub name: &'static str,
    pub signals: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentsUpdate {
    Created,
    Appended,
    Updated,
    Unchanged,
}

impl AgentsUpdate {
    fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Appended => "appended",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AgentsFile {
    pub path: PathBuf,
    pub status: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SetupReport {
    pub project: String,
    pub project_root: PathBuf,
    pub agents_md: AgentsFile,
    pub record: UpsertedRecord,
    pub tools: Vec<DetectedTool>,
    pub hint: String,
}

/// Pure tool detection over an explicit home directory and `PATH`, so tests
/// never read or mutate the real user environment.
pub(crate) fn detect_tools(home: &Path, path_env: Option<&OsStr>) -> Vec<DetectedTool> {
    let mut detected = Vec::new();
    for spec in TOOL_SPECS {
        let mut signals = Vec::new();
        for relative in spec.config_dirs {
            let dir = home.join(relative);
            if dir.is_dir() {
                signals.push(format!("config dir: {}", dir.display()));
            }
        }
        for binary in spec.binaries {
            if binary_on_path(binary, path_env) {
                signals.push(format!("binary: {binary}"));
            }
        }
        if !signals.is_empty() {
            detected.push(DetectedTool {
                id: spec.id,
                name: spec.name,
                signals,
            });
        }
    }
    detected
}

fn binary_on_path(binary: &str, path_env: Option<&OsStr>) -> bool {
    let Some(path_env) = path_env else {
        return false;
    };
    std::env::split_paths(path_env)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| {
            if is_executable_file(&dir.join(binary)) {
                return true;
            }
            #[cfg(windows)]
            {
                return is_executable_file(&dir.join(format!("{binary}.exe")));
            }
            #[cfg(not(windows))]
            {
                false
            }
        })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The nearest ancestor containing `.git` (directory or worktree file), or
/// `None` when `start` is not inside a repository.
pub(crate) fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

pub(crate) fn validate_project_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("project name must not be empty".to_owned());
    }
    if trimmed.chars().any(|ch| ch.is_control()) {
        return Err("project name must not contain control characters".to_owned());
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(format!(
            "invalid project name {trimmed:?}; use a plain name without path separators"
        ));
    }
    Ok(trimmed.to_owned())
}

fn derive_project_name(root: &Path) -> Result<String, String> {
    let Some(name) = root.file_name().and_then(|name| name.to_str()) else {
        return Err(format!(
            "could not derive a project name from {}; pass --project <NAME>",
            root.display()
        ));
    };
    validate_project_name(name)
}

pub(crate) fn render_agents_block(project: &str) -> String {
    format!(
        "{BLOCK_START}\n\
## Noesora memory\n\
\n\
This project is tracked as `{project}` in Noesora.\n\
\n\
- Before guessing, use the Noesora MCP tools: `search` and `query` for cited evidence, and `record_get`, `session_list`, and `session_read` to inspect records and session history.\n\
- Save durable decisions and facts with `remember`; record session handoffs with `handoff`.\n\
- Keep the project name `{project}` on every Noesora record so memory stays attached to this project.\n\
- Use the local `noesora` MCP server (`noesora mcp`), or the Noesora Cloud MCP server at `{CLOUD_MCP_URL}` for Cloud-connected work.\n\
{BLOCK_END}"
    )
}

/// Apply the managed block to existing `AGENTS.md` text. Returns the new text
/// and what changed; unrelated content is preserved byte for byte.
pub(crate) fn apply_agents_block(
    existing: Option<&str>,
    project: &str,
) -> Result<(String, AgentsUpdate), String> {
    let block = render_agents_block(project);
    let Some(text) = existing else {
        return Ok((format!("{block}\n"), AgentsUpdate::Created));
    };
    let start = text.find(BLOCK_START);
    let end = text.find(BLOCK_END);
    if let Some(start) = start {
        let Some(end) = end.filter(|end| *end >= start + BLOCK_START.len()) else {
            return Err(
                "AGENTS.md has a noesora:start marker without a matching noesora:end marker; fix the markers manually".to_owned(),
            );
        };
        let prefix = &text[..start];
        let suffix = &text[end + BLOCK_END.len()..];
        if prefix.contains(BLOCK_END) || suffix.contains(BLOCK_START) || suffix.contains(BLOCK_END)
        {
            return Err(
                "AGENTS.md has malformed or duplicate Noesora markers; fix the markers manually"
                    .to_owned(),
            );
        }
        let updated = format!("{prefix}{block}{suffix}");
        let update = if updated == text {
            AgentsUpdate::Unchanged
        } else {
            AgentsUpdate::Updated
        };
        return Ok((updated, update));
    }
    if end.is_some() {
        return Err(
            "AGENTS.md has a noesora:end marker without a noesora:start marker; fix the markers manually"
                .to_owned(),
        );
    }
    let mut appended = text.to_owned();
    if !appended.is_empty() {
        if !appended.ends_with('\n') {
            appended.push('\n');
        }
        appended.push('\n');
    }
    appended.push_str(&block);
    appended.push('\n');
    Ok((appended, AgentsUpdate::Appended))
}

fn write_agents_block(root: &Path, project: &str) -> Result<(PathBuf, &'static str), String> {
    let path = root.join("AGENTS.md");
    let existing =
        match fs::read(&path) {
            Ok(bytes) => Some(String::from_utf8(bytes).map_err(|_| {
                format!("{} is not valid UTF-8; refusing to edit it", path.display())
            })?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("could not read {}: {error}", path.display())),
        };
    let (content, update) = apply_agents_block(existing.as_deref(), project)?;
    if update != AgentsUpdate::Unchanged {
        fs::write(&path, content.as_bytes())
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    }
    Ok((path, update.as_str()))
}

fn project_record_body(
    project: &str,
    root: &Path,
    agents_path: &Path,
    tools: &[DetectedTool],
) -> String {
    let tools_line = if tools.is_empty() {
        "none detected".to_owned()
    } else {
        tools
            .iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "# Project {project}\n\
\n\
Noesora memory root for `{project}`.\n\
\n\
- Project root: {}\n\
- Agent guide: {} (managed `{BLOCK_START}` block)\n\
- Detected coding tools: {tools_line}\n\
\n\
## Agent guidance\n\
\n\
- Before guessing, use the Noesora MCP tools: `search`, `query`, `record_get`, `session_list`, and `session_read`.\n\
- Save durable decisions with `remember` and session handoffs with `handoff`, always using project `{project}`.\n\
- Use the local `noesora` MCP server (`noesora mcp`) or the Noesora Cloud MCP server at `{CLOUD_MCP_URL}`.",
        root.display(),
        agents_path.display(),
    )
}

fn setup_hint(tools: &[DetectedTool]) -> String {
    if tools.is_empty() {
        return format!(
            "No coding tools detected. AGENTS.md now guides coding agents to use Noesora. Configure the `noesora` MCP server (`noesora mcp`) or the Cloud MCP server ({CLOUD_MCP_URL}) when you install a tool."
        );
    }
    let names = tools
        .iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Detected {names}. AGENTS.md now guides coding agents to use Noesora. Configure the `noesora` MCP server (`noesora mcp`) or the Cloud MCP server ({CLOUD_MCP_URL}) for each detected tool; see docs/agent-guide.md. Tool MCP config files were not modified."
    )
}

/// Testable core of `noesora setup`: explicit cwd, home, and PATH inputs.
pub(crate) fn setup_in(
    store: &Store,
    cwd: &Path,
    home: Option<&Path>,
    path_env: Option<&OsStr>,
    project_arg: Option<&str>,
) -> Result<SetupReport, String> {
    let root = find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let project = match project_arg {
        Some(raw) => validate_project_name(raw)?,
        None => derive_project_name(&root)?,
    };
    let tools = match home {
        Some(home) => detect_tools(home, path_env),
        None => Vec::new(),
    };
    let (agents_path, agents_status) = write_agents_block(&root, &project)?;
    let body = project_record_body(&project, &root, &agents_path, &tools);
    let input = RecordInput {
        title: format!("Project {project}"),
        body,
        kind: "note".to_owned(),
        status: "open".to_owned(),
        project: project.clone(),
        files: Vec::new(),
    };
    crate::mcp::validate_record_fields(&input.title, &input.body, &input.files)?;
    let record = store
        .upsert_record(&input)
        .map_err(|error| error.to_string())?;
    Ok(SetupReport {
        hint: setup_hint(&tools),
        project,
        project_root: root,
        agents_md: AgentsFile {
            path: agents_path,
            status: agents_status,
        },
        record,
        tools,
    })
}

pub(crate) fn run_setup(store: &Store, project: Option<&str>) -> Result<SetupReport, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("could not determine current directory: {error}"))?;
    let home = crate::sources::discovery_home();
    let path_env: Option<OsString> = std::env::var_os("PATH");
    setup_in(store, &cwd, home.as_deref(), path_env.as_deref(), project)
}

pub(crate) fn format_setup(report: &SetupReport) -> String {
    let tools = if report.tools.is_empty() {
        "none detected".to_owned()
    } else {
        report
            .tools
            .iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let record_state = if !report.record.updated {
        "unchanged"
    } else if report.record.revision > 1 {
        "updated"
    } else {
        "created"
    };
    format!(
        "Project: {}\n\
Project root: {}\n\
Detected coding tools: {tools}\n\
AGENTS.md: {} ({})\n\
Project memory root: {} (revision {}, {record_state}) at {}\n\
Hint: {}",
        report.project,
        report.project_root.display(),
        report.agents_md.path.display(),
        report.agents_md.status,
        report.record.id,
        report.record.revision,
        report.record.path.display(),
        report.hint,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock")
                .as_nanos();
            let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "noesora-setup-{label}-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(fs::canonicalize(path).expect("canonical temp dir"))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fake_bin(dir: &Path, name: &str) {
        fs::create_dir_all(dir).expect("create bin dir");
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

    #[test]
    fn detection_uses_home_config_dirs_and_path_binaries() {
        let temp = TempDir::new("detect");
        let home = temp.path().join("home");
        let bin = temp.path().join("bin");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".opencode")).unwrap();
        fs::create_dir_all(home.join(".cursor")).unwrap();
        fake_bin(&bin, "codex");
        fake_bin(&bin, "opencode");
        // A non-executable file named like a binary must not count.
        fs::write(bin.join("omp"), b"not executable").unwrap();

        let path_env = std::env::join_paths([&bin]).unwrap();
        let detected = detect_tools(&home, Some(&path_env));
        let ids: Vec<&str> = detected.iter().map(|tool| tool.id).collect();
        assert_eq!(ids, vec!["claude-code", "codex", "opencode", "cursor"]);
        let opencode = detected
            .iter()
            .find(|tool| tool.id == "opencode")
            .expect("opencode detected");
        assert_eq!(opencode.signals.len(), 2);
        assert!(
            opencode
                .signals
                .iter()
                .any(|signal| signal == "binary: opencode"),
            "{:?}",
            opencode.signals
        );

        // Without PATH only the home config directories are considered.
        let dirs_only = detect_tools(&home, None);
        let ids: Vec<&str> = dirs_only.iter().map(|tool| tool.id).collect();
        assert_eq!(ids, vec!["claude-code", "opencode", "cursor"]);

        // Empty home and empty PATH detect nothing and do not fail.
        assert!(detect_tools(&temp.path().join("empty-home"), Some(OsStr::new(""))).is_empty());
    }

    #[test]
    fn agents_block_create_append_update_and_idempotency_preserve_content() {
        let (created, update) = apply_agents_block(None, "harbor").unwrap();
        assert_eq!(update, AgentsUpdate::Created);
        assert!(created.starts_with(BLOCK_START));
        assert!(created.ends_with(&format!("{BLOCK_END}\n")));
        assert!(created.contains("`harbor`"));
        for tool in [
            "search",
            "query",
            "record_get",
            "session_list",
            "session_read",
            "remember",
            "handoff",
        ] {
            assert!(created.contains(tool), "missing {tool}: {created}");
        }
        assert!(created.contains("noesora mcp"));
        assert!(created.contains(CLOUD_MCP_URL));

        let (again, update) = apply_agents_block(Some(&created), "harbor").unwrap();
        assert_eq!(update, AgentsUpdate::Unchanged);
        assert_eq!(again, created);

        let user = "# Team rules\n\nKeep commits small.";
        let (appended, update) = apply_agents_block(Some(user), "harbor").unwrap();
        assert_eq!(update, AgentsUpdate::Appended);
        assert!(appended.starts_with("# Team rules\n\nKeep commits small.\n\n"));
        assert!(appended.contains(BLOCK_START));
        assert!(appended.contains(BLOCK_END));
        let (again, update) = apply_agents_block(Some(&appended), "harbor").unwrap();
        assert_eq!(update, AgentsUpdate::Unchanged);
        assert_eq!(again, appended);

        let with_block = format!("# Before\n\n{created}\n## After\n\nkeep me\n");
        let (updated, update) = apply_agents_block(Some(&with_block), "atlas").unwrap();
        assert_eq!(update, AgentsUpdate::Updated);
        assert!(updated.starts_with("# Before\n\n<!-- noesora:start -->"));
        assert!(updated.contains("`atlas`"));
        assert!(!updated.contains("`harbor`"));
        assert!(updated.ends_with("<!-- noesora:end -->\n\n## After\n\nkeep me\n"));
        assert_eq!(updated.matches(BLOCK_START).count(), 1);
        assert_eq!(updated.matches(BLOCK_END).count(), 1);
    }

    #[test]
    fn malformed_agents_markers_are_rejected() {
        assert!(apply_agents_block(Some(BLOCK_START), "harbor").is_err());
        assert!(apply_agents_block(Some(BLOCK_END), "harbor").is_err());
        let duplicate = format!("{BLOCK_START}\na\n{BLOCK_END}\n\n{BLOCK_START}\nb\n{BLOCK_END}\n");
        assert!(apply_agents_block(Some(&duplicate), "harbor").is_err());
    }

    #[test]
    fn setup_creates_project_record_once_and_writes_agents_at_git_root() {
        let temp = TempDir::new("project");
        let store_home = temp.path().join("noesora");
        let user_home = temp.path().join("user-home");
        let bin = temp.path().join("bin");
        fs::create_dir_all(user_home.join(".claude")).unwrap();
        fake_bin(&bin, "codex");
        let path_env = std::env::join_paths([&bin]).unwrap();

        let repo = temp.path().join("harbor-repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let nested = repo.join("src").join("lib");
        fs::create_dir_all(&nested).unwrap();
        fs::write(repo.join("AGENTS.md"), "# Existing\n").unwrap();

        let store = Store::open(&store_home).unwrap();
        let first = setup_in(&store, &nested, Some(&user_home), Some(&path_env), None).unwrap();
        assert_eq!(first.project, "harbor-repo");
        assert_eq!(first.project_root, repo);
        assert_eq!(first.agents_md.path, repo.join("AGENTS.md"));
        assert_eq!(first.agents_md.status, "appended");
        let tool_ids: Vec<&str> = first.tools.iter().map(|tool| tool.id).collect();
        assert_eq!(tool_ids, vec!["claude-code", "codex"]);
        assert_eq!(first.record.revision, 1);
        assert!(first.record.updated);
        assert!(first.record.path.is_file());

        let agents = fs::read_to_string(repo.join("AGENTS.md")).unwrap();
        assert!(agents.starts_with("# Existing\n\n<!-- noesora:start -->"));
        assert!(agents.contains("`harbor-repo`"));

        let records = store.list_records(Some("harbor-repo")).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].title, "Project harbor-repo");

        let second = setup_in(&store, &nested, Some(&user_home), Some(&path_env), None).unwrap();
        assert_eq!(second.record.id, first.record.id);
        assert_eq!(second.record.revision, 1);
        assert!(!second.record.updated);
        assert_eq!(second.agents_md.status, "unchanged");
        assert_eq!(fs::read_to_string(repo.join("AGENTS.md")).unwrap(), agents);
        let records = store.list_records(Some("harbor-repo")).unwrap();
        assert_eq!(records.len(), 1);
    }

    #[test]
    fn setup_project_flag_is_validated_and_no_tools_is_fine() {
        let temp = TempDir::new("flag");
        let cwd = temp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::open(temp.path().join("noesora")).unwrap();

        let report = setup_in(&store, &cwd, None, None, Some("  atlas  ")).unwrap();
        assert_eq!(report.project, "atlas");
        assert!(report.tools.is_empty());
        assert_eq!(report.agents_md.status, "created");
        assert!(report.hint.contains("No coding tools detected"));
        assert!(!report.hint.contains("hook"));
        assert_eq!(store.list_records(Some("atlas")).unwrap().len(), 1);

        for bad in ["", "  ", "../escape", "a/b", "a\\b", ".", "..", "bad\0name"] {
            assert!(
                setup_in(&store, &cwd, None, None, Some(bad)).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }
}
