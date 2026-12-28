# Agent guide: connect noesora to coding tools and Noesora Cloud

This guide covers installation, MCP wiring for every supported coding tool, the
local and Cloud connect flows, and the real CLI command surface. For the
retrieval contract (cited evidence or `no_evidence`) see
[`skills/noesora/SKILL.md`](../skills/noesora/SKILL.md) and
[`skills/noesora-cloud/SKILL.md`](../skills/noesora-cloud/SKILL.md).

## Install

Noesora is in invite-only beta. There is no npm or curl installer. Build from
source; the full instructions live in the [README Install section](../README.md#install).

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
noesora init              # creates ~/.noesora/store, discovers tool roots, enables local autosync
noesora init --no-autosync  # skip the background LaunchAgent
noesora status
```

Set `NOESORA_HOME` to relocate the store (`$NOESORA_HOME/store`). The working
directory never selects a vault or database. Every command accepts the global
`--json` flag; errors exit `2` with one JSON object `{"ok": false, "error": "..."}`
on stdout in `--json` mode.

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

Owner mode (`noesora mcp`) exposes seven tools:

| Tool | Purpose |
| --- | --- |
| `search` | Cited recall over notes, handoffs, and imported sessions. |
| `query` | One read-only, row-capped `SELECT`/`WITH`. |
| `note` | Durable approved note; upserts in place by project + title. |
| `remember` | Durable decision upserted by identity (project + title); identical payloads are a dedup no-op. |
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

## Connecting Noesora Cloud

Cloud is optional; local commands and local MCP stay offline without it.

### Terminal device grant

```bash
noesora cloud connect
```

This prints a verification link and user code, waits for browser approval,
stores access and refresh tokens in the OS keyring, and runs an initial
one-way sync. Tokens are never written to files or environment variables.

```bash
noesora cloud status
noesora cloud sync
noesora cloud autosync status|enable|disable   # macOS LaunchAgent, cloud sync every 60s
noesora cloud logout
```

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
2. Show the user the verification link and code exactly as returned; never
   invent a code or claim authorization happened.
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
## Real command list

Local commands (offline):

```text
noesora [--json] <command>
noesora --version
noesora init [--no-autosync]
noesora status
noesora note --title <T> [--status open|done|blocked] [--file <PATH>]... [--project <P>] [BODY]...
noesora records ls [--project <P>]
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
noesora cloud sync
noesora cloud autosync enable
noesora cloud autosync status
noesora cloud autosync disable
noesora cloud logout
noesora cloud mcp
noesora app open [--print]
noesora app status
noesora app list [--offset <N>] [--limit <N>]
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
- Local `note` and MCP `remember`/`note` upsert by identity (project + title);
  handoffs are written through the MCP `handoff` tool. There is no CLI
  `handoff` command.
- `source discover` is read-only discovery of known coding-tool session roots;
  it enables native roots (OMP, Claude Code, Codex) and never re-enables
  disabled roots. `sync` imports only enabled roots.
- Cloud KB documents are create-only from the CLI; there is no update or
  delete. `cloud sync` is a one-way, idempotent push.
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