use std::collections::BTreeMap;

use noesora_engine::{PreparedRecord, Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{api::CloudApi, sync::doc_id_for_record, CloudError};

#[derive(Deserialize)]
pub(crate) struct DocumentSummary {
    doc_id: String,
    sha256: String,
}

#[derive(Deserialize)]
struct DocumentPage {
    schema: String,
    documents: Vec<DocumentSummary>,
    next_offset: Option<usize>,
}

#[derive(Deserialize)]
struct Document {
    doc_id: String,
    sha256: String,
    markdown: String,
}

#[derive(Serialize)]
pub(crate) struct Drift {
    pub(crate) local_only: usize,
    pub(crate) remote_only: usize,
    pub(crate) different: usize,
}

pub(crate) fn inventory(
    api: &CloudApi,
    token: &str,
) -> Result<BTreeMap<String, DocumentSummary>, CloudError> {
    let mut documents = BTreeMap::new();
    let mut offset = 0;
    for _ in 0..100 {
        let page: DocumentPage =
            serde_json::from_value(api.list_documents(token, Some(offset), Some(100), None)?)
                .map_err(|_| invalid("Cloud returned an invalid document listing."))?;
        if page.schema != "noesora.cloud-kb.document-list/v1" {
            return Err(invalid("Cloud returned an unsupported document listing."));
        }
        for document in page.documents {
            if !super::api::is_doc_id(&document.doc_id)
                || !valid_hash(&document.sha256)
                || documents
                    .insert(document.doc_id.clone(), document)
                    .is_some()
            {
                return Err(invalid("Cloud returned an invalid document summary."));
            }
        }
        match page.next_offset {
            None => return Ok(documents),
            Some(next) if next > offset => offset = next,
            Some(_) => return Err(invalid("Cloud document listing did not advance.")),
        }
    }
    Err(invalid(
        "Cloud document listing exceeded the doctor scan limit.",
    ))
}

fn valid_hash(hash: &str) -> bool {
    hash.strip_prefix("sha256:").is_some_and(|digits| {
        digits.len() == 64
            && digits
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

pub(crate) fn document_hashes(local: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    local
        .iter()
        .map(|(id, hash)| (doc_id_for_record(id), format!("sha256:{hash}")))
        .collect()
}

pub(crate) fn drift(
    local: &BTreeMap<String, String>,
    remote: &BTreeMap<String, DocumentSummary>,
) -> Drift {
    Drift {
        local_only: local.keys().filter(|id| !remote.contains_key(*id)).count(),
        remote_only: remote.keys().filter(|id| !local.contains_key(*id)).count(),
        different: local
            .iter()
            .filter(|(id, hash)| remote.get(*id).is_some_and(|doc| &doc.sha256 != *hash))
            .count(),
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Recovery {
    pub(crate) restored: usize,
    pub(crate) skipped: usize,
    pub(crate) errors: Vec<String>,
}

pub(crate) fn restore_missing(
    store: &Store,
    api: &CloudApi,
    token: &str,
    local: &BTreeMap<String, String>,
    remote: &BTreeMap<String, DocumentSummary>,
) -> Recovery {
    let mut report = Recovery::default();
    let mut pending = BTreeMap::new();
    for (id, summary) in remote.iter().filter(|(id, _)| !local.contains_key(*id)) {
        match fetch_backup(api, token, summary) {
            Ok(Some(record)) => {
                pending.insert(record.id.clone(), record);
            }
            Ok(None) => report.skipped += 1,
            Err(error) => {
                let message = error.http_status.map_or(error.message, |status| {
                    format!("Cloud document request failed with HTTP {status}.")
                });
                report.errors.push(format!("{id}: {message}"));
            }
        }
    }
    while !pending.is_empty() {
        let ready: Vec<_> = pending
            .iter()
            .filter(|(_, record)| {
                record
                    .parent
                    .as_ref()
                    .is_none_or(|parent| !pending.contains_key(&parent.object_id))
            })
            .map(|(id, _)| id.clone())
            .collect();
        if ready.is_empty() {
            report
                .errors
                .push("Cloud backup contains a cyclic record lineage.".to_owned());
            break;
        }
        for id in ready {
            let record = pending.remove(&id).expect("record selected from pending");
            // The Engine validates canonical bytes and atomically refuses to
            // overwrite a different record, even one written mid-recovery.
            match store.commit_prepared_record(&record) {
                Ok(_) => report.restored += 1,
                Err(_) => report.errors.push(format!(
                    "{}: could not restore a canonical record without overwriting local data.",
                    doc_id_for_record(&id)
                )),
            }
        }
    }
    report
}

fn fetch_backup(
    api: &CloudApi,
    token: &str,
    summary: &DocumentSummary,
) -> Result<Option<PreparedRecord>, CloudError> {
    let document: Document = serde_json::from_value(api.get_document(token, &summary.doc_id)?)
        .map_err(|_| invalid("Cloud returned an invalid document."))?;
    let digest = format!("{:x}", Sha256::digest(document.markdown.as_bytes()));
    if document.doc_id != summary.doc_id
        || document.sha256 != summary.sha256
        || document.sha256 != format!("sha256:{digest}")
    {
        return Err(invalid(
            "Cloud document changed or failed its content integrity check.",
        ));
    }
    let Ok(prepared) = crate::maintenance::prepare_markdown(document.markdown.into_bytes()) else {
        return Ok(None);
    };
    if doc_id_for_record(&prepared.id) != summary.doc_id {
        return Ok(None);
    }
    Ok(Some(prepared))
}

fn invalid(message: &str) -> CloudError {
    CloudError::new("CLOUD_RECOVERY_INTEGRITY", message)
}
