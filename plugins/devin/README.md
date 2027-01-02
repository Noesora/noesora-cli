# Noesora for Devin

In Devin **Customize → Plugins → From repository**, choose `Noesora/noesora-cli`, enter `plugins/devin` as the subdirectory, and select a reviewed revision. To try an existing checkout in Devin CLI:

```sh
devin plugins install --local ./plugins/devin
```

Start a new Devin session. The package connects to `https://mcp.noesora.xyz/v1` over Streamable HTTP with the public `X-Noesora-Auth: device` selector. Ask Devin to run the Noesora `connect` tool, open the returned verification link and approve the OAuth grant in your browser. Keep the same MCP session while Devin checks `connect_status`, respecting the returned interval. Continue when the hosted tool reports `authorized`; reconnect if the MCP session is lost. You don't need to give Devin a token. A plain browser OAuth connection at this endpoint requires a pre-registered Noesora client; the bundled device flow avoids that requirement.

| Devin skill | Use it to |
| --- | --- |
| `/noesora:noesora-memory-search` | Recover cited decisions before changing architecture or following an older runbook. |
| `/noesora:noesora-handoff` | Draft and submit an approved, structured handoff for steward review. |
| `/noesora:noesora-skills-sync` | Inspect a pinned skill revision before importing it, or propose a reusable workflow. |

For a first check, ask Devin to look up a note you know exists and verify its citation. Use personal KB search for private notes and explicitly choose an organization for shared memory. A submitted proposal isn't canonical memory; approval happens outside chat.
