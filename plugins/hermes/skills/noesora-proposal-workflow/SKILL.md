---
name: noesora-proposal-workflow
description: Draft and submit organization memory for steward review in Hermes, with explicit approval and no unattended writes.
---

# Propose a shared memory update

If the package is enabled, connect from a live Hermes session via the README's device OAuth flow. For a manually managed OAuth connection, the Hermes command is:

```sh
hermes mcp add noesora --url https://mcp.noesora.xyz/v1 --auth oauth
```

That route needs a compatible Noesora OAuth client; see the README before using it. Keep the server untrusted. Never ask for credentials in chat or change trust to get past an approval.

1. Confirm the organization and project. Use cited recall to check for duplication; present the exact Markdown proposal, its destination, and the supporting sources. Ask the user to approve submission. A cron, background job, or chat without a reachable approver may prepare a draft but must not submit it.
2. For new material, call `memory_submit_proposal` with the confirmed `org_id`, `operation: "add"`, `target: null`, and an `idempotency_key` unique to the approved text. Supply `input` with `title`, `body`, `kind: "note"`, `status: "open"`, and `project`. Include exact evidence references where returned. Honor Hermes's tool approval prompt as a separate gate.
3. Return the proposal ID and server-reported status. Steward review is outside chat; the submission does not write canonical memory. For an uncertain result, check via `memory_list_proposals` or `memory_get_proposal` before retrying an unchanged request with the same key and any supplied `base_cursor`. If approval is denied or the tool is unavailable, return the unsent draft.
