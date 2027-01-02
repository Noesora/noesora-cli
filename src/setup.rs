//! Project setup: detect installed coding tools, attach the current project
//! to the local store, and maintain agent guidance in `AGENTS.md`.
//!
//! Detection is read-only and never edits a coding tool's own configuration.
//! The only writes are one idempotent project record in the Noesora store and
//! the managed `<!-- noesora:start -->` block in `AGENTS.md`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

use noesora_engine::{
    RecordDetail, RecordHistoryEntry, RecordInput, RecordSummary, RecordSupersedes, Store,
    UpsertedRecord,
};
use serde::Serialize;

pub(crate) const BLOCK_START: &str = "<!-- noesora:start -->";
pub(crate) const BLOCK_END: &str = "<!-- noesora:end -->";

const CLOUD_MCP_URL: &str = "https://mcp.noesora.xyz/v1";
pub(crate) const SHARED_PROJECT: &str = "shared";
const CONTEXT_RECORD_LIMIT: usize = 10;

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
    #[serde(skip)]
    pub store_root: PathBuf,
}

/// One distinct project present in the local store.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProjectSummary {
    pub project: String,
    pub records: usize,
    pub sessions: usize,
    pub has_root: bool,
    pub last_activity: Option<String>,
}

/// List every distinct project with record/session counts, canonical root
/// presence, and the newest known activity timestamp.
pub(crate) fn list_projects(store: &Store) -> Result<Vec<ProjectSummary>, String> {
    let project_ids = store.project_ids().map_err(|error| error.to_string())?;
    let records = store
        .list_records(None)
        .map_err(|error| error.to_string())?;
    let mut projects = Vec::with_capacity(project_ids.len());
    for project in project_ids {
        let project_records: Vec<&RecordSummary> = records
            .iter()
            .filter(|record| record.project == project)
            .collect();
        let root_title = format!("Project {project}");
        let has_root = project_records
            .iter()
            .any(|record| record.kind == "note" && record.title == root_title);
        let mut last_activity = project_records
            .iter()
            .map(|record| record.updated_at.as_deref().unwrap_or(&record.created_at))
            .filter(|timestamp| !timestamp.is_empty())
            .max()
            .map(str::to_owned);
        let (session_count, session_activity) = session_stats(store, &project)?;
        if let Some(timestamp) = session_activity.filter(|timestamp| !timestamp.is_empty()) {
            if last_activity
                .as_deref()
                .is_none_or(|current| timestamp.as_str() > current)
            {
                last_activity = Some(timestamp);
            }
        }
        projects.push(ProjectSummary {
            project,
            records: project_records.len(),
            sessions: session_count,
            has_root,
            last_activity,
        });
    }
    Ok(projects)
}

fn session_stats(store: &Store, project: &str) -> Result<(usize, Option<String>), String> {
    let escaped = project.replace('\'', "''");
    let result = store
        .query(&format!(
            "SELECT COUNT(*) AS sessions, MAX(updated_at) AS last_activity FROM sessions WHERE project = '{escaped}'"
        ))
        .map_err(|error| error.to_string())?;
    let row = result
        .rows
        .first()
        .ok_or_else(|| "session statistics query returned no rows".to_owned())?;
    let sessions = row
        .first()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| "session count was not a number".to_owned())?;
    let activity = row.get(1).filter(|value| !value.is_empty()).cloned();
    Ok((sessions, activity))
}

pub(crate) fn format_projects(projects: &[ProjectSummary]) -> String {
    if projects.is_empty() {
        return "No projects yet. Run `noesora setup` in a project to add it.".to_owned();
    }
    projects
        .iter()
        .map(|project| {
            format!(
                "{} · {} records · {} sessions · {} · last activity {}",
                project.project,
                project.records,
                project.sessions,
                if project.has_root {
                    "root record present"
                } else {
                    "no root record"
                },
                project.last_activity.as_deref().unwrap_or("-"),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Project memory context for an agent session, read-only.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ContextReport {
    pub project: String,
    pub project_root: PathBuf,
    pub initialized: bool,
    pub root_record: Option<RecordSummary>,
    pub project_records: Vec<RecordSummary>,
    pub shared_records: Vec<RecordSummary>,
    pub hint: String,
}

pub(crate) fn context_in(
    store: &Store,
    cwd: &Path,
    project_arg: Option<&str>,
) -> Result<ContextReport, String> {
    let root = find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let project = match project_arg {
        Some(raw) => validate_project_name(raw)?,
        None => derive_project_name(&root)?,
    };
    let records = store
        .list_records(None)
        .map_err(|error| error.to_string())?;
    let root_title = format!("Project {project}");
    let root_record = records
        .iter()
        .find(|record| {
            record.project == project && record.kind == "note" && record.title == root_title
        })
        .cloned();
    let project_records: Vec<RecordSummary> = records
        .iter()
        .filter(|record| record.project == project)
        .take(CONTEXT_RECORD_LIMIT)
        .cloned()
        .collect();
    let shared_records: Vec<RecordSummary> = if project == SHARED_PROJECT {
        Vec::new()
    } else {
        records
            .iter()
            .filter(|record| record.project == SHARED_PROJECT)
            .take(CONTEXT_RECORD_LIMIT)
            .cloned()
            .collect()
    };
    let initialized = root_record.is_some();
    let hint = if initialized {
        format!(
            "Project memory is ready. Read recent project records and shared decisions before coding; write durable decisions with `noesora remember --project {project}` (or MCP `remember`), and cross-project conventions under project `{SHARED_PROJECT}`."
        )
    } else {
        format!(
            "Project `{project}` is not initialized yet. Run `noesora setup` in {} to create its root record (use `--no-agents` to skip editing AGENTS.md).",
            root.display()
        )
    };
    Ok(ContextReport {
        project,
        project_root: root,
        initialized,
        root_record,
        project_records,
        shared_records,
        hint,
    })
}

pub(crate) fn run_context(store: &Store, project: Option<&str>) -> Result<ContextReport, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("could not determine current directory: {error}"))?;
    context_in(store, &cwd, project)
}

pub(crate) fn format_context(report: &ContextReport) -> String {
    let root_line = match &report.root_record {
        Some(record) => format!(
            "present ({}, {} · rev {})",
            record.title, record.status, record.revision
        ),
        None => "missing — run `noesora setup`".to_owned(),
    };
    let output = format!(
        "Project: {}\n\
Project root: {}\n\
Root record: {root_line}\n\
Project records (recent, up to {CONTEXT_RECORD_LIMIT}):\n\
{}\n\
Shared records (project `{SHARED_PROJECT}`, recent, up to {CONTEXT_RECORD_LIMIT}):\n\
{}\n\
Hint: {}",
        report.project,
        report.project_root.display(),
        format_context_records(&report.project_records),
        format_context_records(&report.shared_records),
        report.hint,
    );
    output
}

fn format_context_records(records: &[RecordSummary]) -> String {
    if records.is_empty() {
        return "  (none)".to_owned();
    }
    records
        .iter()
        .map(|record| {
            let stamp = record.updated_at.as_deref().unwrap_or(&record.created_at);
            format!(
                "  - {} [{} · {} · rev {}] {} · {}",
                record.title, record.kind, record.status, record.revision, record.id, stamp
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read-only project fact view: profile note, current facts, and superseded history.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProjectFactsReport {
    pub project: String,
    pub project_root: PathBuf,
    pub initialized: bool,
    pub profile: Option<RecordDetail>,
    pub facts: Vec<RecordDetail>,
    pub superseded: Vec<RecordHistoryEntry>,
    pub hint: String,
}

pub(crate) fn facts_in(
    store: &Store,
    cwd: &Path,
    project_arg: Option<&str>,
) -> Result<ProjectFactsReport, String> {
    let root = find_git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let project = match project_arg {
        Some(raw) => validate_project_name(raw)?,
        None => derive_project_name(&root)?,
    };
    let facts = store
        .project_facts(&project)
        .map_err(|error| error.to_string())?;
    let initialized = facts.profile.is_some();
    let hint = if initialized {
        format!(
            "Read-only project fact view. Current facts are the latest record revisions and correction-chain terminals for `{project}`; superseded entries are historical evidence. Write durable facts with `noesora remember --project {project}`."
        )
    } else {
        format!(
            "Project `{project}` is not initialized yet. Run `noesora setup` in {} to create its `Project {project}` root note (use `--no-agents` to skip editing AGENTS.md).",
            root.display()
        )
    };
    Ok(ProjectFactsReport {
        project,
        project_root: root,
        initialized,
        profile: facts.profile,
        facts: facts.facts,
        superseded: facts.superseded,
        hint,
    })
}

pub(crate) fn run_facts(
    store: &Store,
    project: Option<&str>,
) -> Result<ProjectFactsReport, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("could not determine current directory: {error}"))?;
    facts_in(store, &cwd, project)
}

fn clean_fact_text(value: &str) -> String {
    crate::cli::clean_terminal(value)
}

fn format_supersedes(supersedes: &RecordSupersedes) -> String {
    if supersedes.resolved {
        format!(
            "{} · declared {} · resolved",
            clean_fact_text(&supersedes.id),
            clean_fact_text(&supersedes.hash)
        )
    } else {
        format!(
            "{} · declared {} · UNRESOLVED — {}",
            clean_fact_text(&supersedes.id),
            clean_fact_text(&supersedes.hash),
            clean_fact_text(
                supersedes
                    .unresolved_reason
                    .as_deref()
                    .unwrap_or("superseded parent could not be resolved")
            ),
        )
    }
}

fn format_fact_record(record: &RecordDetail, indent: &str) -> String {
    let stamp = record.updated_at.as_deref().unwrap_or(&record.created_at);
    let state = if record.current {
        "current"
    } else {
        "superseded"
    };
    let mut lines = vec![
        format!(
            "{} [{} · {} · rev {} · {state}]",
            clean_fact_text(&record.title),
            clean_fact_text(&record.kind),
            clean_fact_text(&record.status),
            record.revision,
        ),
        format!("{}ID: {}", indent, clean_fact_text(&record.id)),
        format!("{}Path: {}", indent, clean_fact_text(&record.relative_path)),
        format!(
            "{}File: {}",
            indent,
            clean_fact_text(&record.path.display().to_string())
        ),
        format!("{}SHA-256: {}", indent, clean_fact_text(&record.sha256)),
        format!("{}Created: {}", indent, clean_fact_text(&record.created_at)),
        format!("{}Updated: {}", indent, clean_fact_text(stamp)),
    ];
    if record.provenance_verified {
        lines.push(format!(
            "{}Provenance: verified (canonical path + whole-file SHA-256)",
            indent
        ));
    } else {
        lines.push(format!(
            "{}Provenance: UNRESOLVED — {}",
            indent,
            clean_fact_text(
                record
                    .provenance_note
                    .as_deref()
                    .unwrap_or("canonical path or whole-file SHA-256 could not be verified")
            ),
        ));
    }
    if !record.files.is_empty() {
        let files = record
            .files
            .iter()
            .map(|file| clean_fact_text(file))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("{}Files: {files}", indent));
    }
    if record.passages_available && !record.passages.is_empty() {
        lines.push(format!("{}Passages ({}):", indent, record.passages.len()));
        for passage in &record.passages {
            lines.push(format!(
                "{}  - span {}..{} [{}] {} · {}",
                indent,
                passage.span[0],
                passage.span[1],
                clean_fact_text(&passage.kind),
                clean_fact_text(&passage.path),
                clean_fact_text(&passage.sha256),
            ));
            lines.push(format!("{}    {}", indent, clean_fact_text(&passage.text)));
        }
    } else {
        lines.push(format!(
            "{}Passages: unavailable — {}",
            indent,
            clean_fact_text(
                record
                    .passages_note
                    .as_deref()
                    .unwrap_or("no indexed passage spans were available for this record digest")
            ),
        ));
    }
    match &record.supersedes {
        None => lines.push(format!(
            "{}Supersedes: none (root record; not a correction)",
            indent
        )),
        Some(supersedes) => lines.push(format!(
            "{}Supersedes: {}",
            indent,
            format_supersedes(supersedes)
        )),
    }
    if !record.history.is_empty() {
        lines.push(format!(
            "{}Superseded chain ({} ancestor(s), newest parent first):",
            indent,
            record.history.len()
        ));
        for entry in &record.history {
            lines.push(format!(
                "{}  - {} [{} · {} · rev {} · superseded] path {} · sha256 {}",
                indent,
                clean_fact_text(&entry.title),
                clean_fact_text(&entry.kind),
                clean_fact_text(&entry.status),
                entry.revision,
                clean_fact_text(&entry.relative_path),
                clean_fact_text(&entry.sha256),
            ));
            if let Some(supersedes) = &entry.supersedes {
                lines.push(format!(
                    "{}    Supersedes: {}",
                    indent,
                    format_supersedes(supersedes)
                ));
            }
        }
    }
    if !record.body.is_empty() {
        lines.push(format!("{}Body:", indent));
        for line in record.body.lines() {
            lines.push(format!("{}  {}", indent, clean_fact_text(line)));
        }
    }
    lines.join("\n")
}

fn format_history_entry(entry: &RecordHistoryEntry, indent: &str) -> String {
    let stamp = entry.updated_at.as_deref().unwrap_or(&entry.created_at);
    let mut lines = vec![
        format!(
            "{} [{} · {} · rev {} · superseded] project {}",
            clean_fact_text(&entry.title),
            clean_fact_text(&entry.kind),
            clean_fact_text(&entry.status),
            entry.revision,
            clean_fact_text(&entry.project),
        ),
        format!("{}ID: {}", indent, clean_fact_text(&entry.id)),
        format!("{}Path: {}", indent, clean_fact_text(&entry.relative_path)),
        format!(
            "{}File: {}",
            indent,
            clean_fact_text(&entry.path.display().to_string())
        ),
        format!("{}SHA-256: {}", indent, clean_fact_text(&entry.sha256)),
        format!("{}Created: {}", indent, clean_fact_text(&entry.created_at)),
        format!("{}Updated: {}", indent, clean_fact_text(stamp)),
    ];
    if !entry.files.is_empty() {
        let files = entry
            .files
            .iter()
            .map(|file| clean_fact_text(file))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("{}Files: {files}", indent));
    }
    match &entry.supersedes {
        None => lines.push(format!(
            "{}Supersedes: none (chain root; not a correction)",
            indent
        )),
        Some(supersedes) => lines.push(format!(
            "{}Supersedes: {}",
            indent,
            format_supersedes(supersedes)
        )),
    }
    lines.join("\n")
}

pub(crate) fn format_facts(report: &ProjectFactsReport) -> String {
    let mut lines = vec![
        format!("Project: {}", clean_fact_text(&report.project)),
        format!(
            "Project root: {}",
            clean_fact_text(&report.project_root.display().to_string())
        ),
        format!(
            "Profile (root note `Project {}`):",
            clean_fact_text(&report.project)
        ),
    ];
    match &report.profile {
        Some(profile) => lines.push(format_fact_record(profile, "  ")),
        None => lines.push(format!(
            "  missing — run `noesora setup` to create the `Project {}` root note",
            clean_fact_text(&report.project)
        )),
    }
    lines.push(format!("Current facts ({}):", report.facts.len()));
    if report.facts.is_empty() {
        lines.push("  (none)".to_owned());
    } else {
        for (index, fact) in report.facts.iter().enumerate() {
            if index != 0 {
                lines.push(String::new());
            }
            lines.push(format!("  - {}", format_fact_record(fact, "    ")));
        }
    }
    lines.push(format!(
        "Superseded chain records ({}):",
        report.superseded.len()
    ));
    if report.superseded.is_empty() {
        lines.push("  (none)".to_owned());
    } else {
        for entry in &report.superseded {
            lines.push(format!("  - {}", format_history_entry(entry, "    ")));
        }
    }
    lines.push(format!("Hint: {}", clean_fact_text(&report.hint)));
    lines.join("\n")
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
- On session start, before coding, open project memory: run `noesora context --project {project}` (or MCP `search`) and check shared decisions under project `{SHARED_PROJECT}`.\n\
- If this project has no root record yet, run `noesora setup` (add `--no-agents` to skip editing AGENTS.md).\n\
- Keep the canonical project tag `{project}` on every Noesora record; use project `{SHARED_PROJECT}` for reusable cross-project conventions.\n\
- Before guessing, use the Noesora MCP tools: `search` and `query` for cited evidence, and `record_get`, `session_list`, and `session_read` to inspect records and session history. Search across projects by default, and check project `{SHARED_PROJECT}` before choosing shared technology.\n\
- Save durable decisions and facts with `remember`; record session handoffs with `handoff`. When a reusable shared choice exists, ask the user whether to reuse it and record the answer.\n\
- Use the local `noesora` MCP server (`noesora mcp`) for writes; the Noesora Cloud MCP server at `{CLOUD_MCP_URL}` serves Cloud memory search and proposal tools.\n\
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

struct PreparedAgents {
    path: PathBuf,
    content: String,
    update: AgentsUpdate,
}

fn prepare_agents_block(root: &Path, project: &str) -> Result<PreparedAgents, String> {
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
    Ok(PreparedAgents {
        path,
        content,
        update,
    })
}

fn write_prepared_agents(prepared: &PreparedAgents) -> Result<(), String> {
    if prepared.update == AgentsUpdate::Unchanged {
        return Ok(());
    }
    fs::write(&prepared.path, prepared.content.as_bytes())
        .map_err(|error| format!("could not write {}: {error}", prepared.path.display()))
}

fn project_record_body(
    project: &str,
    root: &Path,
    agents_path: &Path,
    tools: &[DetectedTool],
    no_agents: bool,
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
    let agents_line = if no_agents {
        format!("{} (not modified; `--no-agents`)", agents_path.display())
    } else {
        format!("{} (managed `{BLOCK_START}` block)", agents_path.display())
    };
    format!(
        "# Project {project}\n\
\n\
Noesora memory root for `{project}`.\n\
\n\
- Project root: {}\n\
- Agent guide: {agents_line}\n\
- Detected coding tools: {tools_line}\n\
\n\
## Agent guidance\n\
\n\
- On session start, open project memory before coding: run `noesora context --project {project}` (or MCP `search`), and check shared decisions under project `{SHARED_PROJECT}`.\n\
- If the project has no root record, run `noesora setup` (add `--no-agents` to skip editing AGENTS.md).\n\
- Use the canonical project tag `{project}` on every record; store reusable cross-project conventions under project `{SHARED_PROJECT}` and record the user's reuse decision.\n\
- Before guessing, use the Noesora MCP tools: `search`, `query`, `record_get`, `session_list`, and `session_read`.\n\
- Save durable decisions with `remember` and session handoffs with `handoff`, always using project `{project}`.\n\
- Use the local `noesora` MCP server (`noesora mcp`) for writes; the Noesora Cloud MCP server at `{CLOUD_MCP_URL}` serves Cloud memory search and proposal tools.",
        root.display(),
    )
}

fn setup_hint(tools: &[DetectedTool], no_agents: bool) -> String {
    let agents_note = if no_agents {
        "AGENTS.md was left untouched (`--no-agents`)."
    } else {
        "AGENTS.md now guides coding agents to use Noesora."
    };
    if tools.is_empty() {
        return format!(
            "No coding tools detected. {agents_note} Open memory at session start with `noesora context`. Configure the `noesora` MCP server (`noesora mcp`) or the Cloud MCP server ({CLOUD_MCP_URL}) when you install a tool."
        );
    }
    let names = tools
        .iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Detected {names}. {agents_note} Open memory at session start with `noesora context`. Configure the `noesora` MCP server (`noesora mcp`) or the Cloud MCP server ({CLOUD_MCP_URL}) for each detected tool; see docs/agent-guide.md. Tool MCP config files were not modified."
    )
}

/// Testable core of `noesora setup`: explicit cwd, home, and PATH inputs.
pub(crate) fn setup_in(
    store: &Store,
    cwd: &Path,
    home: Option<&Path>,
    path_env: Option<&OsStr>,
    project_arg: Option<&str>,
    no_agents: bool,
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
    // Read and validate AGENTS.md before touching the store, then upsert the
    // project record before writing AGENTS.md. A store failure leaves
    // AGENTS.md exactly as it was. With --no-agents, AGENTS.md is neither read
    // nor modified.
    let agents_path = root.join("AGENTS.md");
    let prepared_agents = if no_agents {
        None
    } else {
        Some(prepare_agents_block(&root, &project)?)
    };
    let body = project_record_body(&project, &root, &agents_path, &tools, no_agents);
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
    if let Some(prepared) = &prepared_agents {
        write_prepared_agents(prepared)?;
    }
    let agents_status = match &prepared_agents {
        Some(prepared) => prepared.update.as_str(),
        None => "skipped",
    };
    Ok(SetupReport {
        hint: setup_hint(&tools, no_agents),
        project,
        project_root: root,
        agents_md: AgentsFile {
            path: agents_path,
            status: agents_status,
        },
        record,
        tools,
        store_root: store.root().to_path_buf(),
    })
}

pub(crate) fn run_setup(
    store: &Store,
    project: Option<&str>,
    no_agents: bool,
) -> Result<SetupReport, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("could not determine current directory: {error}"))?;
    let home = crate::sources::discovery_home();
    let path_env: Option<OsString> = std::env::var_os("PATH");
    setup_in(
        store,
        &cwd,
        home.as_deref(),
        path_env.as_deref(),
        project,
        no_agents,
    )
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
    let skipped = report.agents_md.status == "skipped";
    let session_step = if skipped {
        "  - Configure MCP for your coding tool, then start or reload your coding agent session; `--no-agents` left AGENTS.md untouched."
    } else {
        "  - Start or reload your coding agent session so it picks up AGENTS.md."
    };
    format!(
        "[1/5] Coding tools: {tools}\n\
[2/5] Store: ready at {}\n\
[3/5] Project record: {} (revision {}, {record_state})\n\
[4/5] AGENTS.md: {} ({})\n\
[5/5] Next steps:\n\
{session_step}\n\
  - Project-open protocol: at session start run `noesora context --project {}` (or MCP `search`) and check shared decisions under project `{SHARED_PROJECT}` before coding; if a project has no root record, run `noesora setup` (use `--no-agents` to skip AGENTS.md); keep the canonical project tag `{}` on every record.\n\
  - If MCP is not configured for your coding tool yet, add `noesora mcp` to its MCP config (see docs/agent-guide.md).\n\
  - Cloud sync (free tier, 100 MiB): ask the user to confirm connecting, then have them run `noesora cloud connect` and use the same machine for browser approval on Noesora's consent page. Run `noesora cloud autosync enable` if they grant the write permissions for sync. Remote Cloud MCP for other agents: {CLOUD_MCP_URL} (Cloud memory search and proposal tools, not local record writes).\n\
\n\
Project: {}\n\
Project root: {}\n\
Detected coding tools: {tools}\n\
AGENTS.md: {} ({})\n\
Project memory root: {} (revision {}, {record_state}) at {}\n\
Hint: {}",
        report.store_root.display(),
        report.project,
        report.record.revision,
        report.agents_md.path.display(),
        report.agents_md.status,
        report.project,
        report.project,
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
        let first = setup_in(
            &store,
            &nested,
            Some(&user_home),
            Some(&path_env),
            None,
            false,
        )
        .unwrap();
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

        let second = setup_in(
            &store,
            &nested,
            Some(&user_home),
            Some(&path_env),
            None,
            false,
        )
        .unwrap();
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

        let report = setup_in(&store, &cwd, None, None, Some("  atlas  "), false).unwrap();
        assert_eq!(report.project, "atlas");
        assert!(report.tools.is_empty());
        assert_eq!(report.agents_md.status, "created");
        assert!(report.hint.contains("No coding tools detected"));
        assert!(!report.hint.contains("hook"));
        assert_eq!(store.list_records(Some("atlas")).unwrap().len(), 1);

        for bad in ["", "  ", "../escape", "a/b", "a\\b", ".", "..", "bad\0name"] {
            assert!(
                setup_in(&store, &cwd, None, None, Some(bad), false).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn store_failure_leaves_agents_md_untouched() {
        let temp = TempDir::new("store-failure");
        let store = Store::open(temp.path().join("noesora")).unwrap();
        let notes_dir = store.root().join("records").join("notes");
        if notes_dir.is_dir() {
            fs::remove_dir_all(&notes_dir).expect("remove notes dir");
        }
        fs::create_dir_all(notes_dir.parent().expect("notes parent")).unwrap();
        fs::write(&notes_dir, b"not a directory").expect("write blocking file");

        let with_agents = temp.path().join("with-agents");
        fs::create_dir_all(&with_agents).unwrap();
        let existing = "# Existing\n\nKeep me.\n";
        fs::write(with_agents.join("AGENTS.md"), existing).unwrap();
        assert!(setup_in(&store, &with_agents, None, None, None, false).is_err());
        assert_eq!(
            fs::read_to_string(with_agents.join("AGENTS.md")).unwrap(),
            existing
        );

        let without_agents = temp.path().join("without-agents");
        fs::create_dir_all(&without_agents).unwrap();
        assert!(setup_in(&store, &without_agents, None, None, None, false).is_err());
        assert!(!without_agents.join("AGENTS.md").exists());
    }

    #[test]
    fn setup_no_agents_skips_agents_md_and_preserves_malformed_file() {
        let temp = TempDir::new("no-agents");
        let store = Store::open(temp.path().join("noesora")).unwrap();
        let repo = temp.path().join("harbor-repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let nested = repo.join("src");
        fs::create_dir_all(&nested).unwrap();
        let malformed = "# Existing\n\nKeep me.\n\n<!-- noesora:start -->\nno end marker\n";
        fs::write(repo.join("AGENTS.md"), malformed).unwrap();

        // `--no-agents` neither reads nor rewrites AGENTS.md, so even a file
        // with broken Noesora markers is left exactly as it was.
        let report = setup_in(&store, &nested, None, None, None, true).unwrap();
        assert_eq!(report.project, "harbor-repo");
        assert_eq!(report.project_root, repo);
        assert_eq!(report.agents_md.path, repo.join("AGENTS.md"));
        assert_eq!(report.agents_md.status, "skipped");
        assert!(report.hint.contains("--no-agents"));
        assert_eq!(
            fs::read_to_string(repo.join("AGENTS.md")).unwrap(),
            malformed
        );
        assert_eq!(report.record.revision, 1);
        assert!(report.record.updated);
        let records = store.list_records(Some("harbor-repo")).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].title, "Project harbor-repo");
    }

    #[test]
    fn context_in_is_bounded_reports_root_and_shared_records() {
        let temp = TempDir::new("context");
        let store = Store::open(temp.path().join("noesora")).unwrap();
        let repo = temp.path().join("harbor-repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let nested = repo.join("src");
        fs::create_dir_all(&nested).unwrap();

        let before = context_in(&store, &nested, None).unwrap();
        assert_eq!(before.project, "harbor-repo");
        assert_eq!(before.project_root, repo);
        assert!(!before.initialized);
        assert!(before.root_record.is_none());
        assert!(before.project_records.is_empty());
        assert!(before.shared_records.is_empty());
        assert!(before.hint.contains("not initialized"));

        setup_in(&store, &nested, None, None, None, true).unwrap();
        for index in 0..CONTEXT_RECORD_LIMIT + 3 {
            for (project, label) in [("harbor-repo", "harbor"), (SHARED_PROJECT, "shared")] {
                store
                    .upsert_record(&RecordInput {
                        title: format!("{label} note {index}"),
                        body: format!("{label} note body {index}"),
                        kind: "note".to_owned(),
                        status: "open".to_owned(),
                        project: project.to_owned(),
                        files: Vec::new(),
                    })
                    .map_err(|error| error.to_string())
                    .unwrap();
            }
        }

        let after = context_in(&store, &nested, None).unwrap();
        assert_eq!(after.project, "harbor-repo");
        assert_eq!(after.project_root, repo);
        assert!(after.initialized);
        let root_record = after.root_record.expect("root record present");
        assert_eq!(root_record.title, "Project harbor-repo");
        assert_eq!(after.project_records.len(), CONTEXT_RECORD_LIMIT);
        assert_eq!(after.shared_records.len(), CONTEXT_RECORD_LIMIT);
        assert!(after
            .project_records
            .iter()
            .all(|record| record.project == "harbor-repo"));
        assert!(after
            .shared_records
            .iter()
            .all(|record| record.project == SHARED_PROJECT));
        assert!(after.hint.contains("Project memory is ready"));

        // The shared project does not report itself twice as shared records.
        let shared = context_in(&store, &nested, Some(SHARED_PROJECT)).unwrap();
        assert_eq!(shared.project, SHARED_PROJECT);
        assert!(shared.shared_records.is_empty());
        assert_eq!(shared.project_records.len(), CONTEXT_RECORD_LIMIT);
    }
}
