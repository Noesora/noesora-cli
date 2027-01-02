<div align="center">

<img src="assets/noesora-mark.svg" width="88" alt="Noesora" />

# Noesora CLI

**Local-first memory for your terminal and coding agents, with cited search.**

[![Public source checks](https://github.com/Noesora/noesora-cli/actions/workflows/cli.yml/badge.svg)](https://github.com/Noesora/noesora-cli/actions/workflows/cli.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-2d4938.svg)](LICENSE)
[![Status: beta](https://img.shields.io/badge/status-beta-625c4f.svg)](#install)

[noesora.xyz](https://noesora.xyz) · [app.noesora.xyz](https://app.noesora.xyz)

[Install](#install) · [Product Tour](#product-tour) · [Architecture](#architecture) · [Quick Start](#quick-start) · [MCP & Skills](#mcp--skills) · [Cloud Sync](#cloud-sync) · [Commands](#commands) · [Security](#security)

</div>

---

## Install

Paste this into your coding agent:

```bash
curl -fsSL https://noesora.xyz/setup.md
```

The setup guide installs the CLI, the agent skill, and the MCP server, then offers to connect Noesora Cloud (free tier, 100 MiB) as the default setup step. You can sign in or create an account with Google, GitHub, or Apple.

Prebuilt CLI binaries are in beta for macOS (Apple Silicon and Intel), Linux x86_64, and Windows x86_64, published to the [latest GitHub release](https://github.com/Noesora/noesora-cli/releases/latest). On any other platform, use remote MCP. To build from source instead, see [Development](#development).

For per-tool MCP configuration snippets and the full command surface, see [`docs/agent-guide.md`](docs/agent-guide.md).

![Noesora Cloud Mesh connecting three demo projects, with a source excerpt and relationships open in the node inspector](assets/screenshot-mesh.png)

*Mesh connects projects, sessions, and documents. Select a node to see where it came from and what it links to.*

## Product Tour

The screenshots use synthetic demo data.

### CLI: cite, check, diagnose

![Terminal showing a local search hit with a path, byte span, and digest, followed by cloud status and doctor output](assets/screenshot-cli.png)

Search local notes with citations, inspect staged changes with `noesora cloud status`, and check local index health with `noesora doctor`.

### Kanban: review agent work

![Kanban board with tasks across Open, In progress, Waiting for human, Blocked, and Done](assets/screenshot-kanban.png)

Move tasks across the board and see which agent is assigned. Work that needs approval appears in **Waiting for human**.

### Cloud KB: notes and portable skills

![Cloud KB showing a release-checklist SKILL.md next to project notes, with its SHA-256 digest in Document details](assets/screenshot-kb-skills.png)

Open a Markdown runbook or a portable `SKILL.md` alongside related notes. Document details show the SHA-256 digest of the saved revision.

### Settings: access and audit

![Settings showing sync status, registered devices and agents with Revoke buttons, OAuth permissions, and recent audit events](assets/screenshot-settings.png)

See connected agents and devices, revoke an agent immediately, or reduce and disconnect an OAuth grant. The audit log shows recent agent, KB, and skill activity.

## Architecture

The CLI, local MCP server, and terminal browser share one offline-first store for notes, handoffs, and imported session history. Your current working directory never selects a vault or database. Files are canonical; the search index is rebuildable.

```mermaid
flowchart LR
    agents["Coding agents / local MCP"] <--> local
    terminal["Terminal / CLI"] <--> local
    tui["noesora tui"] <--> local
    local["Local offline-first store<br/>Canonical Markdown + session history<br/>SQLite WAL / FTS5<br/>Optional local embeddings"]
    local --> staged["Staged one-way background sync<br/>noesora cloud sync / autosync"]
    staged --> cloud["Noesora Cloud<br/>MongoDB Atlas Vector Search<br/>Mesh graph + Kanban board<br/>Cloud KB + portable SKILL.md<br/>Granular OAuth MCP grants"]
    cloud --- mcp["Hosted MCP bridge<br/>https://mcp.noesora.xyz/v1"]
```

Search retrieves and cites original sources, not generated answers. Cloud sync keeps the same memory available across devices after you connect; local commands, search, and imports keep working offline.

## Highlights

| | |
|---|---|
| **Cited local search** | Text search works out of the box. Optional semantic search runs offline once the pinned local model is installed. |
| **Source or refusal** | Every hit carries its source, span, and digest. No evidence means a clear refusal, not a guess. |
| **Session intake** | Explicit JSONL adapters for OMP, Claude Code, and Codex. Imports preserve the original files. |
| **MCP for any agent** | A local stdio MCP server, with a read-only managed mode for scoped access. |
| **Read-only SQL** | One `SELECT` or `WITH` statement, row-capped, for scriptable inspection. |
| **Terminal browser** | Browse sessions and run live cited search without leaving the terminal. |
| **Cloud sync (free tier, 100 MiB)** | One-way sync of notes, handoffs, and session history to your personal Cloud knowledge base. Everything stays local until you connect. Tokens stay in the OS keyring. |

## Quick Start

The store lives at `~/.noesora/store`. Set `NOESORA_HOME` to relocate it; the store then lives at `$NOESORA_HOME/store`.

```bash
noesora init
noesora setup
noesora context
noesora context --facts
noesora projects
noesora status
noesora note --title "Retry billing" Keep credits on the workspace.
noesora search "credits" --mode text
noesora query 'SELECT count(*) AS total FROM records'
noesora tui
```

Run `noesora setup` inside a project to detect installed coding tools, attach the project to Noesora memory, and write AGENTS.md guidance for coding agents. Pass `--project <P>` to override the detected project name; pass `--no-agents` to skip reading or modifying AGENTS.md while still creating or updating the project record (`agents_md.status = "skipped"`). Run `noesora context [--project <P>]` at session start to open project memory: it reports the project root-record status and lists up to 10 recent project records plus up to 10 shared cross-project records under project `shared`. Add `--facts` to read the read-only project fact view: the `Project <name>` profile note, current facts with revisions and files, superseded correction-chain history, and cited path / SHA-256 / indexed passage-span provenance. It reports unresolved supersedes parents or unavailable passage provenance explicitly and never writes records or extracts facts automatically.

The onboarding sequence is `noesora init`, then `noesora setup`, then configure `noesora mcp` in your agent; open each session with `noesora context`. After local setup, ask the user to connect Cloud sync on the free tier (100 MiB): run `noesora cloud connect`, show the printed verification URI and user code so the user can approve the grant in a browser, then run `noesora cloud autosync enable` to keep the same memory connected across devices.

In a source checkout, replace `noesora` with `cargo run --`.

Pass the global `--json` flag for machine-readable output. Success payloads include `"ok": true`. Errors print `{"ok": false, "error": "..."}` to stdout and exit with code `2`. Text-mode errors go to stderr.

### Progress output

Long-running commands write progress to stderr only, so stdout stays clean for pipes and `--json` payloads. The default is `auto`: progress and spinners appear only when stderr is a terminal. In non-TTY runs and during `noesora cloud autosync`, progress is silent. `--verbose` and `--progress always` expose stage lines (`--verbose` adds elapsed timings); `--progress never` silences all progress output (errors still print). Control the same behavior with the `NOESORA_PROGRESS` environment variable (`auto`, `always`, or `never`), which the `--progress` flag overrides; set `NOESORA_SPINNER=0` to keep stage lines but disable spinner animation.

Progress lines are redacted. They never include user codes, tokens, authorization headers, or URLs that carry a query string or userinfo.

## Local Search & Memory

### Shared knowledge

Cross-project conventions (for example Auth provider, Cloud provider, Git host) live under the canonical project tag `shared`; project-specific decisions stay under the project tag. Agents search across projects by default, check `shared` records before choosing shared technology, and when a reusable choice exists ask the user whether to reuse it for the new project and record the answer. `noesora context` lists recent `shared` records alongside the current project's records. `noesora context --facts` provides the cited project fact view, including superseded correction-chain history and explicit provenance gaps.

### Search and citations

Text is the default mode. Scope defaults to `conversation`; use `--scope tools` for tool messages or `--scope all` for both. All projects are searched unless `--project` narrows the search. The default limit is 10; `--limit` accepts 1 to 100. Each hit carries its source ID, type, title, project/client/session metadata, store-relative path, byte span, whole-file SHA-256, and quoted source text. A no-evidence result is an explicit refusal. When text mode finds nothing and the local model is installed, search falls back to semantic mode automatically; the refusal response carries a `hint` when that fallback was unavailable or also returned nothing.

Semantic search is optional:

```bash
noesora model install
noesora index
noesora search "where are credentials stored" --mode semantic
```

Text search and browsing keep working when the model is unavailable. In `--json` mode, search failures return a typed code (`MODEL_UNAVAILABLE` or `SEARCH_FAILED`) and exit `2`. A healthy no-match refusal stays a successful response.

## Session Intake & Autosync

Imports preserve the source file and store raw history. They do not promote conversations into approved records. Roots are never discovered from the working directory. `noesora init` does not discover transcript roots unless you pass `--discover`. With a custom `NOESORA_HOME`, `init --discover` only previews personal roots; explicitly add the roots intended for that store with `source add`. Running `source discover` explicitly scans the well-known session locations and enables native OMP, Claude Code, and Codex roots unless you pass `--dry-run`; Grok, OpenCode, and cursor-agent locations are only reported because the engine cannot parse their native formats yet. Disabled roots stay disabled across re-discovery.

```bash
noesora session import --client claude-code /path/to/session.jsonl
noesora source discover --dry-run   # preview which roots would be enabled
noesora source discover             # enable discovered native roots
noesora source add --client omp /path/to/session-root
noesora source list
noesora source enable <ID>
noesora source disable <ID>
noesora sync
noesora autosync status
```

To keep memory current without a manual sync, enable background autosync. On macOS each `NOESORA_HOME` gets its own LaunchAgent and log, and `autosync status` checks the installed configuration. Ticks import from enabled roots and build pending local embeddings (install the model with `noesora model install`); they skip the pass when local maintenance is busy. Sync and each tick process at most 20 changed files and 4 MiB total input, and report deferred work. Import any file over 4 MiB explicitly with `session import`. Local autosync never modifies coding tools' files or uploads anything.

```bash
noesora autosync enable | status | disable
noesora init                # enables autosync by default; --no-autosync opts out
noesora init --discover     # opt in to finding known transcript roots
```

If an older installation uses `~/Library/LaunchAgents/xyz.noesora.autosync.plist`, unload that legacy agent before enabling the new store-specific agent; the new CLI does not manage the shared legacy job.

## Repair & `noesora doctor`

`noesora doctor` inspects the SQLite index and WAL, abandoned index files, advisory locks, note integrity, and Cloud credentials and drift. Use `noesora doctor --offline` to skip the API checks. `noesora doctor --fix` quarantines corrupt notes without deleting them, rebuilds SQLite, and can restore missing canonical notes or handoffs from a connected Cloud backup. It can bring back locally deleted records but never overwrites an existing record. `noesora doctor --fix --offline` only repairs the local store.

Run `noesora repair` to recreate the derived index from canonical records and sessions. If a malformed or non-private note prevents opening the index, run `noesora repair --quarantine NOTE.md` using the filename reported under `records/notes/`. The CLI moves the file into a quarantine directory inside the private store and reports its new location so you can inspect and fix it without losing content.

## MCP & Skills

### Local owner mode

`noesora mcp` starts the owner connection against the global store. It exposes `search`, read-only `query`, durable `note`, `remember`, and `handoff` writes, and raw-history `session_list` and `session_read`. Both `note` and `remember` upsert by project and title; `handoff` takes a fixed schema. Per-tool MCP configuration snippets and the full command surface live in [`docs/agent-guide.md`](docs/agent-guide.md).

```json
{
  "mcpServers": {
    "noesora": { "command": "noesora", "args": ["mcp"] }
  }
}
```

### Local managed mode

Managed mode is read-only and requires exactly one explicit scope. It advertises only `search`, `session_list`, and `session_read`; `query`, `note`, `remember`, and `handoff` are omitted from discovery and rejected by method guards.

```bash
noesora mcp --managed --project /projects/harbor
noesora mcp --managed --all-projects
```

> Managed access is an MCP tool policy, not a native operating-system sandbox.

Stdout carries MCP protocol frames only. Diagnostics go to stderr.

### Cloud MCP and portable skills

`noesora cloud mcp` is a read-only stdio MCP server (`kb_search`, `kb_list_documents`, `kb_get_document`). Other agents can use the hosted Cloud MCP bridge at `https://mcp.noesora.xyz/v1`. It serves Cloud memory search and proposal tools (`kb_search`, `memory_search`, `memory_get_object`, `memory_list_proposals`, `memory_get_proposal`, `memory_submit_proposal`) and the `connect`/`connect_status` device grant; local record writes stay on `noesora mcp`. Granular OAuth grants use a separate resource from the `/v1` device-session endpoint and can be reduced or disconnected in Cloud Settings.

Portable skills are Markdown files named `SKILL.md`. The setup guide installs the Noesora skill alongside the CLI and MCP configuration. See the [local skill](skills/noesora/SKILL.md) and [Cloud skill](skills/noesora-cloud/SKILL.md) for the agent retrieval workflow. Cloud KB exposes SHA-256 digests for saved Markdown, including skill documents.

## Cloud Sync

Cloud signup at [app.noesora.xyz](https://app.noesora.xyz) is open, and no invite is needed.

Cloud sync is the default setup step on the free tier (100 MiB). Nothing is uploaded, including session history, until you run `noesora cloud connect` and approve the grant in a browser; `noesora cloud connect` then runs the initial one-way sync. Local memory commands, local MCP, and session imports do not upload anything. `noesora model install` downloads the pinned embedding model from Hugging Face and sends no user data.

```bash
noesora cloud connect      # OAuth device grant; tokens go to the OS keyring
noesora cloud status
noesora cloud sync         # one-way: sends notes/handoffs and brain nodes; never pulls or deletes
noesora cloud sync --full  # force a full resend of every record, node, and edge
noesora cloud logout
```

`cloud sync` is idempotent. It sends local `note` and `handoff` records as Cloud KB documents, each carrying the record's local `project` tag, then sessions, messages, and passages as Brain nodes and structural edges. Local ledgers record what has already been sent, so repeat runs skip unchanged records, nodes, and edges. If another sync is already running, an overlapping sync skips its work and exits with status 0. `--full` forces a full resend. No local embedding vectors are uploaded. On macOS, Cloud autosync uses a per-user LaunchAgent that stores no credentials:

```bash
noesora cloud autosync enable | status | disable
```

`noesora cloud status` and `noesora doctor` show staged note and handoff counts. Local edits don't wait for Cloud. Added and modified records are picked up by the next sync; local deletions are reported against the last sync and aren't propagated to Cloud.

Search stays local by default, including `noesora search <Q> --mode semantic`. Add `--cloud-fallback` to an unfiltered semantic search to allow sending the query to your connected personal Cloud KB if local embeddings are missing or incomplete. If Cloud is unavailable, has no evidence, or returns invalid citations, the command tries local text search. Use `--offline` to request a local text fallback instead.

`noesora app` controls the personal Cloud app (`open`, `status`, `list`, `get`, `search`, `create`, `billing`, `mcp`).

## Terminal browser

`noesora tui` opens the global session browser. It browses raw sessions, canonical records, and the Projects view, and runs live cited search.

| Key | Action |
|---|---|
| Up / Down | Move through sessions or scroll details |
| Enter | Open a session, open a record beside the session, or run a search |
| Tab | Change focus |
| PageUp / PageDown | Page sessions or transcripts |
| Left / Right | Select messages in a transcript |
| `x` | Expand or collapse a tool message |
| `/` then `m` | Search; switch text and semantic |
| `R` | Open Records from Sessions or Search; return to Sessions |
| `P` | Open the Projects view; Enter on a project filters Records by it |
| `f` | Edit the exact project filter on Records |
| `r` | Refresh the session list |
| `q` / Esc / Ctrl-C | Quit (in search input, `q` is query text) |

The browser is read-only. It does not import, sync, or edit records.

## Commands

| Command | Purpose |
|---|---|
| `noesora init` | Initialize the user-global store and enable background autosync (`--no-autosync` opts out). Transcript discovery requires `--discover`. |
| `noesora setup [--project <P>] [--no-agents]` | Detect installed coding tools, attach the current project to memory, and maintain the managed Noesora block in AGENTS.md. `--no-agents` skips reading/modifying AGENTS.md while still creating the project record (`agents_md.status = "skipped"`). |
| `noesora context [--project <P>] [--facts] [--json]` | Read-only project-open view: root-record status, up to 10 recent project records, and up to 10 shared cross-project records under project `shared`. With `--facts`, shows the `Project <name>` profile note, current facts, superseded correction chains, and cited path/SHA-256/indexed passage-span provenance with explicit unresolved notes. |
| `noesora projects [--json]` | List projects with record/session counts, root-record status, and last activity. |
| `noesora status` | Show store and index status. |
| `noesora note --title <T> <BODY>` | Write a durable approved note, upserted by project and title. |
| `noesora search <Q> [--mode text\|semantic] [--scope conversation\|tools\|all]` | Cited local search. |
| `noesora query '<SQL>'` | One read-only `SELECT`/`WITH`, row-capped. |
| `noesora session import --client <omp\|claude-code\|codex> <FILE>` | Import one raw session JSONL file. |
| `noesora source add --client <C> <ROOT>` / `source list` / `source discover [--dry-run]` / `source enable <ID>` / `source disable <ID>` / `sync` | Manage enabled roots, auto-detect known coding-tool session directories, and run a one-shot import. |
| `noesora autosync enable [--interval <S>]` / `autosync status` / `autosync disable` / `autosync tick` | Background autosync: periodically import enabled roots and build embeddings. |
| `noesora records ls [--project <P>]` | List approved records in the store. |
| `noesora import-vault <DIR>` | Import existing Markdown records without modifying originals. |
| `noesora model status` / `model install` / `index` | Manage the local embedding model and pending vectors. |
| `noesora mcp [--managed --project <P> \| --managed --all-projects]` | Serve the local MCP server. |
| `noesora tui` | Open the terminal browser. |
| `noesora cloud ...` / `noesora app ...` | Cloud sync and Cloud app commands. |
| `noesora doctor [--fix] [--offline] [--json]` | Diagnose the local index, corrupt notes, Cloud readiness, staged changes, and autosync. |

## Security

- **Local by default.** Local search, session imports, local MCP, and local autosync do not upload data. Cloud sync requires browser approval, and `noesora search` sends a semantic query to Cloud only when you opt in with `--cloud-fallback`.
- **Citations, not generated answers.** The engine does not call an LLM. Each search hit provides a source path, byte span, and SHA-256 digest; saved Cloud Markdown and portable skills also have SHA-256 digests.
- **Scoped access and protected credentials.** Cloud OAuth access and refresh tokens stay in the OS keyring, not in files, environment variables, or logs. Local managed MCP is read-only and explicitly scoped. Cloud Settings lets you revoke registered agents and review or reduce granular OAuth permissions.

Report vulnerabilities privately. See [SECURITY.md](SECURITY.md). Do not post exploit details in public issues.

## Development

Source builds need the private sibling `../noesora-engine`. Isolated checks can use [`scripts/smoke.mjs`](scripts/smoke.mjs).

```bash
cargo fmt
cargo check
cargo test
```

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

Releases are automated by `.github/workflows/release.yml`, which runs on every push to `main`. If a GitHub release for the `Cargo.toml` version already exists, the run exits without publishing. Otherwise it checks out the pinned private engine using the `NOESORA_ENGINE_TOKEN` secret, runs the checks, builds the matrix targets (macOS Apple Silicon, macOS Intel, Linux x86_64, Windows x86_64), publishes all four assets plus a combined `SHA256SUMS` checksum file, and publishes `v<version>`. Installation links point at `/releases/latest/download`.
