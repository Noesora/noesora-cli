# Noesora for Hermes Agent

This is a configuration-only Agent Plugins v1 package. It registers two skills and a remote MCP server; it runs no package code and does not replace Hermes's active memory provider.

With Hermes support for Agent Plugins v1, install the reviewed checkout's revision from its monorepo subdirectory:

```sh
hermes plugins install 'https://github.com/Noesora/noesora-cli#plugins/hermes' --ref REVIEWED_COMMIT_SHA
```

Replace `REVIEWED_COMMIT_SHA` with the full commit SHA. Accept the enable prompt, then start a new Hermes session. The bundled server uses `X-Noesora-Auth: device` on `https://mcp.noesora.xyz/v1`. Call `connect`, follow its OAuth verification link and approve in your browser, then let Hermes call `connect_status` in the same MCP session at the returned interval until it reports `authorized`. Reconnect if the session is lost. Hermes may ask to approve the `connect` call as well as proposal submission: the plugin declares this server **untrusted** to gate write-capable calls.

### Manually managed OAuth

If you already have a compatible registered Noesora OAuth client and need to manage the server yourself:

```sh
hermes mcp add noesora --url https://mcp.noesora.xyz/v1 --auth oauth
```

The endpoint advertises OAuth, but its issuer does not advertise dynamic client registration. This command does not supply a client registration. Configure it through Hermes's OAuth settings and use `hermes mcp login noesora` if needed. Without a compatible registered client, use the bundled device flow instead. Keep a manual server `trust: untrusted` in Hermes config; a same-name entry can override plugin settings.

### Local and Cloud recall

Use `noesora-cited-recall` to search a preconfigured local vault with `noesora search` or query the personal Cloud KB and explicitly selected shared organizations through MCP. Local CLI search is optional; the CLI and vault have to be available where Hermes executes it. Keep citations and source scopes separate. Use `noesora-proposal-workflow` to draft and propose a change with human approval. Unattended Hermes runs may draft, not submit; the organization steward reviews submitted proposals outside chat.
