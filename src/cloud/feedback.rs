//! Cloud feedback: submit feedback, tickets, and disputes, and list own tickets.
//!
//! These commands use the existing Cloud sign-in, keyring token and
//! `/v1/me/feedback` and `/v1/me/tickets` API. Consent defaults to false.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use clap::ValueEnum;
use noesora_engine::Store;
use serde::Serialize;
use serde_json::Value;

use super::api::CloudApi;
use super::auth;
use super::{CloudError, CloudOutput};

pub(crate) const FEEDBACK_REQUEST_SCHEMA: &str = "noesora.feedback/v1";
pub(crate) const MAX_CATEGORY_UTF16_UNITS: usize = 64;
pub(crate) const MAX_SUMMARY_UTF16_UNITS: usize = 200;
pub(crate) const MAX_DETAILS_UTF16_UNITS: usize = 8192;
const MAX_DETAILS_BYTES: usize = MAX_DETAILS_UTF16_UNITS * 4;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum FeedbackKindArg {
    Feedback,
    Ticket,
    Dispute,
}

impl FeedbackKindArg {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Feedback => "feedback",
            Self::Ticket => "ticket",
            Self::Dispute => "dispute",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FeedbackReference {
    pub(crate) sha256: String,
    pub(crate) span_start: u64,
    pub(crate) span_end: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FeedbackRequest {
    pub(crate) schema: &'static str,
    pub(crate) kind: String,
    pub(crate) category: String,
    pub(crate) summary: String,
    pub(crate) details: String,
    pub(crate) consent_share_identity: bool,
    pub(crate) consent_share_context: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reference: Option<FeedbackReference>,
}

pub(crate) struct SubmitFields<'a> {
    pub(crate) kind: &'a str,
    pub(crate) category: &'a str,
    pub(crate) summary: &'a str,
    pub(crate) details: &'a str,
    pub(crate) consent_share_identity: bool,
    pub(crate) consent_share_context: bool,
    pub(crate) reference: Option<FeedbackReference>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn submit(
    store: &Store,
    kind: &str,
    category: &str,
    summary: &str,
    details: &[String],
    body: &[String],
    file: Option<&Path>,
    stdin: bool,
    consent_share_identity: bool,
    consent_share_context: bool,
    reference: Option<FeedbackReference>,
) -> Result<CloudOutput, CloudError> {
    let details = read_details_body(details, body, file, stdin)?;
    let request = validate_submit(SubmitFields {
        kind,
        category,
        summary,
        details: &details,
        consent_share_identity,
        consent_share_context,
        reference,
    })?;
    let (api, token) = connected(store)?;
    submit_request_with(&api, &token, &request)
}

pub(crate) fn validate_submit(fields: SubmitFields<'_>) -> Result<FeedbackRequest, CloudError> {
    if !matches!(fields.kind, "feedback" | "ticket" | "dispute") {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Feedback kind must be feedback, ticket, or dispute.",
        ));
    }
    let category = validate_text(
        fields.category,
        "Feedback category",
        MAX_CATEGORY_UTF16_UNITS,
        false,
    )?;
    let summary = validate_text(
        fields.summary,
        "Feedback summary",
        MAX_SUMMARY_UTF16_UNITS,
        false,
    )?;
    let details = validate_text(
        fields.details,
        "Feedback details",
        MAX_DETAILS_UTF16_UNITS,
        true,
    )?;
    if let Some(reference) = &fields.reference {
        validate_reference(reference)?;
    }
    Ok(FeedbackRequest {
        schema: FEEDBACK_REQUEST_SCHEMA,
        kind: fields.kind.to_owned(),
        category,
        summary,
        details,
        consent_share_identity: fields.consent_share_identity,
        consent_share_context: fields.consent_share_context,
        reference: fields.reference,
    })
}

pub(crate) fn validate_reference(reference: &FeedbackReference) -> Result<(), CloudError> {
    let Some(hex) = reference.sha256.strip_prefix("sha256:") else {
        return Err(invalid_reference(
            "Feedback reference sha256 must be sha256:<64 lowercase hex>.",
        ));
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid_reference(
            "Feedback reference sha256 must be sha256:<64 lowercase hex>.",
        ));
    }
    if reference.span_start > MAX_SAFE_INTEGER || reference.span_end > MAX_SAFE_INTEGER {
        return Err(invalid_reference(
            "Feedback reference spans must be safe non-negative integers.",
        ));
    }
    if reference.span_start > reference.span_end {
        return Err(invalid_reference(
            "Feedback reference span_end must be greater than or equal to span_start.",
        ));
    }
    Ok(())
}

pub(crate) fn list(store: &Store) -> Result<CloudOutput, CloudError> {
    let (api, token) = connected(store)?;
    list_with(&api, &token)
}

pub(crate) fn submit_request_with(
    api: &CloudApi,
    token: &str,
    request: &FeedbackRequest,
) -> Result<CloudOutput, CloudError> {
    let value = api.submit_feedback(token, request)?;
    let ticket_number = value
        .get("ticket_number")
        .and_then(Value::as_u64)
        .map(|number| format!("#{number}"))
        .unwrap_or_else(|| "submitted".to_owned());
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("open");
    let text = format!("Feedback {ticket_number} ({status})");
    Ok(CloudOutput::success("feedback submit", value, text))
}

pub(crate) fn submit_with(
    api: &CloudApi,
    token: &str,
    fields: SubmitFields<'_>,
) -> Result<CloudOutput, CloudError> {
    let request = validate_submit(fields)?;
    submit_request_with(api, token, &request)
}

pub(crate) fn list_with(api: &CloudApi, token: &str) -> Result<CloudOutput, CloudError> {
    let value = api.list_tickets(token)?;
    let text = serde_json::to_string_pretty(&value)
        .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "Cloud response could not be encoded."))?;
    Ok(CloudOutput::success("feedback list", value, text))
}

fn validate_text(
    value: &str,
    label: &str,
    max_utf16_units: usize,
    allow_empty: bool,
) -> Result<String, CloudError> {
    let text = value.trim();
    if (!allow_empty && text.is_empty())
        || text.encode_utf16().count() > max_utf16_units
        || text.contains('\0')
    {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            if allow_empty {
                format!(
                    "{label} must be at most {max_utf16_units} UTF-16 code units and contain no NUL."
                )
            } else {
                format!(
                    "{label} must be non-empty, at most {max_utf16_units} UTF-16 code units, and contain no NUL."
                )
            },
        ));
    }
    Ok(text.to_owned())
}

fn invalid_reference(message: &str) -> CloudError {
    CloudError::new("INVALID_ARGUMENT", message)
}

fn read_details_body(
    positional: &[String],
    body: &[String],
    file: Option<&Path>,
    stdin: bool,
) -> Result<String, CloudError> {
    let sources = usize::from(!positional.is_empty())
        + usize::from(!body.is_empty())
        + usize::from(file.is_some())
        + usize::from(stdin);
    if sources > 1 {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Provide feedback details with DETAILS..., --body <TEXT>, --file <PATH>, or --stdin.",
        ));
    }
    if let Some(path) = file {
        let file = fs::File::open(path).map_err(|_| {
            CloudError::new(
                "CLOUD_LOCAL_IO",
                "Could not open the feedback details file. Check the path and file permissions, then retry.",
            )
        })?;
        return read_limited(
            file,
            CloudError::new(
                "CLOUD_LOCAL_IO",
                "Could not read the feedback details file. Check the path and file permissions, then retry.",
            ),
        );
    }
    if stdin {
        return read_limited(
            io::stdin().lock(),
            CloudError::new(
                "CLOUD_LOCAL_IO",
                "Could not read feedback details from stdin. Pipe details to stdin or pass --file <PATH> or --body <TEXT>.",
            ),
        );
    }
    if !body.is_empty() {
        return Ok(body.join("\n"));
    }
    Ok(positional.join("\n"))
}

fn read_limited<R: Read>(reader: R, read_error: CloudError) -> Result<String, CloudError> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_DETAILS_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| read_error)?;
    if bytes.len() > MAX_DETAILS_BYTES {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Feedback details must be at most 8192 UTF-16 code units and contain no NUL.",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| CloudError::new("INVALID_ARGUMENT", "Feedback details must be valid UTF-8."))
}

fn connected(store: &Store) -> Result<(CloudApi, String), CloudError> {
    let (account, token) = auth::authenticated_token(store)?;
    let api = CloudApi::new(&account.api_origin)?;
    Ok((api, token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::test_support::{TempStore, TestReply, TestServer};
    use serde_json::json;

    fn fields<'a>(
        kind: &'a str,
        category: &'a str,
        summary: &'a str,
        details: &'a str,
    ) -> SubmitFields<'a> {
        SubmitFields {
            kind,
            category,
            summary,
            details,
            consent_share_identity: false,
            consent_share_context: false,
            reference: None,
        }
    }

    #[test]
    fn validation_enforces_lengths_and_reference_shape() {
        let ok = validate_submit(fields("feedback", " bug ", " summary ", " details "))
            .expect("valid feedback");
        assert_eq!(ok.schema, "noesora.feedback/v1");
        assert_eq!(ok.category, "bug");
        assert_eq!(ok.summary, "summary");
        assert_eq!(ok.details, "details");
        assert_eq!(ok.consent_share_identity, false);
        assert_eq!(ok.consent_share_context, false);
        assert!(ok.reference.is_none());

        assert!(validate_submit(fields("other", "bug", "summary", "")).is_err());
        assert!(validate_submit(fields("feedback", "  ", "summary", "")).is_err());
        assert!(validate_submit(fields("feedback", "bug", "  ", "")).is_err());
        assert!(validate_submit(fields("feedback", &"a".repeat(65), "summary", "")).is_err());
        assert!(validate_submit(fields("feedback", "bug", &"s".repeat(201), "")).is_err());
        assert!(validate_submit(fields("feedback", "bug", "summary", &"d".repeat(8193))).is_err());
        assert!(validate_submit(fields("feedback", "bu\0g", "summary", "")).is_err());
        // 4096 astral characters are 8192 UTF-16 code units and are accepted.
        assert!(validate_submit(fields("feedback", "bug", "summary", &"😀".repeat(4096))).is_ok());
        assert!(validate_submit(fields("feedback", "bug", "summary", &"😀".repeat(4097))).is_err());

        let valid_reference = FeedbackReference {
            sha256: format!("sha256:{}", "a".repeat(64)),
            span_start: 0,
            span_end: 10,
        };
        let mut with_reference = fields("dispute", "bug", "summary", "");
        with_reference.reference = Some(valid_reference.clone());
        assert!(validate_submit(with_reference).is_ok());

        for bad in [
            FeedbackReference {
                sha256: format!("sha256:{}", "A".repeat(64)),
                span_start: 0,
                span_end: 1,
            },
            FeedbackReference {
                sha256: format!("sha256:{}", "a".repeat(63)),
                span_start: 0,
                span_end: 1,
            },
            FeedbackReference {
                sha256: "a".repeat(64),
                span_start: 0,
                span_end: 1,
            },
            FeedbackReference {
                sha256: format!("sha256:{}", "a".repeat(64)),
                span_start: 5,
                span_end: 4,
            },
            FeedbackReference {
                sha256: format!("sha256:{}", "a".repeat(64)),
                span_start: 0,
                span_end: MAX_SAFE_INTEGER + 1,
            },
        ] {
            let mut bad_fields = fields("dispute", "bug", "summary", "");
            bad_fields.reference = Some(bad);
            assert!(validate_submit(bad_fields).is_err());
        }
    }

    #[test]
    fn submit_reads_one_details_source_then_checks_connection() {
        let temp = TempStore::new();
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &["line 1".to_owned(), "line 2".to_owned()],
            &["body".to_owned()],
            None,
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");

        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &[],
            &["body".to_owned()],
            None,
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");

        // Details may be empty when no source is supplied.
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &[],
            &[],
            None,
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");

        let dir = temp.path.join("feedback-files");
        fs::create_dir(&dir).expect("create test file dir");
        let good = dir.join("details.txt");
        fs::write(&good, "Details from file").expect("write details file");
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &[],
            &[],
            Some(&good),
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &[],
            &[],
            Some(&good),
            true,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let missing = dir.join("missing.txt");
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &[],
            &[],
            Some(&missing),
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOUD_LOCAL_IO");
        let bad = dir.join("bad.txt");
        fs::write(&bad, [0xff, 0xfe]).expect("write invalid UTF-8 file");
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &[],
            &[],
            Some(&bad),
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        let oversized = dir.join("oversized.txt");
        fs::write(&oversized, "d".repeat(MAX_DETAILS_BYTES + 1)).expect("write oversized file");
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &[],
            &[],
            Some(&oversized),
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
    }

    #[test]
    fn submit_with_sends_exact_request_and_reference_only_when_present() {
        let response = json!({
            "schema": "noesora.feedback-ticket/v1",
            "ticket_number": 42,
            "status": "open",
            "created_at": "2026-12-28T00:00:00.000Z",
        });
        let server = TestServer::start(vec![
            TestReply::status_json(201, response.clone()),
            TestReply::status_json(201, response),
        ]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let reference = FeedbackReference {
            sha256: format!("sha256:{}", "b".repeat(64)),
            span_start: 3,
            span_end: 9,
        };
        let submitted = submit_with(
            &api,
            "fixture-access-token",
            SubmitFields {
                kind: "dispute",
                category: "accuracy",
                summary: "Wrong citation span",
                details: "The span points to the wrong paragraph.",
                consent_share_identity: true,
                consent_share_context: true,
                reference: Some(reference.clone()),
            },
        )
        .expect("submit output");
        assert_eq!(submitted.payload["ok"], true);
        assert_eq!(submitted.payload["command"], "feedback submit");
        assert_eq!(submitted.payload["schema"], "noesora.feedback-ticket/v1");
        assert_eq!(submitted.payload["ticket_number"], 42);
        assert_eq!(submitted.payload["status"], "open");
        assert_eq!(submitted.text, "Feedback #42 (open)");

        submit_with(
            &api,
            "fixture-access-token",
            SubmitFields {
                kind: "feedback",
                category: "ux",
                summary: "Nice CLI",
                details: "",
                consent_share_identity: false,
                consent_share_context: false,
                reference: None,
            },
        )
        .expect("second submit output");

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/v1/me/feedback");
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-access-token")
            );
            assert!(request
                .headers
                .get("content-type")
                .is_some_and(|value| value.starts_with("application/json")));
        }
        let first: Value = serde_json::from_slice(&requests[0].body).expect("first body JSON");
        assert_eq!(
            first,
            json!({
                "schema": "noesora.feedback/v1",
                "kind": "dispute",
                "category": "accuracy",
                "summary": "Wrong citation span",
                "details": "The span points to the wrong paragraph.",
                "consent_share_identity": true,
                "consent_share_context": true,
                "reference": {
                    "sha256": reference.sha256,
                    "span_start": 3,
                    "span_end": 9,
                },
            })
        );
        let second: Value = serde_json::from_slice(&requests[1].body).expect("second body JSON");
        assert_eq!(
            second,
            json!({
                "schema": "noesora.feedback/v1",
                "kind": "feedback",
                "category": "ux",
                "summary": "Nice CLI",
                "details": "",
                "consent_share_identity": false,
                "consent_share_context": false,
            })
        );
        assert!(second.get("reference").is_none());
    }

    #[test]
    fn submit_validation_fails_before_network() {
        let server = TestServer::start(vec![]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let err = submit_with(
            &api,
            "fixture-access-token",
            SubmitFields {
                kind: "dispute",
                category: "bug",
                summary: "summary",
                details: "",
                consent_share_identity: false,
                consent_share_context: false,
                reference: Some(FeedbackReference {
                    sha256: "not-a-digest".to_owned(),
                    span_start: 0,
                    span_end: 1,
                }),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        assert!(server.finish().is_empty());
    }

    #[test]
    fn list_with_gets_tickets_and_maps_rate_limit() {
        let tickets = json!({
            "schema": "noesora.feedback-ticket-list/v1",
            "tickets": [{
                "ticket_number": 7,
                "kind": "ticket",
                "category": "billing",
                "summary": "Invoice question",
                "status": "ack",
                "created_at": "2026-12-28T00:00:00.000Z",
            }],
        });
        let server = TestServer::start(vec![
            TestReply::json(tickets.clone()),
            TestReply::status_json(
                429,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "RATE_LIMITED",
                    "message": "Too many requests.",
                }),
            ),
        ]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let listed = list_with(&api, "fixture-access-token").expect("list output");
        assert_eq!(listed.payload["ok"], true);
        assert_eq!(listed.payload["command"], "feedback list");
        assert_eq!(listed.payload["schema"], "noesora.feedback-ticket-list/v1");
        assert_eq!(listed.payload["tickets"][0]["ticket_number"], 7);
        let parsed: Value = serde_json::from_str(&listed.text).expect("pretty list text");
        assert_eq!(parsed, tickets);

        let err = list_with(&api, "fixture-access-token").unwrap_err();
        assert_eq!(err.code, "RATE_LIMITED");
        assert_eq!(err.http_status, Some(429));

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/v1/me/tickets");
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-access-token")
            );
        }
    }

    #[test]
    fn list_and_submit_require_login() {
        let temp = TempStore::new();
        assert_eq!(list(&temp.store).unwrap_err().code, "CLOUD_LOGIN_REQUIRED");
        let err = submit(
            &temp.store,
            "feedback",
            "bug",
            "summary",
            &["details".to_owned()],
            &[],
            None,
            false,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "CLOUD_LOGIN_REQUIRED");
    }
}
