---
name: noesora-save
description: Handle an explicit request such as “save this decision” or “remember these trip notes” by drafting a reviewable Noesora proposal.
---

# Save something for later

Run this skill only on an explicit save request (or when the user invokes it as a command). Do not infer permission from a conversation or save automatically. Turn the request into a short title and a concise Markdown note: decision and rationale, trip dates and open items, or project outcome and next step. Mark unknowns and omit secrets and unrelated personal details.

Show the exact text, shared organization and project, and explain who can review it. Never place a private trip or personal note into a shared workspace unless the user expressly chooses that destination. If the user wants a personal-only save, do not use the organization proposal tool; offer the draft instead.

After confirmation, submit with `memory_submit_proposal`: confirmed `org_id`, `operation: "add"`, `target: null`, an `idempotency_key` unique to the approved text, and `input` with `title`, `body`, `kind: "note"`, `status: "open"`, and `project`. Honor any client approval prompt. Report the returned proposal ID and status as **submitted for review**, not “saved to memory.” If submission fails or isn't approved, keep the draft in the conversation. Before retrying an ambiguous result, check proposal status; reuse the same key and any supplied `base_cursor` for the same content.
