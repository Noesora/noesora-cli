# Noesora for Grok Build, Grok Bot, and Cursor

The package root is the repository root: submit that Git repository, not `plugins/cursor` alone. The entry point is `.cursor-plugin/plugin.json`; the skills live in `plugins/cursor/skills`.

### Test before submitting

1. In Grok Build or Cursor, import the Git repository as a plugin from **Customize → Plugins** (or your team's **Plugins & MCPs** dashboard). Select a reviewed revision for testing and enable **Noesora**. Confirm its logo, both skills, and the remote MCP entry appear.
2. In a new chat, ask the agent to run Noesora's `connect` tool. Approve the device OAuth grant using the exact verification link and code it returns. Keep the same session and check `connect_status` at the returned interval until it reports `authorized`. No pasted token is needed.
3. Try “Look up my saved notes on [topic]” and verify a cited answer, then try a query with no matching note and check that it doesn't invent one. Try “Save this decision to [shared project]” and verify the agent drafts the exact proposal and asks before submitting. Only approve with a test workspace if you intend to create a real review proposal.
4. Once the package is reviewed and merged, use the [Grok Build submission form](https://grok.com/marketplace/submit-a-plugin) or the [Cursor publish form](https://cursor.com/marketplace/publish). Provide the Git repository and tested revision, logo, a short description, and disclose the hosted MCP endpoint and user approval flow.

### Add the MCP server in Grok Bot

Open **Connect apps → Add a custom connector**. Name it **Noesora**, choose **Remote HTTPS** (Streamable HTTP), set the server URL to `https://mcp.noesora.xyz/v1`, add the HTTP header `X-Noesora-Auth: device`, and choose **Add plugin**. Use the same `connect` / `connect_status` flow in that Bot. This registers the tools, not the Git package's bundled skills. Ask the Bot for a cited lookup or an explicitly approved proposal; a proposal still needs steward review before it becomes shared memory.
