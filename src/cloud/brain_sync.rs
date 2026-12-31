//! One-way sync of local sessions, messages, and passages into the Cloud brain.
//!
//! Nodes and edges are derived deterministically from local IDs. No local
//! embedding vectors are uploaded; the Cloud derives semantic edges with
//! Atlas Vector Search.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use noesora_engine::Store;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::api::CloudApi;
use super::auth::CloudAccountV1;
use super::brain_state::{self, BrainStateLoad, BrainSyncState, EdgeKey};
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
    #[serde(skip)]
    pub(crate) diagnostics: Vec<String>,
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
    account: &CloudAccountV1,
    force_full: bool,
) -> Result<BrainSyncSummary, CloudError> {
    let mut pacer = Pacer::new(super::pacing::configured_pause());
    sync_brain_with(store, api, token, account, force_full, &mut pacer)
}

/// Syncs the local brain to the Cloud, pacing each batch request.
///
/// Takes a generic [`Pacer`] so tests can inject their own sleep implementation
/// instead of blocking, mirroring the injectable-sleep convention in auth.rs.
pub(crate) fn sync_brain_with<S>(
    store: &Store,
    api: &CloudApi,
    token: &str,
    account: &CloudAccountV1,
    force_full: bool,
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

    let account_fp =
        super::account_fingerprint(&account.api_origin, &account.issuer, &account.client_id);
    let mut ledger: Option<BrainSyncState> = None;
    let mut ledger_rejected = false;
    if !force_full {
        match brain_state::load(store, &account_fp) {
            BrainStateLoad::Missing => {}
            BrainStateLoad::Loaded(state) => ledger = Some(state),
            BrainStateLoad::Rejected(lines) => {
                summary.diagnostics.extend(lines);
                ledger_rejected = true;
            }
        }
    }
    let mut reset = false;
    if let Some(state) = ledger.as_ref() {
        if !state.nodes.is_empty() || !state.edges.is_empty() {
            if server_lost_brain_data(api, token, state) {
                reset = true;
                summary.diagnostics.push(
                    "Cloud brain data is behind the local sync ledger; resending all brain nodes and edges."
                        .to_owned(),
                );
            }
        }
    }
    let use_ledger = if force_full || reset {
        ledger = None;
        None
    } else {
        ledger.as_ref()
    };

    let mut local_node_fps: BTreeMap<String, String> = BTreeMap::new();
    let mut nodes_to_send = Vec::new();
    for node in nodes {
        let fingerprint = node_fingerprint(&node);
        let known =
            use_ledger.is_some_and(|state| state.nodes.get(&node.node_id) == Some(&fingerprint));
        local_node_fps.insert(node.node_id.clone(), fingerprint);
        if known {
            summary.nodes_unchanged += 1;
        } else {
            nodes_to_send.push(node);
        }
    }
    let local_node_ids: BTreeSet<String> = local_node_fps.keys().cloned().collect();
    let mut local_edges: BTreeSet<EdgeKey> = BTreeSet::new();
    let mut edges_to_send = Vec::new();
    for edge in edges {
        let key: EdgeKey = (edge.from.clone(), edge.to.clone(), edge.relation.to_owned());
        let known = use_ledger.is_some_and(|state| state.edges.contains(&key));
        local_edges.insert(key);
        if known {
            summary.edges_unchanged += 1;
        } else {
            edges_to_send.push(edge);
        }
    }

    let mut confirmed_nodes: BTreeMap<String, String> = BTreeMap::new();
    let mut confirmed_edges: BTreeSet<EdgeKey> = BTreeSet::new();
    let node_chunks = node_batches(&nodes_to_send);
    let node_batch_count = node_chunks.len();
    let edge_batch_count = (edges_to_send.len() + MAX_EDGES - 1) / MAX_EDGES;
    let total_batches = node_batch_count + edge_batch_count;
    crate::progress::stage("brain", format!("syncing {total_batches} batch(es)"));
    let mut batch_number = 0usize;
    for chunk in node_chunks {
        batch_number += 1;
        crate::progress::batch("brain", batch_number, total_batches);
        let body = BrainBatch {
            schema: BRAIN_SYNC_SCHEMA,
            nodes: chunk,
            edges: &[],
        };
        pacer.step();
        if apply_batch(api, token, &body, batch_number, &mut summary) {
            for node in chunk {
                if let Some(fingerprint) = local_node_fps.get(&node.node_id) {
                    confirmed_nodes.insert(node.node_id.clone(), fingerprint.clone());
                }
            }
        }
    }
    for chunk in edges_to_send.chunks(MAX_EDGES) {
        batch_number += 1;
        crate::progress::batch("brain", batch_number, total_batches);
        let body = BrainBatch {
            schema: BRAIN_SYNC_SCHEMA,
            nodes: &[],
            edges: chunk,
        };
        pacer.step();
        if apply_batch(api, token, &body, batch_number, &mut summary) {
            for edge in chunk {
                confirmed_edges.insert((
                    edge.from.clone(),
                    edge.to.clone(),
                    edge.relation.to_owned(),
                ));
            }
        }
    }

    crate::progress::finish(
        "brain",
        format!(
            "{} nodes, {} edges, {} failed batch(es)",
            summary.nodes_created + summary.nodes_updated + summary.nodes_unchanged,
            summary.edges_created + summary.edges_updated + summary.edges_unchanged,
            summary.failed_batches
        ),
    );

    let mut state = match ledger {
        Some(state) if !force_full && !reset => state,
        _ => BrainSyncState::empty(account_fp.clone()),
    };
    state.schema = brain_state::BRAIN_STATE_SCHEMA.to_owned();
    state.account = account_fp;
    let sent_any = !confirmed_nodes.is_empty() || !confirmed_edges.is_empty();
    for (node_id, fingerprint) in confirmed_nodes {
        state.nodes.insert(node_id, fingerprint);
    }
    for edge in confirmed_edges {
        state.edges.insert(edge);
    }
    let pruned = state.retain_local(&local_node_ids, &local_edges);
    let dirty = force_full || reset || ledger_rejected || sent_any || pruned;
    if dirty {
        state.last_sync = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        if let Err(error) = brain_state::save(store, &state) {
            summary.diagnostics.push(format!(
                "could not record brain sync state: {}",
                error.message
            ));
        }
    }
    Ok(summary)
}

fn apply_batch(
    api: &CloudApi,
    token: &str,
    body: &BrainBatch<'_>,
    batch_number: usize,
    summary: &mut BrainSyncSummary,
) -> bool {
    match api.post_brain_sync(token, body) {
        Ok(value) => {
            summary.nodes_created += count_field(&value, "nodes_created");
            summary.nodes_updated += count_field(&value, "nodes_updated");
            summary.nodes_unchanged += count_field(&value, "nodes_unchanged");
            summary.edges_created += count_field(&value, "edges_created");
            summary.edges_updated += count_field(&value, "edges_updated");
            summary.edges_unchanged += count_field(&value, "edges_unchanged");
            true
        }
        Err(error) => {
            summary.failed_batches += 1;
            summary.errors.push(BrainSyncError {
                batch: batch_number,
                code: error.code,
                error: error.message,
                http_status: error.http_status,
            });
            false
        }
    }
}

/// Best-effort reset probe: compare server brain counts against the ledger's
/// confirmed counts. Only a drop below the ledger indicates remote data loss.
fn server_lost_brain_data(api: &CloudApi, token: &str, state: &BrainSyncState) -> bool {
    let Ok(status) = api.get_brain_status(token) else {
        return false;
    };
    let Some(counts) = status.get("counts").and_then(Value::as_object) else {
        return false;
    };
    let mut ledger_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for node_id in state.nodes.keys() {
        let kind = node_id.split_once(':').map(|(kind, _)| kind).unwrap_or("");
        if matches!(kind, "session" | "message" | "passage") {
            *ledger_counts.entry(kind).or_insert(0) += 1;
        }
    }
    for (kind, expected) in ledger_counts {
        let key = match kind {
            "session" => "sessions",
            "message" => "messages",
            "passage" => "passages",
            _ => continue,
        };
        let Some(server) = counts
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
        else {
            continue;
        };
        if server < expected {
            return true;
        }
    }
    let Some(edge_count) = status
        .get("edge_count")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
    else {
        return false;
    };
    edge_count < state.edges.len()
}

/// sha256 over every serialized node field except the wire `content_hash`.
fn node_fingerprint(node: &BrainNode) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"noesora.brain-node-fingerprint/v1\0");
    hash_str(&mut hasher, &node.node_id);
    hash_str(&mut hasher, node.kind);
    hash_str(&mut hasher, &node.title);
    hash_str(&mut hasher, &node.text);
    hash_opt(&mut hasher, node.session_id.as_deref());
    hash_opt(&mut hasher, node.message_id.as_deref());
    hash_opt(&mut hasher, node.doc_id.as_deref());
    hash_u32(&mut hasher, node.chunk_index);
    hash_opt(&mut hasher, node.project.as_deref());
    hash_opt(&mut hasher, node.client.as_deref());
    hash_opt(&mut hasher, node.role.as_deref());
    hash_opt(&mut hasher, node.path.as_deref());
    hash_opt(&mut hasher, node.locator.as_deref());
    hash_opt(&mut hasher, node.sha256.as_deref());
    hash_u64(&mut hasher, node.byte_start);
    hash_u64(&mut hasher, node.byte_end);
    hash_opt(&mut hasher, node.timestamp.as_deref());
    format!("sha256:{:x}", hasher.finalize())
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

fn hash_opt(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hash_str(hasher, value);
        }
        None => hasher.update([0]),
    }
}

fn hash_u32(hasher: &mut Sha256, value: Option<u32>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hasher.update(value.to_be_bytes());
        }
        None => hasher.update([0]),
    }
}

fn hash_u64(hasher: &mut Sha256, value: Option<u64>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hasher.update(value.to_be_bytes());
        }
        None => hasher.update([0]),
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

    use crate::cloud::auth::test_account;
    use crate::cloud::test_support::{TempStore, TestReply, TestServer};
    use serde_json::json;
    use std::fs;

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

    fn local_graph(store: &Store) -> (Vec<BrainNode>, Vec<BrainEdge>) {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        let mut edge_keys = BTreeSet::new();
        load_sessions(store, &mut nodes).unwrap();
        load_messages(store, &mut nodes, &mut edges, &mut edge_keys).unwrap();
        load_passages(store, &mut nodes, &mut edges, &mut edge_keys).unwrap();
        (nodes, edges)
    }

    fn import_omp_session(temp: &TempStore, id: &str, messages: usize) {
        let timestamp = "2026-12-28T00:00:00.000Z";
        let mut lines = vec![json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": timestamp,
            "cwd": "/projects/brain-test",
        })
        .to_string()];
        for index in 0..messages {
            let role = if index % 2 == 0 { "user" } else { "assistant" };
            lines.push(
                json!({
                    "type": "message",
                    "id": format!("msg-{index}"),
                    "timestamp": timestamp,
                    "message": {
                        "role": role,
                        "content": [{"type": "text", "text": format!("Message body {index}")}],
                    },
                })
                .to_string(),
            );
        }
        let path = temp.path.join(format!("{id}.jsonl"));
        fs::write(&path, lines.join("\n")).unwrap();
        temp.store
            .import_session(noesora_engine::Client::Omp, &path)
            .expect("import fixture session");
    }

    fn full_ledger(
        store: &Store,
        account: &CloudAccountV1,
        nodes: &[BrainNode],
        edges: &[BrainEdge],
    ) {
        let mut state = BrainSyncState::empty(super::super::account_fingerprint(
            &account.api_origin,
            &account.issuer,
            &account.client_id,
        ));
        for node in nodes {
            state
                .nodes
                .insert(node.node_id.clone(), node_fingerprint(node));
        }
        for edge in edges {
            state
                .edges
                .insert((edge.from.clone(), edge.to.clone(), edge.relation.to_owned()));
        }
        brain_state::save(store, &state).expect("seed brain ledger");
    }

    fn status_reply(sessions: usize, messages: usize, passages: usize, edges: usize) -> TestReply {
        TestReply::json(json!({
            "schema": "noesora.brain.status/v1",
            "counts": {
                "sessions": sessions,
                "messages": messages,
                "passages": passages,
                "documents": 0,
                "chunks": 0,
            },
            "edge_count": edges,
            "last_synced_at": null,
            "vector_index": "ready",
        }))
    }

    fn zero_pacer() -> Pacer<fn(Duration)> {
        Pacer::with_sleeper(Duration::ZERO, (|_| {}) as fn(Duration))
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

    #[test]
    fn node_fingerprint_tracks_metadata_and_wire_hash_stays_text_hash() {
        let base = node(0, "same text".to_owned());
        let fingerprint = node_fingerprint(&base);
        assert_eq!(
            base.content_hash,
            format!("sha256:{:x}", Sha256::digest(base.text.as_bytes())),
            "wire content_hash must remain the text hash"
        );

        let mut content_only = base.clone();
        content_only.content_hash = "sha256:changed".to_owned();
        assert_eq!(node_fingerprint(&content_only), fingerprint);

        for mutate in [
            (|node: &mut BrainNode| node.title = "Other title".to_owned()) as fn(&mut BrainNode),
            |node: &mut BrainNode| node.text = "other text".to_owned(),
            |node: &mut BrainNode| node.project = Some("project".to_owned()),
            |node: &mut BrainNode| node.locator = Some("bytes 1..2".to_owned()),
            |node: &mut BrainNode| node.timestamp = Some("2026-12-28T00:00:00Z".to_owned()),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(node_fingerprint(&changed), fingerprint);
        }
    }

    #[test]
    fn first_sync_sends_all_and_unchanged_run_posts_nothing() {
        let temp = TempStore::new();
        import_omp_session(&temp, "brain-a", 2);
        let (nodes, edges) = local_graph(&temp.store);
        let batch_count = node_batches(&nodes).len()
            + if edges.is_empty() {
                0
            } else {
                (edges.len() + MAX_EDGES - 1) / MAX_EDGES
            };
        assert!(batch_count > 0);
        let mut replies = Vec::new();
        for _ in 0..batch_count {
            replies.push(TestReply::json(json!({})));
        }
        replies.push(status_reply(100, 100, 100, 100));
        let server = TestServer::start(replies);
        let api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        let mut pacer = zero_pacer();
        let first = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("first brain sync");
        assert_eq!(first.failed_batches, 0);

        let second = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("unchanged brain sync");
        assert_eq!(second.nodes_created + second.nodes_updated, 0);
        assert_eq!(second.nodes_unchanged, nodes.len());
        assert_eq!(second.edges_created + second.edges_updated, 0);
        assert_eq!(second.edges_unchanged, edges.len());
        assert_eq!(second.failed_batches, 0);

        let requests = server.finish();
        assert_eq!(requests.len(), batch_count + 1);
        assert!(requests[..batch_count]
            .iter()
            .all(|request| request.method == "POST" && request.path == "/v1/me/brain/sync"));
        assert_eq!(requests[batch_count].method, "GET");
        assert_eq!(requests[batch_count].path, "/v1/me/brain/status");

        let account_fp = super::super::account_fingerprint(
            &account.api_origin,
            &account.issuer,
            &account.client_id,
        );
        let BrainStateLoad::Loaded(state) = brain_state::load(&temp.store, &account_fp) else {
            panic!("brain ledger should load");
        };
        assert_eq!(state.nodes.len(), nodes.len());
        assert_eq!(state.edges.len(), edges.len());
    }

    #[test]
    fn changed_node_and_new_edge_send_only_pending_items() {
        let temp = TempStore::new();
        import_omp_session(&temp, "brain-edge", 1);
        let (nodes, edges) = local_graph(&temp.store);
        assert!(!nodes.is_empty());
        assert!(!edges.is_empty());
        let server = TestServer::start(vec![
            status_reply(100, 100, 100, 100),
            TestReply::json(json!({})),
            TestReply::json(json!({})),
        ]);
        let api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        let account_fp = super::super::account_fingerprint(
            &account.api_origin,
            &account.issuer,
            &account.client_id,
        );
        let mut state = BrainSyncState::empty(account_fp.clone());
        for node in &nodes {
            state
                .nodes
                .insert(node.node_id.clone(), node_fingerprint(node));
        }
        for edge in &edges {
            state
                .edges
                .insert((edge.from.clone(), edge.to.clone(), edge.relation.to_owned()));
        }
        let changed_node_id = nodes[0].node_id.clone();
        state
            .nodes
            .insert(changed_node_id.clone(), "sha256:stale".to_owned());
        let missing_edge = (
            edges[0].from.clone(),
            edges[0].to.clone(),
            edges[0].relation.to_owned(),
        );
        state.edges.remove(&missing_edge);
        brain_state::save(&temp.store, &state).expect("seed ledger");

        let mut pacer = zero_pacer();
        let summary = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("changed brain sync");
        assert_eq!(summary.failed_batches, 0);
        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].method, "GET");
        let nodes_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        let sent_nodes: Vec<&str> = nodes_body["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["node_id"].as_str().unwrap())
            .collect();
        assert_eq!(sent_nodes, vec![changed_node_id.as_str()]);
        let edges_body: Value = serde_json::from_slice(&requests[2].body).unwrap();
        let sent_edges: Vec<(&str, &str, &str)> = edges_body["edges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|edge| {
                (
                    edge["from"].as_str().unwrap(),
                    edge["to"].as_str().unwrap(),
                    edge["relation"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            sent_edges,
            vec![(
                missing_edge.0.as_str(),
                missing_edge.1.as_str(),
                missing_edge.2.as_str()
            )]
        );

        // A new edge with every node unchanged sends only the edge batch.
        let temp = TempStore::new();
        import_omp_session(&temp, "brain-edge-only", 1);
        let (nodes, edges) = local_graph(&temp.store);
        let mut state = BrainSyncState::empty("placeholder".to_owned());
        for node in &nodes {
            state
                .nodes
                .insert(node.node_id.clone(), node_fingerprint(node));
        }
        for edge in &edges[1..] {
            state
                .edges
                .insert((edge.from.clone(), edge.to.clone(), edge.relation.to_owned()));
        }
        let server = TestServer::start(vec![
            status_reply(100, 100, 100, 100),
            TestReply::json(json!({})),
        ]);
        let api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        state.account = super::super::account_fingerprint(
            &account.api_origin,
            &account.issuer,
            &account.client_id,
        );
        brain_state::save(&temp.store, &state).expect("seed ledger");
        let mut pacer = zero_pacer();
        let summary = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("edge-only brain sync");
        assert_eq!(summary.nodes_unchanged, nodes.len());
        assert_eq!(summary.edges_unchanged, edges.len() - 1);
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[1].method, "POST");
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert!(body["nodes"].as_array().unwrap().is_empty());
        assert_eq!(body["edges"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn partial_failure_persists_successful_batches_and_retries_failed_only() {
        let temp = TempStore::new();
        import_omp_session(&temp, "brain-many", 200);
        let (nodes, edges) = local_graph(&temp.store);
        let node_batches_view = node_batches(&nodes);
        assert!(
            node_batches_view.len() >= 2,
            "fixture must produce multiple node batches"
        );
        let failed_ids: BTreeSet<String> = node_batches_view[1]
            .iter()
            .map(|node| node.node_id.clone())
            .collect();
        let first_ok_ids: BTreeSet<String> = node_batches_view[0]
            .iter()
            .map(|node| node.node_id.clone())
            .collect();
        let edge_batch_count = if edges.is_empty() {
            0
        } else {
            (edges.len() + MAX_EDGES - 1) / MAX_EDGES
        };

        let mut replies = Vec::new();
        for (index, _) in node_batches_view.iter().enumerate() {
            if index == 1 {
                replies.push(TestReply::status_json(
                    500,
                    json!({
                        "schema": "noesora.error/v1",
                        "code": "SERVICE_UNAVAILABLE",
                        "message": "batch failed",
                    }),
                ));
            } else {
                replies.push(TestReply::json(json!({})));
            }
        }
        for _ in 0..edge_batch_count {
            replies.push(TestReply::json(json!({})));
        }
        replies.push(status_reply(1000, 1000, 1000, 10000));
        replies.push(TestReply::json(json!({})));

        let server = TestServer::start(replies);
        let api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        let account_fp = super::super::account_fingerprint(
            &account.api_origin,
            &account.issuer,
            &account.client_id,
        );
        let mut pacer = zero_pacer();
        let first = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("partial brain sync");
        assert_eq!(first.failed_batches, 1);
        let BrainStateLoad::Loaded(state) = brain_state::load(&temp.store, &account_fp) else {
            panic!("partial ledger should persist");
        };
        for id in &failed_ids {
            assert!(
                !state.nodes.contains_key(id),
                "failed node {id} must not be led"
            );
        }
        for id in &first_ok_ids {
            assert!(state.nodes.contains_key(id));
        }
        assert_eq!(state.edges.len(), edges.len());

        let second = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("retry brain sync");
        assert_eq!(second.failed_batches, 0);
        let requests = server.finish();
        let first_run_requests = node_batches_view.len() + edge_batch_count;
        assert_eq!(requests.len(), first_run_requests + 2);
        assert_eq!(requests[first_run_requests].method, "GET");
        assert_eq!(requests[first_run_requests + 1].method, "POST");
        let body: Value = serde_json::from_slice(&requests[first_run_requests + 1].body).unwrap();
        let sent: BTreeSet<String> = body["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["node_id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(sent, failed_ids);
        assert!(body["edges"].as_array().unwrap().is_empty());
    }

    #[test]
    fn reset_probe_resends_on_lower_counts_and_probe_error_degrades() {
        let temp = TempStore::new();
        import_omp_session(&temp, "brain-reset", 1);
        let (nodes, edges) = local_graph(&temp.store);
        let batch_count = node_batches(&nodes).len()
            + if edges.is_empty() {
                0
            } else {
                (edges.len() + MAX_EDGES - 1) / MAX_EDGES
            };
        let server = TestServer::start(vec![TestReply::status_json(
            500,
            json!({
                "schema": "noesora.error/v1",
                "code": "SERVICE_UNAVAILABLE",
                "message": "status probe failed",
            }),
        )]);
        let reset_api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        full_ledger(&temp.store, &account, &nodes, &edges);
        let mut pacer = zero_pacer();
        let summary = sync_brain_with(
            &temp.store,
            &reset_api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("probe error fallback");
        assert_eq!(summary.failed_batches, 0);
        assert_eq!(summary.nodes_unchanged, nodes.len());
        assert_eq!(summary.edges_unchanged, edges.len());
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");

        let mut replies = vec![status_reply(0, 0, 0, 0)];
        for _ in 0..batch_count {
            replies.push(TestReply::json(json!({})));
        }
        let server = TestServer::start(replies);
        let reset_api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        full_ledger(&temp.store, &account, &nodes, &edges);
        let summary = sync_brain_with(
            &temp.store,
            &reset_api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("reset brain sync");
        assert_eq!(summary.failed_batches, 0);
        assert!(summary
            .diagnostics
            .iter()
            .any(|line| line.contains("resending all brain nodes and edges")));
        let requests = server.finish();
        assert_eq!(requests.len(), batch_count + 1);
        assert_eq!(requests[0].method, "GET");
        assert!(requests[1..]
            .iter()
            .all(|request| request.method == "POST" && request.path == "/v1/me/brain/sync"));
    }

    #[test]
    fn full_sync_and_binding_mismatch_resend_everything() {
        let temp = TempStore::new();
        import_omp_session(&temp, "brain-full", 1);
        let (nodes, edges) = local_graph(&temp.store);
        let batch_count = node_batches(&nodes).len()
            + if edges.is_empty() {
                0
            } else {
                (edges.len() + MAX_EDGES - 1) / MAX_EDGES
            };
        let mut replies = Vec::new();
        for _ in 0..(batch_count * 2) {
            replies.push(TestReply::json(json!({})));
        }
        let server = TestServer::start(replies);
        let api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        let other = test_account("https://other.invalid");
        full_ledger(&temp.store, &other, &nodes, &edges);
        let mut pacer = zero_pacer();
        let mismatch = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("mismatched ledger sync");
        assert_eq!(mismatch.failed_batches, 0);
        assert!(mismatch
            .diagnostics
            .iter()
            .any(|line| line.contains("another Cloud account")));

        let full = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            true,
            &mut pacer,
        )
        .expect("full brain sync");
        assert_eq!(full.failed_batches, 0);
        let requests = server.finish();
        assert_eq!(requests.len(), batch_count * 2);
        assert!(requests
            .iter()
            .all(|request| request.method == "POST" && request.path == "/v1/me/brain/sync"));
        let account_fp = super::super::account_fingerprint(
            &account.api_origin,
            &account.issuer,
            &account.client_id,
        );
        let BrainStateLoad::Loaded(state) = brain_state::load(&temp.store, &account_fp) else {
            panic!("ledger rewritten for current account");
        };
        assert_eq!(state.account, account_fp);
    }

    #[test]
    fn first_run_failure_does_not_write_ledger() {
        let temp = TempStore::new();
        import_omp_session(&temp, "brain-fail", 1);
        let server = TestServer::start(vec![TestReply::status_json(
            500,
            json!({
                "schema": "noesora.error/v1",
                "code": "SERVICE_UNAVAILABLE",
                "message": "brain down",
            }),
        )]);
        let api = CloudApi::new(&server.origin).expect("test API");
        let account = test_account(&server.origin);
        let mut pacer = zero_pacer();
        let summary = sync_brain_with(
            &temp.store,
            &api,
            "fixture-access-token",
            &account,
            false,
            &mut pacer,
        )
        .expect("failed brain sync");
        assert!(summary.failed_batches >= 1);
        let account_fp = super::super::account_fingerprint(
            &account.api_origin,
            &account.issuer,
            &account.client_id,
        );
        assert!(matches!(
            brain_state::load(&temp.store, &account_fp),
            BrainStateLoad::Missing
        ));
    }
}
