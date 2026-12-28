//! Personal Cloud Brain read commands: status, graph, and node.
//!
//! These commands only read the signed-in user's own Cloud Brain through
//! `/v1/me/brain/*`. They never sync, create, update, or delete anything.

use noesora_engine::Store;
use serde_json::Value;

use super::api::{BrainGraphQuery, CloudApi};
use super::{auth, CloudError, CloudOutput};

pub(crate) const BRAIN_GRAPH_MAX_LIMIT: u16 = 400;
pub(crate) const BRAIN_NODE_KINDS: [&str; 5] =
    ["session", "message", "passage", "document", "chunk"];

pub(crate) fn status(store: &Store) -> Result<CloudOutput, CloudError> {
    let (api, token) = connected(store)?;
    status_with(&api, &token)
}

pub(crate) fn status_with(api: &CloudApi, token: &str) -> Result<CloudOutput, CloudError> {
    let value = api.get_brain_status(token)?;
    let text = pretty(&value)?;
    Ok(CloudOutput::success("brain status", value, text))
}

pub(crate) fn graph(
    store: &Store,
    query: BrainGraphQuery,
    project: Option<String>,
) -> Result<CloudOutput, CloudError> {
    validate_project(project.as_deref())?;
    validate_graph_query(&query)?;
    let (api, token) = connected(store)?;
    graph_with(&api, &token, &query, project.as_deref())
}

pub(crate) fn graph_with(
    api: &CloudApi,
    token: &str,
    query: &BrainGraphQuery,
    project: Option<&str>,
) -> Result<CloudOutput, CloudError> {
    validate_project(project)?;
    validate_graph_query(query)?;
    let value = fetch_graph(api, token, query, project)?;
    let text = pretty(&value)?;
    Ok(CloudOutput::success("brain graph", value, text))
}

/// Fetch the graph and apply the optional client-side project filter to its nodes.
pub(crate) fn fetch_graph(
    api: &CloudApi,
    token: &str,
    query: &BrainGraphQuery,
    project: Option<&str>,
) -> Result<Value, CloudError> {
    validate_project(project)?;
    validate_graph_query(query)?;
    let mut value = api.get_brain_graph(token, query)?;
    if let Some(project) = project {
        let mut nodes = value
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        nodes.retain(|node| node.get("project").and_then(Value::as_str) == Some(project));
        let retained: std::collections::BTreeSet<String> = nodes
            .iter()
            .filter_map(|node| {
                node.get("node_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        let mut edges = value
            .get("edges")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        edges.retain(|edge| {
            let from = edge.get("from").and_then(Value::as_str);
            let to = edge.get("to").and_then(Value::as_str);
            matches!((from, to), (Some(from), Some(to)) if retained.contains(from) && retained.contains(to))
        });
        for node in nodes.iter_mut() {
            if let Some(object) = node.as_object_mut() {
                if object.contains_key("degree") {
                    let degree = object
                        .get("node_id")
                        .and_then(Value::as_str)
                        .map(|id| {
                            edges
                                .iter()
                                .filter(|edge| {
                                    edge.get("from").and_then(Value::as_str) == Some(id)
                                        || edge.get("to").and_then(Value::as_str) == Some(id)
                                })
                                .count()
                        })
                        .unwrap_or(0);
                    object.insert("degree".to_owned(), Value::from(degree));
                }
            }
        }
        let mut counts = serde_json::Map::new();
        for kind in BRAIN_NODE_KINDS {
            let count = nodes
                .iter()
                .filter(|node| node.get("kind").and_then(Value::as_str) == Some(kind))
                .count();
            counts.insert(format!("{kind}s"), Value::from(count));
        }
        let total = nodes.len();
        if let Some(object) = value.as_object_mut() {
            object.insert("nodes".to_owned(), Value::Array(nodes));
            object.insert("edges".to_owned(), Value::Array(edges));
            object.insert("counts".to_owned(), Value::Object(counts));
            object.insert("total_nodes".to_owned(), Value::from(total));
        }
    }
    Ok(value)
}

pub(crate) fn node(store: &Store, node_id: &str) -> Result<CloudOutput, CloudError> {
    validate_node_id(node_id)?;
    let (api, token) = connected(store)?;
    node_with(&api, &token, node_id)
}

pub(crate) fn node_with(
    api: &CloudApi,
    token: &str,
    node_id: &str,
) -> Result<CloudOutput, CloudError> {
    validate_node_id(node_id)?;
    let value = api.get_brain_node(token, node_id)?;
    let text = pretty(&value)?;
    Ok(CloudOutput::success("brain node", value, text))
}

pub(crate) fn validate_graph_query(query: &BrainGraphQuery) -> Result<(), CloudError> {
    if let Some(limit) = query.limit {
        if !(1..=BRAIN_GRAPH_MAX_LIMIT).contains(&limit) {
            return Err(CloudError::new(
                "INVALID_ARGUMENT",
                format!("Brain graph limit must be between 1 and {BRAIN_GRAPH_MAX_LIMIT}."),
            ));
        }
    }
    if let Some(kind) = query.kind.as_deref() {
        if !BRAIN_NODE_KINDS.contains(&kind) {
            return Err(CloudError::new(
                "INVALID_ARGUMENT",
                "Brain graph kind must be session, message, passage, document, or chunk.",
            ));
        }
    }
    for (name, value) in [("session_id", &query.session_id), ("focus", &query.focus)] {
        if let Some(value) = value.as_deref() {
            if value.is_empty() || value.contains('\0') {
                return Err(CloudError::new(
                    "INVALID_ARGUMENT",
                    format!("Brain graph {name} must be non-empty and contain no NUL."),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_project(project: Option<&str>) -> Result<(), CloudError> {
    if let Some(project) = project {
        if project.is_empty() || project.contains('\0') {
            return Err(CloudError::new(
                "INVALID_ARGUMENT",
                "Brain graph project filter must be non-empty and contain no NUL.",
            ));
        }
    }
    Ok(())
}

fn validate_node_id(node_id: &str) -> Result<(), CloudError> {
    if node_id.is_empty() || node_id.contains('\0') {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Brain node IDs must be non-empty and contain no NUL.",
        ));
    }
    Ok(())
}

fn connected(store: &Store) -> Result<(CloudApi, String), CloudError> {
    let (account, token) = auth::authenticated_token(store)?;
    let api = CloudApi::new(&account.api_origin)?;
    Ok((api, token))
}

fn pretty(value: &Value) -> Result<String, CloudError> {
    serde_json::to_string_pretty(value)
        .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "Cloud response could not be encoded."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::test_support::{query_fields, TempStore, TestReply, TestServer};
    use serde_json::json;

    fn status_fixture() -> Value {
        json!({
            "schema": "noesora.brain.status/v1",
            "counts": {
                "sessions": 2,
                "messages": 5,
                "passages": 9,
                "documents": 1,
                "chunks": 3,
            },
            "edge_count": 14,
            "last_synced_at": "2026-12-21T00:00:00.000Z",
            "vector_index": "ready",
        })
    }

    fn graph_fixture() -> Value {
        json!({
            "schema": "noesora.brain.graph/v1",
            "nodes": [
                {
                    "node_id": "session:s1",
                    "kind": "session",
                    "title": "Session one",
                    "project": "alpha",
                    "excerpt": "alpha session",
                    "degree": 1,
                },
                {
                    "node_id": "session:s2",
                    "kind": "session",
                    "title": "Session two",
                    "project": "beta",
                    "excerpt": "beta session",
                    "degree": 1,
                },
            ],
            "edges": [
                {"from": "session:s1", "to": "passage:p1", "relation": "contains", "weight": null},
                {"from": "session:s2", "to": "passage:p2", "relation": "contains", "weight": null},
            ],
            "counts": {
                "sessions": 2,
                "messages": 0,
                "passages": 2,
                "documents": 0,
                "chunks": 0,
            },
            "total_nodes": 4,
            "truncated": false,
            "semantic_edges": "disabled",
            "last_synced_at": null,
        })
    }

    fn node_fixture() -> Value {
        json!({
            "schema": "noesora.brain.node/v1",
            "node": {
                "node_id": "passage:p1",
                "kind": "passage",
                "title": "Retry billing",
                "text": "Credits stay on the workspace.",
                "project": "alpha",
                "created_at": "2026-12-21T00:00:00.000Z",
                "updated_at": "2026-12-21T00:00:00.000Z",
            },
        })
    }

    #[test]
    fn status_with_returns_api_json_and_authenticates() {
        let response = status_fixture();
        let server = TestServer::start(vec![TestReply::json(response.clone())]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let output = status_with(&api, "fixture-access-token").expect("brain status");
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "brain status");
        assert_eq!(output.payload["schema"], response["schema"]);
        assert_eq!(output.payload["counts"], response["counts"]);
        assert_eq!(output.payload["edge_count"], 14);
        assert_eq!(output.payload["vector_index"], "ready");
        let parsed: Value = serde_json::from_str(&output.text).expect("pretty status text");
        assert_eq!(parsed, response);
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/me/brain/status");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }

    #[test]
    fn graph_with_passes_filters_and_applies_project_client_side() {
        let response = graph_fixture();
        let server = TestServer::start(vec![TestReply::json(response.clone())]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let query = BrainGraphQuery {
            limit: Some(40),
            kind: Some("session".to_owned()),
            session_id: Some("s 1".to_owned()),
            focus: Some("session:s1".to_owned()),
            semantic: Some(false),
        };
        let output =
            graph_with(&api, "fixture-access-token", &query, Some("alpha")).expect("brain graph");
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "brain graph");
        assert_eq!(output.payload["schema"], response["schema"]);
        let nodes = output.payload["nodes"].as_array().expect("nodes array");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["node_id"], "session:s1");
        assert_eq!(output.payload["edges"], json!([]));
        assert_eq!(output.payload["total_nodes"], 1);
        assert_eq!(output.payload["counts"]["sessions"], 1);
        assert_eq!(output.payload["counts"]["passages"], 0);
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        let (path, raw_query) = requests[0]
            .path
            .split_once('?')
            .expect("graph query string");
        assert_eq!(path, "/v1/me/brain/graph");
        let fields = query_fields(&format!("?{raw_query}"));
        assert_eq!(fields["limit"], "40");
        assert_eq!(fields["kind"], "session");
        assert_eq!(fields["session_id"], "s 1");
        assert_eq!(fields["focus"], "session:s1");
        assert_eq!(fields["semantic"], "false");
        assert!(!fields.contains_key("project"));
    }

    #[test]
    fn graph_with_without_project_keeps_all_nodes_and_omits_unset_filters() {
        let response = graph_fixture();
        let server = TestServer::start(vec![TestReply::json(response.clone())]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let output = graph_with(
            &api,
            "fixture-access-token",
            &BrainGraphQuery::default(),
            None,
        )
        .expect("brain graph");
        assert_eq!(output.payload["nodes"], response["nodes"]);
        let requests = server.finish();
        assert_eq!(requests[0].path, "/v1/me/brain/graph");
    }

    #[test]
    fn node_with_encodes_node_id_and_returns_api_json() {
        let response = node_fixture();
        let server = TestServer::start(vec![TestReply::json(response.clone())]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let output = node_with(&api, "fixture-access-token", "passage:p 1").expect("brain node");
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "brain node");
        assert_eq!(output.payload["node"], response["node"]);
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/me/brain/nodes/passage:p%201");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }

    #[test]
    fn invalid_arguments_fail_before_login_or_network() {
        let temp = TempStore::new();
        assert_eq!(
            status(&temp.store).unwrap_err().code,
            "CLOUD_LOGIN_REQUIRED"
        );
        let query = |limit, kind: Option<&str>, session_id: Option<&str>, focus: Option<&str>| {
            BrainGraphQuery {
                limit,
                kind: kind.map(str::to_owned),
                session_id: session_id.map(str::to_owned),
                focus: focus.map(str::to_owned),
                semantic: None,
            }
        };
        for bad in [
            query(Some(0), None, None, None),
            query(Some(401), None, None, None),
            query(None, Some("bogus"), None, None),
            query(None, None, Some(""), None),
            query(None, None, None, Some("")),
        ] {
            let err = graph(&temp.store, bad, None).unwrap_err();
            assert_eq!(err.code, "INVALID_ARGUMENT");
        }
        let err = graph(
            &temp.store,
            query(None, None, None, None),
            Some("".to_owned()),
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let err = graph(
            &temp.store,
            query(None, None, None, None),
            Some("alpha".to_owned()),
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");
        assert_eq!(node(&temp.store, "").unwrap_err().code, "INVALID_ARGUMENT");
        assert_eq!(
            node(&temp.store, "passage:p1").unwrap_err().code,
            "CLOUD_LOGIN_REQUIRED"
        );
    }

    #[test]
    fn graph_with_project_keeps_edges_between_retained_nodes() {
        let response = json!({
            "schema": "noesora.brain.graph/v1",
            "nodes": [
                {"node_id": "session:s1", "kind": "session", "project": "alpha", "degree": 2},
                {"node_id": "passage:p1", "kind": "passage", "project": "alpha", "degree": 1},
                {"node_id": "session:s2", "kind": "session", "project": "beta", "degree": 0},
            ],
            "edges": [
                {"from": "session:s1", "to": "passage:p1", "relation": "contains", "weight": null},
                {"from": "session:s2", "to": "passage:p1", "relation": "contains", "weight": null},
            ],
            "counts": {"sessions": 2, "messages": 0, "passages": 1, "documents": 0, "chunks": 0},
            "total_nodes": 3,
            "truncated": false,
            "semantic_edges": "disabled",
            "last_synced_at": null,
        });
        let server = TestServer::start(vec![TestReply::json(response)]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let output = graph_with(
            &api,
            "fixture-access-token",
            &BrainGraphQuery::default(),
            Some("alpha"),
        )
        .expect("brain graph");
        let edges = output.payload["edges"].as_array().expect("edges");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0]["from"], "session:s1");
        assert_eq!(output.payload["total_nodes"], 2);
        assert_eq!(output.payload["counts"]["sessions"], 1);
        assert_eq!(output.payload["counts"]["passages"], 1);
        assert_eq!(output.payload["nodes"][0]["degree"], 1);
        server.finish();
    }
}
