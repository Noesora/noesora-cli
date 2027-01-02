use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use noesora_engine::{Client, ContentScope, RecordInput, SearchFilters, SearchMode, Store};
use serde::Serialize;
use serde_json::{json, Value};

use crate::progress::{self, ProgressMode};
use crate::search_fallback::{cli_search, CliSearchOutcome, SemanticFallback};
use crate::{config, mcp, memory_policy::MemoryPolicy};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ProgressArg {
    Auto,
    Always,
    Never,
}

impl From<ProgressArg> for ProgressMode {
    fn from(arg: ProgressArg) -> Self {
        match arg {
            ProgressArg::Auto => Self::Auto,
            ProgressArg::Always => Self::Always,
            ProgressArg::Never => Self::Never,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "noesora",
    version,
    about = "Local-first session workspace and cited search.",
    after_help = "Cloud sync (free tier, 100 MiB): run `noesora cloud connect` to sign in to your personal Cloud Knowledge Base; once connected, `noesora cloud sync` uploads local notes/handoffs and session history nodes (sessions, messages, passages). Everything stays local-only until you connect.\nCloud app: run `noesora app --help` to open, read, search, or create personal Cloud notes.\nCloud Brain: run `noesora brain --help` to read brain status, graph, and nodes.\nCloud feedback: run `noesora feedback --help` to submit feedback, tickets, or disputes and list your tickets.\nTeam Central: run `noesora team --help` to read organization status and search Team Central cited evidence.\nLocal writes, search, and local MCP stay offline by default. Only `search --mode semantic --cloud-fallback` permits sending a local search query to Cloud. Use `doctor --offline` to skip Cloud checks. `noesora model install` downloads the local embedding model."
)]
struct Cli {
    /// Machine-readable output.
    #[arg(long, global = true)]
    json: bool,
    /// Show detailed progress and timing on stderr.
    #[arg(long, global = true)]
    verbose: bool,
    /// Progress output on stderr: auto, always, or never (env NOESORA_PROGRESS).
    #[arg(long, global = true, value_enum, value_name = "MODE")]
    progress: Option<ProgressArg>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum RecordsCommand {
    /// List stored records, optionally filtered by project.
    Ls {
        /// Restrict to one project.
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Initialize the user-global store.
    Init {
        /// Skip enabling background autosync during init.
        #[arg(long)]
        no_autosync: bool,
        /// Discover coding-tool transcript roots (preview only with a custom NOESORA_HOME).
        #[arg(long)]
        discover: bool,
    },
    /// Show status for the user-global store.
    Status,
    /// Diagnose local store health, Cloud sync, and background autosync.
    Doctor {
        /// Quarantine corrupt notes, rebuild the index, and recover missing Cloud backups.
        #[arg(long)]
        fix: bool,
        /// Do not contact Cloud.
        #[arg(long)]
        offline: bool,
    },
    /// Attach the current project to Noesora memory and write AGENTS.md guidance.
    #[command(
        after_help = "Setup detects installed coding tools (Claude Code, Codex, OpenCode, OMP, Cursor), creates or updates the `Project <name>` note, and maintains a managed `<!-- noesora:start -->` block in AGENTS.md. With --no-agents it still creates or updates the project record but never reads or modifies AGENTS.md. It does not edit tool MCP config files."
    )]
    Setup {
        /// Project to attach memory to; defaults to the git repository or current directory name.
        #[arg(long)]
        project: Option<String>,
        /// Do not read or modify AGENTS.md; still create or update the project record.
        #[arg(long)]
        no_agents: bool,
    },
    /// Open read-only project memory: root-record status, recent project and shared records.
    #[command(
        after_help = "Read-only. Resolves the project from --project or the git/current directory, checks for the `Project <name>` root record, and lists up to 10 recent records for the project plus up to 10 shared cross-project records under project `shared`. With --facts, shows the read-only project fact view: the `Project <name>` profile note, current facts with revisions and files, superseded correction-chain history, and cited path/SHA-256/passage-span provenance with explicit unresolved notes. It never writes records or extracts facts automatically."
    )]
    Context {
        /// Project to open; defaults to the git repository or current directory name.
        #[arg(long)]
        project: Option<String>,
        /// Show the read-only project fact view: profile, current facts, superseded chains, and provenance.
        #[arg(long)]
        facts: bool,
    },
    /// Manage imported raw session history.
    Session {
        #[command(subcommand)]
        action: SessionCommand,
    },
    /// Manage explicitly enabled source roots.
    Source {
        #[command(subcommand)]
        action: SourceCommand,
    },
    /// Import only configured, enabled source roots.
    Sync,
    /// Background autosync: periodically import enabled sources and embed.
    Autosync {
        #[command(subcommand)]
        action: AutosyncCommand,
    },
    /// Inspect or explicitly install the local embedding model.
    Model {
        #[command(subcommand)]
        action: ModelCommand,
    },
    /// Build pending local semantic embeddings.
    Index,
    /// Rebuild derived store data from canonical snapshots and records.
    Rebuild,
    /// Rebuild the index, optionally quarantining one damaged note without deleting it.
    Repair {
        /// Markdown filename in records/notes to move out of the canonical records.
        #[arg(long, value_name = "NOTE.md")]
        quarantine: Option<PathBuf>,
    },
    /// Import existing Markdown records without modifying their originals.
    ImportVault { path: PathBuf },
    /// Search evidence with source citations. Search stays local by default.
    Search {
        /// Query for text or semantic retrieval.
        query: String,
        #[arg(long, value_enum, default_value = "text")]
        mode: SearchModeArg,
        /// Fall back to local text search if local semantic embeddings are unavailable.
        #[arg(long)]
        offline: bool,
        /// Allow sending an unfiltered semantic query to your Cloud KB if local embeddings are unavailable.
        #[arg(long, conflicts_with = "offline")]
        cloud_fallback: bool,
        /// Restrict to one project; all projects are searched by default.
        #[arg(long)]
        project: Option<String>,
        #[arg(long, value_enum)]
        client: Option<SearchClientArg>,
        #[arg(long, value_enum, default_value = "conversation")]
        scope: ContentScopeArg,
        /// Maximum returned passages, between 1 and 100.
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=100))]
        limit: u16,
    },
    /// Write a durable approved note.
    Note {
        /// One-line title.
        #[arg(long)]
        title: String,
        /// open, done, or blocked.
        #[arg(long, default_value = "open")]
        status: String,
        /// Paths this note is about.
        #[arg(long = "file")]
        files: Vec<String>,
        /// Optional project metadata.
        #[arg(long)]
        project: Option<String>,
        /// Note body.
        body: Vec<String>,
    },
    /// Remember a durable decision or fact, upserted by project and title.
    Remember {
        /// One-line title.
        #[arg(long)]
        title: String,
        /// open, done, or blocked.
        #[arg(long, default_value = "open")]
        status: String,
        /// Paths this decision is about.
        #[arg(long = "file")]
        files: Vec<String>,
        /// Optional project metadata.
        #[arg(long)]
        project: Option<String>,
        /// Decision or fact body.
        body: Vec<String>,
    },
    /// Write a durable handoff with fixed Goal, Outcome, Files, Dead ends, and Next sections.
    Handoff {
        /// One-line title.
        #[arg(long)]
        title: String,
        /// What the session set out to do.
        #[arg(long)]
        goal: Option<String>,
        /// What actually happened.
        #[arg(long)]
        outcome: Option<String>,
        /// Paths touched or relevant to the next session.
        #[arg(long = "file")]
        files: Vec<String>,
        /// Approaches tried that did not work.
        #[arg(long = "dead-end")]
        dead_ends: Vec<String>,
        /// What the next session should do.
        #[arg(long = "next")]
        next: Vec<String>,
        /// open, done, or blocked.
        #[arg(long, default_value = "done")]
        status: String,
        /// Optional project metadata.
        #[arg(long)]
        project: Option<String>,
    },
    /// List stored records (notes and handoffs), optionally filtered by project.
    Records {
        /// Restrict to one project.
        #[arg(long)]
        project: Option<String>,
        #[command(subcommand)]
        action: Option<RecordsCommand>,
    },
    /// List projects with record and session counts.
    Projects,
    /// Run one read-only, row-capped SQL query and print CSV.
    Query { sql: String },
    /// Serve shared engine tools over MCP stdio.
    #[command(
        after_help = "MCP exposes search, query, note, remember, handoff, record_get, session_list, and session_read."
    )]
    Mcp {
        /// Restrict this MCP connection to an explicit read-only memory scope.
        #[arg(long)]
        managed: bool,
        /// Exact persisted project identity exposed by this managed connection.
        #[arg(long, requires = "managed", conflicts_with = "all_projects")]
        project: Option<String>,
        /// Explicitly expose read-only memory across all projects.
        #[arg(
            long = "all-projects",
            requires = "managed",
            conflicts_with = "project"
        )]
        all_projects: bool,
    },
    /// Browse local memory in the terminal.
    Tui,
    /// Cloud sync (free tier, 100 MiB): connect, sync, status, logout, or read-only MCP.
    Cloud {
        #[command(subcommand)]
        action: crate::cloud::CloudCommand,
    },
    /// Register, list, or revoke Memory Harness agents and devices.
    Agent {
        #[command(subcommand)]
        action: crate::cloud::agent::AgentCommand,
    },
    /// Work with Cloud tasks, leases, and approval requests.
    Task(crate::cloud::task::TaskArgs),
    /// Control the personal Cloud app and serve a read-write app MCP server.
    App {
        #[command(subcommand)]
        action: crate::cloud::AppCommand,
    },
    /// Read the personal Cloud Brain: status, graph, or one node.
    Brain {
        #[command(subcommand)]
        action: crate::cloud::BrainCommand,
    },
    /// Submit Cloud feedback, tickets, or disputes and list your Cloud tickets.
    Feedback {
        #[command(subcommand)]
        action: crate::cloud::FeedbackCommand,
    },
    /// Read Team Central: organization status and cited organization search.
    Team {
        #[command(subcommand)]
        action: crate::cloud::TeamCommand,
    },
}

#[derive(Subcommand)]
enum SessionCommand {
    /// Explicitly archive one session JSONL file.
    Import {
        #[arg(long, value_enum)]
        client: IntakeClientArg,
        path: PathBuf,
    },
    /// List global sessions, optionally filtered by project.
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, default_value = "50")]
        limit: usize,
    },
    /// Read one paged raw transcript.
    Show {
        id: String,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, default_value = "40")]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum SourceCommand {
    /// Add an explicitly enabled session source root.
    Add {
        #[arg(long, value_enum)]
        client: IntakeClientArg,
        path: PathBuf,
    },
    /// List enabled and disabled source roots.
    List,
    /// Discover known coding-tool session roots and enable the new ones.
    Discover {
        /// Report findings without enabling any source.
        #[arg(long)]
        dry_run: bool,
    },
    /// Re-enable a configured source root by id.
    Enable { id: String },
    /// Disable a configured source root by id; disabled roots are never imported.
    Disable { id: String },
}

#[derive(Subcommand)]
enum AutosyncCommand {
    /// Install and load the background autosync LaunchAgent (macOS).
    Enable {
        /// Seconds between autosync ticks.
        #[arg(
            long,
            default_value_t = crate::autosync::AUTOSYNC_INTERVAL_SECONDS,
            value_parser = clap::value_parser!(u64)
                .range(crate::autosync::MIN_INTERVAL_SECONDS..=crate::autosync::MAX_INTERVAL_SECONDS)
        )]
        interval: u64,
    },
    /// Unload and remove the background autosync job.
    Disable,
    /// Show autosync state, interval, paths, and last log line.
    Status,
    /// Run one autosync pass now: import enabled sources, build embeddings.
    Tick,
}

#[derive(Subcommand)]
enum ModelCommand {
    /// Explicitly install the pinned local embedding model assets.
    Install,
    /// Inspect local model availability without network access.
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
enum IntakeClientArg {
    Omp,
    #[value(name = "claude-code")]
    ClaudeCode,
    Codex,
}

impl From<IntakeClientArg> for Client {
    fn from(value: IntakeClientArg) -> Self {
        match value {
            IntakeClientArg::Omp => Self::Omp,
            IntakeClientArg::ClaudeCode => Self::ClaudeCode,
            IntakeClientArg::Codex => Self::Codex,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum SearchClientArg {
    Omp,
    #[value(name = "claude-code")]
    ClaudeCode,
    Codex,
    Grok,
    #[value(name = "opencode")]
    OpenCode,
    #[value(name = "cursor-agent")]
    Cursor,
}

impl From<SearchClientArg> for Client {
    fn from(value: SearchClientArg) -> Self {
        match value {
            SearchClientArg::Omp => Self::Omp,
            SearchClientArg::ClaudeCode => Self::ClaudeCode,
            SearchClientArg::Codex => Self::Codex,
            SearchClientArg::Grok => Self::Grok,
            SearchClientArg::OpenCode => Self::OpenCode,
            SearchClientArg::Cursor => Self::Cursor,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum SearchModeArg {
    Text,
    Semantic,
}

impl From<SearchModeArg> for SearchMode {
    fn from(value: SearchModeArg) -> Self {
        match value {
            SearchModeArg::Text => Self::Text,
            SearchModeArg::Semantic => Self::Semantic,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ContentScopeArg {
    Conversation,
    Tools,
    All,
}

impl From<ContentScopeArg> for ContentScope {
    fn from(value: ContentScopeArg) -> Self {
        match value {
            ContentScopeArg::Conversation => Self::Conversation,
            ContentScopeArg::Tools => Self::Tools,
            ContentScopeArg::All => Self::All,
        }
    }
}

#[derive(Serialize)]
struct Fail {
    ok: bool,
    error: String,
}

pub fn run() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => return clap_error(err),
    };
    let json = cli.json;
    let quiet_by_default = matches!(
        &cli.command,
        Some(Command::Autosync {
            action: AutosyncCommand::Tick
        })
    );
    let _progress_guard = progress::configure(
        cli.progress.map(ProgressMode::from),
        cli.verbose,
        quiet_by_default,
    );
    let Some(command) = cli.command else {
        let _ = Cli::command().print_help();
        return ExitCode::SUCCESS;
    };

    match command {
        Command::Mcp {
            managed,
            project,
            all_projects,
        } => match mcp_memory_policy(managed, project, all_projects) {
            Ok(policy) => mcp::run(policy),
            Err(err) => fail(json, err),
        },
        Command::Tui => {
            if json {
                return fail(true, "the tui command does not support --json");
            }
            match config::open_store().and_then(crate::tui::run) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => fail(false, err),
            }
        }
        Command::Cloud { action } => crate::cloud::run(action, json),
        Command::Agent { action } => crate::cloud::agent::run(action, json),
        Command::Task(args) => crate::cloud::task::run(args, json),
        Command::App { action } => crate::cloud::run_app(action, json),
        Command::Brain { action } => crate::cloud::run_brain(action, json),
        Command::Feedback { action } => crate::cloud::run_feedback(action, json),
        Command::Team { action } => crate::cloud::run_team(action, json),
        Command::Doctor { fix, offline } => match Store::from_env() {
            Ok(store) => {
                if json {
                    if let Err(err) = config::require_json_safe_store(&store) {
                        return fail(true, err);
                    }
                }
                let (payload, text, fix_failed) = crate::doctor::run(&store, fix, offline);
                emit(json, payload, text);
                if fix_failed {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(err) => fail(json, err),
        },
        command => match config::open_store() {
            Ok(store) => {
                if json {
                    if let Err(err) = config::require_json_safe_store(&store) {
                        return fail(true, err);
                    }
                }
                run_store_command(json, store, command)
            }
            Err(err) => fail(json, err),
        },
    }
}

fn run_store_command(json_output: bool, store: Store, command: Command) -> ExitCode {
    let _maintenance_guard = if matches!(
        command,
        Command::Sync
            | Command::Autosync {
                action: AutosyncCommand::Tick
            }
            | Command::Index
            | Command::Rebuild
            | Command::Repair { .. }
    ) {
        match crate::maintenance::try_begin(&store) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => {
                let error = "The local store is busy; retry after the current operation finishes.";
                if matches!(command, Command::Autosync { .. }) {
                    emit(
                        json_output,
                        json!({
                            "ok": true, "command": "autosync tick", "skipped": "busy",
                        }),
                        error.to_owned(),
                    );
                    return ExitCode::SUCCESS;
                }
                return fail(json_output, error);
            }
            Err(error) => return fail(json_output, error),
        }
    } else {
        None
    };
    match command {
        Command::Init {
            no_autosync,
            discover,
        } => match store.status() {
            Ok(status) => {
                let mut text = format!("Initialized Noesora store at {}", status.root.display());
                let (discovered, enabled, discovery_errors) = if discover {
                    let preview =
                        std::env::var_os("NOESORA_HOME").is_some_and(|home| !home.is_empty());
                    let (discovered, enabled, errors) = run_discovery(&store, preview);
                    text.push('\n');
                    text.push_str(&format_discovery(&discovered, &enabled, preview));
                    if preview {
                        text.push_str("\nCustom NOESORA_HOME: use `noesora source add` to explicitly enable a root.");
                    }
                    (discovered, enabled, errors)
                } else {
                    (Vec::new(), Vec::new(), Vec::new())
                };
                let autosync_payload = if no_autosync {
                    json!({"enabled": false, "skipped": true})
                } else {
                    match crate::autosync::install(
                        &store,
                        crate::autosync::AUTOSYNC_INTERVAL_SECONDS,
                    ) {
                        Ok(state) => {
                            text.push_str(&format!(
                                "\nBackground autosync enabled: imports enabled sources every {} seconds.",
                                state.interval_seconds
                            ));
                            json!({
                                "enabled": true,
                                "interval_seconds": state.interval_seconds,
                                "log_path": state.log_path,
                            })
                        }
                        Err(error) => {
                            text.push_str(&format!(
                                "\nBackground autosync not enabled: {error}. Run `noesora autosync enable` to retry."
                            ));
                            json!({"enabled": false, "error": error})
                        }
                    }
                };
                let payload = if json_output {
                    let root = match serde_json::to_value(&status.root) {
                        Ok(root) => root,
                        Err(err) => return fail(true, err),
                    };
                    let discovered = match serde_json::to_value(&discovered) {
                        Ok(discovered) => discovered,
                        Err(err) => return fail(true, err),
                    };
                    let enabled = match serde_json::to_value(&enabled) {
                        Ok(enabled) => enabled,
                        Err(err) => return fail(true, err),
                    };
                    json!({
                        "ok": true,
                        "command": "init",
                        "root": root,
                        "discovered": discovered,
                        "enabled": enabled,
                        "errors": discovery_errors,
                        "autosync": autosync_payload,
                    })
                } else {
                    Value::Null
                };
                emit(json_output, payload, text);
                ExitCode::SUCCESS
            }
            Err(err) => fail(json_output, err),
        },
        Command::Status => match store.status() {
            Ok(status) => {
                let mut text = format_store_status(&status);
                if !json_output {
                    if let Some(hint) = crate::cloud::status_hint(&store) {
                        text.push('\n');
                        text.push_str(&hint);
                    }
                    text.push('\n');
                    text.push_str(crate::autosync::status_hint());
                }
                emit_command(json_output, "status", status, text)
            }
            Err(err) => fail(json_output, err),
        },
        Command::Setup { project, no_agents } => {
            match crate::setup::run_setup(&store, project.as_deref(), no_agents) {
                Ok(report) => {
                    let text = crate::setup::format_setup(&report);
                    emit_command(json_output, "setup", report, text)
                }
                Err(err) => fail(json_output, err),
            }
        }
        Command::Context { project, facts } => {
            if facts {
                match crate::setup::run_facts(&store, project.as_deref()) {
                    Ok(report) => {
                        let text = crate::setup::format_facts(&report);
                        emit_command(json_output, "context", report, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            } else {
                match crate::setup::run_context(&store, project.as_deref()) {
                    Ok(report) => {
                        let text = crate::setup::format_context(&report);
                        emit_command(json_output, "context", report, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            }
        }
        Command::Session { action } => match action {
            SessionCommand::Import { client, path } => {
                match store.import_session(client.into(), &path) {
                    Ok(report) => {
                        let text = format_import(&report);
                        emit_command(json_output, "session import", report, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            }
            SessionCommand::List {
                project,
                offset,
                limit,
            } => match store.sessions(project.as_deref(), offset, limit) {
                Ok(sessions) => {
                    let text = format_sessions(&sessions, offset);
                    emit(
                        json_output,
                        json!({"ok": true, "sessions": sessions, "offset": offset}),
                        text,
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => fail(json_output, err),
            },
            SessionCommand::Show { id, offset, limit } => {
                match store.read_session(&id, offset, limit) {
                    Ok(page) => {
                        let text = format_transcript(&page);
                        emit_command(json_output, "session show", page, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            }
        },
        Command::Source { action } => match action {
            SourceCommand::Add { client, path } => match store.add_source(client.into(), &path) {
                Ok(source) => {
                    let text = format!(
                        "{} {} source at {}",
                        if source.enabled {
                            "Enabled"
                        } else {
                            "Disabled"
                        },
                        source.client,
                        source.path.display()
                    );
                    emit_command(json_output, "source add", source, text)
                }
                Err(err) => fail(json_output, err),
            },
            SourceCommand::List => match store.sources() {
                Ok(sources) => {
                    let text = format_sources(&sources);
                    let payload = if json_output {
                        let sources = match serde_json::to_value(&sources) {
                            Ok(sources) => sources,
                            Err(err) => return fail(true, err),
                        };
                        json!({"ok": true, "sources": sources})
                    } else {
                        Value::Null
                    };
                    emit(json_output, payload, text);
                    ExitCode::SUCCESS
                }
                Err(err) => fail(json_output, err),
            },
            SourceCommand::Discover { dry_run } => {
                let (discovered, enabled, errors) = run_discovery(&store, dry_run);
                let text = format_discovery(&discovered, &enabled, dry_run);
                let ok = errors.is_empty();
                let payload = if json_output {
                    let discovered = match serde_json::to_value(&discovered) {
                        Ok(discovered) => discovered,
                        Err(err) => return fail(true, err),
                    };
                    let enabled = match serde_json::to_value(&enabled) {
                        Ok(enabled) => enabled,
                        Err(err) => return fail(true, err),
                    };
                    json!({
                        "ok": ok,
                        "command": "source discover",
                        "dry_run": dry_run,
                        "discovered": discovered,
                        "enabled": enabled,
                        "errors": errors,
                    })
                } else {
                    Value::Null
                };
                emit(json_output, payload, text);
                if ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(2)
                }
            }
            SourceCommand::Enable { id } => {
                match crate::sources::set_source_enabled(&store, &id, true) {
                    Ok(source) => {
                        let text = format!(
                            "Enabled {} source at {}",
                            source.client,
                            source.path.display()
                        );
                        emit_command(json_output, "source enable", source, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            }
            SourceCommand::Disable { id } => {
                match crate::sources::set_source_enabled(&store, &id, false) {
                    Ok(source) => {
                        let text = format!(
                            "Disabled {} source at {}",
                            source.client,
                            source.path.display()
                        );
                        emit_command(json_output, "source disable", source, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            }
        },
        Command::Autosync { action } => match action {
            AutosyncCommand::Enable { interval } => {
                match crate::autosync::install(&store, interval) {
                    Ok(state) => {
                        let text = format!(
                        "Background autosync enabled: `noesora autosync tick` runs every {} seconds and at login.\nLog: {}",
                        state.interval_seconds,
                        state.log_path.display()
                    );
                        emit_command(json_output, "autosync enable", state, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            }
            AutosyncCommand::Disable => match crate::autosync::uninstall(&store) {
                Ok(removed) => {
                    let text = if removed {
                        "Background autosync disabled.".to_owned()
                    } else {
                        "Background autosync was not enabled.".to_owned()
                    };
                    emit_command(
                        json_output,
                        "autosync disable",
                        json!({"enabled": false, "removed": removed}),
                        text,
                    )
                }
                Err(err) => fail(json_output, err),
            },
            AutosyncCommand::Status => match crate::autosync::state(&store) {
                Ok(state) => {
                    let mut text = format!(
                        "Background autosync: {}. Interval: {}s. Plist: {}. Log: {}.",
                        if state.configuration_error.is_some() {
                            "configuration mismatch"
                        } else if state.loaded {
                            "loaded"
                        } else if state.enabled {
                            "enabled but not loaded"
                        } else {
                            "not enabled"
                        },
                        state.interval_seconds,
                        state.plist_path.display(),
                        state.log_path.display()
                    );
                    if let Some(error) = &state.configuration_error {
                        text.push(' ');
                        text.push_str(error);
                    }
                    emit_command(json_output, "autosync status", state, text)
                }
                Err(err) => fail(json_output, err),
            },
            AutosyncCommand::Tick => match crate::autosync::tick(&store) {
                Ok(report) => {
                    let has_errors = !report.errors.is_empty() || report.embedding_error.is_some();
                    let text = format_tick(&report);
                    let payload = if json_output {
                        let imports = match serde_json::to_value(&report.imports) {
                            Ok(imports) => imports,
                            Err(err) => return fail(true, err),
                        };
                        let mut payload = json!({
                            "ok": !has_errors,
                            "command": "autosync tick",
                            "imports": imports,
                            "errors": report.errors,
                            "indexed": report.indexed,
                            "remaining": report.remaining,
                            "embedding_error": report.embedding_error,
                            "deferred_files": report.deferred_files,
                            "deferred_bytes": report.deferred_bytes,
                            "complete": report.complete,
                        });
                        if has_errors {
                            payload["error"] = json!(report
                                .embedding_error
                                .as_deref()
                                .unwrap_or("One or more configured sources failed to sync."));
                        }
                        payload
                    } else {
                        Value::Null
                    };
                    emit(json_output, payload, text);
                    if has_errors {
                        ExitCode::from(2)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => fail(json_output, err),
            },
        },
        Command::Sync => {
            progress::stage("sync", "importing enabled sources");
            match crate::maintenance::sync(&store) {
                Ok(report) => {
                    progress::finish(
                        "sync",
                        format!(
                            "{} import(s), {} error(s)",
                            report.imports.len(),
                            report.errors.len()
                        ),
                    );
                    let text = format_sync(&report);
                    let has_errors = !report.errors.is_empty();
                    let payload = if json_output {
                        let imports = match serde_json::to_value(&report.imports) {
                            Ok(imports) => imports,
                            Err(err) => return fail(true, err),
                        };
                        let errors = match serde_json::to_value(&report.errors) {
                            Ok(errors) => errors,
                            Err(err) => return fail(true, err),
                        };
                        let mut payload = json!({
                            "ok": !has_errors,
                            "imports": imports,
                            "errors": errors,
                        });
                        if report.deferred_files > 0 {
                            payload["deferred_files"] = json!(report.deferred_files);
                            payload["deferred_bytes"] = json!(report.deferred_bytes);
                            payload["complete"] = json!(report.complete);
                        }
                        if has_errors {
                            payload["error"] = json!(format!(
                                "{} configured source(s) failed to sync",
                                report.errors.len()
                            ));
                        }
                        payload
                    } else {
                        Value::Null
                    };
                    emit(json_output, payload, text);
                    if has_errors {
                        ExitCode::from(2)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) if json_output => {
                    progress::finish("sync", "failed");
                    let error = err.to_string();
                    emit(
                        true,
                        json!({"ok": false, "error": error, "imports": [], "errors": []}),
                        String::new(),
                    );
                    ExitCode::from(2)
                }
                Err(err) => {
                    progress::finish("sync", "failed");
                    fail(false, err)
                }
            }
        }
        Command::Model { action } => match action {
            ModelCommand::Install => {
                match noesora_engine::embedding::install_model(&store.model_dir()) {
                    Ok(model) => {
                        let text = format_model(&model);
                        emit_command(json_output, "model install", model, text)
                    }
                    Err(err) => fail(json_output, err),
                }
            }
            ModelCommand::Status => {
                let model = noesora_engine::embedding::model_status(&store.model_dir());
                let text = format_model(&model);
                emit_command(json_output, "model status", model, text)
            }
        },
        Command::Index => {
            progress::stage("index", "building pending local embeddings");
            match crate::maintenance::index_embeddings(&store) {
                Ok(report) => {
                    progress::finish(
                        "index",
                        format!("{} indexed, {} remaining", report.indexed, report.remaining),
                    );
                    let text = format!(
                        "Indexed {} passages; {} remain (model fingerprint {}).",
                        report.indexed, report.remaining, report.fingerprint
                    );
                    emit_command(json_output, "index", report, text)
                }
                Err(err) => {
                    progress::finish("index", "failed");
                    fail(json_output, err)
                }
            }
        }
        Command::Rebuild => match store.rebuild() {
            Ok(status) => {
                let text = format_store_status(&status);
                emit_command(json_output, "rebuild", status, text)
            }
            Err(err) => fail(json_output, err),
        },
        Command::Repair { quarantine } => {
            let quarantined = if let Some(name) = quarantine {
                match crate::maintenance::quarantine_note(&store, &name) {
                    Ok(path) => Some(path),
                    Err(error) => return fail(json_output, error),
                }
            } else {
                None
            };
            match store.rebuild() {
                Ok(status) => {
                    let mut text = format_store_status(&status);
                    if let Some(path) = &quarantined {
                        text.push_str(&format!("\nQuarantined note: {}", path.display()));
                    }
                    emit_command(
                        json_output,
                        "repair",
                        json!({"status": status, "quarantined": quarantined}),
                        text,
                    )
                }
                Err(error) => match quarantined {
                    Some(path) => fail(
                        json_output,
                        format!("Moved note to {}; rebuild failed: {error}", path.display()),
                    ),
                    None => fail(json_output, error),
                },
            }
        }
        Command::ImportVault { path } => match store.import_vault(&path) {
            Ok(imported) => {
                emit(
                    json_output,
                    json!({"ok": true, "command": "import-vault", "imported": imported}),
                    format!("Imported {imported} records from {}", path.display()),
                );
                ExitCode::SUCCESS
            }
            Err(err) => fail(json_output, err),
        },
        Command::Search {
            query,
            mode,
            offline,
            cloud_fallback,
            project,
            client,
            scope,
            limit,
        } => {
            let filters = SearchFilters {
                project,
                client: client.map(Into::into),
                scope: scope.into(),
                limit: usize::from(limit),
                source_namespace: None,
            };
            match cli_search(
                &store,
                &query,
                mode.into(),
                &filters,
                if cloud_fallback {
                    SemanticFallback::Cloud
                } else if offline {
                    SemanticFallback::LocalText
                } else {
                    SemanticFallback::None
                },
                &crate::cloud::auth::OsCredentialStore,
            ) {
                Ok(CliSearchOutcome::Cloud(payload)) => {
                    let text = format!("Cloud semantic results (personal KB):\n{payload:#}");
                    emit_command(json_output, "search", payload, text)
                }
                Ok(CliSearchOutcome::Local(outcome)) => {
                    let needs_statuses = outcome
                        .response
                        .hits
                        .iter()
                        .any(|hit| matches!(hit.kind.as_str(), "note" | "handoff"));
                    let statuses = if needs_statuses {
                        mcp::record_status_map(&store)
                    } else {
                        std::collections::HashMap::new()
                    };
                    let mut text = format_search(&outcome.response, &statuses);
                    if let Some(hint) = outcome.hint.as_deref() {
                        text.push('\n');
                        text.push_str("hint: ");
                        text.push_str(hint);
                    }
                    let truncated = outcome.response.truncated;
                    let mut payload = match serde_json::to_value(&outcome.response) {
                        Ok(payload) => payload,
                        Err(err) => return fail(json_output, err),
                    };
                    if let Some(hits) = payload.get_mut("hits").and_then(Value::as_array_mut) {
                        for hit in hits {
                            mcp::enrich_search_hit(hit, &statuses);
                        }
                    }
                    if let Some(hint) = outcome.hint {
                        if let Value::Object(ref mut object) = payload {
                            object.insert("hint".to_owned(), Value::String(hint));
                        }
                    }
                    let exit = emit_command(json_output, "search", payload, text);
                    if truncated && !json_output {
                        let _ = writeln!(
                            io::stderr(),
                            "noesora: more ranked hits exist; showing the returned evidence"
                        );
                    }
                    exit
                }
                Err(err) => fail_search(json_output, err),
            }
        }
        Command::Note {
            title,
            status,
            files,
            project,
            body,
        } => {
            let input = RecordInput {
                title,
                body: body.join(" "),
                kind: "note".to_owned(),
                status,
                project: project.unwrap_or_else(|| "local".to_owned()),
                files,
            };
            if let Err(err) = mcp::validate_record_fields(&input.title, &input.body, &input.files) {
                return fail(json_output, err);
            }
            match store.upsert_record(&input) {
                Ok(upserted) => {
                    let text = if !upserted.updated {
                        format!(
                            "Note {} unchanged at {}",
                            upserted.id,
                            upserted.path.display()
                        )
                    } else if upserted.revision > 1 {
                        format!(
                            "Updated note {} (revision {}) at {}",
                            upserted.id,
                            upserted.revision,
                            upserted.path.display()
                        )
                    } else {
                        format!("Wrote note {} at {}", upserted.id, upserted.path.display())
                    };
                    emit_command(json_output, "note", upserted, text)
                }
                Err(err) => fail(json_output, err),
            }
        }
        Command::Remember {
            title,
            status,
            files,
            project,
            body,
        } => {
            let input = RecordInput {
                title,
                body: body.join(" "),
                kind: "note".to_owned(),
                status,
                project: project.unwrap_or_else(|| "local".to_owned()),
                files,
            };
            if let Err(err) = mcp::validate_record_fields(&input.title, &input.body, &input.files) {
                return fail(json_output, err);
            }
            match store.upsert_record(&input) {
                Ok(upserted) => {
                    let text = format_written_record("note", &upserted);
                    emit_command(json_output, "remember", upserted, text)
                }
                Err(err) => fail(json_output, err),
            }
        }
        Command::Handoff {
            title,
            goal,
            outcome,
            files,
            dead_ends,
            next,
            status,
            project,
        } => {
            let files = mcp::clean_items(&files);
            let body = mcp::handoff_body(
                goal.as_deref().unwrap_or(""),
                outcome.as_deref().unwrap_or(""),
                &files,
                &dead_ends,
                &next,
            );
            let input = RecordInput {
                title,
                body,
                kind: "handoff".to_owned(),
                status,
                project: project.unwrap_or_else(|| "local".to_owned()),
                files,
            };
            if let Err(err) = mcp::validate_record_fields(&input.title, &input.body, &input.files) {
                return fail(json_output, err);
            }
            match store.upsert_record(&input) {
                Ok(upserted) => {
                    let text = format_written_record("handoff", &upserted);
                    emit_command(json_output, "handoff", upserted, text)
                }
                Err(err) => fail(json_output, err),
            }
        }
        Command::Records { project, action } => {
            let project = match action {
                Some(RecordsCommand::Ls { project: nested }) => nested.or(project),
                None => project,
            };
            match store.list_records(project.as_deref()) {
                Ok(records) => {
                    let text = format_records(&records);
                    let payload = if json_output {
                        let records = match serde_json::to_value(&records) {
                            Ok(records) => records,
                            Err(err) => return fail(true, err),
                        };
                        json!({"ok": true, "records": records})
                    } else {
                        Value::Null
                    };
                    emit(json_output, payload, text);
                    ExitCode::SUCCESS
                }
                Err(err) => fail(json_output, err),
            }
        }
        Command::Projects => match crate::setup::list_projects(&store) {
            Ok(projects) => {
                let text = crate::setup::format_projects(&projects);
                emit_command(json_output, "projects", json!({"projects": projects}), text)
            }
            Err(err) => fail(json_output, err),
        },
        Command::Query { sql } => match store.query(&sql) {
            Ok(result) => {
                let truncated = result.truncated;
                let text = result.csv();
                let exit = emit_command(json_output, "query", result, text);
                if truncated && !json_output {
                    let _ = writeln!(
                        io::stderr(),
                        "noesora: query result was capped by the engine"
                    );
                }
                exit
            }
            Err(err) => fail(json_output, err),
        },
        Command::Cloud { .. }
        | Command::Doctor { .. }
        | Command::Agent { .. }
        | Command::Task(_)
        | Command::App { .. }
        | Command::Brain { .. }
        | Command::Feedback { .. }
        | Command::Team { .. }
        | Command::Mcp { .. }
        | Command::Tui => {
            unreachable!("handled before opening the store")
        }
    }
}
fn mcp_memory_policy(
    managed: bool,
    project: Option<String>,
    all_projects: bool,
) -> Result<MemoryPolicy, String> {
    if !managed {
        if project.is_some() || all_projects {
            return Err("MCP scope flags require --managed".to_owned());
        }
        return Ok(MemoryPolicy::Owner);
    }

    match (project, all_projects) {
        (Some(project), false) => MemoryPolicy::project(project),
        (None, true) => Ok(MemoryPolicy::AllReadOnly),
        (None, false) => Err(
            "--managed requires exactly one of --project <exact-id> or --all-projects".to_owned(),
        ),
        (Some(_), true) => {
            Err("--project and --all-projects are conflicting managed scopes".to_owned())
        }
    }
}

fn with_command<T: Serialize>(
    command: &'static str,
    payload: T,
) -> Result<Value, serde_json::Error> {
    let payload = serde_json::to_value(payload)?;
    Ok(match payload {
        Value::Object(mut object) => {
            object.insert("ok".to_owned(), Value::Bool(true));
            object.insert("command".to_owned(), Value::String(command.to_owned()));
            Value::Object(object)
        }
        value => json!({"ok": true, "command": command, "payload": value}),
    })
}

fn emit_command<T: Serialize>(
    json_output: bool,
    command: &'static str,
    payload: T,
    text: String,
) -> ExitCode {
    if !json_output {
        println!("{}", clean_terminal(&text));
        return ExitCode::SUCCESS;
    }
    match with_command(command, payload) {
        Ok(payload) => {
            println!("{payload}");
            ExitCode::SUCCESS
        }
        Err(err) => fail(true, err),
    }
}

/// Scan known coding-tool session roots and (unless dry-run) enable the new
/// native ones. Discovery itself is read-only; only the Noesora store is
/// ever written, and disabled roots are never re-enabled.
fn run_discovery(
    store: &Store,
    dry_run: bool,
) -> (
    Vec<crate::sources::DiscoveredSource>,
    Vec<noesora_engine::SourceConfig>,
    Vec<String>,
) {
    let mut errors = Vec::new();
    let Some(home) = crate::sources::discovery_home() else {
        return (Vec::new(), Vec::new(), errors);
    };
    let discovered = match crate::sources::discover(store, &home) {
        Ok(discovered) => discovered,
        Err(error) => {
            errors.push(format!("discovery: {error}"));
            return (Vec::new(), Vec::new(), errors);
        }
    };
    if dry_run {
        return (discovered, Vec::new(), errors);
    }
    let (enabled, enable_errors) = crate::sources::enable_new(store, &discovered);
    errors.extend(enable_errors);
    (discovered, enabled, errors)
}

fn format_discovery(
    discovered: &[crate::sources::DiscoveredSource],
    enabled: &[noesora_engine::SourceConfig],
    dry_run: bool,
) -> String {
    if discovered.is_empty() {
        return "No coding-tool session roots discovered.".to_owned();
    }
    let mut output = format!(
        "Discovered {} coding-tool session root(s):",
        discovered.len()
    );
    for source in discovered {
        let (marker, note) = match source.state {
            "enabled" => ("=", "already enabled"),
            "disabled" => ("-", "disabled; left disabled"),
            "unsupported" => ("!", "native format unsupported; use managed-run capture"),
            _ if dry_run => ("?", "would enable"),
            _ if enabled
                .iter()
                .any(|config| config.client.as_str() == source.client) =>
            {
                ("+", "enabled now")
            }
            _ => ("+", "enable failed; see errors"),
        };
        output.push_str(&format!(
            "\n  {marker} {} {} ({} session files) - {note}",
            source.client,
            clean_terminal(&source.path.display().to_string()),
            source.session_files
        ));
    }
    if !enabled.is_empty() {
        output.push_str(&format!(
            "\nEnabled {} new source root(s); run `noesora sync` to import them.",
            enabled.len()
        ));
    }
    if dry_run {
        output.push_str("\nDry run: no sources were changed.");
    }
    output
}

fn format_tick(report: &crate::autosync::TickReport) -> String {
    let mut output = format!(
        "Imported {} sessions from configured sources.",
        report.imports.len()
    );
    if let Some(indexed) = report.indexed {
        output.push_str(&format!(
            "\nIndexed {} passage(s); {} pending.",
            indexed,
            report.remaining.unwrap_or(0)
        ));
    }
    if let Some(error) = &report.embedding_error {
        output.push_str("\nEmbedding failed: ");
        output.push_str(&clean_terminal(error));
    }
    if report.deferred_files > 0 {
        output.push_str(&deferred_sync_message(
            report.deferred_files,
            report.deferred_bytes,
        ));
    }
    for error in &report.errors {
        output.push_str("\nSource error: ");
        output.push_str(&clean_terminal(error));
    }
    output
}

fn format_store_status(status: &noesora_engine::StoreStatus) -> String {
    format!(
        "Store {}
{} sessions · {} messages · {} records
{} text chunks · {} embedded · {} pending embeddings",
        clean_terminal(&status.root.display().to_string()),
        status.sessions,
        status.messages,
        status.records,
        status.chunks,
        status.embedded_chunks,
        status.pending_embeddings,
    )
}

fn format_import(report: &noesora_engine::ImportReport) -> String {
    format!(
        "{} session {} · {} · {} messages · {} chunks{}
Snapshot: {}",
        report.client,
        clean_terminal(&report.session_id),
        clean_terminal(&report.project),
        report.messages,
        report.chunks,
        if report.duplicate {
            " (duplicate; already imported)"
        } else {
            ""
        },
        clean_terminal(&report.snapshot.display().to_string()),
    )
}

fn format_sessions(sessions: &[noesora_engine::SessionSummary], offset: usize) -> String {
    if sessions.is_empty() {
        return "No imported sessions on this page.".to_owned();
    }
    use std::fmt::Write as _;
    let mut output = String::new();
    for (index, session) in sessions.iter().enumerate() {
        if index != 0 {
            output.push('\n');
        }
        let _ = write!(
            output,
            "{}. {}  [{} · {}] {} · {} messages · {}",
            offset + index + 1,
            clean_terminal(&session.id),
            clean_terminal(&session.project),
            session.client.map(|c| c.as_str()).unwrap_or("unknown"),
            clean_terminal(&session.title),
            session.messages,
            clean_terminal(session.updated_at.as_deref().unwrap_or("-")),
        );
    }
    output
}

fn format_transcript(page: &noesora_engine::TranscriptPage) -> String {
    let mut output = format!(
        "Raw session {} · project {} · source {}
Snapshot: {}
Messages {}–{} of {}
",
        clean_terminal(&page.session.id),
        clean_terminal(&page.session.project),
        page.session.client.map(|c| c.as_str()).unwrap_or("unknown"),
        clean_terminal(&page.session.snapshot),
        page.offset.saturating_add(1),
        page.offset.saturating_add(page.messages.len()),
        page.total,
    );
    for message in &page.messages {
        let stamp = message.timestamp.as_deref().unwrap_or("-");
        output.push_str(&format!(
            "
[{} · {} · {}] {}
{}
",
            clean_terminal(&message.role),
            clean_terminal(&message.kind),
            clean_terminal(stamp),
            clean_terminal(&message.id),
            clean_terminal(&message.text),
        ));
    }
    output
}

fn format_records(records: &[noesora_engine::RecordSummary]) -> String {
    if records.is_empty() {
        return "No records stored.".to_owned();
    }
    records
        .iter()
        .map(|record| {
            format!(
                "{} [{}] {} \u{00b7} rev {} \u{00b7} {} \u{00b7} {}",
                clean_terminal(&record.id),
                record.kind,
                record.status,
                record.revision,
                clean_terminal(&record.project),
                clean_terminal(&record.title),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_sources(sources: &[noesora_engine::SourceConfig]) -> String {
    if sources.is_empty() {
        return "No source roots configured.".to_owned();
    }
    sources
        .iter()
        .map(|source| {
            format!(
                "{} [{}] {} · {}",
                clean_terminal(&source.id),
                source.client,
                clean_terminal(&source.path.display().to_string()),
                if source.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
            )
        })
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

fn format_sync(report: &noesora_engine::SyncReport) -> String {
    let mut output = format!(
        "Imported {} sessions from configured sources.",
        report.imports.len()
    );
    if report.deferred_files > 0 {
        output.push_str(&deferred_sync_message(
            report.deferred_files,
            report.deferred_bytes,
        ));
    }
    for error in &report.errors {
        output.push_str(
            "
Source error: ",
        );
        output.push_str(&clean_terminal(error));
    }
    output
}

fn deferred_sync_message(files: usize, bytes: u64) -> String {
    format!("\nDeferred {files} changed file(s) ({bytes} bytes) due to sync limits. Run sync again for the remaining files; files over 4 MiB must be imported explicitly.")
}

fn format_model(model: &noesora_engine::ModelStatus) -> String {
    format!(
        "Model {} · {} · {} · {}",
        if model.installed {
            "installed"
        } else {
            "unavailable"
        },
        model.model_id,
        model.revision,
        clean_terminal(&model.path.display().to_string()),
    )
}

fn format_written_record(noun: &str, upserted: &noesora_engine::UpsertedRecord) -> String {
    if !upserted.updated {
        let label = match noun {
            "handoff" => "Handoff",
            _ => "Note",
        };
        format!(
            "{label} {} unchanged at {}",
            upserted.id,
            upserted.path.display()
        )
    } else if upserted.revision > 1 {
        format!(
            "Updated {noun} {} (revision {}) at {}",
            upserted.id,
            upserted.revision,
            upserted.path.display()
        )
    } else {
        format!(
            "Wrote {noun} {} at {}",
            upserted.id,
            upserted.path.display()
        )
    }
}

fn format_search(
    response: &noesora_engine::SearchResponse,
    statuses: &std::collections::HashMap<String, String>,
) -> String {
    if response.refused {
        return format!(
            "Refused: no evidence found ({})",
            response.reason.as_deref().unwrap_or("no_evidence")
        );
    }
    if response.hits.is_empty() {
        return "No evidence found.".to_owned();
    }
    response
        .hits
        .iter()
        .map(|hit| {
            let status = if matches!(hit.kind.as_str(), "note" | "handoff") {
                statuses
                    .get(&hit.id)
                    .map(|status| format!("Status: {}\n", clean_terminal(status)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            format!(
                "{} [{}] {} · {} · {}
ID: {}
Type: {}
{}Role: {}
Path: {}
Span: {}..{}
Hash: {}
Field: {}
{}",
                clean_terminal(&hit.title),
                clean_terminal(&hit.kind),
                clean_terminal(&hit.project),
                clean_terminal(hit.client.map(|c| c.as_str()).unwrap_or("unknown")),
                clean_terminal(&hit.session_id.as_deref().unwrap_or("approved record")),
                clean_terminal(&hit.id),
                clean_terminal(&hit.kind),
                status,
                clean_terminal(&hit.role),
                clean_terminal(&hit.path),
                hit.span[0],
                hit.span[1],
                clean_terminal(&hit.hash),
                clean_terminal(hit.field.as_deref().unwrap_or("-")),
                clean_terminal(&hit.text),
            )
        })
        .collect::<Vec<_>>()
        .join(
            "

---

",
        )
}

pub(crate) fn clean_terminal(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\n' | '\t' => ch,
            ch if ch.is_control() => '�',
            ch => ch,
        })
        .collect()
}

fn emit(json_output: bool, payload: Value, text: String) {
    if json_output {
        println!("{payload}");
    } else {
        println!("{}", clean_terminal(&text));
    }
}

fn clap_error(err: clap::Error) -> ExitCode {
    let json_output = std::env::args_os().skip(1).any(|arg| arg == "--json");
    if json_output && err.exit_code() != 0 {
        return fail(true, err);
    }
    let code = err.exit_code();
    let mut message = clean_terminal(&err.to_string());
    if !message.ends_with('\n') {
        message.push('\n');
    }
    if code != 0 {
        let _ = io::stderr().write_all(message.as_bytes());
    } else {
        let _ = io::stdout().write_all(message.as_bytes());
    }
    ExitCode::from(code as u8)
}

fn fail(json_output: bool, err: impl std::fmt::Display) -> ExitCode {
    if json_output {
        let payload = Fail {
            ok: false,
            error: err.to_string(),
        };
        println!(
            "{}",
            serde_json::to_string(&payload).expect("JSON failure payload")
        );
    } else {
        let message = clean_terminal(&err.to_string());
        let _ = writeln!(io::stderr(), "noesora: {message}");
    }
    ExitCode::from(2)
}

fn fail_search(json_output: bool, err: noesora_engine::SearchError) -> ExitCode {
    if json_output {
        let code = err.code();
        let payload = json!({
            "ok": false,
            "code": code,
            "error": err.to_string(),
        });
        println!("{payload}");
        ExitCode::from(2)
    } else {
        fail(false, err)
    }
}
