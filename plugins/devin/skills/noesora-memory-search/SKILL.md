---
name: noesora-memory-search
description: Recover cited decisions, prior implementation attempts, and ops context from Noesora before planning or resuming Devin work.
---

# Recover prior decisions

1. Identify the repo, component, and decision or incident. Ask which organization to search if the session does not establish one. Use `kb_search` for the user's personal Cloud KB; use `memory_search` with the confirmed `org_id` for shared project history. Start with the exact repo or component name and the decision in question.
2. Cite what actually supports the decision: title, path or object version, and returned span and hash when available. For an exact shared object reference, use `memory_get_object` with the returned organization, object ID, and hash. Do not treat a pending proposal as an accepted decision.
3. Before acting, cross-check dated decisions against the current checkout or runbook. In the session recap, separate **Prior decision**, **Current evidence**, and **Open questions**. Preserve conflicting citations rather than silently picking the newest.
4. If the tool returns `refused: true` or no usable citations, say Noesora did not return supporting evidence. Refine the query once or consult the repo and label that source separately. Report auth or transport failures as such; they do not show that no decision exists.

If disconnected, use this plugin's `connect` flow as described in its README, with the user present. Never ask for a bearer token in chat.
