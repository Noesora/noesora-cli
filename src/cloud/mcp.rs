//! Personal Cloud KB MCP stdio servers: read-only Cloud MCP and read-create app MCP.
//!
//! Stdout is reserved for MCP protocol frames; startup failures and diagnostics go to stderr.

use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;

use noesora_engine::Store;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::api::CloudApi;
use super::auth::{self, CloudAccountV1, CredentialStore, OsCredentialStore};
use super::CloudError;

const CLOUD_INSTRUCTIONS: &str = "Noesora personal Cloud KB. This server is read-only. It searches and reads only the signed-in user's own personal Cloud knowledge base. Cite returned doc_id, locator, span, and doc_sha256 for evidence. If search is refused or returns no hits, state that no evidence was found and do not guess. These tools never create, change, or delete Cloud documents. Use kb_list_documents or kb_search to find a valid doc_id before kb_get_document. If a tool returns CLOUD_LOGIN_REQUIRED, CLOUD_TOKEN_EXPIRED, or a credential error, stop and tell the user to run `noesora cloud connect`, then retry only after the user confirms. Report typed errors with code, error, and the next action from the message.";
const APP_INSTRUCTIONS: &str = "Noesora personal Cloud KB app control. This server searches, reads, and creates documents only in the signed-in user's own personal Cloud knowledge base. Cite returned doc_id, locator, span, and doc_sha256 for evidence. If search is refused or returns no hits, state that no evidence was found and do not guess. kb_create_document only creates a new document; it never updates or deletes documents. billing_overview reads the plan, usage, credits, and invoices and never changes payment, credit, or invoice records. Use kb_list_documents or kb_search to find a valid doc_id before kb_get_document. If kb_create_document returns DOCUMENT_REVISION_MISMATCH, do not overwrite or retry with changed content; report the conflict to the user. If a tool returns CLOUD_LOGIN_REQUIRED, CLOUD_TOKEN_EXPIRED, or a credential error, stop and tell the user to run `noesora cloud connect`, then retry only after the user confirms. Report typed errors with code, error, and the next action from the message.";

pub(crate) fn run() -> ExitCode {
    emit_run(serve())
}

pub(crate) fn run_app() -> ExitCode {
    emit_run(serve_app())
}

fn emit_run(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(
                io::stderr(),
                "noesora: {}",
                crate::cli::clean_terminal(&err)
            );
            ExitCode::from(2)
        }
    }
}

fn connected_account() -> Result<(CloudAccountV1, CloudApi), String> {
    let store: Store = crate::config::open_store().map_err(|err| err.to_string())?;
    let account = auth::load_account(&store)
        .map_err(|err| err.message)?
        .ok_or_else(|| "Cloud is not connected. Run `noesora cloud connect` first.".to_owned())?;
    let api = CloudApi::new(&account.api_origin).map_err(|err| err.message)?;
    Ok((account, api))
}

fn serve() -> Result<(), String> {
    let (account, api) = connected_account()?;
    let service = CloudMcp::new(account, api, Arc::new(OsCredentialStore));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    runtime.block_on(async {
        let running = service
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|err| err.to_string())?;
        running.waiting().await.map_err(|err| err.to_string())?;
        Ok(())
    })
}

fn serve_app() -> Result<(), String> {
    let (account, api) = connected_account()?;
    let service = AppMcp::new(account, api, Arc::new(OsCredentialStore));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    runtime.block_on(async {
        let running = service
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|err| err.to_string())?;
        running.waiting().await.map_err(|err| err.to_string())?;
        Ok(())
    })
}

#[derive(Clone)]
pub(crate) struct CloudMcp {
    account: CloudAccountV1,
    api: CloudApi,
    credentials: Arc<dyn CredentialStore>,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct KbSearchArgs {
    /// Search query text.
    query: String,
    /// hybrid (default), text, or semantic.
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct KbListDocumentsArgs {
    /// Zero-based document offset.
    #[serde(default)]
    offset: Option<usize>,
    /// Maximum documents to return (Cloud KB default 20, maximum 100).
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct KbGetDocumentArgs {
    /// Cloud KB document ID returned by kb_search or kb_list_documents.
    doc_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct KbCreateDocumentArgs {
    /// One-line note title, at most 200 UTF-16 code units.
    title: String,
    /// Note Markdown body, at most 256 KiB UTF-8.
    markdown: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct BillingOverviewArgs {}

async fn api_call<F>(
    account: CloudAccountV1,
    api: CloudApi,
    credentials: Arc<dyn CredentialStore>,
    call: F,
) -> CallToolResult
where
    F: FnOnce(&CloudApi, &str) -> Result<Value, CloudError> + Send + 'static,
{
    let result = tokio::task::spawn_blocking(move || -> Result<Value, CloudError> {
        let token = auth::access_token_for(credentials.as_ref(), &account)?;
        call(&api, &token)
    })
    .await;
    api_result(result)
}

#[tool_router]
impl CloudMcp {
    pub(crate) fn new(
        account: CloudAccountV1,
        api: CloudApi,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        Self {
            account,
            api,
            credentials,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Search the personal Cloud KB for cited evidence. Returns the Cloud KB search response JSON unchanged: schema, mode, hits (doc_id, title, scope, trust_tier, locator, span_start, span_end, doc_sha256, text), refused, and reason. A refusal or no hits means there is no evidence; do not guess."
    )]
    async fn kb_search(&self, Parameters(args): Parameters<KbSearchArgs>) -> CallToolResult {
        let mode = args.mode.unwrap_or_else(|| "hybrid".to_owned());
        if args.query.is_empty() {
            return invalid_argument("Cloud KB search query must be non-empty.");
        }
        if !matches!(mode.as_str(), "hybrid" | "text" | "semantic") {
            return invalid_argument("Cloud KB search mode must be hybrid, text, or semantic.");
        }
        let query = args.query;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.search(token, &query, &mode),
        )
        .await
    }

    #[tool(
        description = "List the personal Cloud KB document summaries. Returns the Cloud KB document-list response JSON unchanged: schema, documents (summaries), and next_offset. Optional offset and limit page through the list. Use returned doc_id values with kb_get_document."
    )]
    async fn kb_list_documents(
        &self,
        Parameters(args): Parameters<KbListDocumentsArgs>,
    ) -> CallToolResult {
        if args.limit == Some(0) {
            return invalid_argument("Cloud KB document limit must be positive.");
        }
        let offset = args.offset;
        let limit = args.limit;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.list_documents(token, offset, limit),
        )
        .await
    }

    #[tool(
        description = "Read one personal Cloud KB document by doc_id. Returns the Cloud KB document response JSON unchanged: schema, doc_id, metadata, and markdown. This tool never modifies the document. Use kb_list_documents or kb_search first to get a valid doc_id."
    )]
    async fn kb_get_document(
        &self,
        Parameters(args): Parameters<KbGetDocumentArgs>,
    ) -> CallToolResult {
        if !super::api::is_doc_id(&args.doc_id) {
            return invalid_argument("Cloud KB document IDs must match doc_<uuid>. Call kb_list_documents to get a valid doc_id.");
        }
        let doc_id = args.doc_id;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.get_document(token, &doc_id),
        )
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CloudMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(CLOUD_INSTRUCTIONS)
    }
}

#[derive(Clone)]
pub(crate) struct AppMcp {
    account: CloudAccountV1,
    api: CloudApi,
    credentials: Arc<dyn CredentialStore>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl AppMcp {
    pub(crate) fn new(
        account: CloudAccountV1,
        api: CloudApi,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        Self {
            account,
            api,
            credentials,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Search the personal Cloud KB for cited evidence. Returns the Cloud KB search response JSON unchanged: schema, mode, hits (doc_id, title, scope, trust_tier, locator, span_start, span_end, doc_sha256, text), refused, and reason. A refusal or no hits means there is no evidence; do not guess."
    )]
    async fn kb_search(&self, Parameters(args): Parameters<KbSearchArgs>) -> CallToolResult {
        let mode = args.mode.unwrap_or_else(|| "hybrid".to_owned());
        if args.query.is_empty() {
            return invalid_argument("Cloud KB search query must be non-empty.");
        }
        if !matches!(mode.as_str(), "hybrid" | "text" | "semantic") {
            return invalid_argument("Cloud KB search mode must be hybrid, text, or semantic.");
        }
        let query = args.query;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.search(token, &query, &mode),
        )
        .await
    }

    #[tool(
        description = "List the personal Cloud KB document summaries. Returns the Cloud KB document-list response JSON unchanged: schema, documents (summaries), and next_offset. Optional offset and limit page through the list. Use returned doc_id values with kb_get_document."
    )]
    async fn kb_list_documents(
        &self,
        Parameters(args): Parameters<KbListDocumentsArgs>,
    ) -> CallToolResult {
        if let Err(error) = super::app::validate_limit(args.limit) {
            return invalid_argument(&error.message);
        }
        let offset = args.offset;
        let limit = args.limit;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.list_documents(token, offset, limit),
        )
        .await
    }

    #[tool(
        description = "Read one personal Cloud KB document by doc_id. Returns the Cloud KB document response JSON unchanged: schema, doc_id, metadata, and markdown. This tool never modifies the document. Use kb_list_documents or kb_search first to get a valid doc_id."
    )]
    async fn kb_get_document(
        &self,
        Parameters(args): Parameters<KbGetDocumentArgs>,
    ) -> CallToolResult {
        if !super::api::is_doc_id(&args.doc_id) {
            return invalid_argument("Cloud KB document IDs must match doc_<uuid>. Call kb_list_documents to get a valid doc_id.");
        }
        let doc_id = args.doc_id;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.get_document(token, &doc_id),
        )
        .await
    }

    #[tool(
        description = "Create one personal Cloud KB document from a title and Markdown. Returns the saved Cloud KB document response JSON unchanged: schema, doc_id, title, sha256, byte_length, revision, scope, trust_tier, timestamps, and markdown. The document ID is derived from the title and Markdown, so repeating the same call returns the same document. This tool never updates or deletes documents. If it returns DOCUMENT_REVISION_MISMATCH, do not overwrite or retry with changed content; report the conflict to the user."
    )]
    async fn kb_create_document(
        &self,
        Parameters(args): Parameters<KbCreateDocumentArgs>,
    ) -> CallToolResult {
        if let Err(error) = super::app::validate_create_fields(&args.title, &args.markdown) {
            return invalid_argument(&error.message);
        }
        let title = args.title;
        let markdown = args.markdown;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| {
                super::app::create_document_with(api, token, &title, &markdown)
                    .map(|created| created.document)
            },
        )
        .await
    }

    #[tool(
        description = "Read the personal Cloud billing overview. Returns the Cloud API response JSON unchanged: schema, plan, usage, payment_method, credits, and invoices. This tool is read-only and never creates, changes, or deletes payment, credit, or invoice records."
    )]
    async fn billing_overview(
        &self,
        Parameters(_args): Parameters<BillingOverviewArgs>,
    ) -> CallToolResult {
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.get_billing_overview(token),
        )
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AppMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(APP_INSTRUCTIONS)
    }
}

fn api_result(result: Result<Result<Value, CloudError>, tokio::task::JoinError>) -> CallToolResult {
    match result {
        Ok(Ok(value)) => CallToolResult::structured(value),
        Ok(Err(error)) => cloud_error(error),
        Err(error) => CallToolResult::structured_error(json!({
            "ok": false,
            "code": "CLOUD_MCP_WORKER_FAILED",
            "error": error.to_string(),
        })),
    }
}

fn cloud_error(error: CloudError) -> CallToolResult {
    let mut body = json!({
        "ok": false,
        "code": error.code,
        "error": error.message,
    });
    if let Some(status) = error.http_status {
        body["http_status"] = json!(status);
    }
    CallToolResult::structured_error(body)
}

fn invalid_argument(message: &str) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "ok": false,
        "code": "INVALID_ARGUMENT",
        "error": message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::auth::{test_account, test_tokens, MemoryCredentialStore};
    use crate::cloud::test_support::{query_fields, TestReply, TestServer};
    use rmcp::handler::server::wrapper::Parameters;
    use serde_json::json;

    fn discovery_metadata(origin: &str) -> Value {
        json!({
            "issuer": origin,
            "device_authorization_endpoint": format!("{origin}/oauth/device_authorization"),
            "token_endpoint": format!("{origin}/oauth/token"),
            "revocation_endpoint": format!("{origin}/oauth/revoke"),
            "grant_types_supported": [
                "authorization_code",
                "urn:ietf:params:oauth:grant-type:device_code",
                "refresh_token",
            ],
        })
    }

    fn valid_doc_id() -> String {
        super::super::sync::doc_id_for_record("nte_fixture")
    }

    fn fixture() -> (CloudAccountV1, Arc<MemoryCredentialStore>) {
        let server = TestServer::start(vec![]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        credentials
            .save(
                &account.api_origin,
                &test_tokens(
                    &account,
                    "fixture-access-token",
                    u64::MAX - 1,
                    Some("refresh"),
                ),
            )
            .expect("seed memory credential");
        let _ = server.finish();
        (account, credentials)
    }

    #[test]
    fn tool_router_exposes_only_three_read_only_tools_and_read_only_instructions() {
        let (account, credentials) = fixture();
        let api = CloudApi::new(&account.api_origin).expect("API client");
        let mcp = CloudMcp::new(account, api, credentials);
        let router = CloudMcp::tool_router();
        let mut names: Vec<String> = router
            .list_all()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(names, ["kb_get_document", "kb_list_documents", "kb_search"]);
        let info = ServerHandler::get_info(&mcp);
        let instructions = info.instructions.unwrap_or_default();
        assert!(instructions.contains("read-only"));
        assert!(instructions.contains("personal"));
        assert!(instructions.contains("no evidence"));
        assert!(instructions.contains("doc_sha256"));
        assert!(instructions.contains("do not guess"));
        assert!(instructions.contains("noesora cloud connect"));
        assert!(instructions.contains("kb_list_documents"));
        for tool in router.list_all() {
            assert!(
                !tool.name.contains("write") && !tool.name.contains("delete"),
                "unexpected mutation tool {}",
                tool.name
            );
        }
    }

    #[test]
    fn kb_search_calls_live_api_returns_exact_response_json_and_defaults_to_hybrid() {
        let response = json!({
            "schema": "noesora.cloud-kb.search/v1",
            "mode": "hybrid",
            "hits": [{
                "doc_id": valid_doc_id(),
                "title": "Fixture document",
                "scope": "personal",
                "trust_tier": "personal-unattested",
                "locator": "paragraph:1",
                "span_start": 0,
                "span_end": 6,
                "doc_sha256": format!("sha256:{}", "a".repeat(64)),
                "text": "needle",
            }],
            "refused": false,
            "reason": null,
        });
        let server = TestServer::start(vec![TestReply::json(response.clone())]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        credentials
            .save(
                &account.api_origin,
                &test_tokens(
                    &account,
                    "fixture-access-token",
                    u64::MAX - 1,
                    Some("refresh"),
                ),
            )
            .expect("seed memory credential");
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = CloudMcp::new(account, api, credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let result = runtime.block_on(mcp.kb_search(Parameters(KbSearchArgs {
            query: "needle query".to_owned(),
            mode: None,
        })));
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.structured_content, Some(response));
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        let (path, query) = requests[0]
            .path
            .split_once('?')
            .expect("search query string");
        assert_eq!(path, "/v1/me/kb/search");
        let query = query_fields(&format!("?{query}"));
        assert_eq!(query["q"], "needle query");
        assert_eq!(query["mode"], "hybrid");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }

    #[test]
    fn kb_list_documents_and_kb_get_document_return_exact_response_json() {
        let doc_id = valid_doc_id();
        let list_response = json!({
            "schema": "noesora.cloud-kb.document-list/v1",
            "documents": [{
                "doc_id": doc_id,
                "title": "Fixture document",
                "sha256": format!("sha256:{}", "b".repeat(64)),
                "byte_length": 42,
                "revision": 1,
                "scope": "personal",
                "trust_tier": "personal-unattested",
                "created_at": "2026-12-17T00:00:00.000Z",
                "updated_at": "2026-12-17T00:00:00.000Z",
            }],
            "next_offset": null,
        });
        let get_response = json!({
            "schema": "noesora.cloud-kb.document/v1",
            "doc_id": doc_id,
            "title": "Fixture document",
            "sha256": format!("sha256:{}", "b".repeat(64)),
            "byte_length": 42,
            "revision": 1,
            "scope": "personal",
            "trust_tier": "personal-unattested",
            "created_at": "2026-12-17T00:00:00.000Z",
            "updated_at": "2026-12-17T00:00:00.000Z",
            "markdown": "---\ntitle: Fixture\n---\n\nBody\n",
        });
        let server = TestServer::start(vec![
            TestReply::json(list_response.clone()),
            TestReply::json(get_response.clone()),
        ]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        credentials
            .save(
                &account.api_origin,
                &test_tokens(
                    &account,
                    "fixture-access-token",
                    u64::MAX - 1,
                    Some("refresh"),
                ),
            )
            .expect("seed memory credential");
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = CloudMcp::new(account, api, credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let list = runtime.block_on(mcp.kb_list_documents(Parameters(KbListDocumentsArgs {
            offset: Some(5),
            limit: Some(10),
        })));
        assert_eq!(list.is_error, Some(false));
        assert_eq!(list.structured_content, Some(list_response));
        let get = runtime.block_on(mcp.kb_get_document(Parameters(KbGetDocumentArgs {
            doc_id: doc_id.clone(),
        })));
        assert_eq!(get.is_error, Some(false));
        assert_eq!(get.structured_content, Some(get_response));
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        let (path, query) = requests[0].path.split_once('?').expect("list query string");
        assert_eq!(path, "/v1/me/kb/documents");
        let query = query_fields(&format!("?{query}"));
        assert_eq!(query["offset"], "5");
        assert_eq!(query["limit"], "10");
        assert_eq!(requests[1].path, format!("/v1/me/kb/documents/{doc_id}"));
        assert_eq!(requests[1].method, "GET");
    }

    #[test]
    fn invalid_arguments_return_structured_errors_without_any_network_call() {
        let server = TestServer::start(vec![]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = CloudMcp::new(account, api, credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let bad_mode = runtime.block_on(mcp.kb_search(Parameters(KbSearchArgs {
            query: "needle".to_owned(),
            mode: Some("bogus".to_owned()),
        })));
        assert_eq!(bad_mode.is_error, Some(true));
        assert_eq!(
            bad_mode.structured_content.unwrap()["code"],
            "INVALID_ARGUMENT"
        );
        let empty_query = runtime.block_on(mcp.kb_search(Parameters(KbSearchArgs {
            query: String::new(),
            mode: None,
        })));
        assert_eq!(empty_query.is_error, Some(true));
        let bad_id = runtime.block_on(mcp.kb_get_document(Parameters(KbGetDocumentArgs {
            doc_id: "../not-a-doc".to_owned(),
        })));
        assert_eq!(bad_id.is_error, Some(true));
        let bad_id_body = bad_id.structured_content.expect("bad id body");
        assert_eq!(bad_id_body["code"], "INVALID_ARGUMENT");
        assert!(
            bad_id_body["error"]
                .as_str()
                .is_some_and(|message| message.contains("kb_list_documents")),
            "{bad_id_body}"
        );
        let bad_limit = runtime.block_on(mcp.kb_list_documents(Parameters(KbListDocumentsArgs {
            offset: None,
            limit: Some(0),
        })));
        assert_eq!(bad_limit.is_error, Some(true));
        assert!(server.finish().is_empty());
    }

    #[test]
    fn tool_call_auto_refreshes_near_expiry_token_and_uses_updated_token() {
        let search_response = json!({
            "schema": "noesora.cloud-kb.search/v1",
            "mode": "text",
            "hits": [],
            "refused": true,
            "reason": "no_evidence",
        });
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(discovery_metadata(origin)),
                TestReply::json(json!({
                    "access_token": "refreshed-access",
                    "refresh_token": "replacement-refresh",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                })),
                TestReply::json(search_response.clone()),
            ]
        });
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        credentials
            .save(
                &account.api_origin,
                &test_tokens(&account, "expired-access", 1, Some("old-refresh")),
            )
            .expect("seed expired memory credential");
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = CloudMcp::new(
            account.clone(),
            api,
            Arc::clone(&credentials) as Arc<dyn CredentialStore>,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let result = runtime.block_on(mcp.kb_search(Parameters(KbSearchArgs {
            query: "fresh".to_owned(),
            mode: Some("text".to_owned()),
        })));
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.structured_content, Some(search_response));
        let updated = credentials
            .load(&account.api_origin)
            .expect("load updated credential")
            .expect("credential present");
        assert_eq!(updated.access_token, "refreshed-access");
        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].path, "/.well-known/openid-configuration");
        assert_eq!(requests[1].path, "/oauth/token");
        assert_eq!(requests[2].path, "/v1/me/kb/search?q=fresh&mode=text");
        assert_eq!(
            requests[2].headers.get("authorization").map(String::as_str),
            Some("Bearer refreshed-access")
        );
    }

    #[test]
    fn app_tool_router_exposes_read_and_create_tools_with_bounded_instructions() {
        let (account, credentials) = fixture();
        let api = CloudApi::new(&account.api_origin).expect("API client");
        let mcp = AppMcp::new(account, api, credentials);
        let router = AppMcp::tool_router();
        let mut names: Vec<String> = router
            .list_all()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "billing_overview",
                "kb_create_document",
                "kb_get_document",
                "kb_list_documents",
                "kb_search"
            ]
        );
        let info = ServerHandler::get_info(&mcp);
        let instructions = info.instructions.unwrap_or_default();
        assert!(instructions.contains("never updates or deletes"));
        assert!(instructions.contains("billing_overview"));
        assert!(instructions.contains("never changes payment, credit, or invoice records"));
        assert!(instructions.contains("personal"));
        assert!(instructions.contains("doc_sha256"));
        assert!(instructions.contains("noesora cloud connect"));
        assert!(instructions.contains("kb_list_documents"));
        assert!(instructions.contains("DOCUMENT_REVISION_MISMATCH"));
        for tool in router.list_all() {
            assert!(
                !tool.name.contains("delete") && !tool.name.contains("update"),
                "unexpected mutation tool {}",
                tool.name
            );
        }
    }

    #[test]
    fn app_kb_create_document_sends_exact_write_and_repeats_unchanged() {
        let title = "MCP create note";
        let markdown = "# MCP create note\n\nCreated through the app MCP.\n";
        let doc_id = super::super::app_doc_id(title, markdown);
        let saved = json!({
            "schema": "noesora.cloud-kb.document/v1",
            "doc_id": doc_id,
            "title": title,
            "sha256": format!("sha256:{}", "d".repeat(64)),
            "byte_length": markdown.len(),
            "revision": 1,
            "scope": "personal",
            "trust_tier": "personal-unattested",
            "created_at": "2026-12-21T00:00:00.000Z",
            "updated_at": "2026-12-21T00:00:00.000Z",
            "markdown": markdown,
        });
        let server = TestServer::start(vec![
            TestReply::status_json(201, saved.clone()),
            TestReply::status_json(200, saved.clone()),
        ]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        credentials
            .save(
                &account.api_origin,
                &test_tokens(
                    &account,
                    "fixture-access-token",
                    u64::MAX - 1,
                    Some("refresh"),
                ),
            )
            .expect("seed memory credential");
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = AppMcp::new(account, api, credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let first = runtime.block_on(mcp.kb_create_document(Parameters(KbCreateDocumentArgs {
            title: title.to_owned(),
            markdown: markdown.to_owned(),
        })));
        assert_eq!(first.is_error, Some(false));
        assert_eq!(first.structured_content, Some(saved.clone()));
        let second = runtime.block_on(mcp.kb_create_document(Parameters(KbCreateDocumentArgs {
            title: title.to_owned(),
            markdown: markdown.to_owned(),
        })));
        assert_eq!(second.is_error, Some(false));
        assert_eq!(second.structured_content, Some(saved));
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "PUT");
            assert_eq!(request.path, format!("/v1/me/kb/documents/{doc_id}"));
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-access-token")
            );
            let body: Value = serde_json::from_slice(&request.body).expect("PUT body JSON");
            assert_eq!(
                body,
                json!({
                    "schema": "noesora.cloud-kb.document-write/v1",
                    "title": title,
                    "markdown": markdown,
                })
            );
        }
    }

    #[test]
    fn app_create_rejects_bad_arguments_without_network() {
        let server = TestServer::start(vec![]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = AppMcp::new(account, api, credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let cases = [
            ("  ".to_owned(), "Body".to_owned()),
            ("Title".to_owned(), String::new()),
            ("a".repeat(201), "Body".to_owned()),
            ("Title".to_owned(), "b".repeat(256 * 1024 + 1)),
        ];
        for (title, markdown) in cases {
            let result = runtime.block_on(
                mcp.kb_create_document(Parameters(KbCreateDocumentArgs { title, markdown })),
            );
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                result.structured_content.expect("error body")["code"],
                "INVALID_ARGUMENT"
            );
        }
        let list = runtime.block_on(mcp.kb_list_documents(Parameters(KbListDocumentsArgs {
            offset: None,
            limit: Some(101),
        })));
        assert_eq!(list.is_error, Some(true));
        assert_eq!(
            list.structured_content.expect("error body")["code"],
            "INVALID_ARGUMENT"
        );
        assert!(server.finish().is_empty());
    }

    #[test]
    fn app_billing_overview_calls_get_billing_and_returns_api_json() {
        let response = json!({
            "schema": "noesora.billing-overview/v1",
            "plan": {
                "id": "personal-alpha",
                "name": "Personal Alpha",
                "access": "invite_only",
                "live_billing": false,
            },
            "usage": { "documents": 2, "chunks": 3, "markdown_bytes": 456 },
            "payment_method": null,
            "credits": [],
            "invoices": [],
        });
        let server = TestServer::start(vec![TestReply::json(response.clone())]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        credentials
            .save(
                &account.api_origin,
                &test_tokens(
                    &account,
                    "fixture-access-token",
                    u64::MAX - 1,
                    Some("refresh"),
                ),
            )
            .expect("seed memory credential");
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = AppMcp::new(account, api, credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let result = runtime.block_on(mcp.billing_overview(Parameters(BillingOverviewArgs {})));
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.structured_content, Some(response));
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/me/billing");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }
}
