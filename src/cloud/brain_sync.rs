//! One-way sync of local sessions, messages, and passages into the Cloud brain.
//!
//! Nodes and edges are derived deterministically from local IDs. No local
//! embedding vectors are uploaded; the Cloud derives semantic edges with
//! Atlas Vector Search.

use std::collections::BTreeSet;
use std::time::Duration;

use noesora_engine::Store;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::api::CloudApi;
use super::pacing::Pacer;
use super::CloudError;

pub(crate) const BRAIN_SYNC_SCHEMA: &str = "noesora.brain.sync/v1";
const PAGE_SIZE: usize = 100;
const MAX_NODES: usize = 200;
const MAX_EDGES: usize = 400;
const MAX_BATCH_BYTES: usize = 512 * 1024;
const MAX_NODE_TEXT_BYTES: usize = 64 * 1024;
const MAX_TITLE_CHARS: usize = 200;

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct BrainSyncSummary {
    pub(crate) nodes_created: usize,
    pub(crate) nodes_updated: usize,
    pub(crate) nodes_unchanged: usize,
    pub(crate) edges_created: usize,
    pub(crate) edges_updated: usize,
    pub(crate) edges_unchanged: usize,
    pub(crate) failed_batches: usize,
    #[serde(skip)]
    pub(crate) errors: Vec<BrainSyncError>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BrainSyncError {
    pub(crate) batch: usize,
    pub(crate) code: String,
    pub(crate) error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) http_status: Option<u16>,
}

#[derive(Debug, Clone, Serialize)]
struct BrainNode {
    node_id: String,
    kind: &'static str,
    title: String,
    text: String,
    content_hash: String,
    session_id: Option<String>,
    message_id: Option<String>,
    doc_id: Option<String>,
    chunk_index: Option<u32>,
    project: Option<String>,
    client: Option<String>,
    role: Option<String>,
    path: Option<String>,
    locator: Option<String>,
    sha256: Option<String>,
    byte_start: Option<u64>,
    byte_end: Option<u64>,
    timestamp: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct BrainEdge {
    from: String,
    to: String,
    relation: &'static str,
    weight: Option<f64>,
}

#[derive(Serialize)]
struct BrainBatch<'a> {
    schema: &'static str,
    nodes: &'a [BrainNode],
    edges: &'a [BrainEdge],
}

pub(crate) fn sync_brain(
    store: &Store,
    api: &CloudApi,
    token: &str,
) -> Result<BrainSyncSummary, CloudError> {
    let mut pacer = Pacer::new(super::pacing::configured_pause());
    sync_brain_with(store, api, token, &mut pacer)
}

/// Syncs the local brain to the Cloud, pacing each batch request.
///
/// Takes a generic [`Pacer`] so tests can inject their own sleep implementation
/// instead of blocking, mirroring the injectable-sleep convention in auth.rs.
pub(crate) fn sync_brain_with<S>(
    store: &Store,
    api: &CloudApi,
    token: &str,
    pacer: &mut Pacer<S>,
) -> Result<BrainSyncSummary, CloudError>
where
    S: FnMut(Duration),
{
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut edge_keys = BTreeSet::new();
    load_sessions(store, &mut nodes)?;
    load_messages(store, &mut nodes, &mut edges, &mut edge_keys)?;
    load_passages(store, &mut nodes, &mut edges, &mut edge_keys)?;
    let mut summary = BrainSyncSummary::default();
    let mut batch_number = 0usize;
    for chunk in node_batches(&nodes) {
        batch_number += 1;
        let body = BrainBatch {
            schema: BRAIN_SYNC_SCHEMA,
            nodes: chunk,
            edges: &[],
        };
        pacer.step();
        apply_batch(api, token, &body, batch_number, &mut summary);
    }
    for chunk in edges.chunks(MAX_EDGES) {
        batch_number += 1;
        let body = BrainBatch {
            schema: BRAIN_SYNC_SCHEMA,
            nodes: &[],
            edges: chunk,
        };
        pacer.step();
        apply_batch(api, token, &body, batch_number, &mut summary);
    }
    Ok(summary)
}

fn apply_batch(
    api: &CloudApi,
    token: &str,
    body: &BrainBatch<'_>,
    batch_number: usize,
    summary: &mut BrainSyncSummary,
) {
    match api.post_brain_sync(token, body) {
        Ok(value) => {
            summary.nodes_created += count_field(&value, "nodes_created");
            summary.nodes_updated += count_field(&value, "nodes_updated");
            summary.nodes_unchanged += count_field(&value, "nodes_unchanged");
            summary.edges_created += count_field(&value, "edges_created");
            summary.edges_updated += count_field(&value, "edges_updated");
            summary.edges_unchanged += count_field(&value, "edges_unchanged");
        }
        Err(error) => {
            summary.failed_batches += 1;
            summary.errors.push(BrainSyncError {
                batch: batch_number,
                code: error.code,
                error: error.message,
                http_status: error.http_status,
            });
        }
    }
}

fn count_field(value: &serde_json::Value, key: &str) -> usize {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0)
}

fn node_batches(nodes: &[BrainNode]) -> Vec<&[BrainNode]> {
    let mut batches = Vec::new();
    let mut start = 0usize;
    while start < nodes.len() {
        let mut end = start;
        let mut bytes = 0usize;
        while end < nodes.len() && end - start < MAX_NODES {
            let size = serde_json::to_vec(&nodes[end])
                .map(|value| value.len())
                .unwrap_or(0);
            if end > start && bytes + size > MAX_BATCH_BYTES {
                break;
            }
            bytes += size;
            end += 1;
        }
        batches.push(&nodes[start..end]);
        start = end;
    }
    batches
}

fn load_sessions(store: &Store, nodes: &mut Vec<BrainNode>) -> Result<(), CloudError> {
    let mut offset = 0usize;
    loop {
        let page = store
            .query(&format!(
                "SELECT id, client, project, title, created_at, updated_at, hash, message_count FROM sessions ORDER BY id LIMIT {PAGE_SIZE} OFFSET {offset}"
            ))
            .map_err(|error| local_error(format!("Could not list local sessions: {error}")))?;
        let count = page.rows.len();
        for row in page.rows {
            if row.len() != 8 {
                return Err(local_error(
                    "Local session listing returned an unexpected row.",
                ));
            }
            let id = value_text(&row[0]);
            let client = value_text(&row[1]);
            let project = value_text(&row[2]);
            let title = value_text(&row[3]);
            let created_at = value_text(&row[4]);
            let updated_at = value_text(&row[5]);
            let hash = value_text(&row[6]);
            let message_count = value_text(&row[7]);
            let text = format!(
                "Session {title}\nProject: {project}\nClient: {client}\nMessages: {message_count}\nStarted: {created_at}\nUpdated: {updated_at}"
            );
            let node = build_node(
                format!("session:{id}"),
                "session",
                title,
                text,
                Some(id.clone()),
                None,
                None,
                non_empty(&project),
                non_empty(&client),
                None,
                None,
                None,
                Some(hash),
                None,
                None,
                if updated_at.is_empty() {
                    None
                } else {
                    Some(updated_at)
                },
            );
            nodes.push(node);
        }
        if count < PAGE_SIZE {
            break;
        }
        offset += count;
    }
    Ok(())
}

fn load_messages(
    store: &Store,
    nodes: &mut Vec<BrainNode>,
    edges: &mut Vec<BrainEdge>,
    edge_keys: &mut BTreeSet<(String, String, &'static str)>,
) -> Result<(), CloudError> {
    let mut offset = 0usize;
    loop {
        let page = store
            .query(&format!(
                "SELECT id, session_id, role, kind, timestamp, text, byte_start, byte_end FROM messages ORDER BY id LIMIT {PAGE_SIZE} OFFSET {offset}"
            ))
            .map_err(|error| local_error(format!("Could not list local messages: {error}")))?;
        let count = page.rows.len();
        for row in page.rows {
            if row.len() != 8 {
                return Err(local_error(
                    "Local message listing returned an unexpected row.",
                ));
            }
            let id = value_text(&row[0]);
            let session_id = value_text(&row[1]);
            let role = value_text(&row[2]);
            let timestamp = value_text(&row[4]);
            let body = value_text(&row[5]);
            let byte_start = value_u64(&row[6]);
            let byte_end = value_u64(&row[7]);
            let title = format!("{role} message {id}");
            let locator = match (byte_start, byte_end) {
                (Some(start), Some(end)) => Some(format!("bytes {start}..{end}")),
                _ => None,
            };
            let node = build_node(
                format!("message:{id}"),
                "message",
                title,
                body,
                non_empty(&session_id),
                Some(id.clone()),
                None,
                None,
                None,
                non_empty(&role),
                None,
                locator,
                None,
                byte_start,
                byte_end,
                non_empty(&timestamp),
            );
            nodes.push(node);
            if !session_id.is_empty() {
                add_edge(
                    edges,
                    edge_keys,
                    format!("session:{session_id}"),
                    format!("message:{id}"),
                    "contains",
                );
            }
        }
        if count < PAGE_SIZE {
            break;
        }
        offset += count;
    }
    Ok(())
}

fn load_passages(
    store: &Store,
    nodes: &mut Vec<BrainNode>,
    edges: &mut Vec<BrainEdge>,
    edge_keys: &mut BTreeSet<(String, String, &'static str)>,
) -> Result<(), CloudError> {
    let mut offset = 0usize;
    loop {
        let page = store
            .query(&format!(
                "SELECT id, passage_key, kind, title, project, client, session_id, message_id, role, path, byte_start, byte_end, hash, text FROM passages ORDER BY id LIMIT {PAGE_SIZE} OFFSET {offset}"
            ))
            .map_err(|error| local_error(format!("Could not list local passages: {error}")))?;
        let count = page.rows.len();
        for row in page.rows {
            if row.len() != 14 {
                return Err(local_error(
                    "Local passage listing returned an unexpected row.",
                ));
            }
            let id = value_text(&row[0]);
            let passage_key = value_text(&row[1]);
            let title = value_text(&row[3]);
            let project = value_text(&row[4]);
            let client = value_text(&row[5]);
            let session_id = value_text(&row[6]);
            let message_id = value_text(&row[7]);
            let role = value_text(&row[8]);
            let path = value_text(&row[9]);
            let byte_start = value_u64(&row[10]);
            let byte_end = value_u64(&row[11]);
            let hash = value_text(&row[12]);
            let text = value_text(&row[13]);
            let node_id = if passage_key.is_empty() {
                format!("passage:{id}")
            } else {
                format!("passage:{passage_key}")
            };
            let locator = match (byte_start, byte_end) {
                (Some(start), Some(end)) => Some(format!("bytes {start}..{end}")),
                _ => None,
            };
            let node = build_node(
                node_id.clone(),
                "passage",
                title,
                text,
                non_empty(&session_id),
                non_empty(&message_id),
                None,
                non_empty(&project),
                non_empty(&client),
                non_empty(&role),
                non_empty(&path),
                locator,
                non_empty(&hash),
                byte_start,
                byte_end,
                None,
            );
            nodes.push(node);
            if !session_id.is_empty() {
                add_edge(
                    edges,
                    edge_keys,
                    format!("session:{session_id}"),
                    node_id.clone(),
                    "contains",
                );
            }
            if !message_id.is_empty() {
                add_edge(
                    edges,
                    edge_keys,
                    format!("message:{message_id}"),
                    node_id,
                    "contains",
                );
            }
        }
        if count < PAGE_SIZE {
            break;
        }
        offset += count;
    }
    Ok(())
}

fn add_edge(
    edges: &mut Vec<BrainEdge>,
    keys: &mut BTreeSet<(String, String, &'static str)>,
    from: String,
    to: String,
    relation: &'static str,
) {
    let key = (from.clone(), to.clone(), relation);
    if keys.insert(key) {
        edges.push(BrainEdge {
            from,
            to,
            relation,
            weight: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn build_node(
    node_id: String,
    kind: &'static str,
    title: String,
    text: String,
    session_id: Option<String>,
    message_id: Option<String>,
    doc_id: Option<String>,
    project: Option<String>,
    client: Option<String>,
    role: Option<String>,
    path: Option<String>,
    locator: Option<String>,
    sha256: Option<String>,
    byte_start: Option<u64>,
    byte_end: Option<u64>,
    timestamp: Option<String>,
) -> BrainNode {
    let sanitized = sanitize_text(&text);
    let content_hash = format!("sha256:{:x}", Sha256::digest(sanitized.as_bytes()));
    BrainNode {
        node_id,
        kind,
        title: truncate_chars(&title, MAX_TITLE_CHARS),
        text: sanitized,
        content_hash,
        session_id,
        message_id,
        doc_id,
        chunk_index: None,
        project,
        client,
        role,
        path,
        locator,
        sha256,
        byte_start,
        byte_end,
        timestamp,
    }
}

fn sanitize_text(value: &str) -> String {
    let replaced = value.replace('\0', " ");
    truncate_utf8(&replaced, MAX_NODE_TEXT_BYTES)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    value.chars().take(max_chars).collect()
}

fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn value_text(value: &str) -> String {
    value.to_owned()
}

fn value_u64(value: &str) -> Option<u64> {
    value.parse().ok()
}

fn local_error(message: impl Into<String>) -> CloudError {
    CloudError::new("CLOUD_LOCAL_STORE", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(index: usize, text: String) -> BrainNode {
        build_node(
            format!("passage:{index}"),
            "passage",
            format!("Title {index}"),
            text,
            Some("s1".to_owned()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn build_node_truncates_text_titles_and_sanitizes_nul() {
        let big = format!("start\0{}", "x".repeat(MAX_NODE_TEXT_BYTES + 100));
        let built = node(1, big);
        assert_eq!(built.text.len(), MAX_NODE_TEXT_BYTES);
        assert!(!built.text.contains('\0'));
        assert!(built.text.starts_with("start "));
        assert!(built.content_hash.starts_with("sha256:"));
        assert_eq!(built.content_hash.len(), 7 + 64);
        let long_title = build_node(
            "passage:2".to_owned(),
            "passage",
            "t".repeat(500),
            "body".to_owned(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(long_title.title.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn node_batches_respect_count_and_byte_limits() {
        let nodes = (0..401)
            .map(|index| node(index, "small text".to_owned()))
            .collect::<Vec<_>>();
        let batches = node_batches(&nodes);
        assert_eq!(batches.len(), 3);
        assert!(batches.iter().all(|batch| batch.len() <= MAX_NODES));
        assert_eq!(batches.iter().map(|batch| batch.len()).sum::<usize>(), 401);

        let large = (0..20)
            .map(|index| node(index, "y".repeat(40 * 1024)))
            .collect::<Vec<_>>();
        let batches = node_batches(&large);
        assert!(batches.len() > 1, "byte cap should split large batches");
        for batch in batches {
            let bytes: usize = batch
                .iter()
                .map(|node| serde_json::to_vec(node).unwrap().len())
                .sum();
            assert!(bytes <= MAX_BATCH_BYTES);
        }
    }
}
