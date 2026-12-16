# Security Policy

## Reporting a vulnerability

Do not open a public GitHub issue for security vulnerabilities.

Report security issues privately through GitHub Security Advisories for `Noesora/noesora-cli`:
https://github.com/Noesora/noesora-cli/security/advisories/new

Include:
- Affected command, MCP tool, or installer script.
- Exact steps to reproduce and expected versus observed behavior.
- Commit SHA or package version.

## Security model and boundaries

- **Local-first storage**: All records, session snapshots, and indexes live under `~/.noesora/store` (or `$NOESORA_HOME/store`). Standalone CLI, TUI, and MCP commands do not contact external services.
- **No automatic redaction on import**: `session import`, `session ingest`, and `sync` copy exact source bytes. Review source files for secrets before importing or sharing.
- **Explicit Cloud disclosure**: `cloud push` never uploads without a second `--confirm <preview-sha256>` invocation bound to the exact selected bytes and recipient organization.
- **Managed MCP scope**: `--managed --project <id>` and `--managed --all-projects` enforce MCP tool-level read-only policy; they are not an OS sandbox.
- **Binary verification**: The npm postinstall script checks the downloaded native binary against the GitHub Release `SHA256SUMS` manifest over HTTPS before replacing any local binary.
