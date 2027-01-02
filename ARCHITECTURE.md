# Noesora CLI architecture

The CLI is a single Rust binary (`noesora`) that exposes the local Noesora store,
a local stdio MCP server, a terminal browser, and the personal Cloud commands.
Memory storage, search, session import, and embedding index state belong to the
private pinned `noesora-engine` crate (`../noesora-engine`). The CLI owns command
dispatch, JSON/text presentation, Cloud HTTP integration, MCP and TUI surfaces,
and diagnostic output.

## Module map

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Declares modules and enters `cli::run()`. |
| `src/cli.rs` | Clap command definitions, global flags (`--json`, `--verbose`, `--progress`), command dispatch, local command output, and exit codes. |
| `src/progress.rs` | Stderr-only stage/batch/retry/timing reporter with TTY spinner and plain-line fallback. |
| `src/config.rs` | Opens the global store through the Engine (`NOESORA_HOME` or `~/.noesora/store`). |
| `src/autosync.rs` | Local background autosync LaunchAgent and `autosync tick` (source import plus pending embeddings). |
| `src/setup.rs` | Project discovery, project records, `AGENTS.md` maintenance, and `context` output. |
| `src/sources.rs` | Enabled source-root discovery and management. |
| `src/memory_policy.rs` | MCP managed-mode policy validation. |
| `src/search_fallback.rs` | Text-to-semantic search fallback and refusal hints. |
| `src/mcp.rs` | Local owner/managed MCP stdio server. |
| `src/tui.rs` | Read-only Ratatui session browser and cited search UI. |
| `src/cloud/mod.rs` | Cloud subcommands, shared `CloudError`/`CloudOutput`, output emission, stable IDs, and account fingerprinting. |
| `src/cloud/auth.rs` | CLI OAuth with loopback PKCE, read-only MCP device grant, keyring binding, refresh, status, and logout. |
| `src/cloud/api.rs` | Blocking Cloud HTTP client, origin validation, and response mapping. |
| `src/cloud/sync.rs` | One-way record sync plus orchestration of the Cloud brain pass and sync ledger. |
| `src/cloud/brain_sync.rs` | Batched Cloud Brain node/edge sync and brain ledger handling. |
| `src/cloud/pacing.rs` | Configurable pause between consecutive Cloud writes (`NOESORA_SYNC_PAUSE_MS`). |
| `src/cloud/autosync.rs` | macOS LaunchAgent that runs `noesora --json cloud sync` periodically. |
| `src/cloud/brain.rs`, `app.rs`, `team.rs`, `feedback.rs`, `mcp.rs`, `local.rs`, `sync_lock.rs`, `brain_state.rs` | Cloud read commands, app control, Team Central, feedback, Cloud MCP servers, sidecar files, sync locking, and brain ledger state. |

The sibling `tests/` directory drives the compiled binary end to end where
possible (`tests/cli.rs`, `tests/cloud.rs`, `tests/mcp.rs`, `tests/setup.rs`);
network-dependent Cloud flows use in-process mock servers inside `#[cfg(test)]`
modules.

## Command flow

1. `cli::run()` parses global flags and resolves progress configuration before
   dispatching the selected command.
2. Local commands open the single global store via `config::open_store()`,
   invoke Engine APIs, and write either JSON (`--json`) or cleaned text to
   stdout. Diagnostics and errors in text mode go to stderr.
3. Cloud commands open the same store, load the account sidecar and OS-keyring
   credential, and call the Cloud API with blocking `reqwest`. Progress output is
   stderr-only; Cloud results follow the `CloudOutput` JSON/text contract.
4. `mcp` reserves stdout for MCP protocol frames; diagnostics go to stderr. The
   TUI runs interactively and restores terminal state on exit or error.

## Progress reporting

`src/progress.rs` is the single progress path for long-running work. It is
configured once per CLI invocation from:

- `--progress auto|always|never`, overriding `NOESORA_PROGRESS`;
- `--verbose`, which forces progress on in `auto` mode and appends elapsed
  timings to emitted lines;
- `NOESORA_SPINNER=0` (also `false`, `off`, `no`), which disables the TTY spinner
  while keeping plain stage lines.

Behavior:

- `auto` (default) is active only when stderr is a terminal and the command is
  not background-oriented (`autosync tick` is quiet by default).
- `always` emits plain lines even on a non-TTY; a TTY additionally gets an
  in-place spinner updated by `batch`/`tick` events.
- `never` silences progress even when `--verbose` is set.
- Stage, batch, retry, and finish lines use the `•`, `!`, and `✓` markers and
  include retry reasons/delays (`slow_down`, refreshed record) and batch counts.
- `Reporter` clears any transient spinner line on `Drop`. Progress text is
  sanitized for control characters and URL-like tokens are replaced so tokens,
  user codes, headers, and URLs with query/userinfo cannot leak through progress
  details.
- The reporter is thread-local state; command code calls the free functions
  (`stage`, `batch`, `retry`, `finish`, `tick`) with no stdout side effects.

Wired stages:

- `cloud connect`: `auth` -> `device-wait` (with `slow_down` retry lines) ->
  `initial-sync`.
- `cloud sync`: `records` stage with per-record batch counts, then `brain`
  stages with per-batch node/edge counts; the existing record-refresh retry is
  reported as a retry line.
- local `sync`, `index`, and `autosync tick`: stage/finish lines around Engine
  calls where no finer hooks exist.

No new HTTP retry policy is introduced: progress only reports existing device
grant `slow_down` handling and the existing single record-refresh retry.

## Data and credential boundaries

- The local store is the single source of truth for local commands; Cloud
  credentials live only in the OS keyring with non-secret account metadata in
  the store sidecar.
- Cloud sync is one-way from local to Cloud; it updates existing Cloud documents
  and never pulls or deletes. Local sync ledgers and brain state live under the
  store's `cloud/` directory.
- Progress never changes payloads, exit codes, or stdout formats; JSON success
  and error contracts remain the command's stdout output.

## Verification approach

Tests cover the reporter renderer directly (plain lines, TTY spinner + Drop
clear, non-TTY silence, `--verbose` timings, URL/control sanitization), Cloud
stage/retry output through mocked API servers without leaking tokens or codes,
and compiled-binary behavior for JSON stdout, non-TTY silence, `--progress
always`, `--progress never`, `NOESORA_PROGRESS`, and `NOESORA_SPINNER=0`.
