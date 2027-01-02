---
name: noesora-lookup
description: Answer casual questions about saved notes, past decisions, trips, or project context with citations from Noesora Cloud.
---

# Look up something we saved

When asked “What did we decide?”, “What were the dates for that trip?”, or “Where are my notes on this?”, turn the request into a focused query. Use `kb_search` for personal notes; use `memory_search` with the confirmed `org_id` for a shared project. Ask a short clarification if the notebook or organization is unclear, rather than searching multiple destinations.

Answer the question first, then cite the supporting note titles and returned pointers (document revision, object version, or path and span as available). Distinguish a remembered plan from a current fact. Never paste unrelated private context into the conversation.

If Noesora returns `refused: true` or nothing supports the answer, say you couldn't find a supporting note. You may offer one narrower search. If the connection failed, say it needs to be restored. Do not fill gaps with guesses, call a search miss a verified absence, or save anything during lookup.
