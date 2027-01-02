//! Cloud auth metadata and personal Cloud KB HTTP calls.
//!
//! This module never stores credentials. Tokens are passed in from the
//! keyring-backed auth module and are only attached as Authorization headers.

use std::time::Duration;

use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::CloudError;

pub(crate) const AUTH_METADATA_SCHEMA: &str = "noesora.auth-metadata/v1";
pub(crate) const ORG_READ_SCOPE: &str = "user:org:read";
pub(super) const CLI_OAUTH_CLIENT_ID: &str = "noesora-cli";
pub(super) const CLI_OAUTH_REDIRECT_URI_PATTERN: &str = "http://127.0.0.1:<port>/callback";
pub(crate) const DOCUMENT_WRITE_SCHEMA: &str = "noesora.cloud-kb.document-write/v1";
pub(crate) const DOCUMENT_UPDATE_SCHEMA: &str = "noesora.cloud-kb.document-update/v1";

#[derive(Clone)]
pub(crate) struct CloudApi {
    origin: String,
    client: Client,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuthMetadata {
    pub(crate) schema: String,
    pub(crate) issuer: String,
    pub(crate) client_id: Option<String>,
    pub(crate) api_origin: String,
    pub(crate) required_scopes: Vec<String>,
    pub(crate) sync_scopes: Option<Vec<String>>,
    pub(crate) cli_oauth: Option<CliOAuthMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CliOAuthMetadata {
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    pub(crate) authorization_endpoint: String,
    pub(crate) token_endpoint: String,
    pub(crate) revocation_endpoint: String,
    pub(crate) resource: String,
    pub(crate) scopes_supported: Vec<String>,
    pub(crate) default_scopes: Vec<String>,
    pub(crate) redirect_uri_pattern: String,
    pub(crate) code_challenge_methods_supported: Vec<String>,
}

impl CliOAuthMetadata {
    fn matches_contract(&self, origin: &str) -> bool {
        self.issuer == origin
            && self.client_id == CLI_OAUTH_CLIENT_ID
            && self.authorization_endpoint == format!("{origin}/oauth/authorize")
            && self.token_endpoint == format!("{origin}/oauth/token")
            && self.revocation_endpoint == format!("{origin}/oauth/revoke")
            && endpoint_is_secure(&self.resource)
            && self.redirect_uri_pattern == CLI_OAUTH_REDIRECT_URI_PATTERN
            && self.code_challenge_methods_supported == ["S256"]
            && ["mcp:connect", "kb:read", "kb:write"]
                .iter()
                .all(|required| self.default_scopes.iter().any(|scope| scope == required))
            && self
                .scopes_supported
                .iter()
                .all(|scope| is_oauth_scope(scope))
            && self
                .default_scopes
                .iter()
                .all(|scope| self.scopes_supported.contains(scope))
    }
}

pub(crate) fn is_oauth_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope
            .bytes()
            .all(|byte| matches!(byte, b'!' | b'#'..=b'[' | b']'..=b'~'))
}

#[derive(Debug)]
pub(crate) enum PutOutcome {
    Created(Value),
    Unchanged(Value),
    Conflict(CloudError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BrainGraphQuery {
    pub(crate) limit: Option<u16>,
    pub(crate) kind: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) focus: Option<String>,
    pub(crate) semantic: Option<bool>,
}

/// One organization the authenticated user can act in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct OrganizationListItemV1 {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) region: String,
    pub(crate) steward: bool,
    pub(crate) can_manage: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrganizationListPageV1 {
    pub(crate) organizations: Vec<OrganizationListItemV1>,
    pub(crate) next_offset: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TeamSearchHitV1 {
    pub(crate) doc_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) org_id: Option<String>,
    pub(crate) title: String,
    pub(crate) scope: String,
    pub(crate) trust_tier: String,
    pub(crate) locator: String,
    pub(crate) span_start: u64,
    pub(crate) span_end: u64,
    pub(crate) doc_sha256: String,
    pub(crate) text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TeamSearchResponseV1 {
    pub(crate) schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) org_id: Option<String>,
    pub(crate) mode: String,
    pub(crate) hits: Vec<TeamSearchHitV1>,
    pub(crate) refused: bool,
    pub(crate) reason: Option<String>,
}

#[derive(Serialize)]
struct DocumentWrite<'a> {
    schema: &'static str,
    title: &'a str,
    markdown: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<&'a str>,
}

#[derive(Serialize)]
struct DocumentUpdate<'a> {
    schema: &'static str,
    title: &'a str,
    markdown: &'a str,
    base_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<&'a str>,
}

impl CloudApi {
    pub(crate) fn new(origin: &str) -> Result<Self, CloudError> {
        Self::new_with_timeouts(origin, Duration::from_secs(10), Duration::from_secs(30))
    }

    pub(crate) fn new_with_timeouts(
        origin: &str,
        connect_timeout: Duration,
        timeout: Duration,
    ) -> Result<Self, CloudError> {
        let parsed = parse_origin(origin)?;
        let origin = parsed.as_str().trim_end_matches('/').to_owned();
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(connect_timeout)
            .timeout(timeout)
            .user_agent(concat!("noesora/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| {
                CloudError::new(
                    "CLOUD_CLIENT_FAILED",
                    "Could not initialize the Cloud HTTPS client.",
                )
            })?;
        Ok(Self { origin, client })
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    fn endpoint(&self, path: &str) -> Result<Url, CloudError> {
        Url::parse(&format!("{}{path}", self.origin))
            .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "Cloud endpoint is invalid."))
    }

    pub(crate) fn get_auth_metadata(&self) -> Result<AuthMetadata, CloudError> {
        let value = self.get_json("/v1/auth/metadata", None)?;
        let metadata: AuthMetadata = serde_json::from_value(value).map_err(|_| {
            CloudError::new(
                "CLOUD_INTEGRITY",
                "Cloud authentication metadata did not match its contract.",
            )
        })?;
        let metadata_origin = parse_origin(&metadata.api_origin)?;
        if metadata.schema != AUTH_METADATA_SCHEMA
            || metadata
                .client_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            || (metadata.client_id.is_none() && metadata.cli_oauth.is_none())
            || metadata.issuer.trim().is_empty()
            || !metadata
                .required_scopes
                .iter()
                .any(|scope| scope == ORG_READ_SCOPE)
            || !metadata
                .required_scopes
                .iter()
                .all(|scope| is_oauth_scope(scope))
            || metadata_origin.as_str().trim_end_matches('/') != self.origin
            || metadata
                .sync_scopes
                .iter()
                .flatten()
                .any(|scope| !is_oauth_scope(scope))
            || metadata
                .cli_oauth
                .as_ref()
                .is_some_and(|oauth| !oauth.matches_contract(&self.origin))
        {
            return Err(CloudError::new(
                "CLOUD_INTEGRITY",
                "Cloud authentication metadata did not match the selected API origin or required scope.",
            ));
        }
        Ok(metadata)
    }

    pub(crate) fn list_documents(
        &self,
        token: &str,
        offset: Option<usize>,
        limit: Option<usize>,
        project: Option<&str>,
    ) -> Result<Value, CloudError> {
        let mut url = self.endpoint("/v1/me/kb/documents")?;
        {
            let mut query = url.query_pairs_mut();
            if let Some(offset) = offset {
                query.append_pair("offset", &offset.to_string());
            }
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(project) = project {
                query.append_pair("project", project);
            }
        }
        self.get_json_url(url, Some(token))
    }

    pub(crate) fn get_document(&self, token: &str, doc_id: &str) -> Result<Value, CloudError> {
        if !is_doc_id(doc_id) {
            return Err(invalid_document_id());
        }
        let url = self.endpoint(&format!("/v1/me/kb/documents/{doc_id}"))?;
        self.get_json_url(url, Some(token))
    }

    pub(crate) fn get_billing_overview(&self, token: &str) -> Result<Value, CloudError> {
        self.get_json("/v1/me/billing", Some(token))
    }

    pub(super) fn human_account_id(&self, token: &str) -> Result<String, CloudError> {
        let reply = self.get_json("/v1/me", Some(token))?;
        if reply["schema"] == "noesora.identity/v1" {
            if let Some(id) = reply["user_id"].as_str().filter(|id| !id.trim().is_empty()) {
                return Ok(id.to_owned());
            }
        }
        Err(CloudError::new(
            "CLOUD_INTEGRITY",
            "Cloud returned an invalid identity response.",
        ))
    }

    pub(crate) fn list_organizations(
        &self,
        token: &str,
        offset: Option<u64>,
    ) -> Result<OrganizationListPageV1, CloudError> {
        let mut url = self.endpoint("/v1/me/organizations")?;
        if let Some(offset) = offset {
            url.query_pairs_mut()
                .append_pair("offset", &offset.to_string());
        }
        let value = self.get_json_url(url, Some(token))?;
        parse_organization_list(&value)
    }

    pub(crate) fn team_search(
        &self,
        token: &str,
        org_id: &str,
        search_query: &str,
        mode: &str,
    ) -> Result<Value, CloudError> {
        validate_team_search(org_id, search_query, mode)?;
        let mut url = self.endpoint("/v1/orgs/")?;
        url.path_segments_mut()
            .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "Cloud endpoint is invalid."))?
            .pop_if_empty()
            .push(org_id)
            .push("kb")
            .push("search");
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("q", search_query);
            query.append_pair("mode", mode);
        }
        self.get_json_url(url, Some(token))
    }

    pub(crate) fn search(
        &self,
        token: &str,
        search_query: &str,
        mode: &str,
    ) -> Result<Value, CloudError> {
        if search_query.is_empty() {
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
        let mut url = self.endpoint("/v1/me/kb/search")?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("q", search_query);
            query.append_pair("mode", mode);
        }
        self.get_json_url(url, Some(token))
    }

    pub(crate) fn put_document(
        &self,
        token: &str,
        doc_id: &str,
        title: &str,
        markdown: &str,
        project: Option<&str>,
    ) -> Result<PutOutcome, CloudError> {
        if !is_doc_id(doc_id) {
            return Err(invalid_document_id());
        }
        let url = self.endpoint(&format!("/v1/me/kb/documents/{doc_id}"))?;
        let body = DocumentWrite {
            schema: DOCUMENT_WRITE_SCHEMA,
            title,
            markdown,
            project,
        };
        let response = self.send(Method::PUT, url, Some(token), Some(&body))?;
        let (status, value) = read_json(status_and_body(response)?)?;
        match status {
            201 => Ok(PutOutcome::Created(value)),
            200 => Ok(PutOutcome::Unchanged(value)),
            409 => {
                let error = public_error(status, &value, Some("DOCUMENT_REVISION_MISMATCH"));
                Ok(PutOutcome::Conflict(error))
            }
            _ => Err(public_error(status, &value, None)),
        }
    }

    pub(crate) fn update_document(
        &self,
        token: &str,
        doc_id: &str,
        title: &str,
        markdown: &str,
        base_revision: u64,
        project: Option<&str>,
    ) -> Result<Value, CloudError> {
        if !is_doc_id(doc_id) {
            return Err(invalid_document_id());
        }
        let url = self.endpoint(&format!("/v1/me/kb/documents/{doc_id}"))?;
        let body = DocumentUpdate {
            schema: DOCUMENT_UPDATE_SCHEMA,
            title,
            markdown,
            base_revision,
            project,
        };
        let response = self.send(Method::PUT, url, Some(token), Some(&body))?;
        let (status, value) = read_json(status_and_body(response)?)?;
        match status {
            200 => Ok(value),
            409 => Err(public_error(
                status,
                &value,
                Some("DOCUMENT_REVISION_MISMATCH"),
            )),
            _ => Err(public_error(status, &value, None)),
        }
    }

    pub(crate) fn get_brain_status(&self, token: &str) -> Result<Value, CloudError> {
        self.get_json("/v1/me/brain/status", Some(token))
    }

    pub(crate) fn get_brain_graph(
        &self,
        token: &str,
        query: &BrainGraphQuery,
    ) -> Result<Value, CloudError> {
        let mut url = self.endpoint("/v1/me/brain/graph")?;
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(limit) = query.limit {
                pairs.append_pair("limit", &limit.to_string());
            }
            if let Some(kind) = query.kind.as_deref() {
                pairs.append_pair("kind", kind);
            }
            if let Some(session_id) = query.session_id.as_deref() {
                pairs.append_pair("session_id", session_id);
            }
            if let Some(focus) = query.focus.as_deref() {
                pairs.append_pair("focus", focus);
            }
            if let Some(semantic) = query.semantic {
                pairs.append_pair("semantic", if semantic { "true" } else { "false" });
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }
        self.get_json_url(url, Some(token))
    }

    pub(crate) fn get_brain_node(&self, token: &str, node_id: &str) -> Result<Value, CloudError> {
        if node_id.is_empty() || node_id.contains('\0') {
            return Err(CloudError::new(
                "INVALID_ARGUMENT",
                "Brain node IDs must be non-empty and contain no NUL.",
            ));
        }
        let mut url = self.endpoint("/v1/me/brain/nodes/")?;
        url.path_segments_mut()
            .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "Cloud endpoint is invalid."))?
            .pop_if_empty()
            .push(node_id);
        self.get_json_url(url, Some(token))
    }

    pub(crate) fn post_brain_sync(
        &self,
        token: &str,
        body: &impl Serialize,
    ) -> Result<Value, CloudError> {
        let url = self.endpoint("/v1/me/brain/sync")?;
        let response = self.send(Method::POST, url, Some(token), Some(body))?;
        let (status, value) = read_json(status_and_body(response)?)?;
        if !(200..300).contains(&status) {
            return Err(public_error(status, &value, None));
        }
        Ok(value)
    }

    pub(crate) fn submit_feedback(
        &self,
        token: &str,
        body: &impl Serialize,
    ) -> Result<Value, CloudError> {
        let url = self.endpoint("/v1/me/feedback")?;
        let response = self.send(Method::POST, url, Some(token), Some(body))?;
        let (status, value) = read_json(status_and_body(response)?)?;
        if !(200..300).contains(&status) {
            return Err(public_error(status, &value, None));
        }
        Ok(value)
    }

    pub(crate) fn list_tickets(&self, token: &str) -> Result<Value, CloudError> {
        self.get_json("/v1/me/tickets", Some(token))
    }

    fn get_json(&self, path: &str, token: Option<&str>) -> Result<Value, CloudError> {
        let url = self.endpoint(path)?;
        self.get_json_url(url, token)
    }

    pub(crate) fn harness_request(
        &self,
        method: Method,
        segments: &[&str],
        after: Option<&str>,
        token: &str,
        body: Option<(Option<&str>, &Value)>,
        expected: u16,
    ) -> Result<Value, CloudError> {
        let mut url = self.endpoint("/")?;
        if segments
            .iter()
            .any(|segment| matches!(*segment, "" | "." | ".."))
        {
            return Err(CloudError::new(
                "INVALID_ARGUMENT",
                "Invalid agent or task ID.",
            ));
        }
        url.path_segments_mut()
            .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "Cloud endpoint is invalid."))?
            .extend(segments.iter().copied());
        if let Some(after) = after {
            url.query_pairs_mut().append_pair("after", after);
        }
        let mut request = self
            .client
            .request(method, url)
            .header(ACCEPT, "application/json")
            .bearer_auth(token);
        if let Some((key, body)) = body {
            request = request.json(body);
            if let Some(key) = key {
                let key = reqwest::header::HeaderValue::from_str(key).map_err(|_| {
                    CloudError::new("INVALID_ARGUMENT", "Invalid Idempotency-Key header.")
                })?;
                request = request.header("Idempotency-Key", key);
            }
        }
        let response = send_request(request)?;
        let status = response.status().as_u16();
        if status == 204 && expected == 204 {
            return Ok(Value::Null);
        }
        let (status, value) = read_json(status_and_body(response)?)?;
        if !(200..300).contains(&status) {
            return Err(public_error(status, &value, None));
        }
        if status != expected {
            return Err(CloudError::new(
                "CLOUD_INTEGRITY",
                "Cloud returned an unexpected success status.",
            )
            .with_http(status));
        }
        Ok(value)
    }

    fn get_json_url(&self, url: Url, token: Option<&str>) -> Result<Value, CloudError> {
        let response = self.send(Method::GET, url, token, None::<&Value>)?;
        let (status, value) = read_json(status_and_body(response)?)?;
        if !(200..300).contains(&status) {
            return Err(public_error(status, &value, None));
        }
        Ok(value)
    }

    fn send(
        &self,
        method: Method,
        url: Url,
        token: Option<&str>,
        body: Option<&impl Serialize>,
    ) -> Result<Response, CloudError> {
        let mut request = self
            .client
            .request(method, url)
            .header(ACCEPT, "application/json");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        send_request(request)
    }
}

fn send_request(request: reqwest::blocking::RequestBuilder) -> Result<Response, CloudError> {
    request.send().map_err(|error| {
        if error.is_timeout() {
            CloudError::new(
                "CLOUD_OFFLINE",
                "Cloud request timed out. Check your network and retry.",
            )
        } else {
            CloudError::new(
                "CLOUD_OFFLINE",
                "Cloud could not be reached. Check your network and retry.",
            )
        }
    })
}

type RawResponse = (u16, Vec<u8>, String);

fn status_and_body(response: Response) -> Result<RawResponse, CloudError> {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = response
        .bytes()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_OFFLINE",
                "Cloud response was interrupted. Retry the request.",
            )
        })?
        .to_vec();
    Ok((status, bytes, content_type))
}

fn read_json(raw: RawResponse) -> Result<(u16, Value), CloudError> {
    let (status, bytes, content_type) = raw;
    let is_json = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json");
    if !is_json {
        return Err(CloudError::new(
            "CLOUD_HTTP_ERROR",
            format!("Cloud returned HTTP {status} without a JSON response. Retry the request; if it repeats, run `noesora cloud status`."),
        )
        .with_http(status));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        CloudError::new("CLOUD_INTEGRITY", "Cloud returned malformed JSON.").with_http(status)
    })?;
    Ok((status, value))
}

fn public_error(status: u16, value: &Value, fallback_code: Option<&str>) -> CloudError {
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .or(fallback_code)
        .unwrap_or("CLOUD_HTTP_ERROR");
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Cloud request failed with HTTP {status}."));
    CloudError::new(code, message).with_http(status)
}

pub(crate) fn is_doc_id(value: &str) -> bool {
    let Some(uuid) = value.strip_prefix("doc_") else {
        return false;
    };
    let bytes = uuid.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        let separator = matches!(index, 8 | 13 | 18 | 23);
        if separator {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() || byte.is_ascii_uppercase() {
            return false;
        }
    }
    true
}

pub(crate) fn invalid_document_id() -> CloudError {
    CloudError::new(
        "INVALID_CLOUD_DOCUMENT_ID",
        "Cloud KB document IDs must match doc_<uuid>. Run `noesora app list` to get a valid doc_id.",
    )
}

pub(crate) fn parse_origin(value: &str) -> Result<Url, CloudError> {
    let url = Url::parse(value).map_err(|_| {
        CloudError::new(
            "INVALID_CLOUD_ORIGIN",
            "Cloud origin must be an absolute HTTPS origin.",
        )
    })?;
    let loopback = url.host_str().is_some_and(is_loopback_host);
    if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (url.path() != "/" && !url.path().is_empty())
    {
        return Err(CloudError::new(
            "INVALID_CLOUD_ORIGIN",
            "Cloud origin must use HTTPS and contain no credentials, path, query, or fragment.",
        ));
    }
    Ok(url)
}

pub(crate) fn endpoint_is_secure(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    let loopback = url.host_str().is_some_and(is_loopback_host);
    url.host_str().is_some()
        && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

pub(crate) fn parse_organization_list(value: &Value) -> Result<OrganizationListPageV1, CloudError> {
    let object = value.as_object().ok_or_else(organization_list_integrity)?;
    if object.len() != 2
        || !object.contains_key("organizations")
        || !object.contains_key("next_offset")
    {
        return Err(organization_list_integrity());
    }
    let raw = object
        .get("organizations")
        .and_then(Value::as_array)
        .ok_or_else(organization_list_integrity)?;
    let mut organizations = Vec::with_capacity(raw.len());
    for item in raw {
        let organization: OrganizationListItemV1 =
            serde_json::from_value(item.clone()).map_err(|_| organization_list_integrity())?;
        if !organization_matches_contract(&organization) {
            return Err(organization_list_integrity());
        }
        organizations.push(organization);
    }
    let next_offset = match object.get("next_offset") {
        Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|offset| *offset <= 9_007_199_254_740_991)
                .ok_or_else(organization_list_integrity)?,
        ),
        None => return Err(organization_list_integrity()),
    };
    Ok(OrganizationListPageV1 {
        organizations,
        next_offset,
    })
}

fn organization_list_integrity() -> CloudError {
    CloudError::new(
        "CLOUD_INTEGRITY",
        "Cloud organization list did not match its contract.",
    )
}

fn organization_matches_contract(organization: &OrganizationListItemV1) -> bool {
    const STATUSES: [&str; 5] = [
        "invited",
        "provisioning",
        "ready",
        "failed",
        "restore_quarantined",
    ];
    let valid_text = |value: &str| !value.trim().is_empty() && !value.contains('\0');
    valid_text(&organization.id)
        && valid_text(&organization.name)
        && valid_text(&organization.region)
        && STATUSES.contains(&organization.status.as_str())
}

pub(crate) fn parse_team_search_response(
    value: &Value,
    expected_org_id: &str,
    expected_mode: &str,
) -> Result<TeamSearchResponseV1, CloudError> {
    let integrity = || {
        CloudError::new(
            "CLOUD_INTEGRITY",
            "Team Central search response did not match its contract.",
        )
    };
    let object = value.as_object().ok_or_else(integrity)?;
    if ["schema", "mode", "hits", "refused", "reason"]
        .iter()
        .any(|key| !object.contains_key(*key))
    {
        return Err(integrity());
    }
    let response: TeamSearchResponseV1 =
        serde_json::from_value(value.clone()).map_err(|_| integrity())?;
    if !matches!(
        response.schema.as_str(),
        "noesora.cloud-kb.search/v1" | "noesora.team-kb.search/v1"
    ) {
        return Err(integrity());
    }
    if let Some(org_id) = response.org_id.as_deref() {
        if org_id != expected_org_id {
            return Err(integrity());
        }
    }
    if response.mode != expected_mode {
        return Err(integrity());
    }
    if response.refused {
        if !response.hits.is_empty() || response.reason.as_deref() != Some("no_evidence") {
            return Err(integrity());
        }
    } else if response.hits.is_empty() || response.reason.is_some() {
        return Err(integrity());
    }
    for hit in &response.hits {
        if !team_search_hit_matches_contract(hit, expected_org_id) {
            return Err(integrity());
        }
    }
    Ok(response)
}

fn team_search_hit_matches_contract(hit: &TeamSearchHitV1, expected_org_id: &str) -> bool {
    let locator_ok = !hit.locator.trim().is_empty()
        && !hit.locator.contains('\0')
        && !hit.locator.contains("..")
        && !hit.locator.starts_with('/');
    let title_ok = !hit.title.trim().is_empty()
        && hit.title.encode_utf16().count() <= 200
        && !hit.title.contains('\0');
    let text_ok = !hit.text.is_empty() && !hit.text.contains('\0');
    let org_ok = hit
        .org_id
        .as_deref()
        .is_none_or(|org_id| org_id == expected_org_id);
    let identity_ok = matches!(
        (hit.scope.as_str(), hit.trust_tier.as_str()),
        ("personal", "personal-unattested") | ("central", "central-attested")
    );
    is_doc_id(&hit.doc_id)
        && org_ok
        && title_ok
        && identity_ok
        && locator_ok
        && hit.span_end > hit.span_start
        && is_sha256_digest(&hit.doc_sha256)
        && text_ok
}

pub(crate) fn is_sha256_digest(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn validate_organization_id(org_id: &str) -> Result<(), CloudError> {
    if org_id.is_empty() || org_id.contains('\0') {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Team Central organization ID must be non-empty and contain no NUL.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_team_search(
    org_id: &str,
    search_query: &str,
    mode: &str,
) -> Result<(), CloudError> {
    validate_organization_id(org_id)?;
    if search_query.is_empty() {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Team Central search query must be non-empty.",
        ));
    }
    if !matches!(mode, "hybrid" | "text" | "semantic") {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Team Central search mode must be hybrid, text, or semantic.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn new_with_timeouts_enforces_custom_request_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener address");
        let server = thread::spawn(move || {
            let accepted = listener.accept();
            // Hold the connection open without responding so the client times out.
            thread::sleep(Duration::from_millis(400));
            drop(accepted);
        });
        let origin = format!("http://{addr}");
        let api = CloudApi::new_with_timeouts(
            &origin,
            Duration::from_millis(150),
            Duration::from_millis(150),
        )
        .expect("build Cloud API with custom timeouts");
        let started = Instant::now();
        let error = api
            .get_billing_overview("token")
            .expect_err("slow Cloud response must time out");
        let elapsed = started.elapsed();
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains("CLOUD_OFFLINE"),
            "expected CLOUD_OFFLINE error code, got: {rendered}"
        );
        assert!(
            rendered.contains("timed out"),
            "expected timeout message, got: {rendered}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "request timeout took too long: {elapsed:?}"
        );
        server.join().expect("server thread should finish");
    }
}
