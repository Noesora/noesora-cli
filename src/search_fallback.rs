//! CLI-layer text-to-semantic fallback shared by CLI and MCP search handlers.

use std::time::Duration;

use noesora_engine::{ContentScope, SearchError, SearchFilters, SearchMode, SearchResponse, Store};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cloud::{
    api::{is_doc_id, is_sha256_digest, CloudApi},
    auth::{self, CredentialStore},
    CloudError,
};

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

pub(crate) enum CliSearchOutcome {
    Local(SearchOutcome),
    Cloud(Value),
}

pub(crate) enum SemanticFallback {
    None,
    LocalText,
    Cloud,
}

pub(crate) fn cli_search(
    store: &Store,
    query: &str,
    mode: SearchMode,
    filters: &SearchFilters,
    fallback: SemanticFallback,
    credentials: &dyn CredentialStore,
) -> Result<CliSearchOutcome, SearchError> {
    let local = search_with_text_fallback(store, query, mode, filters);
    let needs_embeddings = local
        .as_ref()
        .is_ok_and(|outcome| outcome.response.refused && !outcome.response.index_complete)
        || local.as_ref().is_err_and(|error| {
            matches!(error, SearchError::ModelUnavailable(_))
                || error
                    .to_string()
                    .starts_with("Semantic embeddings are missing or stale.")
        });
    if matches!(fallback, SemanticFallback::None)
        || mode != SearchMode::Semantic
        || !needs_embeddings
        || query.trim().is_empty()
    {
        return local.map(CliSearchOutcome::Local);
    }
    let hint = if matches!(fallback, SemanticFallback::LocalText) {
        "Local semantic embeddings unavailable offline; showing local text results."
    } else if cloud_eligible(filters) {
        match cloud_semantic(store, query, filters.limit, credentials) {
            Some(Ok(payload)) if payload["refused"] == false => {
                return Ok(CliSearchOutcome::Cloud(payload));
            }
            Some(Ok(_)) => "Cloud semantic search found no evidence; showing local text results.",
            Some(Err(error)) if error.code == "CLOUD_INTEGRITY" => {
                "Cloud semantic search returned invalid evidence (CLOUD_INTEGRITY); showing local text results."
            }
            Some(Err(_)) => "Cloud semantic search unavailable; showing local text results. Run noesora doctor to check Cloud readiness.",
            None => return local.map(CliSearchOutcome::Local),
        }
    } else {
        return local.map(CliSearchOutcome::Local);
    };
    let response = store.search(query, SearchMode::Text, filters)?;
    Ok(CliSearchOutcome::Local(SearchOutcome {
        response,
        hint: Some(hint.to_owned()),
    }))
}

fn cloud_eligible(filters: &SearchFilters) -> bool {
    filters.project.is_none()
        && filters.client.is_none()
        && filters.source_namespace.is_none()
        && filters.scope == ContentScope::Conversation
}

#[derive(Deserialize, Serialize)]
struct CloudSearchHit {
    doc_id: String,
    title: String,
    scope: String,
    trust_tier: String,
    locator: String,
    span_start: u64,
    span_end: u64,
    doc_sha256: String,
    text: String,
}

impl CloudSearchHit {
    fn has_citation(&self) -> bool {
        is_doc_id(&self.doc_id)
            && self.scope == "personal"
            && self.trust_tier == "personal-unattested"
            && !self.title.trim().is_empty()
            && !self.title.contains('\0')
            && self.title.encode_utf16().count() <= 200
            && !self.locator.trim().is_empty()
            && !self.locator.starts_with('/')
            && !self.locator.contains('\0')
            && !self.locator.contains("..")
            && self.span_start < self.span_end
            && self.span_end < (1 << 53)
            && is_sha256_digest(&self.doc_sha256)
            && !self.text.is_empty()
            && !self.text.contains('\0')
    }
}

#[derive(Deserialize, Serialize)]
struct CloudSearchResponse {
    schema: String,
    mode: String,
    hits: Vec<CloudSearchHit>,
    refused: bool,
    reason: Option<String>,
}

fn cited_cloud_response(response: Value, limit: usize) -> Result<Value, CloudError> {
    let integrity =
        || CloudError::new("CLOUD_INTEGRITY", "Invalid Cloud semantic search evidence.");
    let mut response: CloudSearchResponse =
        serde_json::from_value(response).map_err(|_| integrity())?;
    if response.schema != "noesora.cloud-kb.search/v1"
        || response.mode != "semantic"
        || response.hits.is_empty() != response.refused
        || response.reason.as_deref() != response.refused.then_some("no_evidence")
        || !response.hits.iter().all(CloudSearchHit::has_citation)
    {
        return Err(integrity());
    }
    let truncated = response.hits.len() > limit;
    response.hits.truncate(limit);
    let mut payload = serde_json::to_value(response).map_err(|_| integrity())?;
    payload["truncated"] = json!(truncated);
    payload["source"] = json!("cloud");
    Ok(payload)
}

fn cloud_semantic(
    store: &Store,
    query: &str,
    limit: usize,
    credentials: &dyn CredentialStore,
) -> Option<Result<Value, CloudError>> {
    let result = || -> Result<Option<Value>, CloudError> {
        let Some(account) = auth::load_account(store)? else {
            return Ok(None);
        };
        let Some(tokens) = auth::stored_credentials(credentials, &account)? else {
            return Ok(None);
        };
        if auth::access_token_expired(&tokens) {
            return Err(CloudError::new(
                "CLOUD_TOKEN_EXPIRED",
                "Cloud access token expired.",
            ));
        }
        let api = CloudApi::new_with_timeouts(
            &account.api_origin,
            Duration::from_secs(2),
            Duration::from_secs(3),
        )?;
        let response = api.search(&tokens.access_token, query, "semantic")?;
        cited_cloud_response(response, limit).map(Some)
    };
    result().transpose()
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
    use crate::cloud::auth::{test_account, test_tokens, MemoryCredentialStore};
    use crate::cloud::test_support::{TempStore, TestReply, TestServer};
    use noesora_engine::RecordInput;

    fn cloud_hit(text: &str) -> Value {
        json!({
            "doc_id": "doc_12345678-1234-1234-1234-123456789abc",
            "title": "Cloud fixture",
            "scope": "personal",
            "trust_tier": "personal-unattested",
            "locator": "kb/doc_12345678-1234-1234-1234-123456789abc.md",
            "span_start": 0,
            "span_end": text.len(),
            "doc_sha256": format!("sha256:{}", "a".repeat(64)),
            "text": text,
        })
    }

    fn cloud_response(hits: Vec<Value>) -> Value {
        let refused = hits.is_empty();
        json!({
            "schema": "noesora.cloud-kb.search/v1",
            "mode": "semantic",
            "refused": refused,
            "reason": refused.then_some("no_evidence"),
            "hits": hits,
        })
    }

    #[test]
    fn cloud_evidence_requires_each_citation_field_on_every_hit() {
        for field in [
            "doc_id",
            "title",
            "scope",
            "trust_tier",
            "locator",
            "span_start",
            "span_end",
            "doc_sha256",
            "text",
        ] {
            let mut uncited = cloud_hit("uncited");
            uncited.as_object_mut().unwrap().remove(field);
            let response = cloud_response(vec![cloud_hit("valid"), uncited]);
            assert_eq!(
                cited_cloud_response(response, 1).unwrap_err().code,
                "CLOUD_INTEGRITY",
                "{field}"
            );
        }
        for (field, value) in [
            ("doc_id", json!("not-a-document")),
            ("locator", json!("../outside")),
            ("span_end", json!(0)),
            ("span_start", json!(-1)),
            ("span_end", json!(1_u64 << 53)),
            ("doc_sha256", json!("sha256:abc")),
        ] {
            let mut hit = cloud_hit("invalid");
            hit[field] = value;
            assert_eq!(
                cited_cloud_response(cloud_response(vec![hit]), 1)
                    .unwrap_err()
                    .code,
                "CLOUD_INTEGRITY",
                "{field}"
            );
        }
    }

    #[test]
    fn explicit_cloud_semantic_search_uses_the_personal_endpoint_and_preserves_refusals() {
        let temp = TempStore::new();
        let credentials = MemoryCredentialStore::default();
        assert!(cloud_semantic(&temp.store, "fixture", 1, &credentials).is_none());
        temp.store
            .write_record(&RecordInput {
                title: "Fixture terms".to_owned(),
                body: "Staged local search evidence.".to_owned(),
                project: "demo".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                files: Vec::new(),
            })
            .unwrap();
        let server = TestServer::start(vec![
            TestReply::json(cloud_response(vec![
                cloud_hit("first"),
                cloud_hit("second"),
            ])),
            TestReply::json(cloud_response(vec![])),
            TestReply::json(cloud_response(vec![json!({"text": "uncited"})])),
            TestReply::status_json(503, json!({"code": "UNAVAILABLE", "message": "offline"})),
        ]);
        let account = test_account(&server.origin);
        auth::save_account(&temp.store, &account).unwrap();
        credentials
            .save(
                &account.api_origin,
                &test_tokens(&account, "fixture-access-token", u64::MAX, None),
            )
            .unwrap();
        let filters = SearchFilters {
            limit: 1,
            ..SearchFilters::default()
        };
        let search = |mode, fallback| {
            cli_search(
                &temp.store,
                "fixture terms",
                mode,
                &filters,
                fallback,
                &credentials,
            )
        };
        assert!(matches!(
            search(SearchMode::Text, SemanticFallback::Cloud),
            Ok(CliSearchOutcome::Local(_))
        ));
        assert!(matches!(
            search(SearchMode::Semantic, SemanticFallback::None),
            Err(SearchError::ModelUnavailable(_))
        ));
        assert!(matches!(
            search(SearchMode::Semantic, SemanticFallback::LocalText),
            Ok(CliSearchOutcome::Local(_))
        ));
        let Ok(CliSearchOutcome::Cloud(hits)) =
            search(SearchMode::Semantic, SemanticFallback::Cloud)
        else {
            panic!("opted-in semantic search should use Cloud when the model is missing");
        };
        assert_eq!(hits["hits"], json!([cloud_hit("first")]));
        assert_eq!(hits["source"], "cloud");
        assert_eq!(hits["truncated"], true);
        for hint in ["found no evidence", "CLOUD_INTEGRITY", "unavailable"] {
            let Ok(CliSearchOutcome::Local(outcome)) =
                search(SearchMode::Semantic, SemanticFallback::Cloud)
            else {
                panic!("Cloud failure should keep local text evidence available");
            };
            assert_eq!(outcome.response.mode, SearchMode::Text);
            assert_eq!(outcome.response.hits[0].title, "Fixture terms");
            assert!(outcome.hint.unwrap().contains(hint));
        }
        let requests = server.finish();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].path.starts_with("/v1/me/kb/search?"));
        assert!(requests[0].path.contains("mode=semantic"));
        assert!(requests[0].path.contains("q=fixture+terms"));
    }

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
