# Noesora CLI

Local-first project memory for developers and coding agents.

Noesora gives your terminal, MCP clients, and terminal browser one user-global memory store (`~/.noesora/store`). Your current working directory never selects a vault or database. Search returns source-cited matches with byte spans and SHA-256 digests, or an explicit no-evidence refusal.

## Quick start

### Install

Pre-built native binaries will be distributed through npm (`noesora`) once the first release is published (requires Node.js `>=18`):

```bash
npm install --global noesora --allow-scripts=noesora
noesora --version
```

The postinstall script downloads the version-matched native binary for your platform and verifies its SHA-256 against the GitHub Release `SHA256SUMS` manifest. See [Installation](docs/install.md) for platform details and source-build instructions.

### Initialize and search

```bash
noesora init
noesora status
noesora note --title "Retry billing" Keep credits on the workspace.
noesora search "credits" --mode text
noesora query 'SELECT count(*) AS total FROM records'
noesora tui
```

Set `NOESORA_HOME` to override `~/.noesora`; the store then lives at `$NOESORA_HOME/store`. In a source checkout, replace `noesora` with `cargo run --`.

## Core capabilities

- **Cited local search**: Text search works out of the box with no downloads. Optional local semantic search (`noesora model install` + `noesora index`) runs offline once the pinned embedding model is installed.
- **Session history intake**: Explicit JSONL adapters for OMP, Claude Code, and Codex (`noesora source discover`, `noesora source add`, `noesora sync`, `noesora session import`), plus adapter-neutral intake (`noesora session ingest`).
- **Terminal browser**: `noesora tui` browses sessions, expands tool messages, and runs live cited text or semantic search.
- **MCP access**: `noesora mcp` runs a local stdio MCP server; `noesora serve` exposes the same tools on a foreground loopback HTTP endpoint (`127.0.0.1`).
- **Read-only SQL**: `noesora query` executes one read-only `SELECT` or `WITH` statement (CSV in text mode, structured JSON with `--json`).
- **Scriptable output**: Pass global `--json` for structured output (`{"ok": true, ...}` on success; `{"ok": false, "error": "..."}` with exit code `2` on failure).

See [Commands](docs/commands.md) for the full command reference.

## MCP and Claude Code plugin

Owner mode exposes `search`, read-only `query`, durable `note` and `handoff` writes, and raw-history `session_list` / `session_read`:

```bash
noesora mcp
noesora serve
```

Managed read-only mode requires one explicit scope and omits `query`, `note`, and `handoff` from both tool discovery and direct calls:

```bash
noesora mcp --managed --project /projects/harbor
noesora mcp --managed --all-projects
```

To install the bundled Claude Code plugin after installing `noesora` globally:

```bash
claude plugin marketplace add "$(npm root -g)/noesora"
claude plugin install noesora@noesora-cli
```

See [MCP setup](docs/mcp.md) for OMP, Codex, generic MCP JSON, and HTTP loopback configuration.

## Optional Cloud sync

Standalone local CLI, TUI, MCP, and local semantic search never require Cloud or network access. Optional two-way sync is available for invited organizations:

```bash
noesora cloud login --url <https-api-origin>
noesora cloud status
noesora cloud push --org <id> --record <id>... [--session <id>...]
noesora cloud push --org <id> --record <id>... [--session <id>...] --confirm <preview-sha256>
noesora cloud pull --org <id>
noesora cloud logout
```

`cloud push` uses a two-step confirmation flow. The first invocation prints the recipient organization, selected IDs, byte lengths, SHA-256 digests, and structured evidence references without uploading. Nothing leaves your machine until you pass the exact preview digest to `--confirm`.

## Documentation

- [Installation](docs/install.md)
- [Commands](docs/commands.md)
- [MCP setup](docs/mcp.md)
- [Compatibility](docs/compatibility.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Release process](docs/release.md)

## Local development

`Cargo.toml` depends on sibling `../noesora-engine` pinned to the exact commit recorded in `.github/engine-revision`.

```bash
cargo fmt --check
cargo check --locked --all-targets
cargo test --locked
npm test
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for development workflow and PR guidelines, and [SECURITY.md](SECURITY.md) for reporting vulnerabilities.

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
