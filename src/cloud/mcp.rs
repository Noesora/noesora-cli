//! Personal Cloud KB MCP stdio servers: read-only Cloud MCP and read-create app MCP.
//!
//! Stdout is reserved for MCP protocol frames; startup failures and diagnostics go to stderr.

use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noesora_engine::Store;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::api::CloudApi;
use super::auth::{self, CloudAccountV1, CredentialStore, DeviceGrantPurpose, OsCredentialStore};
use super::CloudError;

const CLOUD_INSTRUCTIONS: &str = "Noesora personal Cloud KB. The kb tools are read-only: they search and read only the signed-in user's own personal Cloud knowledge base. The brain tools brain_status and brain_graph are read-only and only describe the signed-in user's own Cloud Brain; brain_graph --project filters the already-fetched nodes client-side. Cite returned doc_id, locator, span, and doc_sha256 for evidence. If search is refused or returns no hits, state that no evidence was found and do not guess. These tools never create, change, or delete Cloud documents. Use kb_list_documents or kb_search to find a valid doc_id before kb_get_document. Sign-in is two steps: call connect, show the user the returned verification link and user code, wait for them to authorize, then call connect_status (optionally with wait_seconds) until it returns status connected; the token is stored in the OS keyring and the kb tools become enabled. If a tool returns CLOUD_LOGIN_REQUIRED, CLOUD_TOKEN_EXPIRED, or a credential error, run that connect flow or tell the user to run `noesora cloud connect`, then retry only after the user confirms. Report typed errors with code, error, and the next action from the message.";
const APP_INSTRUCTIONS: &str = "Noesora personal Cloud KB app control. This server searches, reads, and creates documents only in the signed-in user's own personal Cloud knowledge base. Cite returned doc_id, locator, span, and doc_sha256 for evidence. If search is refused or returns no hits, state that no evidence was found and do not guess. kb_create_document only creates a new document; it never updates or deletes documents. billing_overview reads the plan, usage, credits, and invoices and never changes payment, credit, or invoice records. Use kb_list_documents or kb_search to find a valid doc_id before kb_get_document. If kb_create_document returns DOCUMENT_REVISION_MISMATCH, do not overwrite or retry with changed content; report the conflict to the user. feedback_submit sends feedback, a ticket, or a dispute to the Noesora Cloud team; it requires explicit boolean consent flags consent_share_identity and consent_share_context, and the agent must obtain explicit user consent before setting either to true (both default to false; never share identity or context without explicit user consent). feedback_list is read-only and lists the user's own Cloud feedback tickets. If a tool returns CLOUD_LOGIN_REQUIRED, CLOUD_TOKEN_EXPIRED, or a credential error, stop and tell the user to run `noesora cloud connect`, then retry only after the user confirms. Report typed errors with code, error, and the next action from the message.";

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
    let store: Store = crate::config::open_store().map_err(|err| err.to_string())?;
    let account = auth::load_account(&store).map_err(|err| err.message)?;
    let api = match &account {
        Some(account) => Some(CloudApi::new(&account.api_origin).map_err(|err| err.message)?),
        None => None,
    };
    let service = CloudMcp::new(store, account, api, Arc::new(OsCredentialStore));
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

const MAX_CONNECT_WAIT_SECONDS: u64 = 600;

struct CloudMcpState {
    account: Option<CloudAccountV1>,
    api: Option<CloudApi>,
    pending_connect: Option<auth::DeviceGrantSession>,
}

#[derive(Clone)]
pub(crate) struct CloudMcp {
    store: Store,
    state: Arc<Mutex<CloudMcpState>>,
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
    /// Filter by project.
    #[serde(default)]
    project: Option<String>,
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

#[derive(Deserialize, schemars::JsonSchema)]
struct BrainStatusArgs {}

#[derive(Deserialize, schemars::JsonSchema)]
struct BrainGraphArgs {
    /// Maximum nodes to fetch (1 to 400; server default 200).
    #[serde(default)]
    limit: Option<u16>,
    /// Node kind: session, message, passage, document, or chunk.
    #[serde(default)]
    kind: Option<String>,
    /// Restrict the fetched graph to one session ID.
    #[serde(default)]
    session_id: Option<String>,
    /// Center the graph on one node ID.
    #[serde(default)]
    focus: Option<String>,
    /// Include semantic similarity edges (true/false; defaults to the server default).
    #[serde(default)]
    semantic: Option<bool>,
    /// Filter the fetched graph nodes by project client-side after the request.
    #[serde(default)]
    project: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct FeedbackReferenceArgs {
    /// Content hash of the cited record, sha256:<64 lowercase hex>.
    sha256: String,
    /// Zero-based start byte offset of the cited span.
    span_start: u64,
    /// Zero-based end byte offset of the cited span.
    span_end: u64,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct FeedbackSubmitArgs {
    /// Feedback kind: feedback, ticket, or dispute.
    kind: String,
    /// Feedback category, at most 64 UTF-16 code units.
    category: String,
    /// One-line feedback summary, at most 200 UTF-16 code units.
    summary: String,
    /// Feedback details, at most 8192 UTF-16 code units.
    details: String,
    /// Explicit user consent to share the Cloud account identity. Must be obtained from the user before setting true.
    consent_share_identity: bool,
    /// Explicit user consent to share details and any cited reference. Must be obtained from the user before setting true.
    consent_share_context: bool,
    /// Optional cited record reference used by disputes.
    #[serde(default)]
    reference: Option<FeedbackReferenceArgs>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct FeedbackListArgs {}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConnectArgs {}

#[derive(Deserialize, schemars::JsonSchema)]
struct ConnectStatusArgs {
    /// Seconds to keep polling within this call before returning authorization_pending. 0 (default) checks once. Maximum 600.
    #[serde(default)]
    wait_seconds: Option<u64>,
}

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
        store: Store,
        account: Option<CloudAccountV1>,
        api: Option<CloudApi>,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        Self {
            store,
            state: Arc::new(Mutex::new(CloudMcpState {
                account,
                api,
                pending_connect: None,
            })),
            credentials,
            tool_router: Self::tool_router(),
        }
    }

    fn connected(&self) -> Result<(CloudAccountV1, CloudApi), CallToolResult> {
        let state = self.state.lock().expect("cloud MCP state lock");
        match (state.account.clone(), state.api.clone()) {
            (Some(account), Some(api)) => Ok((account, api)),
            _ => Err(cloud_error(not_connected())),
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
        let (account, api) = match self.connected() {
            Ok(pair) => pair,
            Err(result) => return result,
        };
        api_call(account, api, self.credentials.clone(), move |api, token| {
            api.search(token, &query, &mode)
        })
        .await
    }

    #[tool(
        description = "List the personal Cloud KB document summaries. Returns the Cloud KB document-list response JSON unchanged: schema, documents (summaries), total, and next_offset. Optional offset and limit page through the list, and the optional project parameter filters documents by project. Use returned doc_id values with kb_get_document."
    )]
    async fn kb_list_documents(
        &self,
        Parameters(args): Parameters<KbListDocumentsArgs>,
    ) -> CallToolResult {
        if args.limit == Some(0) {
            return invalid_argument("Cloud KB document limit must be positive.");
        }
        if let Err(error) = super::app::validate_project(args.project.as_deref()) {
            return invalid_argument(&error.message);
        }
        let offset = args.offset;
        let limit = args.limit;
        let project = args.project;
        let (account, api) = match self.connected() {
            Ok(pair) => pair,
            Err(result) => return result,
        };
        api_call(account, api, self.credentials.clone(), move |api, token| {
            api.list_documents(token, offset, limit, project.as_deref())
        })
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
        let (account, api) = match self.connected() {
            Ok(pair) => pair,
            Err(result) => return result,
        };
        api_call(account, api, self.credentials.clone(), move |api, token| {
            api.get_document(token, &doc_id)
        })
        .await
    }

    #[tool(
        description = "Read the personal Cloud Brain status. Returns the Cloud API response JSON unchanged: schema, counts (sessions, messages, passages, documents, chunks), edge_count, last_synced_at, and vector_index. This tool is read-only and never syncs or changes the brain."
    )]
    async fn brain_status(&self, Parameters(_args): Parameters<BrainStatusArgs>) -> CallToolResult {
        let (account, api) = match self.connected() {
            Ok(pair) => pair,
            Err(result) => return result,
        };
        api_call(account, api, self.credentials.clone(), move |api, token| {
            api.get_brain_status(token)
        })
        .await
    }

    #[tool(
        description = "Read the personal Cloud Brain graph. Returns the Cloud API response JSON unchanged: schema, nodes (node_id, kind, title, excerpt, project, degree, metadata), edges, counts, total_nodes, truncated, semantic_edges, and last_synced_at. Optional filters: limit (1-400), kind (session, message, passage, document, chunk), session_id, focus, and semantic (true/false). The project parameter filters the already-fetched nodes client-side after the request and is not sent to the server. This tool is read-only and never syncs or changes the brain."
    )]
    async fn brain_graph(&self, Parameters(args): Parameters<BrainGraphArgs>) -> CallToolResult {
        let query = super::api::BrainGraphQuery {
            limit: args.limit,
            kind: args.kind,
            session_id: args.session_id,
            focus: args.focus,
            semantic: args.semantic,
        };
        if let Err(error) = super::brain::validate_graph_query(&query) {
            return invalid_argument(&error.message);
        }
        if let Err(error) = super::brain::validate_project(args.project.as_deref()) {
            return invalid_argument(&error.message);
        }
        let project = args.project;
        let (account, api) = match self.connected() {
            Ok(pair) => pair,
            Err(result) => return result,
        };
        api_call(account, api, self.credentials.clone(), move |api, token| {
            super::brain::fetch_graph(api, token, &query, project.as_deref())
        })
        .await
    }

    #[tool(
        description = "Start signing in to the user's personal Noesora Cloud (step 1 of 2, OAuth device grant). Returns verification_uri, verification_uri_complete, user_code, interval, and expires_in. Show the verification link and user code to the user exactly as returned and ask them to open the link and authorize; never invent a code or claim authorization happened. Then call connect_status (step 2) to finish. The device code stays in CLI process memory and is never returned."
    )]
    async fn connect(&self, Parameters(_args): Parameters<ConnectArgs>) -> CallToolResult {
        let store = self.store.clone();
        let credentials = Arc::clone(&self.credentials);
        let state = Arc::clone(&self.state);
        let result = tokio::task::spawn_blocking(move || -> Result<(String, Value), CloudError> {
            let origin = auth::selected_origin(None);
            let session = auth::begin_device_grant(
                &store,
                &origin,
                credentials.as_ref(),
                DeviceGrantPurpose::ReadOnlyMcp,
            )?;
            let info = session.info();
            let mut text = session.instructions();
            text.push_str("\nAfter the user authorizes, call connect_status to finish sign-in.");
            let payload = json!({
                "ok": true,
                "status": "authorization_required",
                "verification_uri": info.verification_uri,
                "verification_uri_complete": info.verification_uri_complete,
                "user_code": info.user_code,
                "interval": info.interval,
                "expires_in": info.expires_in,
                "message": "Show the verification link and user code to the user, wait for authorization, then call connect_status.",
            });
            state
                .lock()
                .expect("cloud MCP state lock")
                .pending_connect = Some(session);
            Ok((text, payload))
        })
        .await;
        text_result(result)
    }

    #[tool(
        description = "Finish the device sign-in started by connect (step 2 of 2). Exchanges the device code until the user authorizes or this call's wait_seconds budget runs out (0 = single check, maximum 600). Returns status authorization_pending with retry_after_seconds while waiting; call again after the user opens the verification link. On success it stores the token in the OS keyring, saves the account, and returns status connected, which enables kb_search, kb_list_documents, and kb_get_document. OAUTH_ACCESS_DENIED or OAUTH_DEVICE_EXPIRED ends the grant; start a new one with connect."
    )]
    async fn connect_status(
        &self,
        Parameters(args): Parameters<ConnectStatusArgs>,
    ) -> CallToolResult {
        let wait_seconds = args.wait_seconds.unwrap_or(0).min(MAX_CONNECT_WAIT_SECONDS);
        let store = self.store.clone();
        let credentials = Arc::clone(&self.credentials);
        let state = Arc::clone(&self.state);
        let result = tokio::task::spawn_blocking(move || -> Result<(String, Value), CloudError> {
            {
                let locked = state.lock().expect("cloud MCP state lock");
                if let Some(account) = locked.account.as_ref() {
                    return Ok(connected_result(account));
                }
            }
            let mut session = state
                .lock()
                .expect("cloud MCP state lock")
                .pending_connect
                .take()
                .ok_or_else(no_sign_in_progress)?;
            match auth::poll_device_grant(
                &mut session,
                &store,
                credentials.as_ref(),
                Duration::from_secs(wait_seconds),
                std::thread::sleep,
                Instant::now,
            ) {
                Ok(auth::DeviceGrantPoll::Complete { account }) => {
                    let api = CloudApi::new(&account.api_origin)?;
                    let mut locked = state.lock().expect("cloud MCP state lock");
                    locked.account = Some(account.clone());
                    locked.api = Some(api);
                    locked.pending_connect = None;
                    Ok(connected_result(&account))
                }
                Ok(auth::DeviceGrantPoll::Pending {
                    retry_after_seconds,
                }) => {
                    restore_pending_connect(&state, session);
                    Ok((
                        format!(
                            "Waiting for the user to authorize. Call connect_status again in about {retry_after_seconds}s."
                        ),
                        json!({
                            "ok": true,
                            "status": "authorization_pending",
                            "retry_after_seconds": retry_after_seconds,
                        }),
                    ))
                }
                Err(error) => {
                    if error.code == "CLOUD_OFFLINE" {
                        // A network blip must not consume the pending grant.
                        restore_pending_connect(&state, session);
                    }
                    Err(error)
                }
            }
        })
        .await;
        text_result(result)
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
        description = "List the personal Cloud KB document summaries. Returns the Cloud KB document-list response JSON unchanged: schema, documents (summaries), total, and next_offset. Optional offset and limit page through the list, and the optional project parameter filters documents by project. Use returned doc_id values with kb_get_document."
    )]
    async fn kb_list_documents(
        &self,
        Parameters(args): Parameters<KbListDocumentsArgs>,
    ) -> CallToolResult {
        if let Err(error) = super::app::validate_limit(args.limit) {
            return invalid_argument(&error.message);
        }
        if let Err(error) = super::app::validate_project(args.project.as_deref()) {
            return invalid_argument(&error.message);
        }
        let offset = args.offset;
        let limit = args.limit;
        let project = args.project;
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.list_documents(token, offset, limit, project.as_deref()),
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
        description = "Read the personal Cloud billing overview. Returns the Cloud API response JSON unchanged: schema, plan, usage, payment_method, credits, and invoices. The usage fields include used_bytes and limit_bytes (limit_bytes may be null for unlimited). If used_bytes >= limit_bytes, Cloud storage is full and writes are blocked with 402 STORAGE_LIMIT_EXCEEDED; tell the user to upgrade at https://app.noesora.xyz/settings — Personal $4.99/mo (500 MB), Pro $20/mo (2 GB, most popular), or Premium $50/mo (5 GB). This tool is read-only and never creates, changes, or deletes payment, credit, or invoice records."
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

    #[tool(
        description = "Submit feedback, a ticket, or a dispute to the Noesora Cloud team. Requires kind (feedback, ticket, or dispute), category, summary, details, and explicit boolean consent flags consent_share_identity and consent_share_context. Consent rule: the agent MUST obtain explicit user consent before setting consent_share_identity or consent_share_context to true; both default to false and sharing identity or context without explicit user consent is forbidden. Optional reference (sha256, span_start, span_end) cites a record for disputes. Returns the Cloud API response JSON unchanged: schema, ticket_number, status, created_at."
    )]
    async fn feedback_submit(
        &self,
        Parameters(args): Parameters<FeedbackSubmitArgs>,
    ) -> CallToolResult {
        let reference = args
            .reference
            .map(|reference| super::feedback::FeedbackReference {
                sha256: reference.sha256,
                span_start: reference.span_start,
                span_end: reference.span_end,
            });
        let request = match super::feedback::validate_submit(super::feedback::SubmitFields {
            kind: &args.kind,
            category: &args.category,
            summary: &args.summary,
            details: &args.details,
            consent_share_identity: args.consent_share_identity,
            consent_share_context: args.consent_share_context,
            reference,
        }) {
            Ok(request) => request,
            Err(error) => return invalid_argument(&error.message),
        };
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.submit_feedback(token, &request),
        )
        .await
    }

    #[tool(
        description = "List your own Cloud feedback tickets. Returns the Cloud API response JSON unchanged: schema and tickets (ticket_number, kind, category, summary, status, created_at). This tool is read-only."
    )]
    async fn feedback_list(
        &self,
        Parameters(_args): Parameters<FeedbackListArgs>,
    ) -> CallToolResult {
        api_call(
            self.account.clone(),
            self.api.clone(),
            self.credentials.clone(),
            move |api, token| api.list_tickets(token),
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

fn not_connected() -> CloudError {
    CloudError::new(
        "CLOUD_LOGIN_REQUIRED",
        "Cloud is not connected. Call the connect tool, show the user the verification link and user code, then call connect_status until it reports connected.",
    )
}

fn no_sign_in_progress() -> CloudError {
    CloudError::new(
        "CLOUD_LOGIN_REQUIRED",
        "No Cloud sign-in is in progress. Call the connect tool first.",
    )
}

fn restore_pending_connect(state: &Arc<Mutex<CloudMcpState>>, session: auth::DeviceGrantSession) {
    let mut locked = state.lock().expect("cloud MCP state lock");
    if locked.pending_connect.is_none() {
        locked.pending_connect = Some(session);
    }
}

fn connected_result(account: &CloudAccountV1) -> (String, Value) {
    (
        format!("Connected to Noesora Cloud at {}.", account.api_origin),
        json!({
            "ok": true,
            "status": "connected",
            "api_origin": account.api_origin,
            "issuer": account.issuer,
            "client_id": account.client_id,
            "message": "Cloud connected. kb_search, kb_list_documents, kb_get_document, brain_status, and brain_graph are now enabled.",
        }),
    )
}

fn text_result(
    result: Result<Result<(String, Value), CloudError>, tokio::task::JoinError>,
) -> CallToolResult {
    match result {
        Ok(Ok((text, payload))) => {
            let mut call = CallToolResult::success(vec![ContentBlock::text(text)]);
            call.structured_content = Some(payload);
            call
        }
        Ok(Err(error)) => cloud_error(error),
        Err(error) => CallToolResult::structured_error(json!({
            "ok": false,
            "code": "CLOUD_MCP_WORKER_FAILED",
            "error": error.to_string(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::auth::{test_account, test_tokens, MemoryCredentialStore};
    use crate::cloud::test_support::{form_fields, query_fields, TempStore, TestReply, TestServer};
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

    fn auth_metadata(origin: &str) -> Value {
        json!({
            "schema": "noesora.auth-metadata/v1",
            "issuer": origin,
            "client_id": "fixture-public-client",
            "api_origin": origin,
            "required_scopes": ["user:org:read"],
        })
    }

    fn device_reply(origin: &str, interval: u64, expires_in: u64) -> Value {
        json!({
            "device_code": "private-device-code",
            "user_code": "ABCD-EFGH",
            "verification_uri": format!("{origin}/device"),
            "verification_uri_complete": format!("{origin}/device?user_code=ABCD-EFGH"),
            "expires_in": expires_in,
            "interval": interval,
        })
    }

    fn token_reply() -> Value {
        json!({
            "access_token": "fixture-access-token",
            "refresh_token": "fixture-refresh-token",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_expires_in": 7200,
        })
    }

    fn first_text(result: &CallToolResult) -> String {
        result
            .content
            .first()
            .expect("text content")
            .as_text()
            .expect("text block")
            .text
            .to_string()
    }

    fn valid_doc_id() -> String {
        super::super::sync::doc_id_for_record("nte_fixture")
    }

    fn fixture() -> (TempStore, CloudAccountV1, Arc<MemoryCredentialStore>) {
        let temp = TempStore::new();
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
        (temp, account, credentials)
    }

    #[test]
    fn tool_router_exposes_read_only_tools_plus_two_step_connect() {
        let (temp, account, credentials) = fixture();
        let api = CloudApi::new(&account.api_origin).expect("API client");
        let mcp = CloudMcp::new(temp.store.clone(), Some(account), Some(api), credentials);
        let router = CloudMcp::tool_router();
        let mut names: Vec<String> = router
            .list_all()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "brain_graph",
                "brain_status",
                "connect",
                "connect_status",
                "kb_get_document",
                "kb_list_documents",
                "kb_search"
            ]
        );
        let info = ServerHandler::get_info(&mcp);
        let instructions = info.instructions.unwrap_or_default();
        assert!(instructions.contains("read-only"));
        assert!(instructions.contains("personal"));
        assert!(instructions.contains("no evidence"));
        assert!(instructions.contains("doc_sha256"));
        assert!(instructions.contains("do not guess"));
        assert!(instructions.contains("noesora cloud connect"));
        assert!(instructions.contains("kb_list_documents"));
        assert!(instructions.contains("connect_status"));
        assert!(instructions.contains("verification link"));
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
        let temp = TempStore::new();
        let mcp = CloudMcp::new(temp.store.clone(), Some(account), Some(api), credentials);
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
        let temp = TempStore::new();
        let mcp = CloudMcp::new(temp.store.clone(), Some(account), Some(api), credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let list = runtime.block_on(mcp.kb_list_documents(Parameters(KbListDocumentsArgs {
            offset: Some(5),
            limit: Some(10),
            project: Some("demo".to_owned()),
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
        assert_eq!(query["project"], "demo");
        assert_eq!(requests[1].path, format!("/v1/me/kb/documents/{doc_id}"));
        assert_eq!(requests[1].method, "GET");
    }

    #[test]
    fn brain_tools_read_live_api_and_filter_graph_project_client_side() {
        let status_response = json!({
            "schema": "noesora.brain.status/v1",
            "counts": {
                "sessions": 1,
                "messages": 2,
                "passages": 3,
                "documents": 0,
                "chunks": 0,
            },
            "edge_count": 4,
            "last_synced_at": null,
            "vector_index": "unavailable",
        });
        let graph_response = json!({
            "schema": "noesora.brain.graph/v1",
            "nodes": [
                {"node_id": "session:s1", "kind": "session", "project": "alpha"},
                {"node_id": "session:s2", "kind": "session", "project": "beta"},
            ],
            "edges": [],
            "counts": {
                "sessions": 2,
                "messages": 0,
                "passages": 0,
                "documents": 0,
                "chunks": 0,
            },
            "total_nodes": 2,
            "truncated": false,
            "semantic_edges": "disabled",
            "last_synced_at": null,
        });
        let server = TestServer::start(vec![
            TestReply::json(status_response.clone()),
            TestReply::json(graph_response.clone()),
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
        let temp = TempStore::new();
        let mcp = CloudMcp::new(temp.store.clone(), Some(account), Some(api), credentials);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let status = runtime.block_on(mcp.brain_status(Parameters(BrainStatusArgs {})));
        assert_eq!(status.is_error, Some(false));
        assert_eq!(status.structured_content, Some(status_response));
        let graph = runtime.block_on(mcp.brain_graph(Parameters(BrainGraphArgs {
            limit: Some(40),
            kind: Some("session".to_owned()),
            session_id: Some("s 1".to_owned()),
            focus: Some("session:s1".to_owned()),
            semantic: Some(false),
            project: Some("alpha".to_owned()),
        })));
        assert_eq!(graph.is_error, Some(false));
        let graph_body = graph.structured_content.expect("graph structured body");
        assert_eq!(graph_body["schema"], "noesora.brain.graph/v1");
        assert_eq!(graph_body["nodes"].as_array().expect("nodes").len(), 1);
        assert_eq!(graph_body["nodes"][0]["node_id"], "session:s1");
        assert_eq!(graph_body["total_nodes"], 1);
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/v1/me/brain/status");
        let (path, query) = requests[1]
            .path
            .split_once('?')
            .expect("brain graph query string");
        assert_eq!(path, "/v1/me/brain/graph");
        let query = query_fields(&format!("?{query}"));
        assert_eq!(query["limit"], "40");
        assert_eq!(query["kind"], "session");
        assert_eq!(query["session_id"], "s 1");
        assert_eq!(query["focus"], "session:s1");
        assert_eq!(query["semantic"], "false");
        assert!(!query.contains_key("project"));
        for request in &requests {
            assert_eq!(request.method, "GET");
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer fixture-access-token")
            );
        }
    }

    #[test]
    fn invalid_arguments_return_structured_errors_without_any_network_call() {
        let server = TestServer::start(vec![]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        let api = CloudApi::new(&server.origin).expect("API client");
        let temp = TempStore::new();
        let mcp = CloudMcp::new(temp.store.clone(), Some(account), Some(api), credentials);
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
            project: None,
        })));
        assert_eq!(bad_limit.is_error, Some(true));
        let bad_brain_limit = runtime.block_on(mcp.brain_graph(Parameters(BrainGraphArgs {
            limit: Some(401),
            kind: None,
            session_id: None,
            focus: None,
            semantic: None,
            project: None,
        })));
        assert_eq!(bad_brain_limit.is_error, Some(true));
        assert_eq!(
            bad_brain_limit.structured_content.unwrap()["code"],
            "INVALID_ARGUMENT"
        );
        let bad_brain_kind = runtime.block_on(mcp.brain_graph(Parameters(BrainGraphArgs {
            limit: None,
            kind: Some("bogus".to_owned()),
            session_id: None,
            focus: None,
            semantic: None,
            project: None,
        })));
        assert_eq!(bad_brain_kind.is_error, Some(true));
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
        let temp = TempStore::new();
        let mcp = CloudMcp::new(
            temp.store.clone(),
            Some(account.clone()),
            Some(api),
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
        let (_temp, account, credentials) = fixture();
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
                "feedback_list",
                "feedback_submit",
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
        assert!(instructions.contains("consent_share_identity"));
        assert!(instructions.contains("consent_share_context"));
        assert!(instructions.contains("explicit user consent"));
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
            project: None,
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
                "id": "personal-pro",
                "name": "Personal Pro",
                "access": "paid",
                "live_billing": true,
            },
            "usage": {
                "documents": 2,
                "chunks": 3,
                "markdown_bytes": 456,
                "used_bytes": 1024,
                "limit_bytes": 1048576,
            },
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

    fn connect_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    fn unconnected_mcp(temp: &TempStore, credentials: Arc<MemoryCredentialStore>) -> CloudMcp {
        CloudMcp::new(
            temp.store.clone(),
            None,
            None,
            credentials as Arc<dyn CredentialStore>,
        )
    }

    /// Serializes tests that mutate the process-wide Cloud origin environment variable.
    static ORIGIN_ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Points the Cloud origin environment variable at a test server and restores it on drop.
    struct OriginEnv {
        _guard: std::sync::MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
    }

    impl OriginEnv {
        fn set(origin: &str) -> Self {
            let guard = ORIGIN_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = std::env::var_os(super::super::API_ORIGIN_ENV);
            std::env::set_var(super::super::API_ORIGIN_ENV, origin);
            Self {
                _guard: guard,
                previous,
            }
        }
    }

    impl Drop for OriginEnv {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(super::super::API_ORIGIN_ENV, value),
                None => std::env::remove_var(super::super::API_ORIGIN_ENV),
            }
        }
    }

    #[test]
    fn connect_tool_schema_has_no_api_origin_and_rejects_api_origin_argument() {
        let router = CloudMcp::tool_router();
        let tools = router.list_all();
        let connect = tools
            .iter()
            .find(|tool| tool.name.as_ref() == "connect")
            .expect("connect tool registered");
        let schema = Value::Object(connect.input_schema.as_ref().clone());
        assert!(
            !schema.to_string().contains("api_origin"),
            "connect schema must not expose api_origin: {schema}"
        );
        // Unknown arguments (such as a caller-supplied api_origin) must fail
        // deserialization before the handler is reached.
        assert!(serde_json::from_value::<ConnectArgs>(json!({
            "api_origin": "https://attacker.example",
        }))
        .is_err());
        assert!(serde_json::from_value::<ConnectArgs>(json!({
            "api_origin": "https://attacker.example",
            "origin": "https://attacker.example",
        }))
        .is_err());
        assert!(serde_json::from_value::<ConnectArgs>(json!({})).is_ok());
    }

    #[test]
    fn connect_returns_verification_link_and_code_and_gates_kb_tools() {
        let temp = TempStore::new();
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(auth_metadata(origin)),
                TestReply::json(discovery_metadata(origin)),
                TestReply::json(device_reply(origin, 5, 60)),
            ]
        });
        let origin = server.origin.clone();
        let _origin_env = OriginEnv::set(&origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        let mcp = unconnected_mcp(&temp, Arc::clone(&credentials));
        let runtime = connect_runtime();

        let gated = runtime.block_on(mcp.kb_search(Parameters(KbSearchArgs {
            query: "needle".to_owned(),
            mode: None,
        })));
        assert_eq!(gated.is_error, Some(true));
        assert_eq!(
            gated.structured_content.expect("gated body")["code"],
            "CLOUD_LOGIN_REQUIRED"
        );

        let result = runtime.block_on(mcp.connect(Parameters(ConnectArgs {})));
        assert_eq!(result.is_error, Some(false));
        let text = first_text(&result);
        let payload = result.structured_content.expect("connect payload");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["status"], "authorization_required");
        assert_eq!(payload["verification_uri"], format!("{origin}/device"));
        assert_eq!(
            payload["verification_uri_complete"],
            format!("{origin}/device?user_code=ABCD-EFGH")
        );
        assert_eq!(payload["user_code"], "ABCD-EFGH");
        assert_eq!(payload["interval"], 5);
        assert_eq!(payload["expires_in"], 60);
        assert!(text.contains(&format!("{origin}/device")), "{text}");
        assert!(text.contains("ABCD-EFGH"), "{text}");
        assert!(text.contains("connect_status"), "{text}");
        assert!(!text.contains("private-device-code"), "{text}");
        assert!(!payload.to_string().contains("private-device-code"));

        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].path, "/v1/auth/metadata");
        assert_eq!(requests[1].path, "/.well-known/openid-configuration");
        assert_eq!(requests[2].path, "/oauth/device_authorization");
        let form = form_fields(&requests[2].body);
        assert_eq!(form["client_id"], "fixture-public-client");
        assert_eq!(form["scope"], "user:org:read offline_access");
        assert_eq!(form["resource"], origin);
    }

    #[test]
    fn connect_requests_only_read_only_scopes_from_metadata() {
        let temp = TempStore::new();
        let server = TestServer::start_with(|origin| {
            let mut metadata = auth_metadata(origin);
            metadata["required_scopes"] = json!([
                "user:org:read",
                "user:kb:write",
                "user:kb:read",
                "user:org:admin",
                "offline_access"
            ]);
            vec![
                TestReply::json(metadata),
                TestReply::json(discovery_metadata(origin)),
                TestReply::json(device_reply(origin, 5, 60)),
            ]
        });
        let _origin_env = OriginEnv::set(&server.origin);
        let mcp = unconnected_mcp(&temp, Arc::new(MemoryCredentialStore::default()));
        let result = connect_runtime().block_on(mcp.connect(Parameters(ConnectArgs {})));
        assert_eq!(result.is_error, Some(false));

        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].path, "/oauth/device_authorization");
        assert_eq!(
            form_fields(&requests[2].body)["scope"],
            "user:org:read offline_access"
        );
    }

    #[test]
    fn connect_status_completes_grant_stores_token_and_enables_kb_tools() {
        let temp = TempStore::new();
        let search_response = json!({
            "schema": "noesora.cloud-kb.search/v1",
            "mode": "hybrid",
            "hits": [],
            "refused": false,
            "reason": null,
        });
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(auth_metadata(origin)),
                TestReply::json(discovery_metadata(origin)),
                TestReply::json(device_reply(origin, 5, 600)),
                TestReply::json(token_reply()),
                TestReply::json(search_response.clone()),
            ]
        });
        let origin = server.origin.clone();
        let _origin_env = OriginEnv::set(&origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        let mcp = unconnected_mcp(&temp, Arc::clone(&credentials));
        let runtime = connect_runtime();

        let started = runtime.block_on(mcp.connect(Parameters(ConnectArgs {})));
        assert_eq!(
            started.structured_content.expect("connect payload")["status"],
            "authorization_required"
        );

        let done = runtime.block_on(mcp.connect_status(Parameters(ConnectStatusArgs {
            wait_seconds: Some(0),
        })));
        assert_eq!(done.is_error, Some(false));
        assert!(first_text(&done).contains("Connected to Noesora Cloud"));
        let payload = done.structured_content.expect("connect_status payload");
        assert_eq!(payload["status"], "connected");
        assert_eq!(payload["api_origin"], origin);

        let stored = credentials
            .load(&origin)
            .expect("load credential")
            .expect("token stored after connect");
        assert_eq!(stored.access_token, "fixture-access-token");
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("fixture-refresh-token")
        );
        let sidecar = std::fs::read_to_string(temp.store.root().join("cloud/account.json"))
            .expect("account sidecar written");
        assert!(sidecar.contains("fixture-public-client"));
        assert!(!sidecar.contains("fixture-access-token"));
        assert!(!sidecar.contains("private-device-code"));

        // Idempotent once connected, without further network calls.
        let again = runtime
            .block_on(mcp.connect_status(Parameters(ConnectStatusArgs { wait_seconds: None })));
        assert_eq!(again.is_error, Some(false));
        assert_eq!(
            again.structured_content.expect("payload")["status"],
            "connected"
        );
        let reconnect = runtime.block_on(mcp.connect(Parameters(ConnectArgs {})));
        assert_eq!(reconnect.is_error, Some(true));
        assert_eq!(
            reconnect.structured_content.expect("payload")["code"],
            "CLOUD_ALREADY_CONNECTED"
        );

        // The kb tools are enabled and use the freshly stored token.
        let search = runtime.block_on(mcp.kb_search(Parameters(KbSearchArgs {
            query: "needle".to_owned(),
            mode: None,
        })));
        assert_eq!(search.is_error, Some(false));
        assert_eq!(search.structured_content, Some(search_response));

        let requests = server.finish();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[3].method, "POST");
        assert_eq!(requests[3].path, "/oauth/token");
        let form = form_fields(&requests[3].body);
        assert_eq!(
            form["grant_type"],
            "urn:ietf:params:oauth:grant-type:device_code"
        );
        assert_eq!(form["device_code"], "private-device-code");
        assert_eq!(form["client_id"], "fixture-public-client");
        assert_eq!(requests[4].path, "/v1/me/kb/search?q=needle&mode=hybrid");
        assert_eq!(
            requests[4].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }

    #[test]
    fn connect_status_reports_pending_then_denial_and_clears_the_grant() {
        let temp = TempStore::new();
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(auth_metadata(origin)),
                TestReply::json(discovery_metadata(origin)),
                TestReply::json(device_reply(origin, 5, 600)),
                TestReply::status_json(400, json!({"error": "authorization_pending"})),
                TestReply::status_json(400, json!({"error": "access_denied"})),
            ]
        });
        let origin = server.origin.clone();
        let _origin_env = OriginEnv::set(&origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        let mcp = unconnected_mcp(&temp, Arc::clone(&credentials));
        let runtime = connect_runtime();

        let started = runtime.block_on(mcp.connect(Parameters(ConnectArgs {})));
        assert_eq!(started.is_error, Some(false));

        let pending = runtime.block_on(mcp.connect_status(Parameters(ConnectStatusArgs {
            wait_seconds: Some(0),
        })));
        assert_eq!(pending.is_error, Some(false));
        let payload = pending.structured_content.expect("pending payload");
        assert_eq!(payload["status"], "authorization_pending");
        assert_eq!(payload["retry_after_seconds"], 5);
        assert!(credentials.load(&origin).expect("load").is_none());

        let denied = runtime.block_on(mcp.connect_status(Parameters(ConnectStatusArgs {
            wait_seconds: Some(0),
        })));
        assert_eq!(denied.is_error, Some(true));
        let body = denied.structured_content.expect("denied body");
        assert_eq!(body["code"], "OAUTH_ACCESS_DENIED");

        // The grant is cleared; a new connect is required.
        let cleared = runtime.block_on(mcp.connect_status(Parameters(ConnectStatusArgs {
            wait_seconds: Some(0),
        })));
        assert_eq!(cleared.is_error, Some(true));
        assert_eq!(
            cleared.structured_content.expect("cleared body")["code"],
            "CLOUD_LOGIN_REQUIRED"
        );

        let requests = server.finish();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[3].path, "/oauth/token");
        assert_eq!(requests[4].path, "/oauth/token");
        assert!(credentials.load(&origin).expect("load").is_none());
    }

    #[test]
    fn app_feedback_submit_and_list_call_feedback_routes() {
        let submit_response = json!({
            "schema": "noesora.feedback-ticket/v1",
            "ticket_number": 11,
            "status": "open",
            "created_at": "2026-12-28T00:00:00.000Z",
        });
        let list_response = json!({
            "schema": "noesora.feedback-ticket-list/v1",
            "tickets": [{
                "ticket_number": 11,
                "kind": "dispute",
                "category": "accuracy",
                "summary": "Wrong citation span",
                "status": "open",
                "created_at": "2026-12-28T00:00:00.000Z",
            }],
        });
        let server = TestServer::start(vec![
            TestReply::status_json(201, submit_response.clone()),
            TestReply::json(list_response.clone()),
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
        let runtime = connect_runtime();

        let sha256 = format!("sha256:{}", "e".repeat(64));
        let submitted = runtime.block_on(mcp.feedback_submit(Parameters(FeedbackSubmitArgs {
            kind: "dispute".to_owned(),
            category: "accuracy".to_owned(),
            summary: "Wrong citation span".to_owned(),
            details: "The span points to the wrong paragraph.".to_owned(),
            consent_share_identity: true,
            consent_share_context: true,
            reference: Some(FeedbackReferenceArgs {
                sha256: sha256.clone(),
                span_start: 0,
                span_end: 5,
            }),
        })));
        assert_eq!(submitted.is_error, Some(false));
        assert_eq!(submitted.structured_content, Some(submit_response));

        let listed = runtime.block_on(mcp.feedback_list(Parameters(FeedbackListArgs {})));
        assert_eq!(listed.is_error, Some(false));
        assert_eq!(listed.structured_content, Some(list_response));

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/v1/me/feedback");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
        let body: Value = serde_json::from_slice(&requests[0].body).expect("feedback body JSON");
        assert_eq!(
            body,
            json!({
                "schema": "noesora.feedback/v1",
                "kind": "dispute",
                "category": "accuracy",
                "summary": "Wrong citation span",
                "details": "The span points to the wrong paragraph.",
                "consent_share_identity": true,
                "consent_share_context": true,
                "reference": {
                    "sha256": sha256,
                    "span_start": 0,
                    "span_end": 5,
                },
            })
        );
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].path, "/v1/me/tickets");
        assert_eq!(
            requests[1].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }

    #[test]
    fn app_feedback_submit_rejects_invalid_arguments_and_requires_explicit_consent() {
        let server = TestServer::start(vec![]);
        let account = test_account(&server.origin);
        let credentials = Arc::new(MemoryCredentialStore::default());
        let api = CloudApi::new(&server.origin).expect("API client");
        let mcp = AppMcp::new(account, api, credentials);
        let runtime = connect_runtime();

        let cases = [
            ("other", "bug", "summary", "details", None),
            ("feedback", "  ", "summary", "details", None),
            ("feedback", "bug", &"s".repeat(201), "details", None),
            ("feedback", "bug", "summary", &"d".repeat(8193), None),
            (
                "dispute",
                "bug",
                "summary",
                "details",
                Some(FeedbackReferenceArgs {
                    sha256: "not-a-digest".to_owned(),
                    span_start: 0,
                    span_end: 1,
                }),
            ),
            (
                "dispute",
                "bug",
                "summary",
                "details",
                Some(FeedbackReferenceArgs {
                    sha256: format!("sha256:{}", "a".repeat(64)),
                    span_start: 5,
                    span_end: 4,
                }),
            ),
        ];
        for (kind, category, summary, details, reference) in cases {
            let result = runtime.block_on(mcp.feedback_submit(Parameters(FeedbackSubmitArgs {
                kind: kind.to_owned(),
                category: category.to_owned(),
                summary: summary.to_owned(),
                details: details.to_owned(),
                consent_share_identity: false,
                consent_share_context: false,
                reference,
            })));
            assert_eq!(result.is_error, Some(true), "{kind} {category}");
            assert_eq!(
                result.structured_content.expect("error body")["code"],
                "INVALID_ARGUMENT"
            );
        }
        assert!(server.finish().is_empty());

        // Omitting either consent boolean must fail deserialization so the
        // handler is never reached and nothing is submitted.
        let missing_consents = json!({
            "kind": "feedback",
            "category": "bug",
            "summary": "summary",
            "details": "details",
        });
        assert!(serde_json::from_value::<FeedbackSubmitArgs>(missing_consents).is_err());
        let missing_context = json!({
            "kind": "feedback",
            "category": "bug",
            "summary": "summary",
            "details": "details",
            "consent_share_identity": false,
        });
        assert!(serde_json::from_value::<FeedbackSubmitArgs>(missing_context).is_err());
        let missing_identity = json!({
            "kind": "feedback",
            "category": "bug",
            "summary": "summary",
            "details": "details",
            "consent_share_context": false,
        });
        assert!(serde_json::from_value::<FeedbackSubmitArgs>(missing_identity).is_err());
        let explicit_false = json!({
            "kind": "feedback",
            "category": "bug",
            "summary": "summary",
            "details": "details",
            "consent_share_identity": false,
            "consent_share_context": false,
        });
        assert!(serde_json::from_value::<FeedbackSubmitArgs>(explicit_false).is_ok());
    }
}
