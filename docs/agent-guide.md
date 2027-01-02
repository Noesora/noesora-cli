# Agent guide: connect noesora to coding tools and Noesora Cloud

This guide covers installation, MCP wiring for every supported coding tool, the
local and Cloud connect flows, and the real CLI command surface. For the
retrieval contract (cited evidence or `no_evidence`) see
[`skills/noesora/SKILL.md`](../skills/noesora/SKILL.md) and
[`skills/noesora-cloud/SKILL.md`](../skills/noesora-cloud/SKILL.md).

## Install

Use the setup guide:

```bash
curl -fsSL https://noesora.xyz/setup.md
```

The guide installs the prebuilt CLI on macOS (Apple Silicon and Intel), Linux
x86_64, and Windows x86_64, installs the skill, wires MCP, and asks the user
before connecting Noesora Cloud. On unsupported platforms, use the remote Cloud
MCP server at `https://mcp.noesora.xyz/v1`.

Source build (requires the private sibling engine):

```bash
git clone https://github.com/Noesora/noesora-cli.git
cd noesora-cli
# Clone the private sibling engine at ../noesora-engine, checked out to the
# commit pinned in .github/engine-revision.
cargo build --release --locked
# Binary: target/release/noesora
# Optional: cargo install --path .
```

Verify the binary and store:

```bash
noesora --version
noesora init              # creates ~/.noesora/store and enables local autosync
noesora init --discover   # opt in to transcript discovery; preview only with a custom NOESORA_HOME
noesora init --no-autosync  # skip the background LaunchAgent
noesora setup             # attach this project to memory and write AGENTS.md guidance
noesora context           # read-only project memory: root status, recent project and shared records
noesora context --facts     # read-only project fact view: profile, current facts, superseded chains, provenance
noesora projects          # list known projects with record/session counts and root-record status
noesora status
```

`noesora setup` detects Claude Code, Codex, OpenCode, OMP, and Cursor from home config directories and PATH, creates or updates the `Project <name>` note, and maintains the managed `<!-- noesora:start -->` block in AGENTS.md. Pass `--no-agents` to skip reading or modifying AGENTS.md entirely while still creating or updating the project record; JSON reports `agents_md.status = "skipped"` and text output prints `(skipped)`. It does not edit MCP config files.

The onboarding sequence is `noesora init` -> `noesora setup` (or `noesora setup --no-agents` to leave AGENTS.md untouched) -> configure `noesora mcp` in your coding tool -> open sessions with `noesora context`. `noesora projects` lists known projects with record/session counts and root-record status. Run `noesora context --facts` for the cited project fact view (profile note, current facts, superseded correction chains, and path/SHA-256/indexed passage-span provenance with explicit unresolved notes).

Set `NOESORA_HOME` to relocate the store (`$NOESORA_HOME/store`). The working
directory never selects a vault or database. Every command accepts the global
`--json` flag; errors exit `2` with one JSON object `{"ok": false, "error": "..."}`
on stdout in `--json` mode. Global output controls also include `--verbose` and `--progress auto|always|never` (env `NOESORA_PROGRESS`); progress is stderr-only and `NOESORA_SPINNER=0` disables the TTY spinner.

## Project-open protocol and shared knowledge

At the start of every coding session, before coding:

1. Run `noesora context` (optionally `--project <P>` or `--json`) or the MCP `search` tool. `context` resolves the project from `--project` or the git/current directory, reports whether the `Project <name>` root record exists, and lists up to 10 recent project records plus up to 10 shared records from project `shared`. It is read-only. With `--facts`, `context` instead returns the read-only project fact view: the `Project <name>` profile note, current facts with revisions and files, superseded correction-chain history, and cited path/SHA-256/indexed passage-span provenance; unresolved supersedes parents or unavailable passages are reported explicitly and nothing is written or extracted.
2. If the project has no root record, run `noesora setup` (use `--no-agents` to avoid reading or modifying AGENTS.md) to create the canonical project tag and root record.
3. Read the project records and the shared decisions under project `shared` before choosing technology. Agents search across projects by default; check `shared` before picking shared technology.
4. Store cross-project conventions (for example Auth provider, Cloud provider, Git host) under the canonical project tag `shared`. Project-specific decisions stay under the project's canonical tag.
5. When a reusable shared choice exists, ask the user whether to reuse it for the new project and record the answer (for example with `noesora remember --project shared` or a project note). Never invent a new project tag or fork the canonical one.

## Local MCP server per tool

All local tools use the same stdio server: `noesora mcp` (or
`cargo run -- mcp` from a source checkout).

### OMP

Config file: `~/.omp/agent/mcp.json` (global) or `.mcp.json` in the project
root (project-scoped).

```json
{
  "mcpServers": {
    "noesora": { "command": "noesora", "args": ["mcp"] }
  }
}
```

### Claude Code

Project config: `.mcp.json` in the project root. User config lives in
`~/.claude.json`, or register it with the CLI:

```bash
claude mcp add noesora -- noesora mcp
```

```json
{
  "mcpServers": {
    "noesora": { "command": "noesora", "args": ["mcp"] }
  }
}
```

### Codex

Config file: `~/.codex/config.toml`.

```toml
[mcp_servers.noesora]
command = "noesora"
args = ["mcp"]
```

### OpenCode

Config file: `~/.config/opencode/opencode.json` or project `opencode.json`.
Configure the server under `mcp.servers.noesora`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "noesora": { "type": "local", "command": ["noesora", "mcp"] }
    }
  }
}
```

### Cursor

Config file: `.cursor/mcp.json` (project) or `~/.cursor/mcp.json` (global).

```json
{
  "mcpServers": {
    "noesora": { "command": "noesora", "args": ["mcp"] }
  }
}
```

### Managed (read-only) MCP

Managed mode is an MCP tool policy, not an OS sandbox. It requires exactly one
scope and exposes only `search`, `session_list`, and `session_read`:

```bash
noesora mcp --managed --project /projects/harbor
noesora mcp --managed --all-projects
```

Add `--managed`, `--project <P>` (or `--all-projects`) to the tool's `args`
array. Managed connections reject `query`, `note`, `remember`, and `handoff`.

Stdout carries MCP protocol frames only; diagnostics go to stderr.

## Owner MCP tools

Owner mode (`noesora mcp`) exposes eight tools:

| Tool | Purpose |
| --- | --- |
| `search` | Cited recall over notes, handoffs, and imported sessions. |
| `query` | One read-only, row-capped `SELECT`/`WITH`. |
| `note` | Durable approved note; upserts in place by project + title. |
| `remember` | Durable decision upserted by identity (project + title); identical payloads are a dedup no-op. |
| `record_get` | Read the current record for identity project + note + normalized title; returns id, kind, title, project, status, revision, updated_at, path, and body when available, or a structured error if not found. |
| `handoff` | Durable handoff record with fixed sections. |
| `session_list` | Browse imported raw sessions. |
| `session_read` | Read one raw transcript page. |

`handoff` schema: `title` is required. `goal`, `outcome`, `files`,
`dead_ends` (also accepted as `deadEnds`), `next`, `status` (`open` / `done` /
`blocked`, default `done`), and `project` are optional. Empty sections are
stored as `None`. `note` and `remember` default `status` to `open` and
`project` to `local`; writing the same project + title updates the record in
place with a bumped revision, and replaying an identical payload returns
`updated: false`.

Search hits carry `id`, `type`, `title`, `project`, `client`, `session_id`,
`role`, `path`, `span`, `hash`, and `text`. Cite path, span, and quoted text.
A refusal (`refused: true`, `reason: "no_evidence"`) means say no evidence was
found; never invent a citation. Text-mode search falls back to semantic
retrieval on zero hits when the local model is installed, and a refusal
carries a hint (for example to install the model or retry `--mode semantic`).
Hits for notes and handoffs also carry `status` (`open` / `done` / `blocked`)
in CLI `--json` payloads and MCP structured content; CLI text output prints a
`Status: <s>` line for those hits.

## Automation hooks (KB on push)

Autosync (the macOS LaunchAgent) imports raw sessions only; curated records
need a hook. The hook-callable surface is the CLI `noesora remember` and
`noesora handoff`; agents in a session can use the MCP `remember` and
`handoff` tools. `noesora records --project P` works without `ls`
(equivalent to `noesora records ls --project P`). The MCP `query` tool
already returns structured content (`columns`, `rows`, `truncated`);
there is no `--json` flag for MCP tools.

### Repo rule template (AGENTS.md / CLAUDE.md)

Copy this into the repo's agent instructions:

```markdown
## Noesora memory
- On session start, before coding, run `noesora context --project <project>` (or MCP `search`) and check shared decisions under project `shared`. Use `noesora context --facts` when you need the cited project profile, current facts, superseded chain history, and provenance gaps.
- If the project has no root record, run `noesora setup` (use `--no-agents` to skip editing AGENTS.md).
- Store reusable cross-project conventions under project `shared`; when one exists, ask the user whether to reuse it and record the answer.
- On handoff or before push, upsert canonical notes with `noesora remember --title "Status" --project <project> "<body>" --json` (or MCP `remember`) and write the handoff with `noesora handoff --title "Handoff" --project <project> --goal "..." --outcome "..." --next "..." --json` (or MCP `handoff`).
- Reuse the same canonical titles (`Status`, `Handoff`, `Decisions`) for every update; never edit a title to rename it — renaming creates a new record.
- Use one canonical project tag per repo; check existing tags with `noesora records ls --json` or `noesora query 'SELECT DISTINCT project FROM records'`.
```

### Fail-silent pre-push hook

The executable template lives at [`docs/hooks/pre-push`](hooks/pre-push). It:

- reads the project tag from `NOESORA_KB_PROJECT`, otherwise the git remote or
  repo basename lowercased (falling back to `local`);
- upserts one `Status` note via `noesora remember --title "Status" --project "$P" ... --json`
  and a `Handoff` via `noesora handoff --title "Handoff" --project "$P" ... --json`
  with a short body from `git log -1`;
- never fails the push (`|| true`, always exits 0) and skips quietly when
  `noesora` is not on PATH.

Install it in a repo:

```bash
cp docs/hooks/pre-push .git/hooks/pre-push && chmod +x .git/hooks/pre-push
```

The hook is fail-silent by design: a missing CLI, store, or network never
blocks a push. Run `noesora records --project <project>` afterwards to confirm
the upsert landed.

## Connecting Noesora Cloud

Cloud sync is the default setup path on the free tier (100 MiB). Local commands and local MCP stay offline without it.

In plain terms: connecting copies data off your machine. Nothing is sent to
Noesora Cloud until you run `noesora cloud connect` (or an app-level connect)
and approve it in a browser; after that, the Cloud commands below, the hosted
MCP endpoint, and Cloud autosync read and write records in your Noesora Cloud
account over the network. When connected, Cloud sync also uploads your local
notes, handoffs, and session history (sessions, messages, and passages) as
brain nodes. Sync from CLI to Cloud is one-way and only updates existing Cloud
docs — the CLI never deletes anything in Cloud. Local notes,
search, and MCP keep working from `~/.noesora/store` while you are offline or
after `noesora cloud logout`.

### Terminal device grant

```bash
noesora cloud connect
```

This prints a verification link and user code, waits for browser approval,
stores access and refresh tokens in the OS keyring, and runs an initial
one-way sync. Tokens are never written to files or environment variables.

The link opens the Clerk verification page, where users can sign in or create
an account with Google, GitHub, or Apple. Sign-up is available on the free tier
(100 MiB). If the page asks for the code manually, it must be entered without
the hyphen; the complete link fills it in.

```bash
noesora cloud status
noesora cloud sync [--full]
noesora cloud autosync status|enable|disable   # macOS LaunchAgent, cloud sync every 60s
noesora cloud logout
```

Agent handoff for Cloud: ask the user to connect Cloud sync (free tier, 100 MiB), then run `noesora cloud connect`, show the printed verification URI and user code, and wait for the user to approve it in the browser, then run `noesora cloud autosync enable`. Give `https://mcp.noesora.xyz/v1` as the remote Cloud MCP endpoint for other agents. That endpoint serves Cloud memory search and proposal tools (`kb_search`, `memory_search`, `memory_get_object`, `memory_list_proposals`, `memory_get_proposal`, `memory_submit_proposal`) plus the `connect`/`connect_status` device grant; it does not write approved local records. Local record writes stay on `noesora mcp`.

### Remote hosted MCP

Endpoint: `https://mcp.noesora.xyz/v1` (streamable HTTP). Use this branded
subdomain only, never a raw platform URL. For example in a tool that accepts
remote MCP servers:

```json
{
  "mcpServers": {
    "noesora": {
      "type": "http",
      "url": "https://mcp.noesora.xyz/v1"
    }
  }
}
```

The bridge serves Cloud memory/tooling (`kb_search`, `memory_search`,
`memory_get_object`, `memory_list_proposals`, `memory_get_proposal`,
`memory_submit_proposal`) and, for session-mode connections, the two-step
`connect` / `connect_status` device grant.

### Agent-driven device grant (local or remote)

1. Call `connect`. It returns `status: "authorization_required"` with
   `verification_uri`, `verification_uri_complete`, `user_code`, `interval`,
   and `expires_in`.
2. Show the user the verification link and code exactly as returned; the link
   opens the Clerk verification page, where users can sign in or create an
   account with Google, GitHub, or Apple (sign-up is available on the free
   tier, 100 MiB). If the page asks for the code manually, it must be entered
   without the hyphen. Never invent a code, and never claim authorization
   happened before `connect_status` reports `connected`.
3. After the user authorizes, call `connect_status` (optionally
   `{"wait_seconds": 30}`, maximum `600`; default `0` checks once). Pending
   returns `authorization_pending` with `retry_after_seconds`; success returns
   `connected` and enables the Cloud KB tools.

`noesora cloud mcp` is the local read-only Cloud MCP server that carries this
flow (`kb_search`, `kb_list_documents`, `kb_get_document`, read-only
`brain_status`, read-only `brain_graph`, `connect`, `connect_status`).
`brain_graph` accepts optional `limit` (1-400), `kind` (`session`, `message`,
`passage`, `document`, `chunk`), `session_id`, `focus`, `semantic`
(`true`/`false`), and `project`; `project` filters the already-fetched nodes
client-side. `noesora app mcp` adds `kb_create_document` (create-only),
read-only `billing_overview`, `feedback_submit`, and `feedback_list`.
`feedback_submit` requires `kind` (`feedback`, `ticket`, or `dispute`),
`category`, `summary`, `details`, and explicit boolean consent fields
`consent_share_identity` and `consent_share_context`; omitting either consent
field is a validation error. The agent must obtain explicit user consent
before setting either consent field to true.

## Progress output

Progress output is written to stderr only; stdout carries command results,
including `--json` payloads. Progress stages are `auth`, `device-wait`,
`initial-sync`, `records`, `brain`, `sync`, `index`, and `autosync`. Retries are
reported, including `slow_down` waits and refreshed records. The default
`--progress auto` stays quiet on non-TTY streams and for `autosync`, and shows
the TTY spinner on interactive terminals; `NOESORA_SPINNER=0` disables the TTY
spinner. `--verbose` adds stage timings. `--progress always` emits plain
progress lines even on non-TTY streams, and `--progress never` silences progress
output entirely. Progress lines never include tokens, user codes, headers, or URLs
containing a query string or userinfo. Agents should depend on
stdout only and may pass `--progress never`.

## Real command list

Local commands (offline):

```text
noesora [--json] [--verbose] [--progress auto|always|never] <command>
noesora --version
noesora init [--no-autosync]
noesora status
noesora setup [--project <P>] [--no-agents]
noesora context [--project <P>] [--facts]
noesora projects [--json]
noesora note --title <T> [--status open|done|blocked] [--file <PATH>]... [--project <P>] [BODY]...
noesora remember --title <T> [--status open|done|blocked] [--file <PATH>]... [--project <P>] [BODY]...
noesora handoff --title <T> [--goal <S>] [--outcome <S>] [--file <PATH>]... [--dead-end <S>]... [--next <S>]... [--status done|open|blocked] [--project <P>]
noesora records [ls] [--project <P>]
noesora search <QUERY> [--mode text|semantic] [--project <P>]
  [--client omp|claude-code|codex|grok|opencode|cursor-agent]
  [--scope conversation|tools|all] [--limit 1-100]
noesora query <SQL>
noesora session import --client omp|claude-code|codex <FILE>
noesora session list [--project <P>] [--offset <N>] [--limit <N>]
noesora session show <ID> [--offset <N>] [--limit <N>]
noesora source add --client omp|claude-code|codex <ROOT>
noesora source list
noesora source discover [--dry-run]
noesora source enable <ID>
noesora source disable <ID>
noesora sync
noesora autosync enable [--interval <SECONDS>]
noesora autosync status
noesora autosync disable
noesora autosync tick
noesora model install
noesora model status
noesora index
noesora rebuild
noesora import-vault <DIR>
noesora mcp [--managed --project <P> | --managed --all-projects]
noesora tui
```

Cloud and app commands (network only for these):

```text
noesora cloud connect [--api-origin <URL>]
noesora cloud status
noesora cloud sync [--full]
noesora cloud autosync enable
noesora cloud autosync status
noesora cloud autosync disable
noesora cloud logout
noesora cloud mcp
noesora app open [--print]
noesora app status
noesora app list [--offset <N>] [--limit <N>] [--project <P>]
noesora app get <DOC_ID>
noesora app search <QUERY> [--mode hybrid|text|semantic]
noesora app create --title <T> [--file <PATH> | --stdin | BODY...]
noesora app billing
noesora app mcp
noesora brain status
noesora brain graph [--limit <1-400>] [--kind session|message|passage|document|chunk]
  [--session-id <ID>] [--focus <NODE_ID>] [--semantic [true|false]] [--project <P>]
noesora brain node <NODE_ID>
noesora feedback submit <feedback|ticket|dispute> --category <CAT> --summary <SUM>
  [DETAILS... | --body <TEXT> | --file <PATH> | --stdin]
  [--consent-share-identity] [--consent-share-context]
  [--reference-sha256 <sha256:...> --span-start <N> --span-end <N>]
noesora feedback list```

Notes:

- `search --mode hybrid` does not exist for local search. Hybrid (`hybrid`
  default, plus `text` and `semantic`) exists only on Cloud KB search
  (`noesora app search` / `kb_search`).
- `noesora app list` returns `total` (all matching documents) and
  `next_offset`; `--project` filters server-side.
- Local `note`, CLI `remember`, CLI `handoff`, and the MCP `note`/`remember`/
  `handoff` tools all upsert by identity (project + title); reusing a canonical
  title updates the record in place. `records` is a shorthand for `records ls`.
  MCP `record_get` reads a record back by identity project + note + normalized
  title, the MCP `query` tool returns structured content (`columns`, `rows`,
  `truncated`), and search hits for notes and handoffs carry `status`.
- `source discover` is read-only discovery of known coding-tool session roots;
  it enables native roots (OMP, Claude Code, Codex) and never re-enables
  disabled roots. `sync` imports only enabled roots.
- Cloud sync updates existing Cloud docs in place (create-first; on 409 it
  fetches the revision and sends a document-update with base_revision); there
  is no delete from the CLI. Each synced document carries the local record's
  `project` tag when valid.
- The `noesora brain` commands are read-only Cloud Brain inspection: `status`
  returns counts, edge count, last sync time, and vector index state; `graph`
  returns nodes and edges; `node` returns one node by ID. `--project` on
  `brain graph` filters the fetched nodes client-side, not on the server.
  `brain node` exists in the CLI only; the local Cloud MCP exposes
  `brain_status` and `brain_graph`.
- `feedback submit` consent flags default to false. Set
  `--consent-share-identity` only with explicit user consent to store the Cloud
  identity with the ticket, and `--consent-share-context` only with explicit
  user consent to store details and any cited reference. Never set either
  without explicit user consent. Details may be empty and accept at most one of
  `DETAILS...`, `--body`, `--file`, or `--stdin`; the reference flags must be
  passed together and validate `sha256:<64 lowercase hex>` with
  `span_end >= span_start`. `feedback list` returns your own tickets; anonymous
  submissions without identity consent do not appear. Feedback is rate limited
  to 10 per 10 minutes per user (`RATE_LIMITED`).
- Global output controls: `--verbose` adds stage timings, and `--progress
  auto|always|never` (env `NOESORA_PROGRESS`) controls stderr-only progress.
  Progress defaults to `auto` (quiet on non-TTY streams and for `autosync`);
  `NOESORA_SPINNER=0` disables the TTY spinner. Agents should depend on stdout
  only and may pass `--progress never`.