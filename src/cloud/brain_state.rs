//! Local ledger of brain nodes and edges already accepted by the Cloud brain.
//!
//! The ledger binds to the connected Cloud account and records a full-node
//! fingerprint for every confirmed node plus `(from, to, relation)` for every
//! confirmed edge. It is a local acceleration cache only: corruption or an
//! account mismatch discards it and triggers a full resync, and the Cloud
//! remains idempotent on upserts.
//!
//! Local deletions only prune ledger entries: the Cloud has no brain delete
//! contract, so rows already accepted by the server stay behind.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use noesora_engine::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::CloudError;

pub(crate) const BRAIN_STATE_SCHEMA: &str = "noesora.cloud-brain-sync-state/v1";

/// Canonical edge identity excluding weight (weight updates in place).
pub(crate) type EdgeKey = (String, String, String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BrainSyncState {
    pub(crate) schema: String,
    pub(crate) account: String,
    #[serde(default)]
    pub(crate) last_sync: String,
    #[serde(default)]
    pub(crate) nodes: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) edges: BTreeSet<EdgeKey>,
}

impl BrainSyncState {
    pub(crate) fn empty(account: String) -> Self {
        Self {
            schema: BRAIN_STATE_SCHEMA.to_owned(),
            account,
            last_sync: String::new(),
            nodes: BTreeMap::new(),
            edges: BTreeSet::new(),
        }
    }

    /// Drop ledger entries whose nodes or edges no longer exist locally.
    /// Returns true when anything was pruned.
    pub(crate) fn retain_local(
        &mut self,
        node_ids: &BTreeSet<String>,
        edges: &BTreeSet<EdgeKey>,
    ) -> bool {
        let nodes_before = self.nodes.len();
        self.nodes.retain(|node_id, _| node_ids.contains(node_id));
        let edges_before = self.edges.len();
        self.edges.retain(|edge| edges.contains(edge));
        self.nodes.len() != nodes_before || self.edges.len() != edges_before
    }
}

pub(crate) enum BrainStateLoad {
    Missing,
    Loaded(BrainSyncState),
    Rejected(Vec<String>),
}

fn state_path(store: &Store) -> PathBuf {
    store.root().join("cloud").join("brain-sync-state.json")
}

/// Load and validate the brain ledger for one Cloud account.
pub(crate) fn load(store: &Store, account: &str) -> BrainStateLoad {
    let bytes = match fs::read(state_path(store)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return BrainStateLoad::Missing;
        }
        Err(_) => {
            return BrainStateLoad::Rejected(vec![
                "Cloud brain sync ledger could not be read; resending all brain nodes and edges."
                    .to_owned(),
            ]);
        }
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            return BrainStateLoad::Rejected(vec![
                "Cloud brain sync ledger is unreadable; resending all brain nodes and edges."
                    .to_owned(),
            ]);
        }
    };
    if value.get("schema").and_then(Value::as_str) != Some(BRAIN_STATE_SCHEMA) {
        return BrainStateLoad::Rejected(vec![
            "Cloud brain sync ledger has an unsupported schema; resending all brain nodes and edges."
                .to_owned(),
        ]);
    }
    let state: BrainSyncState = match serde_json::from_value(value) {
        Ok(state) => state,
        Err(_) => {
            return BrainStateLoad::Rejected(vec![
                "Cloud brain sync ledger does not match its schema; resending all brain nodes and edges."
                    .to_owned(),
            ]);
        }
    };
    if state.account != account {
        return BrainStateLoad::Rejected(vec![
            "Cloud brain sync ledger belongs to another Cloud account; resending all brain nodes and edges."
                .to_owned(),
        ]);
    }
    BrainStateLoad::Loaded(state)
}

pub(crate) fn save(store: &Store, state: &BrainSyncState) -> Result<(), CloudError> {
    let bytes = serde_json::to_vec(state).map_err(|_| {
        CloudError::new(
            "CLOUD_LOCAL_IO",
            "Could not encode the Cloud brain sync ledger.",
        )
    })?;
    super::local::write_private_bytes(&state_path(store), &bytes, ".brain-sync-state.json")
}

pub(crate) fn clear(store: &Store) -> Result<(), CloudError> {
    match fs::remove_file(state_path(store)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(CloudError::new(
            "CLOUD_LOCAL_IO",
            "Could not clear the Cloud brain sync ledger. Check permissions on the Noesora store and retry.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::test_support::TempStore;

    fn edge(from: &str, to: &str, relation: &str) -> EdgeKey {
        (from.to_owned(), to.to_owned(), relation.to_owned())
    }

    #[test]
    fn roundtrip_preserves_nodes_edges_and_account() {
        let temp = TempStore::new();
        let mut state = BrainSyncState::empty("account-a".to_owned());
        state.last_sync = "2026-12-28T00:00:00Z".to_owned();
        state.nodes.insert(
            "session:s1".to_owned(),
            "sha256:node-fingerprint".to_owned(),
        );
        state
            .edges
            .insert(edge("session:s1", "message:m1", "contains"));

        save(&temp.store, &state).expect("save ledger");
        let BrainStateLoad::Loaded(loaded) = load(&temp.store, "account-a") else {
            panic!("ledger should load");
        };
        assert_eq!(loaded, state);

        let raw: Value =
            serde_json::from_slice(&fs::read(state_path(&temp.store)).unwrap()).unwrap();
        assert_eq!(raw["schema"], BRAIN_STATE_SCHEMA);
        assert_eq!(
            raw["edges"][0],
            serde_json::json!(["session:s1", "message:m1", "contains"])
        );
        assert!(!raw["edges"][0][2].as_str().unwrap().contains('\u{1f}'));
    }

    #[test]
    fn missing_corrupt_schema_and_account_mismatch_are_handled() {
        let temp = TempStore::new();
        assert!(matches!(
            load(&temp.store, "account-a"),
            BrainStateLoad::Missing
        ));

        let path = state_path(&temp.store);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"not json").unwrap();
        assert!(matches!(
            load(&temp.store, "account-a"),
            BrainStateLoad::Rejected(lines) if lines.iter().any(|line| line.contains("unreadable"))
        ));

        fs::write(&path, br#"{"schema":"noesora.cloud-brain-sync-state/v9","account":"a","last_sync":"","nodes":{},"edges":[]}"#).unwrap();
        assert!(matches!(
            load(&temp.store, "account-a"),
            BrainStateLoad::Rejected(lines) if lines.iter().any(|line| line.contains("unsupported schema"))
        ));

        let mut state = BrainSyncState::empty("account-a".to_owned());
        state.nodes.insert("session:s1".to_owned(), "fp".to_owned());
        save(&temp.store, &state).unwrap();
        assert!(matches!(
            load(&temp.store, "account-b"),
            BrainStateLoad::Rejected(lines) if lines.iter().any(|line| line.contains("another Cloud account"))
        ));
    }

    #[test]
    fn retain_local_prunes_deleted_nodes_and_edges() {
        let mut state = BrainSyncState::empty("account".to_owned());
        state
            .nodes
            .insert("session:s1".to_owned(), "fp1".to_owned());
        state
            .nodes
            .insert("session:s2".to_owned(), "fp2".to_owned());
        state
            .edges
            .insert(edge("session:s1", "message:m1", "contains"));
        state
            .edges
            .insert(edge("session:s2", "message:m2", "contains"));
        let nodes = BTreeSet::from(["session:s1".to_owned()]);
        let edges = BTreeSet::from([edge("session:s1", "message:m1", "contains")]);
        assert!(state.retain_local(&nodes, &edges));
        assert_eq!(
            state.nodes.keys().cloned().collect::<Vec<_>>(),
            vec!["session:s1".to_owned()]
        );
        assert_eq!(state.edges.len(), 1);
        assert!(!state.retain_local(&nodes, &edges));
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temporary_file() {
        let temp = TempStore::new();
        let state = BrainSyncState::empty("account".to_owned());
        save(&temp.store, &state).unwrap();
        let cloud_dir = temp.store.root().join("cloud");
        let names: Vec<String> = fs::read_dir(&cloud_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["brain-sync-state.json".to_owned()]);
    }

    #[test]
    fn clear_removes_ledger_and_is_idempotent() {
        let temp = TempStore::new();
        save(&temp.store, &BrainSyncState::empty("account".to_owned())).unwrap();
        clear(&temp.store).unwrap();
        assert!(!state_path(&temp.store).exists());
        clear(&temp.store).unwrap();
    }
}
