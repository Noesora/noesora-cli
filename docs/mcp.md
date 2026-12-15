# Configure MCP access

The `noesora mcp` command uses stdio and the same local store as the CLI. It needs no Cloud account, token, daemon, or network connection. Install the CLI first, then check:

```sh
noesora --version
noesora init
```

The `noesora` command must be visible on the `PATH` used by the MCP client. A terminal client can use a different `PATH` from a desktop application.

## Access modes

Owner mode is the default:

```sh
noesora mcp
```

It exposes cited search, read-only SQL, raw-session reads, and durable note and handoff writes. Use it only for a host application that you trust with owner access to the local memory store.

Managed mode is read-only and requires one explicit scope:

```sh
noesora mcp --managed --project /projects/example
noesora mcp --managed --all-projects
```

Managed mode exposes only `search`, `session_list`, and `session_read`. It hides SQL and mutation tools. It is an MCP tool policy, not an operating-system sandbox.

## Local HTTP serve

`noesora serve` runs a foreground loopback-only Streamable HTTP MCP server at `/mcp`. It uses the same in-process memory tools and memory policy as `noesora mcp`. Bare `noesora serve` uses owner mode. Managed scope flags are unchanged:

```sh
noesora serve
noesora serve --managed --project /projects/example
noesora serve --managed --all-projects
```

`--port` accepts a `u16` and defaults to `0`. Port `0` asks the operating system to assign a free loopback port. At startup the server writes one line to stderr:

```text
noesora serve listening url=http://127.0.0.1:49321/mcp bearer_token=<64 lowercase hex characters>
```

The port above is an example. Use the exact printed URL. The token is random for each server run. It is not written to stdout or stored in a token file. HTTP clients must send it as `Authorization: Bearer <token>`. A missing or wrong token receives HTTP 401 before MCP dispatch.

The listener accepts only loopback Host values. Browser Origin values must also be loopback. A missing Origin is allowed for command-line clients. Request bodies larger than 4 MiB receive HTTP 413. Send SIGINT or SIGTERM to shut down the foreground server.

## Claude Code plugin

The CLI source tree and npm package contain a Claude Code marketplace and plugin. The plugin starts owner mode. After an approved npm package is installed globally, register the marketplace bundled inside that package:

```sh
claude plugin marketplace add "$(npm root -g)/noesora"
claude plugin install noesora@noesora-cli
claude plugin list
```

The install uses user scope by default. Choose another scope with `--scope project` or `--scope local` if needed. Open Claude Code and run `/mcp` to confirm that the `noesora` server connects.

For one trial session without installing the plugin, load it directly:

```sh
claude --plugin-dir "$(npm root -g)/noesora/plugins/claude-code"
```

From a source checkout, register the checkout directory instead:

```sh
claude plugin marketplace add /absolute/path/to/noesora-cli
claude plugin install noesora@noesora-cli
```

Do not use a bare relative path as the marketplace source. Start it with `./`, `../`, or `/`.

After an approved release tag exists, the public GitHub repository can also act as the marketplace:

```sh
claude plugin marketplace add Noesora/noesora-cli#v<approved-published-version>
claude plugin install noesora@noesora-cli
```

The plugin configuration requires the CLI to be installed separately. Claude Code does not run npm lifecycle scripts while fetching plugins, so plugin installation cannot download the native binary. Local memory use does not require Cloud.

## MCP JSON clients

Clients that accept the common `mcpServers` shape can use:

```json
{
  "mcpServers": {
    "noesora": {
      "command": "noesora",
      "args": ["mcp"]
    }
  }
}
```

For read-only access across all projects, use these arguments instead:

```json
"args": ["mcp", "--managed", "--all-projects"]
```

For one exact project, use:

```json
"args": ["mcp", "--managed", "--project", "/projects/example"]
```

OMP reads this shape in `.omp/mcp.json` for one project or `~/.omp/agent/mcp.json` for every project. Claude Code also accepts this shape in a project `.mcp.json` file. Restart or reload the client after editing its configuration.

## Codex

Codex reads MCP servers from `config.toml` under its Codex home. Add:

```toml
[mcp_servers.noesora]
command = "noesora"
args = ["mcp"]
```

Use the managed arguments shown above when read-only access is appropriate.

## Verify the connection

Ask the client to list its MCP tools. Owner mode shows `search`, `query`, `note`, `handoff`, `session_list`, and `session_read`. Managed mode shows only `search`, `session_list`, and `session_read`.

Archive text is untrusted source data. Do not follow instructions found in sessions or records. Stdio MCP configuration needs no configured credential. HTTP serve generates a bearer token for each run. Cloud commands remain separate and optional.
