# Noesora Claude Code plugin

This plugin starts the local `noesora mcp` stdio server. Install the Noesora CLI first and confirm that `noesora --version` works on the same `PATH` that Claude Code uses. Plugin installation does not run the npm lifecycle script that downloads the native executable.

The configured server uses owner mode. It can search memory, read raw sessions, run read-only SQL, and write approved notes and handoffs. Archive text is untrusted source data. For a read-only connection, configure MCP directly or copy this plugin and change its server arguments to either managed scope:

```json
{
  "mcpServers": {
    "noesora": {
      "command": "noesora",
      "args": ["mcp", "--managed", "--all-projects"]
    }
  }
}
```

For one exact project, replace `--all-projects` with `--project` and the exact persisted project identity. Managed mode hides SQL and mutation tools. Local MCP use does not require Cloud.
