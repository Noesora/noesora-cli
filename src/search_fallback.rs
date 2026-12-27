//! CLI-layer text-to-semantic fallback shared by CLI and MCP search handlers.

use noesora_engine::{SearchError, SearchFilters, SearchMode, SearchResponse, Store};

const HINT_FALLBACK_USED: &str =
    "Text search found no evidence; these results come from the semantic fallback.";
const HINT_SEMANTIC_EMPTY: &str = "No text evidence found; semantic fallback also returned no evidence. Try `--mode semantic` or install the local model with `noesora model install` and `noesora index`.";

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
    let response = store.search(query, mode, filters)?;
    if mode != SearchMode::Text || !response.refused || !response.hits.is_empty() {
        return Ok(SearchOutcome {
            response,
            hint: None,
        });
    }

    let hint = match store.search(query, SearchMode::Semantic, filters) {
        Ok(fallback) if !fallback.refused && !fallback.hits.is_empty() => {
            return Ok(SearchOutcome {
                response: fallback,
                hint: Some(HINT_FALLBACK_USED.to_owned()),
            });
        }
        Ok(_) => HINT_SEMANTIC_EMPTY.to_owned(),
        Err(SearchError::ModelUnavailable(_)) => {
            "No text evidence found; semantic fallback is unavailable because the local model is not installed. Try `--mode semantic` or install the model with `noesora model install` and `noesora index`.".to_owned()
        }
        Err(error) => format!(
            "No text evidence found; semantic fallback failed ({error}). Try `--mode semantic` or install the local model with `noesora model install` and `noesora index`."
        ),
    };
    Ok(SearchOutcome {
        response,
        hint: Some(hint),
    })
}
