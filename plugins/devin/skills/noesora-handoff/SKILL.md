---
name: noesora-handoff
description: Prepare and submit a reviewed Noesora memory handoff for another Devin session, including shipped changes, decisions, and remaining work.
---

# Propose a Devin session handoff

When transferring work across sessions or closing a task, draft a short handoff:

- **Goal and scope:** repo, project, issue, and the expected outcome.
- **Shipped or verified:** PR or commit, changed paths, and checks actually run. State what is only proposed or still unverified.
- **Decisions and evidence:** why this approach, citations, and dead ends worth avoiding.
- **Next action:** owner if known, remaining blockers, and the next useful check.

Confirm the destination organization and project and get approval for the exact text before sending it. Remove secrets, private transcripts, and unrelated context.

Submit with `memory_submit_proposal` using the confirmed `org_id`, `operation: "add"`, `target: null`, and an `idempotency_key` unique to this handoff. Supply `input` with `title`, Markdown `body`, `kind: "note"`, `status: "open"`, and `project`. Include relevant `files` and exact returned `evidence_refs` when available, never fabricated locators. For an identical retry, reuse the key and any supplied `base_cursor`; after an ambiguous response, check for the proposal before sending again.

Return the proposal ID and reported status. Tell the receiving Devin session that it is pending steward review; don't call it canonical memory or imply a merge, deploy, or approval. If submission is denied or unavailable, return the draft to the user instead.
