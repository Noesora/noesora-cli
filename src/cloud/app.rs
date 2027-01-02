//! Personal Cloud app commands: open, status, list, get, search and create.
//!
//! These commands use the existing Cloud sign-in, keyring token and
//! `/v1/me/kb/*` API. They never update or delete Cloud documents.

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command as ProcessCommand, Stdio};

use noesora_engine::Store;
use serde_json::{json, Value};

use super::api::{self, CloudApi, PutOutcome};
use super::auth;
use super::{app_doc_id, CloudError, CloudOutput, DEFAULT_APP_ORIGIN};

pub(crate) const MAX_TITLE_UTF16_UNITS: usize = 200;
pub(crate) const MAX_MARKDOWN_BYTES: usize = 256 * 1024;
pub(crate) const MAX_LIST_LIMIT: usize = 100;
pub(crate) const MAX_PROJECT_BYTES: usize = 16 * 1024;

pub(crate) struct CreatedDocument {
    pub(crate) document: Value,
    pub(crate) unchanged: bool,
}

pub(crate) fn open(print_only: bool) -> Result<CloudOutput, CloudError> {
    let url = DEFAULT_APP_ORIGIN;
    let payload = json!({ "url": url, "opened": !print_only });
    if print_only {
        return Ok(CloudOutput::success("app open", payload, url));
    }
    spawn_opener(url)?;
    Ok(CloudOutput::success(
        "app open",
        payload,
        format!("Opened {url}"),
    ))
}

pub(crate) fn status(store: &Store) -> Result<CloudOutput, CloudError> {
    let mut output = auth::status(store)?;
    if let Some(object) = output.payload.as_object_mut() {
        object.insert("command".to_owned(), Value::String("app status".to_owned()));
        object.insert(
            "app_origin".to_owned(),
            Value::String(DEFAULT_APP_ORIGIN.to_owned()),
        );
    }
    output.text = format!("{}\nApp: {DEFAULT_APP_ORIGIN}", output.text);
    Ok(output)
}

pub(crate) fn list(
    store: &Store,
    offset: Option<usize>,
    limit: Option<usize>,
    project: Option<&str>,
) -> Result<CloudOutput, CloudError> {
    validate_limit(limit)?;
    validate_project(project)?;
    let (api, token) = connected(store)?;
    list_with(&api, &token, offset, limit, project)
}

pub(crate) fn get(store: &Store, doc_id: &str) -> Result<CloudOutput, CloudError> {
    validate_doc_id(doc_id)?;
    let (api, token) = connected(store)?;
    get_with(&api, &token, doc_id)
}

pub(crate) fn search(store: &Store, query: &str, mode: &str) -> Result<CloudOutput, CloudError> {
    validate_search(query, mode)?;
    let (api, token) = connected(store)?;
    search_with(&api, &token, query, mode)
}

pub(crate) fn billing(store: &Store) -> Result<CloudOutput, CloudError> {
    let (api, token) = connected(store)?;
    billing_with(&api, &token)
}

pub(crate) fn billing_with(api: &CloudApi, token: &str) -> Result<CloudOutput, CloudError> {
    let value = api.get_billing_overview(token)?;
    let text = format_billing_text(&value)?;
    Ok(CloudOutput::success("app billing", value, text))
}

pub(crate) fn create(
    store: &Store,
    title: &str,
    file: Option<&Path>,
    stdin: bool,
    body: &[String],
) -> Result<CloudOutput, CloudError> {
    let markdown = read_create_body(file, stdin, body)?;
    validate_create_fields(title, &markdown)?;
    let (api, token) = connected(store)?;
    create_with(&api, &token, title, &markdown)
}

pub(crate) fn validate_create_fields(title: &str, markdown: &str) -> Result<(), CloudError> {
    if title.trim().is_empty()
        || title.encode_utf16().count() > MAX_TITLE_UTF16_UNITS
        || title.contains('\0')
    {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Cloud KB titles must be non-empty, at most 200 UTF-16 code units, and contain no NUL.",
        ));
    }
    if markdown.is_empty() || markdown.len() > MAX_MARKDOWN_BYTES || markdown.contains('\0') {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Cloud KB Markdown must be non-empty, at most 256 KiB, and contain no NUL.",
        ));
    }
    Ok(())
}

pub(crate) fn create_document_with(
    api: &CloudApi,
    token: &str,
    title: &str,
    markdown: &str,
) -> Result<CreatedDocument, CloudError> {
    validate_create_fields(title, markdown)?;
    let doc_id = app_doc_id(title, markdown);
    match api.put_document(token, &doc_id, title, markdown, None)? {
        PutOutcome::Created(document) => Ok(CreatedDocument {
            document,
            unchanged: false,
        }),
        PutOutcome::Unchanged(document) => Ok(CreatedDocument {
            document,
            unchanged: true,
        }),
        PutOutcome::Conflict(error) => Err(error),
    }
}

pub(crate) fn create_with(
    api: &CloudApi,
    token: &str,
    title: &str,
    markdown: &str,
) -> Result<CloudOutput, CloudError> {
    let created = create_document_with(api, token, title, markdown)?;
    let doc_id = created
        .document
        .get("doc_id")
        .and_then(Value::as_str)
        .unwrap_or("Cloud KB document")
        .to_owned();
    let mut payload = created.document;
    if let Some(object) = payload.as_object_mut() {
        object.insert("unchanged".to_owned(), Value::Bool(created.unchanged));
    }
    let text = if created.unchanged {
        format!("Cloud KB note already saved: {doc_id}")
    } else {
        format!("Saved Cloud KB note: {doc_id}")
    };
    Ok(CloudOutput::success("app create", payload, text))
}

struct KnownBillingPlan {
    id: &'static str,
    name: &'static str,
    access: &'static str,
    live_billing: bool,
}

const KNOWN_BILLING_PLANS: [KnownBillingPlan; 7] = [
    KnownBillingPlan {
        id: "free",
        name: "Free",
        access: "free",
        live_billing: true,
    },
    KnownBillingPlan {
        id: "personal-alpha",
        name: "Personal Alpha",
        access: "invite_only",
        live_billing: false,
    },
    KnownBillingPlan {
        id: "personal-trial",
        name: "Personal Cloud Trial",
        access: "trial",
        live_billing: true,
    },
    KnownBillingPlan {
        id: "personal-paid",
        name: "Personal Cloud",
        access: "paid",
        live_billing: true,
    },
    KnownBillingPlan {
        id: "personal-pro",
        name: "Personal Cloud Pro",
        access: "paid",
        live_billing: true,
    },
    KnownBillingPlan {
        id: "personal-premium",
        name: "Personal Cloud Premium",
        access: "paid",
        live_billing: true,
    },
    KnownBillingPlan {
        id: "team",
        name: "Team",
        access: "team",
        live_billing: true,
    },
];

const BILLING_BASE_KEYS: [&str; 6] = [
    "schema",
    "plan",
    "usage",
    "payment_method",
    "credits",
    "invoices",
];

const BILLING_SUBSCRIPTION_STATUSES: [&str; 9] = [
    "none",
    "trialing",
    "active",
    "past_due",
    "canceled",
    "unpaid",
    "incomplete",
    "incomplete_expired",
    "paused",
];

struct BillingUsage {
    documents: u64,
    chunks: u64,
    markdown_bytes: u64,
    used_bytes: u64,
    limit_bytes: Option<u64>,
}

struct BillingFields {
    plan_line: String,
    usage_line: String,
    storage_lines: Vec<String>,
    subscription_line: Option<String>,
}

fn format_billing_text(value: &Value) -> Result<String, CloudError> {
    let fields = parse_billing_fields(value)?;
    let mut lines = vec![fields.plan_line, fields.usage_line];
    lines.extend(fields.storage_lines);
    if let Some(line) = fields.subscription_line {
        lines.push(line);
    }
    lines.push("Payment method: none".to_owned());
    lines.push("Credits: none".to_owned());
    lines.push("Invoices: none".to_owned());
    Ok(lines.join("\n"))
}

pub(crate) fn format_billing_status(value: &Value) -> Result<String, CloudError> {
    let fields = parse_billing_fields(value)?;
    let mut lines = vec![fields.plan_line];
    lines.extend(fields.storage_lines);
    if let Some(line) = fields.subscription_line {
        lines.push(line);
    }
    Ok(lines.join("\n"))
}

fn parse_billing_fields(value: &Value) -> Result<BillingFields, CloudError> {
    let object = value.as_object().ok_or_else(billing_integrity)?;
    let known_base_keys = BILLING_BASE_KEYS
        .iter()
        .all(|key| object.contains_key(*key));
    let no_unknown_keys = object
        .keys()
        .all(|key| key == "subscription" || BILLING_BASE_KEYS.contains(&key.as_str()));
    if !known_base_keys
        || !no_unknown_keys
        || object.get("schema").and_then(Value::as_str) != Some("noesora.billing-overview/v1")
    {
        return Err(billing_integrity());
    }

    let plan_line = format_billing_plan_line(object)?;
    let usage_value = object.get("usage").ok_or_else(billing_integrity)?;
    let (usage_line, storage_lines) = if usage_value.is_null() {
        (
            "Usage: unavailable while Cloud KB storage is not configured.".to_owned(),
            Vec::new(),
        )
    } else {
        let usage_object = usage_value.as_object().ok_or_else(billing_integrity)?;
        let usage = parse_billing_usage(usage_object)?;
        let usage_line = format!(
            "Usage: {} documents · {} chunks · {} Markdown stored",
            usage.documents,
            usage.chunks,
            format_bytes(usage.markdown_bytes)
        );
        let mut lines = vec![format_storage_line(&usage)];
        if usage
            .limit_bytes
            .is_some_and(|limit| usage.used_bytes >= limit)
        {
            lines.push(format!(
                "Your memory is full. Upgrade at {DEFAULT_APP_ORIGIN}/settings — Pro ($20/mo, 2 GB) is most popular."
            ));
        }
        (usage_line, lines)
    };

    if object.get("payment_method") != Some(&Value::Null)
        || object
            .get("credits")
            .and_then(Value::as_array)
            .is_none_or(|credits| !credits.is_empty())
        || object
            .get("invoices")
            .and_then(Value::as_array)
            .is_none_or(|invoices| !invoices.is_empty())
    {
        return Err(billing_integrity());
    }

    let subscription_line = parse_billing_subscription_line(object.get("subscription"))?;

    Ok(BillingFields {
        plan_line,
        usage_line,
        storage_lines,
        subscription_line,
    })
}

fn parse_billing_subscription_line(value: Option<&Value>) -> Result<Option<String>, CloudError> {
    let value = match value {
        None => return Ok(None),
        Some(Value::Null) => return Ok(Some("Subscription: none".to_owned())),
        Some(value) => value,
    };
    let object = value.as_object().ok_or_else(billing_integrity)?;
    if !has_exact_keys(object, &["status", "trial_end", "checkout_available"]) {
        return Err(billing_integrity());
    }
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| BILLING_SUBSCRIPTION_STATUSES.contains(status))
        .ok_or_else(billing_integrity)?;
    let trial_end = match object.get("trial_end") {
        Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(billing_integrity)?),
        None => return Err(billing_integrity()),
    };
    let checkout_available = object
        .get("checkout_available")
        .and_then(Value::as_bool)
        .ok_or_else(billing_integrity)?;
    let _ = checkout_available;
    let line = if status == "trialing" {
        if let Some(epoch) = trial_end {
            let timestamp = i64::try_from(epoch)
                .ok()
                .and_then(|epoch| chrono::DateTime::from_timestamp(epoch, 0))
                .ok_or_else(billing_integrity)?;
            format!(
                "Subscription: {status} (trial ends {})",
                timestamp.format("%Y-%m-%d")
            )
        } else {
            format!("Subscription: {status}")
        }
    } else {
        format!("Subscription: {status}")
    };
    Ok(Some(line))
}

fn format_billing_plan_line(object: &serde_json::Map<String, Value>) -> Result<String, CloudError> {
    let plan = object
        .get("plan")
        .and_then(Value::as_object)
        .filter(|plan| has_exact_keys(plan, &["id", "name", "access", "live_billing"]))
        .ok_or_else(billing_integrity)?;
    let id = plan
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(billing_integrity)?;
    let expected = KNOWN_BILLING_PLANS
        .iter()
        .find(|known| known.id == id)
        .ok_or_else(billing_integrity)?;
    if plan.get("name").and_then(Value::as_str) != Some(expected.name)
        || plan.get("access").and_then(Value::as_str) != Some(expected.access)
        || plan.get("live_billing").and_then(Value::as_bool) != Some(expected.live_billing)
    {
        return Err(billing_integrity());
    }
    Ok(format!(
        "Plan: {} ({}, live billing {})",
        expected.name,
        expected.access.replace('_', " "),
        if expected.live_billing { "on" } else { "off" }
    ))
}

fn parse_billing_usage(usage: &serde_json::Map<String, Value>) -> Result<BillingUsage, CloudError> {
    if !has_exact_keys(
        usage,
        &[
            "documents",
            "chunks",
            "markdown_bytes",
            "used_bytes",
            "limit_bytes",
        ],
    ) {
        return Err(billing_integrity());
    }
    let documents = billing_count(usage.get("documents"))?;
    let chunks = billing_count(usage.get("chunks"))?;
    let markdown_bytes = billing_count(usage.get("markdown_bytes"))?;
    let used_bytes = billing_count(usage.get("used_bytes"))?;
    let limit_bytes = match usage.get("limit_bytes") {
        Some(Value::Null) => None,
        value => Some(billing_count(value)?),
    };
    Ok(BillingUsage {
        documents,
        chunks,
        markdown_bytes,
        used_bytes,
        limit_bytes,
    })
}

fn format_storage_line(usage: &BillingUsage) -> String {
    match usage.limit_bytes {
        None => format!("Storage: {} (unlimited)", format_bytes(usage.used_bytes)),
        Some(limit) => {
            let percent = if limit == 0 {
                if usage.used_bytes == 0 {
                    0.0
                } else {
                    100.0
                }
            } else {
                usage.used_bytes as f64 / limit as f64 * 100.0
            };
            format!(
                "Storage: {} / {} ({}%)",
                format_bytes(usage.used_bytes),
                format_bytes(limit),
                format_percent(percent)
            )
        }
    }
}

fn format_percent(percent: f64) -> String {
    let rounded = (percent * 10.0).round() / 10.0;
    if (rounded.fract()).abs() < f64::EPSILON {
        format!("{}", rounded as u64)
    } else {
        format!("{rounded:.1}")
    }
}

fn has_exact_keys(object: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
}

fn billing_count(value: Option<&Value>) -> Result<u64, CloudError> {
    value
        .and_then(Value::as_u64)
        .filter(|count| *count <= 9_007_199_254_740_991)
        .ok_or_else(billing_integrity)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let rounded = (value * 10.0).round() / 10.0;
    if (rounded.fract()).abs() < f64::EPSILON {
        format!("{} {}", rounded as u64, UNITS[unit])
    } else {
        format!("{rounded:.1} {}", UNITS[unit])
    }
}

fn billing_integrity() -> CloudError {
    CloudError::new(
        "CLOUD_INTEGRITY",
        "Cloud billing overview did not match its contract.",
    )
}

fn list_with(
    api: &CloudApi,
    token: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    project: Option<&str>,
) -> Result<CloudOutput, CloudError> {
    validate_limit(limit)?;
    validate_project(project)?;
    let value = api.list_documents(token, offset, limit, project)?;
    let text = pretty(&value)?;
    Ok(CloudOutput::success("app list", value, text))
}

fn get_with(api: &CloudApi, token: &str, doc_id: &str) -> Result<CloudOutput, CloudError> {
    validate_doc_id(doc_id)?;
    let value = api.get_document(token, doc_id)?;
    let text = pretty(&value)?;
    Ok(CloudOutput::success("app get", value, text))
}

fn search_with(
    api: &CloudApi,
    token: &str,
    query: &str,
    mode: &str,
) -> Result<CloudOutput, CloudError> {
    validate_search(query, mode)?;
    let value = api.search(token, query, mode)?;
    let text = pretty(&value)?;
    Ok(CloudOutput::success("app search", value, text))
}

fn connected(store: &Store) -> Result<(CloudApi, String), CloudError> {
    let (account, token) = auth::authenticated_token(store)?;
    let api = CloudApi::new(&account.api_origin)?;
    Ok((api, token))
}

pub(crate) fn validate_limit(limit: Option<usize>) -> Result<(), CloudError> {
    if matches!(limit, Some(0)) || limit.is_some_and(|value| value > MAX_LIST_LIMIT) {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Cloud KB document limit must be between 1 and 100.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_project(project: Option<&str>) -> Result<(), CloudError> {
    if let Some(project) = project {
        if project.trim().is_empty() || project.contains('\0') {
            return Err(CloudError::new(
                "INVALID_ARGUMENT",
                "Cloud KB project must be non-empty.",
            ));
        }
        if project.len() > MAX_PROJECT_BYTES {
            return Err(CloudError::new(
                "INVALID_ARGUMENT",
                "Cloud KB project must be at most 16384 bytes.",
            ));
        }
    }
    Ok(())
}

fn validate_doc_id(doc_id: &str) -> Result<(), CloudError> {
    if !api::is_doc_id(doc_id) {
        return Err(api::invalid_document_id());
    }
    Ok(())
}

fn validate_search(query: &str, mode: &str) -> Result<(), CloudError> {
    if query.is_empty() {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Cloud KB search query must be non-empty.",
        ));
    }
    if !matches!(mode, "hybrid" | "text" | "semantic") {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Cloud KB search mode must be hybrid, text, or semantic.",
        ));
    }
    Ok(())
}

fn pretty(value: &Value) -> Result<String, CloudError> {
    serde_json::to_string_pretty(value)
        .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "Cloud response could not be encoded."))
}

fn read_create_body(
    file: Option<&Path>,
    stdin: bool,
    body: &[String],
) -> Result<String, CloudError> {
    let sources = usize::from(file.is_some()) + usize::from(stdin) + usize::from(!body.is_empty());
    if sources != 1 {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Provide the Cloud note body with BODY..., --file <PATH>, or --stdin.",
        ));
    }
    if let Some(path) = file {
        let file = fs::File::open(path).map_err(|_| {
            CloudError::new(
                "CLOUD_LOCAL_IO",
                "Could not open the Cloud note file. Check the path and file permissions, then retry.",
            )
        })?;
        return read_limited(
            file,
            CloudError::new(
                "CLOUD_LOCAL_IO",
                "Could not read the Cloud note file. Check the file and retry.",
            ),
        );
    }
    if stdin {
        return read_limited(
            io::stdin().lock(),
            CloudError::new(
                "CLOUD_LOCAL_IO",
                "Could not read Cloud note Markdown from stdin. Pipe Markdown to stdin or pass --file <PATH> or BODY.",
            ),
        );
    }
    Ok(body.join("\n"))
}

fn read_limited<R: Read>(reader: R, read_error: CloudError) -> Result<String, CloudError> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_MARKDOWN_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| read_error)?;
    if bytes.len() > MAX_MARKDOWN_BYTES {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Cloud KB Markdown must be non-empty, at most 256 KiB, and contain no NUL.",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| CloudError::new("INVALID_ARGUMENT", "Cloud KB Markdown must be valid UTF-8."))
}

#[cfg(target_os = "macos")]
pub(super) fn opener_program_and_args(url: &str) -> (&'static str, Vec<String>) {
    ("open", vec![url.to_owned()])
}

#[cfg(target_os = "windows")]
fn opener_program_and_args(url: &str) -> (&'static str, Vec<String>) {
    (
        "cmd",
        vec![
            "/C".to_owned(),
            "start".to_owned(),
            String::new(),
            url.to_owned(),
        ],
    )
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub(super) fn opener_program_and_args(url: &str) -> (&'static str, Vec<String>) {
    ("xdg-open", vec![url.to_owned()])
}

fn spawn_opener(url: &str) -> Result<(), CloudError> {
    let (program, args) = opener_program_and_args(url);
    let status = ProcessCommand::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| app_open_failed(url))?;
    if !status.success() {
        return Err(app_open_failed(url));
    }
    Ok(())
}

fn app_open_failed(url: &str) -> CloudError {
    CloudError::new(
        "APP_OPEN_FAILED",
        format!("Could not open the Noesora app. Open {url} in a browser."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::sync::doc_id_for_record;
    use crate::cloud::test_support::{query_fields, TempStore, TestReply, TestServer};
    use serde_json::json;

    fn document(doc_id: &str, title: &str, markdown: &str) -> Value {
        json!({
            "schema": "noesora.cloud-kb.document/v1",
            "doc_id": doc_id,
            "title": title,
            "sha256": format!("sha256:{}", "c".repeat(64)),
            "byte_length": markdown.len(),
            "revision": 1,
            "scope": "personal",
            "trust_tier": "personal-unattested",
            "created_at": "2026-12-21T00:00:00.000Z",
            "updated_at": "2026-12-21T00:00:00.000Z",
            "markdown": markdown,
        })
    }

    #[test]
    fn app_doc_id_is_stable_uuid_shaped_and_input_sensitive() {
        let id = app_doc_id("Title", "Body");
        assert_eq!(id, "doc_aecb0623-54f5-8413-a19a-d1eb7b5343a8");
        assert_eq!(id, app_doc_id("Title", "Body"));
        assert!(api::is_doc_id(&id), "{id}");
        assert_eq!(id.len(), 40);
        let bytes = id.as_bytes();
        assert_eq!(bytes[4 + 14], b'8');
        assert!(matches!(bytes[4 + 19], b'8' | b'9' | b'a' | b'b'));
        assert_ne!(id, app_doc_id("Title", "Body\n"));
        assert_ne!(id, app_doc_id("Title 2", "Body"));
        assert_ne!(app_doc_id("ab", "c"), app_doc_id("a", "bc"));
        let record_id = doc_id_for_record("nte_fixture");
        assert!(api::is_doc_id(&record_id));
        assert_ne!(record_id, id);
    }

    #[test]
    fn create_validation_enforces_server_limits() {
        assert!(validate_create_fields("Title", "Body").is_ok());
        assert!(validate_create_fields("  ", "Body").is_err());
        assert!(validate_create_fields("Title", "").is_err());
        let title_200 = "a".repeat(200);
        assert!(validate_create_fields(&title_200, "Body").is_ok());
        let title_201 = "a".repeat(201);
        let err = validate_create_fields(&title_201, "Body").unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let title_utf16_201 = format!("{}😀", "a".repeat(199));
        assert!(validate_create_fields(&title_utf16_201, "Body").is_err());
        let body_max = "b".repeat(MAX_MARKDOWN_BYTES);
        assert!(validate_create_fields("Title", &body_max).is_ok());
        let body_over = "b".repeat(MAX_MARKDOWN_BYTES + 1);
        assert!(validate_create_fields("Title", &body_over).is_err());
        assert!(validate_create_fields("Ti\0tle", "Body").is_err());
        assert!(validate_create_fields("Title", "Bo\0dy").is_err());
    }

    #[test]
    fn create_reads_one_body_source_then_checks_connection() {
        let temp = TempStore::new();
        let err = create(&temp.store, "Title", None, false, &[]).unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let err = create(&temp.store, "Title", None, false, &["line".to_owned()]).unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");
        let err = create(
            &temp.store,
            "Title",
            None,
            false,
            &["line 1".to_owned(), "line 2".to_owned()],
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");

        let dir = temp.path.join("app-files");
        fs::create_dir(&dir).expect("create test file dir");
        let good = dir.join("note.md");
        fs::write(&good, "Body from file").expect("write Markdown file");
        let err = create(&temp.store, "Title", Some(&good), false, &[]).unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");
        let err = create(&temp.store, "Title", Some(&good), true, &[]).unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let missing = dir.join("missing.md");
        let err = create(&temp.store, "Title", Some(&missing), false, &[]).unwrap_err();
        assert_eq!(err.code, "CLOUD_LOCAL_IO");
        let bad = dir.join("bad.md");
        fs::write(&bad, [0xff, 0xfe]).expect("write invalid UTF-8 file");
        let err = create(&temp.store, "Title", Some(&bad), false, &[]).unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let err = create(&temp.store, "", None, false, &["Body".to_owned()]).unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let oversized = dir.join("oversized.md");
        fs::write(&oversized, "b".repeat(MAX_MARKDOWN_BYTES + 1)).expect("write oversized file");
        let err = create(&temp.store, "Title", Some(&oversized), false, &[]).unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
    }

    #[test]
    fn read_limited_stops_after_one_over_limit_byte() {
        let max_body = "a".repeat(MAX_MARKDOWN_BYTES);
        let ok = read_limited(
            max_body.as_bytes(),
            CloudError::new("CLOUD_LOCAL_IO", "fixture read error"),
        )
        .expect("body at limit is accepted");
        assert_eq!(ok.len(), MAX_MARKDOWN_BYTES);
        let mut over = max_body.into_bytes();
        over.push(b'b');
        let err = read_limited(
            over.as_slice(),
            CloudError::new("CLOUD_LOCAL_IO", "fixture read error"),
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let infinite = io::repeat(b'a');
        let err = read_limited(
            infinite,
            CloudError::new("CLOUD_LOCAL_IO", "fixture read error"),
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
    }

    #[test]
    fn open_print_reports_url_without_launching_a_browser() {
        let output = open(true).expect("print open output");
        assert_eq!(output.text, DEFAULT_APP_ORIGIN);
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "app open");
        assert_eq!(output.payload["url"], DEFAULT_APP_ORIGIN);
        assert_eq!(output.payload["opened"], false);
        let (program, args) = opener_program_and_args(DEFAULT_APP_ORIGIN);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(program, "open");
            assert_eq!(args, vec![DEFAULT_APP_ORIGIN.to_owned()]);
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(program, "cmd");
            assert_eq!(args[..3], ["/C", "start", ""]);
            assert_eq!(args[3], DEFAULT_APP_ORIGIN);
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            assert_eq!(program, "xdg-open");
            assert_eq!(args, vec![DEFAULT_APP_ORIGIN.to_owned()]);
        }
    }

    #[test]
    fn status_reports_local_connection_and_app_origin_without_network() {
        let temp = TempStore::new();
        let output = status(&temp.store).expect("app status output");
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "app status");
        assert_eq!(output.payload["connected"], false);
        assert_eq!(output.payload["app_origin"], DEFAULT_APP_ORIGIN);
        assert!(output.text.contains("Cloud: not connected"));
        assert!(output.text.contains("App: https://app.noesora.xyz"));
    }

    #[test]
    fn bad_arguments_fail_before_login_or_network() {
        let temp = TempStore::new();
        assert_eq!(
            list(&temp.store, None, Some(0), None).unwrap_err().code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            list(&temp.store, None, Some(MAX_LIST_LIMIT + 1), None)
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            list(&temp.store, None, None, Some("")).unwrap_err().code,
            "INVALID_ARGUMENT"
        );
        let oversized_project = "p".repeat(MAX_PROJECT_BYTES + 1);
        assert_eq!(
            list(&temp.store, None, None, Some(&oversized_project))
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        let bad_id = get(&temp.store, "../not-a-doc").unwrap_err();
        assert_eq!(bad_id.code, "INVALID_CLOUD_DOCUMENT_ID");
        assert!(
            bad_id.message.contains("noesora app list"),
            "{}",
            bad_id.message
        );
        assert_eq!(
            search(&temp.store, "", "hybrid").unwrap_err().code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            search(&temp.store, "needle", "bogus").unwrap_err().code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            list(&temp.store, None, None, None).unwrap_err().code,
            "CLOUD_LOGIN_REQUIRED"
        );
    }

    #[test]
    fn create_with_sends_exact_write_and_reports_created_then_unchanged() {
        let title = "App command note";
        let markdown = "# App command note\n\nSaved from the CLI.\n";
        let doc_id = app_doc_id(title, markdown);
        let saved = document(&doc_id, title, markdown);
        let server = TestServer::start(vec![
            TestReply::status_json(201, saved.clone()),
            TestReply::status_json(200, saved.clone()),
        ]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let created = create_with(&api, "fixture-access-token", title, markdown)
            .expect("created create output");
        assert_eq!(created.payload["ok"], true);
        assert_eq!(created.payload["command"], "app create");
        assert_eq!(created.payload["doc_id"], doc_id);
        assert_eq!(created.payload["title"], title);
        assert_eq!(created.payload["markdown"], markdown);
        assert_eq!(created.payload["unchanged"], false);
        assert!(created.text.contains(&doc_id), "{}", created.text);
        let unchanged = create_with(&api, "fixture-access-token", title, markdown)
            .expect("unchanged create output");
        assert_eq!(unchanged.payload["unchanged"], true);
        assert!(
            unchanged.text.contains("already saved"),
            "{}",
            unchanged.text
        );
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "PUT");
            assert_eq!(request.path, format!("/v1/me/kb/documents/{doc_id}"));
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-access-token")
            );
            assert!(request
                .headers
                .get("content-type")
                .is_some_and(|value| value.starts_with("application/json")));
            let body: Value = serde_json::from_slice(&request.body).expect("PUT body JSON");
            assert_eq!(
                body,
                json!({
                    "schema": "noesora.cloud-kb.document-write/v1",
                    "title": title,
                    "markdown": markdown,
                })
            );
            assert!(!body.as_object().expect("PUT body").contains_key("project"));
        }
    }

    #[test]
    fn create_with_maps_conflict_and_http_errors() {
        let conflict = TestServer::start(vec![TestReply::status_json(
            409,
            json!({
                "schema": "noesora.error/v1",
                "code": "DOCUMENT_REVISION_MISMATCH",
                "message": "The document already exists with different content.",
            }),
        )]);
        let api = CloudApi::new(&conflict.origin).expect("API client");
        let err = create_with(&api, "fixture-access-token", "Title", "Body").unwrap_err();
        assert_eq!(err.code, "DOCUMENT_REVISION_MISMATCH");
        assert_eq!(err.http_status, Some(409));
        let _ = conflict.finish();

        let failed = TestServer::start(vec![TestReply::status_json(
            500,
            json!({
                "schema": "noesora.error/v1",
                "code": "INTERNAL_ERROR",
                "message": "Cloud request failed.",
            }),
        )]);
        let api = CloudApi::new(&failed.origin).expect("API client");
        let err = create_with(&api, "fixture-access-token", "Title", "Body").unwrap_err();
        assert_eq!(err.code, "INTERNAL_ERROR");
        assert_eq!(err.http_status, Some(500));
        let _ = failed.finish();
    }

    #[test]
    fn list_get_search_with_return_api_json_and_paths() {
        let doc_id = app_doc_id("Fixture", "Body");
        let list_response = json!({
            "schema": "noesora.cloud-kb.document-list/v1",
            "documents": [],
            "total": 0,
            "next_offset": null,
        });
        let get_response = document(&doc_id, "Fixture", "Body");
        let search_response = json!({
            "schema": "noesora.cloud-kb.search/v1",
            "mode": "semantic",
            "hits": [],
            "refused": true,
            "reason": "no_evidence",
        });
        let server = TestServer::start(vec![
            TestReply::json(list_response.clone()),
            TestReply::json(get_response.clone()),
            TestReply::json(search_response.clone()),
        ]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let list_out =
            list_with(&api, "fixture-access-token", Some(4), Some(5), Some("demo")).expect("list");
        assert_eq!(list_out.payload["schema"], list_response["schema"]);
        assert_eq!(list_out.payload["documents"], list_response["documents"]);
        assert_eq!(list_out.payload["total"], list_response["total"]);
        assert_eq!(list_out.payload["next_offset"], Value::Null);
        assert_eq!(list_out.payload["command"], "app list");
        let parsed: Value = serde_json::from_str(&list_out.text).expect("pretty list text");
        assert_eq!(parsed, list_response);

        let get_out = get_with(&api, "fixture-access-token", &doc_id).expect("get");
        assert_eq!(get_out.payload["doc_id"], doc_id);
        assert_eq!(get_out.payload["markdown"], "Body");
        assert_eq!(get_out.payload["command"], "app get");
        let parsed: Value = serde_json::from_str(&get_out.text).expect("pretty get text");
        assert_eq!(parsed, get_response);

        let search_out =
            search_with(&api, "fixture-access-token", "needle", "semantic").expect("search");
        assert_eq!(search_out.payload["refused"], true);
        assert_eq!(search_out.payload["command"], "app search");

        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        let (path, query) = requests[0].path.split_once('?').expect("list query");
        assert_eq!(path, "/v1/me/kb/documents");
        let query = query_fields(&format!("?{query}"));
        assert_eq!(query["offset"], "4");
        assert_eq!(query["limit"], "5");
        assert_eq!(query["project"], "demo");
        assert_eq!(requests[1].path, format!("/v1/me/kb/documents/{doc_id}"));
        let (path, query) = requests[2].path.split_once('?').expect("search query");
        assert_eq!(path, "/v1/me/kb/search");
        let query = query_fields(&format!("?{query}"));
        assert_eq!(query["q"], "needle");
        assert_eq!(query["mode"], "semantic");
    }

    fn billing_fixture(usage: Value) -> Value {
        billing_fixture_with_plan(
            json!({
                "id": "personal-alpha",
                "name": "Personal Alpha",
                "access": "invite_only",
                "live_billing": false,
            }),
            usage,
        )
    }

    fn billing_fixture_with_plan(plan: Value, usage: Value) -> Value {
        json!({
            "schema": "noesora.billing-overview/v1",
            "plan": plan,
            "usage": usage,
            "payment_method": null,
            "credits": [],
            "invoices": [],
        })
    }

    #[test]
    fn billing_with_formats_plan_usage_and_read_only_states() {
        let with_usage = billing_fixture(json!({
            "documents": 2,
            "chunks": 3,
            "markdown_bytes": 1260,
            "used_bytes": 1536,
            "limit_bytes": 1048576,
        }));
        let without_usage = billing_fixture(Value::Null);
        let server = TestServer::start(vec![
            TestReply::json(with_usage.clone()),
            TestReply::json(without_usage.clone()),
        ]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let first = billing_with(&api, "fixture-access-token").expect("billing output");
        assert_eq!(first.payload["ok"], true);
        assert_eq!(first.payload["command"], "app billing");
        assert_eq!(first.payload["schema"], "noesora.billing-overview/v1");
        assert_eq!(first.payload["plan"]["name"], "Personal Alpha");
        assert_eq!(first.payload["usage"]["documents"], 2);
        assert_eq!(
            first.text,
            "Plan: Personal Alpha (invite only, live billing off)\nUsage: 2 documents · 3 chunks · 1.2 KB Markdown stored\nStorage: 1.5 KB / 1 MB (0.1%)\nPayment method: none\nCredits: none\nInvoices: none"
        );

        let second = billing_with(&api, "fixture-access-token").expect("null usage output");
        assert_eq!(second.payload["usage"], Value::Null);
        assert!(second
            .text
            .contains("Usage: unavailable while Cloud KB storage is not configured."));

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/v1/me/billing");
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-access-token")
            );
        }
    }

    #[test]
    fn billing_maps_missing_route_errors_and_rejects_malformed_bodies() {
        let server = TestServer::start(vec![
            TestReply::status_json(
                404,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "RESOURCE_NOT_FOUND",
                    "message": "The requested resource was not found.",
                }),
            ),
            TestReply::status_json(
                503,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "SERVICE_UNAVAILABLE",
                    "message": "Billing usage is temporarily unavailable.",
                }),
            ),
            TestReply::json(billing_fixture(json!({
                "documents": 1,
                "chunks": 1,
                "markdown_bytes": 5,
                "used_bytes": 5,
                "limit_bytes": 100,
                "unexpected": true,
            }))),
        ]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let missing = billing_with(&api, "fixture-access-token").unwrap_err();
        assert_eq!(missing.code, "RESOURCE_NOT_FOUND");
        assert_eq!(missing.http_status, Some(404));
        let unavailable = billing_with(&api, "fixture-access-token").unwrap_err();
        assert_eq!(unavailable.code, "SERVICE_UNAVAILABLE");
        assert_eq!(unavailable.http_status, Some(503));
        let malformed = billing_with(&api, "fixture-access-token").unwrap_err();
        assert_eq!(malformed.code, "CLOUD_INTEGRITY");
        let _ = server.finish();

        let valid = billing_fixture(json!({
            "documents": 1,
            "chunks": 1,
            "markdown_bytes": 5,
            "used_bytes": 5,
            "limit_bytes": 100,
        }));
        let invalid_cases = [
            json!("not an object"),
            json!({ "schema": "noesora.billing-overview/v2" }),
            {
                let mut value = valid.clone();
                value.as_object_mut().unwrap().remove("credits");
                value
            },
            {
                let mut value = valid.clone();
                value["plan"]["id"] = json!("personal-enterprise");
                value
            },
            {
                let mut value = valid.clone();
                value["plan"] = json!({
                    "id": "free",
                    "name": "Free Plan",
                    "access": "free",
                    "live_billing": true,
                });
                value
            },
            {
                let mut value = valid.clone();
                value["plan"] = json!({
                    "id": "free",
                    "name": "Free",
                    "access": "trial",
                    "live_billing": true,
                });
                value
            },
            {
                let mut value = valid.clone();
                value["plan"] = json!({
                    "id": "free",
                    "name": "Free",
                    "access": "free",
                    "live_billing": false,
                });
                value
            },
            {
                let mut value = valid.clone();
                value["plan"]["live_billing"] = json!("yes");
                value
            },
            {
                let mut value = valid.clone();
                value["plan"]["name"] = json!("  ");
                value
            },
            {
                let mut value = valid.clone();
                value["plan"]["access"] = json!("");
                value
            },
            {
                let mut value = valid.clone();
                value["plan"]["extra"] = json!(true);
                value
            },
            {
                let mut value = valid.clone();
                value["usage"]["documents"] = json!(-1);
                value
            },
            {
                let mut value = valid.clone();
                value["usage"]["chunks"] = json!(1.5);
                value
            },
            {
                let mut value = valid.clone();
                value["usage"].as_object_mut().unwrap().remove("used_bytes");
                value
            },
            {
                let mut value = valid.clone();
                value["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove("limit_bytes");
                value
            },
            {
                let mut value = valid.clone();
                value["usage"]["used_bytes"] = json!(-1);
                value
            },
            {
                let mut value = valid.clone();
                value["usage"]["limit_bytes"] = json!("unlimited");
                value
            },
            {
                let mut value = valid.clone();
                value["usage"]["limit_bytes"] = json!({"bytes": 1});
                value
            },
            {
                let mut value = valid.clone();
                value["payment_method"] = json!({"brand": "visa"});
                value
            },
            {
                let mut value = valid.clone();
                value["credits"] = json!(["$5"]);
                value
            },
            {
                let mut value = valid.clone();
                value["invoices"] = json!([{}]);
                value
            },
        ];
        for invalid in invalid_cases {
            let err = format_billing_text(&invalid).unwrap_err();
            assert_eq!(err.code, "CLOUD_INTEGRITY");
        }
    }

    #[test]
    fn billing_requires_login_before_network_and_formats_byte_units() {
        let temp = TempStore::new();
        let err = billing(&temp.store).unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1_048_576), "1 MB");
        assert_eq!(format_bytes(1_610_612_736), "1.5 GB");
    }

    #[test]
    fn billing_accepts_known_plans_and_quota_states() {
        let plans = [
            (
                "free",
                "Free",
                "free",
                true,
                "Plan: Free (free, live billing on)",
            ),
            (
                "personal-alpha",
                "Personal Alpha",
                "invite_only",
                false,
                "Plan: Personal Alpha (invite only, live billing off)",
            ),
            (
                "personal-trial",
                "Personal Cloud Trial",
                "trial",
                true,
                "Plan: Personal Cloud Trial (trial, live billing on)",
            ),
            (
                "personal-paid",
                "Personal Cloud",
                "paid",
                true,
                "Plan: Personal Cloud (paid, live billing on)",
            ),
            (
                "personal-pro",
                "Personal Cloud Pro",
                "paid",
                true,
                "Plan: Personal Cloud Pro (paid, live billing on)",
            ),
            (
                "personal-premium",
                "Personal Cloud Premium",
                "paid",
                true,
                "Plan: Personal Cloud Premium (paid, live billing on)",
            ),
            (
                "team",
                "Team",
                "team",
                true,
                "Plan: Team (team, live billing on)",
            ),
        ];
        for (id, name, access, live_billing, expected_line) in plans {
            let value = billing_fixture_with_plan(
                json!({
                    "id": id,
                    "name": name,
                    "access": access,
                    "live_billing": live_billing,
                }),
                json!({
                    "documents": 1,
                    "chunks": 1,
                    "markdown_bytes": 512,
                    "used_bytes": 512,
                    "limit_bytes": null,
                }),
            );
            let text = format_billing_text(&value).expect("plan line");
            assert!(
                text.contains(expected_line),
                "expected {expected_line:?} in billing text for {id}: {text}"
            );
        }

        let unlimited = billing_fixture(json!({
            "documents": 1,
            "chunks": 1,
            "markdown_bytes": 512,
            "used_bytes": 512,
            "limit_bytes": null,
        }));
        let unlimited_text = format_billing_text(&unlimited).expect("unlimited storage");
        assert!(unlimited_text.contains("Storage: 512 B (unlimited)"));
        assert!(!unlimited_text.contains("Upgrade"));

        let over_limit = billing_fixture(json!({
            "documents": 1,
            "chunks": 1,
            "markdown_bytes": 1536,
            "used_bytes": 1536,
            "limit_bytes": 1024,
        }));
        let over_limit_text = format_billing_text(&over_limit).expect("over-limit storage");
        assert!(over_limit_text.contains("Storage: 1.5 KB / 1 KB (150%)"));
        let full_warning = format!(
            "Your memory is full. Upgrade at {DEFAULT_APP_ORIGIN}/settings — Pro ($20/mo, 2 GB) is most popular."
        );
        assert!(over_limit_text.contains(&full_warning));
        assert!(over_limit_text.contains(DEFAULT_APP_ORIGIN));
        assert!(over_limit_text.contains("Pro ($20/mo, 2 GB) is most popular"));
        let over_limit_status = format_billing_status(&over_limit).expect("over-limit status");
        assert!(over_limit_status.contains(&full_warning));

        let at_limit = billing_fixture(json!({
            "documents": 1,
            "chunks": 1,
            "markdown_bytes": 1024,
            "used_bytes": 1024,
            "limit_bytes": 1024,
        }));
        let at_limit_text = format_billing_text(&at_limit).expect("at-limit storage");
        assert!(at_limit_text.contains("(100%)"));
        assert!(at_limit_text.contains(&full_warning));

        let below_limit = billing_fixture(json!({
            "documents": 1,
            "chunks": 1,
            "markdown_bytes": 256,
            "used_bytes": 256,
            "limit_bytes": 1024,
        }));
        let below_limit_text = format_billing_text(&below_limit).expect("below-limit storage");
        assert!(below_limit_text.contains("(25%)"));
        assert!(!below_limit_text.contains("Your memory is full"));
        assert!(!below_limit_text.contains(&full_warning));
    }

    #[test]
    fn billing_accepts_free_plan_with_100_mb_quota() {
        let free = billing_fixture_with_plan(
            json!({
                "id": "free",
                "name": "Free",
                "access": "free",
                "live_billing": true,
            }),
            json!({
                "documents": 2,
                "chunks": 3,
                "markdown_bytes": 1260,
                "used_bytes": 1536,
                "limit_bytes": 104857600,
            }),
        );
        let text = format_billing_text(&free).expect("free plan billing text");
        assert!(text.contains("Plan: Free (free, live billing on)"));
        assert!(text.contains("Storage: 1.5 KB / 100 MB (0%)"));
        assert!(!text.contains("Your memory is full"));
        assert!(!text.contains("Upgrade"));
    }

    fn live_trial_billing_fixture() -> Value {
        let mut value = billing_fixture_with_plan(
            json!({
                "id": "personal-trial",
                "name": "Personal Cloud Trial",
                "access": "trial",
                "live_billing": true,
            }),
            json!({
                "documents": 2,
                "chunks": 3,
                "markdown_bytes": 1260,
                "used_bytes": 1536,
                "limit_bytes": 1048576,
            }),
        );
        value["subscription"] = json!({
            "status": "trialing",
            "trial_end": 1767225600u64,
            "checkout_available": true,
        });
        value
    }

    #[test]
    fn billing_accepts_live_subscription_field_and_formats_it() {
        let live = live_trial_billing_fixture();
        assert_eq!(
            format_billing_text(&live).expect("billing text"),
            "Plan: Personal Cloud Trial (trial, live billing on)\n\
Usage: 2 documents · 3 chunks · 1.2 KB Markdown stored\n\
Storage: 1.5 KB / 1 MB (0.1%)\n\
Subscription: trialing (trial ends 2026-01-01)\n\
Payment method: none\n\
Credits: none\n\
Invoices: none"
        );
        assert_eq!(
            format_billing_status(&live).expect("status billing text"),
            "Plan: Personal Cloud Trial (trial, live billing on)\n\
Storage: 1.5 KB / 1 MB (0.1%)\n\
Subscription: trialing (trial ends 2026-01-01)"
        );
        assert_eq!(live["payment_method"], Value::Null);
        assert_eq!(live["credits"], json!([]));
        assert_eq!(live["invoices"], json!([]));
    }

    #[test]
    fn billing_formats_null_subscription_as_none() {
        let mut value = live_trial_billing_fixture();
        value["subscription"] = Value::Null;
        let text = format_billing_text(&value).expect("billing text");
        assert!(text.contains(
            "Storage: 1.5 KB / 1 MB (0.1%)\nSubscription: none\nPayment method: none\nCredits: none\nInvoices: none"
        ));
        let status = format_billing_status(&value).expect("status billing text");
        assert!(status.ends_with("\nSubscription: none"));
    }

    #[test]
    fn billing_rejects_malformed_subscription_and_unknown_keys() {
        let malformed_subscriptions = [
            json!({"status": "delinquent", "trial_end": null, "checkout_available": true}),
            json!({"status": "active", "trial_end": null}),
            json!({"status": "active", "trial_end": null, "checkout_available": true, "extra": true}),
            json!({"status": "trialing", "trial_end": -1, "checkout_available": true}),
            json!({"status": "active", "trial_end": "2026-01-01", "checkout_available": true}),
            json!({"status": "active", "trial_end": null, "checkout_available": "yes"}),
            json!("active"),
        ];
        for subscription in malformed_subscriptions {
            let mut value = live_trial_billing_fixture();
            value["subscription"] = subscription;
            assert_eq!(
                format_billing_text(&value).unwrap_err().code,
                "CLOUD_INTEGRITY"
            );
            assert_eq!(
                format_billing_status(&value).unwrap_err().code,
                "CLOUD_INTEGRITY"
            );
        }

        let mut unknown_top_level = live_trial_billing_fixture();
        unknown_top_level["unexpected"] = json!(true);
        assert_eq!(
            format_billing_text(&unknown_top_level).unwrap_err().code,
            "CLOUD_INTEGRITY"
        );
    }
}
