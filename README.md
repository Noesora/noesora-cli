# Noesora CLI

Public command-line client for Noesora. The CLI, MCP stdio server, and terminal browser share one local, user-global store; the current working directory never selects a vault or database.

## Store and commands

By default, the application home is `~/.noesora` and the store is `~/.noesora/store`. Set `NOESORA_HOME` to change the application home; the store is then `$NOESORA_HOME/store`.

```bash
cargo run -- init
cargo run -- status
cargo run -- search "credits" --mode text
cargo run -- query 'SELECT count(*) AS total FROM records'
cargo run -- note --title "Retry billing" Keep credits on the workspace.
cargo run -- tui
cargo run -- mcp
```

`--json` is a global CLI option, for example `cargo run -- --json status`. Successful command JSON payloads include `"ok": true`; fields vary by command. Non-MCP CLI errors print `{"ok":false,"error":"..."}` to stdout and exit with code 2; text-mode errors go to stderr. A partial `sync --json` keeps successful imports in its `imports` array, returns source failures in `errors` with `"ok": false`, and exits with code 2. JSON CLI mutations and MCP startup preflight store-root paths for safe response encoding before creating canonical records. Plain-text output and diagnostics sanitize untrusted terminal controls while preserving ordinary Unicode, newlines, and tabs; JSON preserves original data with JSON escaping. MCP startup diagnostics go to stderr, and `--json` does not wrap MCP protocol traffic on stdout.

## Import and migration

Raw session history has three explicit JSONL adapters: OMP, Claude Code, and Codex. Import one file with its matching client:

```bash
cargo run -- session import --client omp /path/to/session.jsonl
cargo run -- session import --client claude-code /path/to/session.jsonl
cargo run -- session import --client codex /path/to/session.jsonl
```

Imports preserve the source file and store raw session history. They do not promote conversations into approved records. For explicitly enabled roots, add a source, inspect configured roots, and run a one-shot sync:

```bash
cargo run -- source add --client omp /path/to/session-root
cargo run -- source list
cargo run -- sync
```

No roots are discovered from the working directory, and sync is not a background watcher. To bring in existing Markdown records, use `cargo run -- import-vault /path/to/old-vault`; it imports records without modifying the originals. This does not select that vault as the CLI store. Existing vaults and session logs are not migrated implicitly.

## Search and local model

Search is local retrieval with source citations, not generated answers. Text is the default mode; semantic retrieval is optional. Scope defaults to `conversation`; use `--scope tools` to search tool messages or `--scope all` to include both. All projects are searched unless `--project` narrows the search. Each hit carries its source ID, type, title, project/client/session metadata, store-relative path, byte span, whole-file SHA-256, and quoted source text. The default limit is 10; `--limit` accepts 1 to 100. JSON reports `truncated`; a no-evidence result is an explicit refusal rather than an answer.

```bash
cargo run -- search "connection refused" --mode text --scope tools
cargo run -- model status
cargo run -- model install
cargo run -- index
cargo run -- search "where are credentials stored" --mode semantic
```

`model install` installs the pinned local embedding model; `index` builds pending embeddings. Semantic search reports whether index coverage is complete. Text search and browsing remain available if the model is unavailable.

Search Engine failures in `--json` mode return `{"ok":false,"code":"MODEL_UNAVAILABLE","error":"..."}` or `{"ok":false,"code":"SEARCH_FAILED","error":"..."}` and exit with code 2. The first category identifies unavailable semantic-model prerequisites; the second covers other search failures. A healthy no-match refusal remains a successful response, and generic validation errors do not receive an Engine search category.

`query` accepts one read-only `SELECT` or `WITH` statement. Text output is CSV with a header and at most 100 rows; JSON returns `columns`, `rows`, and `truncated`. Capped text output reports the cap on stderr while stdout stays CSV.

The smoke driver accepts `node scripts/smoke.mjs [<binary>] [--model | --model-dir <installed-directory>] [--keep]`. The default binary is `target/debug/noesora`. `--model` installs the model for the isolated smoke store and may download assets; `--model-dir` instead supplies a previously installed pinned cache and validates its manifest/model identity. These options are mutually exclusive. `--keep` retains the isolated smoke store. With `--model-dir`, model status, indexing, and semantic retrieval run in offline mode. On macOS those checks use a network-denying `sandbox-exec` policy; other platforms do not get that OS-level network boundary.

## Optional personal Cloud KB

Cloud is opt-in. Local commands and local MCP (`noesora mcp`) stay offline unless a Cloud or app command is used.

```bash
noesora cloud connect
noesora cloud status
noesora cloud sync
noesora cloud logout
noesora cloud mcp
```

`cloud connect` runs the OAuth 2.0 Device Authorization Grant for the public CLI client. It reads `/v1/auth/metadata` from `https://api.noesora.xyz`, discovers the issuer's endpoints, prints the verification URI, user code, and complete verification link, then polls at the server interval with slow_down and expiry handling. Tokens are stored only in the OS keyring. Non-secret account metadata (`api_origin`, `issuer`, `client_id`) is in `$NOESORA_HOME/store/cloud/account.json`. After login, `cloud connect` runs an initial one-way sync and prints an MCP host hint. `--api-origin <url>` selects another HTTPS origin; HTTP is accepted only for explicit loopback test servers. The `NOESORA_CLOUD_API_ORIGIN` environment variable overrides `cloud connect` for tests.

`cloud sync` sends local `note` and `handoff` records as Cloud KB documents, then sends sessions, messages, and passages as Cloud Brain nodes and structural edges. Each record document keeps the existing title, canonical Markdown, and deterministic document ID. Brain nodes use deterministic IDs derived from local session, message, and passage IDs; text is sanitized, capped at 64 KiB, and hashed locally. No local embedding vectors are uploaded; the Cloud derives semantic edges with Atlas Vector Search on `text`. Records are read with `Store::query` in pages of 100; sessions, messages, and passages are read in pages of 100 and sent in batches of at most 200 nodes or 512 KiB. Sync is one-way: it never pulls or deletes Cloud data. Re-running sync is idempotent. HTTP 409 `DOCUMENT_REVISION_MISMATCH` is a per-record error and the record is not overwritten. The summary reports document counts, `nodes_created`, `nodes_updated`, `nodes_unchanged`, `edges_created`, `edges_updated`, `edges_unchanged`, `failed`, `failed_batches`, and `errors`, and exits 2 if any record or brain batch failed.

Limits: only `note` and `handoff` records are sent. Raw sessions, transcripts, tool output, and organisation sync are outside this slice. Titles are limited to 200 characters and Markdown to 256 KiB. There is no remote delete or pull. This uses the existing personal Cloud KB API and adds no server endpoint.

### Autonomous Cloud sync

After one-time setup, the CLI can keep local memory synced without a manual `cloud sync` command. macOS uses a per-user LaunchAgent at `~/Library/LaunchAgents/xyz.noesora.cloud-autosync.plist` with `RunAtLoad` and a 60-second interval running the installed `noesora --json cloud sync`. The plist stores no credentials; logs go to `$NOESORA_HOME/logs/autosync.log`.

```bash
noesora cloud autosync enable
noesora cloud autosync status
noesora cloud autosync disable
```

`enable` writes and loads the job. `status` reports plist/loaded state and the last log line. `disable` unloads and removes the plist. Linux and Windows schedulers are not part of this slice. Failures are logged and retried on the next interval; local data is never deleted.

### Cloud MCP

`noesora cloud mcp` is a read-only stdio MCP server for any MCP host. The host configuration needs no token:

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

The server reads the keyring credential for the stored account and refreshes it near expiry. Its tools are `kb_search` (`query`, optional `mode`: `hybrid` default, `text`, or `semantic`), `kb_list_documents` (optional `offset` and `limit`), and `kb_get_document` (`doc_id`). Every call goes to the live Cloud API and returns the API response JSON in structured content. The server exposes only these three read-only tools. Its instructions require citations from returned fields, a clear no-evidence statement when search refuses or returns no hits, and a stop-and-ask-user handoff for login or credential errors. Stdout carries MCP protocol frames only; diagnostics go to stderr.

### App commands

`noesora app` controls the personal Cloud app from the CLI. It reuses the `cloud connect` account and keyring credential. `app open` and `app status` make no network call; the other commands call the existing `/v1/me/kb/*` API and read-only `/v1/me/billing`.

```bash
noesora app open [--print]
noesora app status
noesora app list [--offset N] [--limit N]
noesora app get <doc_id>
noesora app search <query> [--mode hybrid|text|semantic]
noesora app create --title <TITLE> [--file <PATH> | --stdin | BODY...]
noesora app billing
```

`app open` launches `https://app.noesora.xyz` in the default browser; `--print` prints the URL only. `app status` reports the local connection state, API origin, and app origin. `app list`, `app get`, and `app search` return the Cloud API response fields. `app search` defaults to `hybrid`. Input errors return `INVALID_ARGUMENT` or `INVALID_CLOUD_DOCUMENT_ID` with exit 2 before any network call; a missing account returns `CLOUD_LOGIN_REQUIRED`. When a failure needs user action, the `error` text names the next command or step, for example `noesora cloud connect` or `noesora app list`.

`app billing` is read-only `GET /v1/me/billing`. JSON output returns the billing overview fields plus `ok: true` and `command: "app billing"`. Text output prints plan, usage, payment method, credits, and invoices. A missing route, 503, or malformed body returns a typed error and exit 2, never fake zero usage or credits. Live billing requires the cloud deploy that includes `b60d1f9`.

`app create` reads Markdown from exactly one of positional `BODY...` arguments (joined with newlines), `--file <PATH>`, or `--stdin`. Titles must be non-empty, at most 200 UTF-16 code units, and contain no NUL. Markdown must be non-empty, at most 256 KiB, contain no NUL, and be valid UTF-8. The document ID is derived from SHA-256 of the domain `noesora.cloud-kb.app-doc-id/v1` with a trailing NUL byte, the 4-byte big-endian title byte length, the title UTF-8 bytes, and the Markdown UTF-8 bytes, formatted as a version-8 UUID with RFC 4122 variant bits, so the same title and Markdown always map to the same `doc_id`. A repeated create returns HTTP 200 with `unchanged: true`. Different bytes map to a different `doc_id`. Documents are create-only: Cloud KB has no update or delete route, and an existing `doc_id` with different bytes returns 409 `DOCUMENT_REVISION_MISMATCH`. JSON success responses carry the Cloud document fields plus `ok: true`, `command: "app create"`, and `unchanged`.

### App MCP

`noesora app mcp` is the full premium stdio MCP server with five tools. The host configuration needs no token:

```json
{
  "mcpServers": {
    "noesora-app": {
      "command": "noesora",
      "args": ["app", "mcp"]
    }
  }
}
```

Its tools are `kb_search`, `kb_list_documents`, `kb_get_document`, `kb_create_document` (`title`, `markdown`), and `billing_overview`. `kb_create_document` creates one personal Cloud KB document and returns the saved Cloud document JSON. It never updates or deletes documents. `billing_overview` returns the read-only billing overview JSON and never changes payment, credit, or invoice records. The read-only `noesora cloud mcp` server is unchanged and still exposes only `kb_search`, `kb_list_documents`, and `kb_get_document`.

### Cloud premium skill

The repo ships an agent skill at [`skills/noesora-cloud/SKILL.md`](skills/noesora-cloud/SKILL.md). It tells agents to check `noesora app status`, guide `noesora cloud connect` when disconnected, use the `app` commands or the five-tool `app mcp` server, cite returned spans and digests, report `no_evidence` refusals, and never claim update, delete, or payment actions. Copy the folder into the agent's skills directory to install it. Plugin marketplace files are not part of this slice.

Security: OAuth access and refresh tokens stay in the OS keyring. They are never written to the account sidecar, files, environment variables, or logs. The device code stays in process memory and is not printed. `cloud logout` removes the keyring credential and account metadata, and asks the provider to revoke tokens when its metadata advertises a revocation endpoint. A failed revocation does not block local removal. TLS is required except for explicit loopback test origins. `cloud connect --json` prints device instructions to stderr and one JSON result to stdout. Cloud JSON failures are one object with `ok:false`, `code`, and `error`, and exit 2. Non-JSON `noesora status` hints at `cloud connect` only when account metadata is absent. JSON output has no Cloud hint.

## MCP access

`cargo run -- mcp` starts the owner connection against the global store. It exposes `search`, read-only `query`, durable `note` and `handoff` writes, and raw-history `session_list` and `session_read`. MCP record writes do not ask Noesora for a second confirmation; approval by the host application is separate. An omitted project on an owner note or handoff defaults to `local`; an explicitly empty project is rejected.

Managed MCP requires exactly one explicit scope:

```bash
cargo run -- mcp --managed --project /projects/harbor
cargo run -- mcp --managed --all-projects
```

`--project` must be an exact, nonempty persisted project identity. Project mode exposes only that project. `--all-projects` exposes all projects read-only. Both managed modes advertise only `search`, `session_list`, and `session_read`; `query`, `note`, and `handoff` are omitted from tool discovery and are also rejected by direct method guards. Managed access is an MCP tool policy, not a native operating-system sandbox.

MCP search Engine failures set `isError: true` and preserve `ok: false`, `code`, and `error` in structured content. The codes are `MODEL_UNAVAILABLE` and `SEARCH_FAILED`. Healthy refusals remain successful tool results; argument, policy and worker-transport errors are not mislabeled as model failures.

[VERIFIED local] The MCP typed-error slice passed the offline all-target check and full 47-test suite. Removing only the structured `code` field made its one collected stdio regression fail. An actual CLI/MCP wire smoke under OS network denial observed both categories, `isError: true`, healthy refusals, recovery and independently verified citations; all children exited normally and were reaped. Exact-head private paired CI for this new commit remains pending.

## Terminal browser

`cargo run -- tui` opens the global session browser and local cited search. The session list fetches 50 entries plus one lookahead to detect another page; transcripts page 20 messages at a time. Use ↑/↓ to move through sessions or scroll details, Enter to open a session or run a search, Tab to change focus, and PageUp/PageDown to page sessions or transcripts. In a transcript, ←/→ selects messages and `x` expands or collapses a tool message. Press `r` in the session list to refresh.

Press `/` to search. Type the query (including `q`), Backspace to edit, Enter to run it, and `m` to switch between text and semantic search. In non-input views, `q` quits; in the search input, `q` is query text. Ctrl-C quits. Esc backs out of a detail/search view, and Esc from the session list quits.

The TUI loads session pages, store/index readiness, and model status in background workers. Loading, incomplete indexing, unavailable model, and operation errors are displayed in the interface. Browsing and search do not import or sync history, edit sessions or approved records, or change source configuration; derived index state remains Engine-owned. The terminal restoration guard runs on normal exit and errors. This R1 UI is a read-only memory browser, not a native-agent workspace. The R02 UI is approved but not implemented; native-provider and native-session compatibility are not verified. Fresh macOS PTY proof passed paging, transcript visibility, races, and restoration. It observed `q` as query text in search input and as a quit from session-list focus; other non-input focus paths were not tested. Page/transcript worker completion and partial-initialization entry/terminal-attribute transition while the child was alive were unobserved.

## Local development

`Cargo.toml` uses the private sibling `../noesora-engine`; `.github/engine-revision` pins `fc63febea88a2d27302e77a11b4647230fae5f3b`. Public CI checks source formatting and smoke-driver syntax, not CLI behavior. The private Trusted CLI workflow verifies the exact CLI SHA and declared Engine pin before merge.

[VERIFIED baseline] Published R1 CLI commit `75fc796958e11419b976499649f9b35f06b56f59` passed its Linux/macOS paired checks against the earlier Engine pin. That result does not attest to this typed-error change; its focused verification is recorded separately in the PR. History import support does not establish native-agent control compatibility.

[VERIFIED local] The CLI typed-error slice passed `cargo check --offline --locked --all-targets` and `cargo test --offline --locked`: 46 tests passed. Removing the typed search handler made its one collected category/recovery test fail; restoring it returned the full suite to green. An actual binary smoke under OS network denial observed both error codes, a healthy refusal, and text-search recovery. These checks do not attest to installed native-agent compatibility or exact-head paired CI for this new commit.

Apache-2.0. See [LICENSE](LICENSE).
