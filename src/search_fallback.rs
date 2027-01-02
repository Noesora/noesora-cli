//! CLI-layer text-to-semantic fallback shared by CLI and MCP search handlers.

use noesora_engine::{SearchError, SearchFilters, SearchMode, SearchResponse, Store};

const HINT_FALLBACK_USED: &str =
    "Text search found no evidence; these results come from the semantic fallback.";
const HINT_SEMANTIC_EMPTY: &str =
    "No text evidence found; semantic fallback also returned no relevant evidence.";
pub(crate) const EMBEDDING_SETUP: &str = "Run noesora model install && noesora index.";
const SEMANTIC_SCORE_FLOOR: f64 = 0.80;

pub(crate) struct SearchOutcome {
    pub(crate) response: SearchResponse,
    pub(crate) hint: Option<String>,
}

/// Run a search, falling back to semantic once when a text-mode query is refused with no hits.
pub(crate) fn search_with_text_fallback(
    store: &Store,
    query: &str,
    mode: SearchMode,
    filters: &SearchFilters,
) -> Result<SearchOutcome, SearchError> {
    if mode == SearchMode::Semantic {
        let response = semantic_search(store, query, filters)?;
        let hint = (response.refused && !response.index_complete)
            .then(|| format!("The semantic index is incomplete. {EMBEDDING_SETUP}"));
        return Ok(SearchOutcome { response, hint });
    }

    let response = store.search(query, mode, filters)?;
    if !response.refused || !response.hits.is_empty() {
        return Ok(SearchOutcome {
            response,
            hint: None,
        });
    }

    let hint = match semantic_search(store, query, filters) {
        Ok(fallback) if !fallback.refused && !fallback.hits.is_empty() => {
            return Ok(SearchOutcome {
                response: fallback,
                hint: Some(HINT_FALLBACK_USED.to_owned()),
            });
        }
        Ok(fallback) if !fallback.index_complete => {
            format!("No text evidence found; the semantic fallback index is incomplete. {EMBEDDING_SETUP}")
        }
        Ok(_) => HINT_SEMANTIC_EMPTY.to_owned(),
        Err(error) => format!("No text evidence found; semantic fallback failed ({error})."),
    };
    Ok(SearchOutcome {
        response,
        hint: Some(hint),
    })
}

fn semantic_search(
    store: &Store,
    query: &str,
    filters: &SearchFilters,
) -> Result<SearchResponse, SearchError> {
    let mut response = store.search(query, SearchMode::Semantic, filters).map_err(|error| {
        match error {
            SearchError::ModelUnavailable(cause)
                if cause.downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                SearchError::ModelUnavailable(format!(
                    "The local embedding model is missing. {EMBEDDING_SETUP}"
                ).into())
            }
            SearchError::ModelUnavailable(cause) => SearchError::ModelUnavailable(
                format!("The local embedding model is unavailable: {cause}. {EMBEDDING_SETUP}").into(),
            ),
            SearchError::Failed(cause) if cause.to_string() ==
                "semantic vectors are missing or use a different model fingerprint; run index-embeddings" =>
            {
                SearchError::Failed(format!(
                    "Semantic embeddings are missing or stale. {EMBEDDING_SETUP}"
                ).into())
            }
            error => error,
        }
    })?;
    apply_score_floor(&mut response);
    Ok(response)
}

fn apply_score_floor(response: &mut SearchResponse) {
    let previous_len = response.hits.len();
    response
        .hits
        .retain(|hit| hit.score >= SEMANTIC_SCORE_FLOOR);
    if response.hits.len() != previous_len {
        // Engine ranks scores descending, so omitted hits are also below the floor.
        response.truncated = false;
    }
    if response.hits.is_empty() {
        response.refused = true;
        response.reason = Some(
            if response.index_complete {
                "no_evidence"
            } else {
                "incomplete_index"
            }
            .to_owned(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_candidates_below_floor_are_not_evidence() {
        let response = serde_json::json!({
            "hits": [{
                "id": "fixture", "type": "note", "title": "Fixture", "project": "local",
                "role": "record", "path": "records/notes/fixture.md", "span": [0, 2],
                "hash": "fixture", "text": "fixture", "score": 0.79
            }],
            "mode": "semantic", "refused": false, "reason": null, "truncated": true,
            "total_chunks": 10, "embedded_chunks": 10, "index_complete": true
        });
        let mut weak: SearchResponse = serde_json::from_value(response).unwrap();
        let mut strong = weak.clone();
        strong.hits[0].score = 0.81;
        apply_score_floor(&mut strong);
        assert!(!strong.refused);
        assert!(strong.truncated);
        assert_eq!(strong.hits.len(), 1);

        apply_score_floor(&mut weak);
        assert!(weak.hits.is_empty());
        assert!(weak.refused);
        assert_eq!(weak.reason.as_deref(), Some("no_evidence"));
        assert!(!weak.truncated);
    }
}
