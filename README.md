# Noesora CLI

Public command-line client for Noesora. The CLI, MCP stdio server, and terminal browser share one local, user-global store; the current working directory never selects a vault or database.

## Store and commands

By default, the application home is `~/.noesora` and the store is `~/.noesora/store`. Set `NOESORA_HOME` to change the application home; the store is then `$NOESORA_HOME/store`.

```bash
noesora init
noesora status
noesora note --title "Retry billing" Keep credits on the workspace.
noesora search "credits" --mode text
noesora query 'SELECT count(*) AS total FROM records'
noesora tui
noesora mcp
```

The examples use the installed binary name. In a source checkout, replace `noesora` with `cargo run --`.

`--json` is a global CLI option, for example `noesora --json status`. Successful command JSON payloads include `"ok": true`; fields vary by command. Non-MCP CLI errors print `{"ok":false,"error":"..."}` to stdout and exit with code 2; text-mode errors go to stderr. A partial `sync --json` keeps successful imports in its `imports` array, returns source failures in `errors` with `"ok": false`, and exits with code 2. JSON CLI mutations and MCP startup preflight store-root paths for safe response encoding before creating canonical records. Plain-text output and diagnostics sanitize untrusted terminal controls while preserving ordinary Unicode, newlines, and tabs; JSON preserves original data with JSON escaping. MCP startup diagnostics go to stderr, and `--json` does not wrap MCP protocol traffic on stdout.

## Import and migration

Raw session history has explicit JSONL adapters for OMP, Claude Code, and Codex. Start with metadata-only candidate-root discovery:

```bash
noesora source discover
```

Discovery reports candidate roots. It does not register or enable them. It reads root-hint environment variables and filesystem metadata only. The default budget is 100,000 child entries, with a depth limit of 16. It never opens the Noesora Store, reads session payloads or client config files, imports history, or changes registered roots.

Root and child-directory handles anchor the walk. It opens a volume anchor, then each normal path component without following symlinks. Metadata calls stay relative to held directories. It rejects `ParentDir` and unsupported or ambiguous path prefixes. It does not canonicalize configured roots or use ambient child paths. Skipped symlinks make the result incomplete.

Counts are live, non-atomic observations, not a filesystem snapshot. Complete means the walk finished without a reported cap/error, or an optional root was missing. No direct network client runs, but filesystem calls to network-mounted roots can still cause OS traffic. OS/architecture support needs separate runtime evidence.

Counts cover lowercase `.jsonl` and `.zst` files, not valid sessions. Compressed `.zst` files are counted as metadata only and skipped for parsing/import. Caps, unreadable roots, or unsupported configuration yield `complete: false`, JSON `ok: false`, and exit 2. OpenCode, Cursor Agent, and Grok native intake remain unsupported. Discovery runs once; it has no watcher.
Discovery resolves/scans only on macOS/Linux. Windows and other non-macOS/Linux targets skip resolution and filesystem access. Result: four ordered `unsupported_config` rows (null paths, zero file/byte counts, incomplete, bounded platform errors), JSON `ok: false`/`complete: false`, `visited_entries: 0`, selected `max_entries`, `max_depth: 16`, exit 2. Strict handle-bound Windows discovery remains unfinished; other CLI scope is unchanged.

To import one exact uncompressed `.jsonl` file, provide its full path and matching client. Import copies the full file without redaction. Review it for sensitive content first. The original file stays unchanged:

```bash
noesora session import --client omp /path/to/session.jsonl
noesora session import --client claude-code /path/to/session.jsonl
noesora session import --client codex /path/to/session.jsonl
```

Imports preserve source files and store raw session history; they do not promote conversations into approved records. For root intake, explicitly add chosen path, inspect its effective state, then run one-shot sync if enabled:

```bash
noesora source add --client omp /path/to/session-root
noesora source list
noesora sync
```

Discovery never adds or enables a source, and no root is inferred from working directory. Embedding/indexing is separate; after model setup, run `noesora index`. To bring in existing Markdown records, use `noesora import-vault /path/to/old-vault`; it imports records without modifying originals or selecting that vault as CLI store. Existing vaults and session logs are not migrated implicitly.

## Cloud and optional two-way sync

The commands below are implemented in this source checkout. Login, push and pull require a configured Cloud service; this checkout is not a published release. Cloud is optional for standalone local use. The approved customer scope is invited organizations without live charges, public signup or public pricing. `source add`, `source list` and bare `sync` manage explicitly enabled local roots only. Local commands do not authenticate to or contact Cloud:

```text
noesora cloud login --url <https-api-origin>
noesora cloud logout
noesora cloud status
noesora cloud push --org <id> --record <id>... [--session <id>...]
noesora cloud push --org <id> --record <id>... [--session <id>...] --confirm <preview-sha256>
noesora cloud pull --org <id>
```

Push discloses selected objects to one named organization. The first invocation shows the recipient, selected IDs, byte lengths, SHA-256 digests and known structured evidence references. It does not upload objects until a second invocation supplies the exact preview digest with `--confirm`. The client does not infer references from prose or file metadata. Review the selected bytes before confirming; an object can contain secrets. Sessions require explicit `--session` selection and consent to the entire exact raw snapshot. No root, all-project or all-session sharing is implicit. Original canonical bytes and project IDs remain unchanged. The client sends safe relative locators, not the local Store root or incidental storage paths. It excludes the derived SQLite index, vectors, model assets, credentials and managed-run resume receipts.

A push receipt means the proposal reached Cloud; it is not organization approval, a committed canonical change or a locally applied sync event.

Cloud canonical changes require current organization membership and approval of the exact reviewed bytes and evidence. A source author may approve only when authorship is verified against an active member; otherwise an assigned active steward must approve. Multi-source changes and removals require an active steward. Local frontmatter authorship, project names and session IDs do not grant approval rights.

Optional CLI login uses the standard Clerk public-client Device Authorization Grant. Keep `device_code` in process memory and use OS secure storage for tokens; do not write credentials to source/config, sync sidecars, checkpoints or logs. Pull is organization-scoped: verify each event and exact object bytes before applying, and advance its durable checkpoint only after verified application. Lost replies and stale bases remain distinct; no last-write-wins or silent merge. A Cloud removal is an approved tombstone; unlinking or membership revocation does not erase local copies or backups.

Daily independent backups and manual restore are the approved recovery shape, not an operating-service claim. Customer data remains gated on an implemented, verified restore and recovery review. Local use continues if Cloud is unavailable.

### Neutral session sources

[VERIFIED SOURCE] Use `noesora session ingest /path/to/neutral.jsonl` for explicit adapter-neutral intake. The file starts with one session header, followed by message rows:

```jsonl
{"type":"session","schema":"noesora.session/v1","source_namespace":"example:harbor","external_id":"chat/7","project":"/projects/harbor","title":"Credential storage"}
{"type":"message","external_id":"turn/1","role":"user","kind":"conversation","payload":{"text":"Keep credentials in the operating system credential store."},"parts":[{"field":"/text","scope":"conversation"}]}
```

[VERIFIED SOURCE] `parts` selects indexed strings through JSON pointers relative to `payload`; it does not redact stored payloads. Scope is `conversation`, `tools`, or `unclassified`. Unknown structural fields, duplicate message IDs/selectors, invalid pointers/times, and oversized metadata fail visibly. The caller must exclude secrets before intake. [Engine codec](https://github.com/Noesora/noesora-engine/blob/main/src/neutral.rs)

[VERIFIED SOURCE] Neutral results use hashed `mem:` identities and preserve the opaque external ID. `client` is null rather than a synthetic native client; absent source times display as unknown. Intake never executes archived commands or creates native resume ownership. Native-history imports remain unchanged.

```bash
noesora search "credentials" --source-namespace example:harbor --project /projects/harbor
```

[RELEASE BOUNDARY] Neutral v2 manifests require coordinated compatible readers. Unsupported old readers must fail visibly rather than return a partial corpus. Do not mix old and new writers. This source change does not update an installed CLI or publish a release.

## Search and local model

[VERIFIED SOURCE] Search is local retrieval with source citations, not generated answers. Text is default; semantic retrieval is optional. Scope defaults to `conversation`. `tools` selects tool content; `all` also includes unclassified neutral parts. All projects are searched unless `--project` narrows them. `--source-namespace` is independent of `--client`. Hits include source identity, store-relative path, byte span, whole-file SHA-256, and quoted text. Session hits also include message identity, JSON pointer, and decoded-text span. Filters precede the cap and coverage. JSON reports `truncated`; no evidence is a refusal, not an answer.

```bash
noesora search "connection refused" --mode text --scope tools
noesora model status
noesora model install
noesora index
noesora search "where are credentials stored" --mode semantic
```

`model install` installs the pinned local embedding model; `index` builds pending embeddings. Semantic search reports whether index coverage is complete. Text search and browsing remain available if the model is unavailable.

Search Engine failures in `--json` mode return `{"ok":false,"code":"MODEL_UNAVAILABLE","error":"..."}` or `{"ok":false,"code":"SEARCH_FAILED","error":"..."}` and exit with code 2. The first category identifies unavailable semantic-model prerequisites; the second covers other search failures. A healthy no-match refusal remains a successful response, and generic validation errors do not receive an Engine search category.

`query` accepts one read-only `SELECT` or `WITH` statement. Text output is CSV with a header and at most 100 rows; JSON returns `columns`, `rows`, and `truncated`. Capped text output reports the cap on stderr while stdout stays CSV.

The smoke driver accepts `node scripts/smoke.mjs [<binary>] [--model | --model-dir <installed-directory>] [--keep]`. The default binary is `target/debug/noesora`. `--model` installs the model for the isolated smoke store and may download assets; `--model-dir` instead supplies a previously installed pinned cache and validates its manifest/model identity. These options are mutually exclusive. `--keep` retains the isolated smoke store. With `--model-dir`, model status, indexing, and semantic retrieval run in offline mode. On macOS those checks use a network-denying `sandbox-exec` policy; other platforms do not get that OS-level network boundary.

## MCP access

`noesora mcp` starts the owner connection against the global store. It exposes `search`, read-only `query`, durable `note` and `handoff` writes, and raw-history `session_list` and `session_read`. `noesora serve` exposes the same memory tools through a foreground loopback HTTP endpoint. MCP record writes do not ask Noesora for a second confirmation; approval by the host application is separate. An omitted project on an owner note or handoff defaults to `local`; an explicitly empty project is rejected.

Managed MCP requires exactly one explicit scope:

```bash
noesora mcp --managed --project /projects/harbor
noesora mcp --managed --all-projects
```

`--project` must be an exact, nonempty persisted project identity. Project mode exposes only that project. `--all-projects` exposes all projects read-only. Both managed modes advertise only `search`, `session_list`, and `session_read`; `query`, `note`, and `handoff` are omitted from tool discovery and are also rejected by direct method guards. Managed access is an MCP tool policy, not a native operating-system sandbox.

### MCP clients and Claude Code plugin

The source tree and npm package include a Claude Code marketplace and owner-mode plugin. After an approved package is installed globally, register the bundled marketplace and install the plugin:

```bash
claude plugin marketplace add "$(npm root -g)/noesora"
claude plugin install noesora@noesora-cli
```

For OMP, Codex, generic MCP JSON, read-only managed examples, a source-checkout path, HTTP serve behavior, and a one-session plugin command, see [Configure MCP access](docs/mcp.md). MCP use is local. It does not require Cloud.

MCP search Engine failures set `isError: true` and preserve `ok: false`, `code`, and `error` in structured content. The codes are `MODEL_UNAVAILABLE` and `SEARCH_FAILED`. Healthy refusals remain successful tool results; argument, policy and worker-transport errors are not mislabeled as model failures.

[VERIFIED local] The MCP typed-error slice passed the offline all-target check and full 47-test suite. Removing only the structured `code` field made its one collected stdio regression fail. An actual CLI/MCP wire smoke under OS network denial observed both categories, `isError: true`, healthy refusals, recovery and independently verified citations; all children exited normally and were reaped. Exact-head private paired CI for this new commit remains pending.

## Terminal browser

`noesora tui` opens the global session browser and local cited search. The session list fetches 50 entries plus one lookahead to detect another page; transcripts page 20 messages at a time. Use ↑/↓ to move through sessions or scroll details, Enter to open a session or run a search, Tab to change focus, and PageUp/PageDown to page sessions or transcripts. In a transcript, ←/→ selects messages and `x` expands or collapses a tool message. Press `r` in the session list to refresh.
Selected session and message text use explicit foreground and background colors.

Press `/` to search. Type the query (including `q`), Backspace to edit, Enter to run it, and `m` to switch between text and semantic search. In non-input views, `q` quits; in the search input, `q` is query text. Ctrl-C quits. Esc backs out of a detail/search view, and Esc from the session list quits.

[VERIFIED SOURCE] The standalone TUI host owns terminal initialization and restoration. The memory component draws into a supplied `Frame`/`Rect`; workers retain generation, session, and page-offset guards. Browsing stays global, including when launch project/client/namespace flags narrow search. Memory views perform no native discovery, agent launch, login, Attach action, or integration/configuration write. Native workspace work remains paused outside UM1-I2.

[VERIFIED LOCAL] The actual 72/120-column PTY flow passed global browsing, wrapped and expanded transcripts, and the archived-command canary. It selected a real search hit and checked current evidence frames against source-verified CLI/MCP IDs, path/hash, event byte span, JSON pointer, decoded-text span, and quote. The flow also checked terminal restoration before harness reset. This is synthetic local proof, not installed-harness compatibility or remote CI. [Smoke](scripts/tui-smoke.py)

## Packaged installation and release boundary

[PLANNED LIFECYCLE] This README does not claim a published package, release version or supported OS/architecture. Once an owner-approved version has been published, the local install path is:

```bash
npm install --global noesora@<approved-published-version> --registry=https://registry.npmjs.org --allow-scripts=noesora
noesora --version
noesora init
noesora status
```

The intended npm installer requires Node.js `>=18` and acquires the versioned native executable and SHA-256 manifest during package installation. The launcher uses the installed local binary and performs no runtime download. `--allow-scripts=noesora` approves only this package's install hook where npm uses install-script review. Do not use `--ignore-scripts`; it leaves the launcher without the native executable. Explicit `model install` is a separate user action that may download the pinned model. Local CLI, MCP, plugin and local inference flows do not require Cloud. The package also carries the Claude Code marketplace/plugin files and MCP setup guide.

Derive package version and release tag from the final `package.json` manifest, never a branch snapshot or guessed version. Build against the exact full Engine commit in `.github/engine-revision`, never a moving branch. The installer verifies the downloaded binary's SHA-256 against the GitHub Release `SHA256SUMS` over HTTPS/TLS; trust includes GitHub/TLS and the checksum's origin and is not an independent signature. Do not advertise OS/architecture support until that target has its own build, install, checksum and runtime evidence. No release or package publication is claimed here.

## Local development

[VERIFIED SOURCE] `Cargo.toml` uses sibling `../noesora-engine`. `.github/engine-revision` contains the required full Engine commit; read it at the exact CLI commit instead of relying on a copied value. Earlier local macOS arm64 verification passed 95 Engine tests and the real fixed-baseline correction/neutral compatibility driver against an earlier pin. This is not GitHub CI or release approval, and it does not attest later pin changes. The paired release gate must check the exact CLI commit and the file's Engine pin on each advertised platform; never build a release from a moving branch.

[VERIFIED baseline] Published R1 CLI commit `75fc796958e11419b976499649f9b35f06b56f59` passed its Linux/macOS paired checks against the earlier Engine pin. That result does not attest to this typed-error change; its focused verification is recorded separately in the PR. History import support does not establish native-agent control compatibility.

[VERIFIED local] The CLI typed-error slice passed `cargo check --offline --locked --all-targets` and `cargo test --offline --locked`: 46 tests passed. Removing the typed search handler made its one collected category/recovery test fail; restoring it returned the full suite to green. An actual binary smoke under OS network denial observed both error codes, a healthy refusal, and text-search recovery. These checks do not attest to installed native-agent compatibility or exact-head paired CI for this new commit.

### UM1-I2 local verification

[VERIFIED LOCAL] `cargo test --offline --locked` passed 51 tests: 24 unit, 17 CLI, and 10 MCP. Formatter and offline locked all-target checks exited `0`. The paired Engine passed 79 tests. One obsolete fixed-scroll test was removed; incremental physical-row tests and the actual narrow/wide PTY flow cover tail reachability.

[VERIFIED LOCAL] The full cached-model smoke ran under OS network denial and printed `Neutral semantic projection and namespace-scoped citation passed`. The same run passed native late-window evidence, source integrity, and the actual current-frame TUI/CLI/MCP checks. Real renderer variants with a different selected hit, a hash corrupted only after scrolling, or a one-byte event-span error each failed the pane verifier. Restoring the exact renderer returned the full PTY flow to success.
[CORRECTION TO CI STATUS] The first paired run `40544122341` passed Linux and failed on macOS after its tests and neutral semantic search passed. macOS reported `expected: sha256:90c2f19a9fd47baa591ada6c28c2c25526c4aa2e5a4e47da4123bec9bfc36fba` and `actual: sha256:90c2f19a9fd47bsha256:90c2f19a9fd47baa591ada6c28c2c25526c4aa2e5a4e47da4123bec9bfc36fba`. This was one discrepant rendered frame. The verifier now retries that field after a redraw and still rejects a repeated wrong value. The regression passes a one-frame truncated hash and fails a stable wrong hash. The same physical PTY flow passed afterward.

[VERIFIED LOCAL] Against the pre-fix CLI commit `31819979cab3c38e78bb2666b937cd9b12cfe9df`, the new frame-transition test failed on the transient hash frame. With the fix, `python3 -m unittest discover -s tests -p 'test_tui_smoke.py' -v` reported `Ran 2 tests ... OK`; the tests cover transient recovery and stable bad-hash refusal. Public source CI runs this command.

[LIMITS] These local synthetic-fixture results preceded publication. They do not attest remote CI, a merge, an installed upgrade, or deployment. No model download or private-store change occurred. The declared Engine pin must match the exact private paired run.


## Historical source-candidate baseline

[PARENT-REPORTED, PRE-CHANGE] Engine candidate `a9eee088525a17efc8e3dcd953dac2112e611877` recorded format checks and 84 passing tests. Paired CLI candidate `3ed6a190f41afd3f03fd373970703a22ce02e917` recorded format checks, 54 passing tests and a locked binary build. Its fresh binary (`SHA-256 002cb70a53cd70e0e5ab9004fbb33ee67a116a55363bfbb3da812caa55345e87`) passed local cached-model and actual 72/120-column PTY smoke under OS network denial. This baseline predates the R2.1 documentation/source changes; it is not evidence for current edits, Cloud, sync, public installation, supported platforms, deployment or remote CI.
Apache-2.0. See [LICENSE](LICENSE).
