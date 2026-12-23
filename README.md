# Noesora CLI

Noesora is a local memory store for notes, handoffs, and imported session history. This public command-line client, the MCP stdio server, and the terminal browser share one user-global store. The current working directory never selects a vault or database. By default the application home is `~/.noesora` and the store is `~/.noesora/store`. Set `NOESORA_HOME` to change the application home; the store is then `$NOESORA_HOME/store`.

## Install

No public package is available yet. Source builds require access to the private sibling `../noesora-engine`. Binaries will be provided through releases when published.

```bash
git clone https://github.com/Noesora/noesora-cli.git
```

## Quick start

Local commands operate on the global store:

```bash
cargo run -- init
cargo run -- status
cargo run -- search "credits" --mode text
cargo run -- query 'SELECT count(*) AS total FROM records'
cargo run -- note --title "Retry billing" Keep credits on the workspace.
cargo run -- tui
cargo run -- mcp
```

`--json` is a global option, for example `cargo run -- --json status`. Successful JSON payloads include `"ok": true`; fields vary by command. Non-MCP CLI errors print `{"ok":false,"error":"..."}` to stdout and exit with code 2. Text-mode errors go to stderr.

`query` accepts one read-only `SELECT` or `WITH` statement. Text output is CSV with a header and at most 100 rows. JSON returns `columns`, `rows`, and `truncated`.

Search is local retrieval with source citations, not generated answers. When there is no evidence, the result is an explicit refusal rather than an answer.

## Search and citations

Text search is the default. Semantic retrieval is optional after you install the pinned local embedding model and build embeddings:

```bash
cargo run -- search "connection refused" --mode text --scope tools
cargo run -- model status
cargo run -- model install
cargo run -- index
cargo run -- search "where are credentials stored" --mode semantic
```

Scope defaults to `conversation`. Use `--scope tools` for tool messages or `--scope all` for both. All projects are searched unless `--project` narrows the search. Each hit carries its source ID, type, title, project/client/session metadata, store-relative path, byte span, whole-file SHA-256, and quoted source text. The default limit is 10; `--limit` accepts 1 to 100. JSON reports `truncated`. A no-evidence result is an explicit refusal.

`model install` installs the pinned local embedding model. `index` builds pending embeddings. Semantic search reports whether index coverage is complete. Text search and browsing remain available if the model is unavailable.

Search failures in `--json` mode return `{"ok":false,"code":"MODEL_UNAVAILABLE","error":"..."}` or `{"ok":false,"code":"SEARCH_FAILED","error":"..."}` and exit with code 2. A healthy no-match refusal remains a successful response.

## Session import

Raw session history uses three explicit JSONL adapters: OMP, Claude Code, and Codex. Import one file with its matching client:

```bash
cargo run -- session import --client omp /path/to/session.jsonl
cargo run -- session import --client claude-code /path/to/session.jsonl
cargo run -- session import --client codex /path/to/session.jsonl
```

Imports preserve the source file and store raw session history. They do not promote conversations into approved records.

For explicitly configured roots, add a source, inspect configured roots, and run a one-shot sync:

```bash
cargo run -- source add --client omp /path/to/session-root
cargo run -- source list
cargo run -- sync
```

No roots are discovered from the working directory, and sync is not a background watcher. To bring in existing Markdown records, use `cargo run -- import-vault /path/to/old-vault`. It imports records without modifying the originals and does not select that vault as the CLI store. Existing vaults and session logs are not migrated implicitly.

## MCP

`cargo run -- mcp` starts the owner connection against the global store. It exposes `search`, read-only `query`, durable `note` and `handoff` writes, and raw-history `session_list` and `session_read`. An omitted project on an owner note or handoff defaults to `local`; an explicitly empty project is rejected.

Managed MCP requires exactly one explicit scope:

```bash
cargo run -- mcp --managed --project /projects/harbor
cargo run -- mcp --managed --all-projects
```

`--project` must be an exact, nonempty persisted project identity. Project mode exposes only that project. `--all-projects` exposes all projects read-only. Both managed modes advertise only `search`, `session_list`, and `session_read`; `query`, `note`, and `handoff` are omitted from tool discovery and rejected by method guards. Managed access is an MCP tool policy, not a native operating-system sandbox.

Stdout carries MCP protocol frames only. Diagnostics go to stderr. `--json` does not wrap MCP protocol traffic on stdout.

## Optional Cloud

Cloud is opt-in. Local commands and local MCP (`noesora mcp`) stay offline unless a Cloud or app command is used.

```bash
noesora cloud connect
noesora cloud status
noesora cloud sync
noesora cloud logout
noesora cloud mcp
```

`cloud connect` runs the OAuth 2.0 Device Authorization Grant. Tokens are stored only in the OS keyring. Non-secret account metadata is in `$NOESORA_HOME/store/cloud/account.json`. After login, `cloud connect` runs an initial one-way sync.

`cloud sync` is one-way: it never pulls or deletes Cloud data. It sends local `note` and `handoff` records as Cloud KB documents, then sessions, messages, and passages as Cloud Brain nodes and structural edges. Re-running sync is idempotent. `cloud logout` removes the keyring credential and account metadata.

On macOS, optional autosync uses a per-user LaunchAgent. The plist stores no credentials.

```bash
noesora cloud autosync enable
noesora cloud autosync status
noesora cloud autosync disable
```

`noesora cloud mcp` is a read-only stdio MCP server. The host configuration needs no token:

```json
{
  "mcpServers": {
    "noesora-cloud": {
      "command": "noesora",
      "args": ["cloud", "mcp"]
    }
  }
}
```

Its tools are `kb_search`, `kb_list_documents`, and `kb_get_document`.

`noesora app` reuses the `cloud connect` account and keyring credential:

```bash
noesora app open [--print]
noesora app status
noesora app list [--offset N] [--limit N]
noesora app get <doc_id>
noesora app search <query> [--mode hybrid|text|semantic]
noesora app create --title <TITLE> [--file <PATH> | --stdin | BODY...]
noesora app billing
noesora app mcp
```

`app open` launches the Cloud app in the default browser; `--print` prints the URL only. `app status` reports local connection state. `app create` creates one document and never updates or deletes. `app billing` is read-only.

`noesora app mcp` is a stdio MCP server with `kb_search`, `kb_list_documents`, `kb_get_document`, `kb_create_document`, and `billing_overview`.

OAuth access and refresh tokens stay in the OS keyring. They are never written to the account sidecar, files, environment variables, or logs.

## TUI keys

`cargo run -- tui` opens the global session browser and local cited search.

- Up/Down: move through sessions or scroll details
- Enter: open a session or run a search
- Tab: change focus
- PageUp/PageDown: page sessions or transcripts
- Left/Right in a transcript: select messages
- `x`: expand or collapse a tool message
- `r` in the session list: refresh
- `/`: search; `m` switches text and semantic; Enter runs the query
- `q` quits except in search input, where it is query text
- Esc: back out; Esc from the session list quits
- Ctrl-C: quit

## Development

Source builds need the private sibling `../noesora-engine`. Isolated checks can use `scripts/smoke.mjs`.

```bash
cargo fmt
cargo check
cargo test
```

## License

Apache-2.0. See [LICENSE](LICENSE).
