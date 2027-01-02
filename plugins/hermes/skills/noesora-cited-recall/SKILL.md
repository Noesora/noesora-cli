---
name: noesora-cited-recall
description: Retrieve and verify cited evidence from a local Noesora vault and from Noesora Cloud without silently changing scope.
---

# Recall with citations

1. In a Hermes session with access to the user's local vault, start with `noesora --json search "<query>" --mode text --project "<project>"` (omit `--project` only when a broader local search is intended). Use semantic mode for a paraphrase only when local embeddings are available. Do not initialize a store or use `--cloud-fallback` just to satisfy a lookup.
2. If the user asked for Cloud context, or agrees to a Cloud search after a local miss, send only the necessary query. Use `kb_search` for personal KB notes, or `memory_search` for a confirmed organization. In a gateway or hosted Hermes session, say if the local vault is unavailable rather than implying it was searched.
3. Label each answer's sources **Local vault**, **Personal Cloud KB**, or **Shared organization**. Quote only supporting text and retain returned paths, spans, hashes, or document revisions. For a shared exact object reference, use `memory_get_object` to check the claim against the cited version when needed. Report conflicting evidence rather than merging it into one conclusion.
4. If a source refuses (`refused: true`) or returns no usable evidence, report that for that source. An auth failure, unavailable vault, or incomplete index is not evidence of absence. Do not infer a fact from an empty result.
