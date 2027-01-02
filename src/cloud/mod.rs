//! Personal Cloud KB commands and a read-only stdio MCP server.
//!
//! Cloud commands use the network, as can connected doctor and semantic
//! searches with `--cloud-fallback`. Local writes and local MCP stay offline.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Subcommand;
use noesora_engine::Store;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) mod agent;
pub(crate) mod api;
pub(crate) mod app;
pub(crate) mod auth;
pub(crate) mod autosync;
pub(crate) mod brain;
pub(crate) mod brain_state;
pub(crate) mod brain_sync;
pub(crate) mod feedback;
pub(crate) mod local;
mod loopback;
pub(crate) mod mcp;
pub(crate) mod pacing;
pub(crate) mod recovery;
pub(crate) mod sync;
pub(crate) mod sync_lock;
pub(crate) mod task;
pub(crate) mod team;

#[cfg(test)]
mod harness_tests;

pub(crate) const DEFAULT_API_ORIGIN: &str = "https://api.noesora.xyz";
pub(crate) const DEFAULT_APP_ORIGIN: &str = "https://app.noesora.xyz";
pub(crate) const API_ORIGIN_ENV: &str = "NOESORA_CLOUD_API_ORIGIN";
const APP_DOC_ID_DOMAIN: &[u8] = b"noesora.cloud-kb.app-doc-id/v1\0";
const ACCOUNT_FINGERPRINT_DOMAIN: &[u8] = b"noesora.cloud-kb.account-fingerprint/v1\0";

#[derive(Subcommand)]
pub(crate) enum CloudCommand {
    /// Sign in to the personal Cloud KB and run an initial one-way sync if write access is granted.
    Connect {
        /// HTTPS API origin. HTTP is accepted only for an explicit loopback test server.
        #[arg(long, value_name = "URL")]
        api_origin: Option<String>,
    },
    /// Show whether this store is connected to a personal Cloud KB.
    Status,
    /// Sync local notes, handoffs, sessions, messages, and passages to the personal Cloud.
    Sync {
        /// Force a full sync instead of an incremental one.
        #[arg(long)]
        full: bool,
    },
    /// Manage automatic background sync on macOS.
    Autosync {
        #[command(subcommand)]
        action: AutosyncCommand,
    },
    /// Remove the stored Cloud credential and account metadata.
    Logout,
    /// Serve the personal Cloud KB as a read-only MCP stdio server.
    Mcp,
}

#[derive(Subcommand)]
pub(crate) enum AutosyncCommand {
    /// Install and load the macOS LaunchAgent that runs cloud sync every 60 seconds.
    Enable,
    /// Unload and remove the autosync LaunchAgent.
    Disable,
    /// Show autosync state, loaded state, paths, and last log line.
    Status,
}

#[derive(Subcommand)]
pub(crate) enum BrainCommand {
    /// Show Cloud Brain counts, edge count, last sync time, and vector index status.
    Status,
    /// Read the Cloud Brain graph; --project filters the fetched nodes client-side.
    Graph {
        /// Maximum nodes to fetch (1 to 400; server default 200).
        #[arg(long)]
        limit: Option<u16>,
        /// Node kind: session, message, passage, document, or chunk.
        #[arg(long)]
        kind: Option<String>,
        /// Restrict the fetched graph to one session ID.
        #[arg(long = "session-id")]
        session_id: Option<String>,
        /// Center the graph on one node ID.
        #[arg(long)]
        focus: Option<String>,
        /// Include semantic similarity edges (true/false; defaults to the server default).
        #[arg(long, num_args = 0..=1, default_missing_value = "true", value_parser = clap::value_parser!(bool))]
        semantic: Option<bool>,
        /// Filter the fetched graph nodes by project after the request (not a server filter).
        #[arg(long)]
        project: Option<String>,
    },
    /// Read one Cloud Brain node by node_id.
    Node {
        /// Brain node ID from `noesora brain graph`, such as session:s1 or passage:p1.
        node_id: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum TeamCommand {
    /// Show the connected Cloud account and its accessible organizations.
    Status,
    /// Search Team Central for cited evidence in one organization.
    Search {
        /// Search query text.
        query: String,
        /// Organization ID to search; required when the account belongs to more than one organization.
        #[arg(long, value_name = "ORG_ID")]
        org: Option<String>,
        /// hybrid (default), text, or semantic.
        #[arg(long, default_value = "hybrid")]
        mode: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum AppCommand {
    /// Open the personal Cloud app in the default browser.
    Open {
        /// Print the app URL without launching a browser.
        #[arg(long)]
        print: bool,
    },
    /// Show the local Cloud connection state and app origin.
    Status,
    /// List Cloud KB document summaries.
    List {
        /// Zero-based document offset.
        #[arg(long)]
        offset: Option<usize>,
        /// Maximum documents to return (Cloud KB default 20, maximum 100).
        #[arg(long)]
        limit: Option<usize>,
        /// Filter by project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Read one Cloud KB document by doc_id.
    Get {
        /// Cloud KB document ID returned by `app list` or `app search`.
        doc_id: String,
    },
    /// Search Cloud KB notes for cited spans.
    Search {
        /// Search query text.
        query: String,
        /// hybrid (default), text, or semantic.
        #[arg(long, default_value = "hybrid")]
        mode: String,
    },
    /// Create a Markdown note in the personal Cloud KB.
    Create {
        /// One-line note title.
        #[arg(long)]
        title: String,
        /// Read Markdown from a file.
        #[arg(long, value_name = "PATH", conflicts_with_all = ["stdin", "body"])]
        file: Option<PathBuf>,
        /// Read Markdown from standard input.
        #[arg(long, conflicts_with = "body")]
        stdin: bool,
        /// Markdown body passed as arguments; joined with newlines.
        #[arg(value_name = "BODY")]
        body: Vec<String>,
    },
    /// Read the personal Cloud billing overview.
    Billing,
    /// Serve the personal Cloud app as an MCP stdio server with read, create, and billing tools.
    Mcp,
}

#[derive(Subcommand)]
pub(crate) enum FeedbackCommand {
    /// Submit feedback, a ticket, or a dispute to the Noesora Cloud team.
    Submit {
        /// Feedback kind: feedback, ticket, or dispute.
        #[arg(value_enum)]
        kind: feedback::FeedbackKindArg,
        /// Feedback category, at most 64 UTF-16 code units.
        #[arg(long)]
        category: String,
        /// One-line feedback summary, at most 200 UTF-16 code units.
        #[arg(long)]
        summary: String,
        /// Feedback details passed as arguments; joined with newlines.
        #[arg(value_name = "DETAILS")]
        details: Vec<String>,
        /// Feedback details passed with --body; joined with newlines.
        #[arg(long = "body", value_name = "TEXT")]
        body: Vec<String>,
        /// Read feedback details from a file.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Read feedback details from standard input.
        #[arg(long)]
        stdin: bool,
        /// Consent to store your Cloud identity with this submission (default false).
        #[arg(long)]
        consent_share_identity: bool,
        /// Consent to store details and any cited reference with this submission (default false).
        #[arg(long)]
        consent_share_context: bool,
        /// Referenced record sha256:<64 lowercase hex> (disputes).
        #[arg(long, value_name = "SHA256")]
        reference_sha256: Option<String>,
        /// Referenced span start byte offset (requires --reference-sha256 and --span-end).
        #[arg(long, value_name = "BYTE")]
        span_start: Option<u64>,
        /// Referenced span end byte offset (requires --reference-sha256 and --span-start).
        #[arg(long, value_name = "BYTE")]
        span_end: Option<u64>,
    },
    /// List your Cloud feedback tickets.
    List,
}

#[derive(Debug)]
pub(crate) struct CloudError {
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) http_status: Option<u16>,
}

impl CloudError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            http_status: None,
        }
    }

    pub(crate) fn with_http(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    pub(crate) fn json(&self) -> Value {
        let mut value = json!({
            "ok": false,
            "code": self.code,
            "error": self.message,
        });
        if let Some(status) = self.http_status {
            value["http_status"] = json!(status);
        }
        value
    }
}

#[derive(Debug)]
pub(crate) struct CloudOutput {
    pub(crate) payload: Value,
    pub(crate) text: String,
    pub(crate) exit: ExitCode,
    pub(crate) diagnostics: Vec<String>,
}

impl CloudOutput {
    pub(crate) fn success(command: &'static str, payload: Value, text: impl Into<String>) -> Self {
        let mut value = payload;
        if !value.is_object() {
            value = json!({ "result": value });
        }
        if let Some(object) = value.as_object_mut() {
            object.insert("ok".to_owned(), Value::Bool(true));
            object.insert("command".to_owned(), Value::String(command.to_owned()));
        }
        Self {
            payload: value,
            text: text.into(),
            exit: ExitCode::SUCCESS,
            diagnostics: Vec::new(),
        }
    }
}

pub(crate) fn run(command: CloudCommand, json_output: bool) -> ExitCode {
    if let CloudCommand::Mcp = command {
        return mcp::run();
    }
    let store = match crate::config::open_store() {
        Ok(store) => store,
        Err(err) => {
            return emit_error(
                json_output,
                CloudError::new("CLOUD_LOCAL_STORE", err.to_string()),
            )
        }
    };
    let result = match command {
        CloudCommand::Connect { api_origin } => auth::connect(&store, api_origin.as_deref()),
        CloudCommand::Status => auth::status(&store),
        CloudCommand::Sync { full } => sync::sync(&store, json_output, full),
        CloudCommand::Autosync { action } => match action {
            AutosyncCommand::Enable => autosync::enable(&store),
            AutosyncCommand::Disable => autosync::disable(&store),
            AutosyncCommand::Status => autosync::status(&store),
        },
        CloudCommand::Logout => auth::logout(&store),
        CloudCommand::Mcp => unreachable!("handled above"),
    };
    match result {
        Ok(output) => emit_output(json_output, output),
        Err(err) => emit_error(json_output, err),
    }
}

pub(crate) fn run_brain(command: BrainCommand, json_output: bool) -> ExitCode {
    let store = match crate::config::open_store() {
        Ok(store) => store,
        Err(err) => {
            return emit_error(
                json_output,
                CloudError::new("CLOUD_LOCAL_STORE", err.to_string()),
            )
        }
    };
    let result = match command {
        BrainCommand::Status => brain::status(&store),
        BrainCommand::Graph {
            limit,
            kind,
            session_id,
            focus,
            semantic,
            project,
        } => brain::graph(
            &store,
            api::BrainGraphQuery {
                limit,
                kind,
                session_id,
                focus,
                semantic,
            },
            project,
        ),
        BrainCommand::Node { node_id } => brain::node(&store, &node_id),
    };
    match result {
        Ok(output) => emit_output(json_output, output),
        Err(err) => emit_error(json_output, err),
    }
}

pub(crate) fn run_team(command: TeamCommand, json_output: bool) -> ExitCode {
    let store = match crate::config::open_store() {
        Ok(store) => store,
        Err(err) => {
            return emit_error(
                json_output,
                CloudError::new("CLOUD_LOCAL_STORE", err.to_string()),
            )
        }
    };
    let result = match command {
        TeamCommand::Status => team::status(&store),
        TeamCommand::Search { query, org, mode } => {
            team::search(&store, &query, org.as_deref(), &mode)
        }
    };
    match result {
        Ok(output) => emit_output(json_output, output),
        Err(err) => emit_error(json_output, err),
    }
}

pub(crate) fn run_app(command: AppCommand, json_output: bool) -> ExitCode {
    match command {
        AppCommand::Mcp => return mcp::run_app(),
        AppCommand::Open { print } => {
            return match app::open(print) {
                Ok(output) => emit_output(json_output, output),
                Err(err) => emit_error(json_output, err),
            };
        }
        _ => {}
    }
    let store = match crate::config::open_store() {
        Ok(store) => store,
        Err(err) => {
            return emit_error(
                json_output,
                CloudError::new("CLOUD_LOCAL_STORE", err.to_string()),
            )
        }
    };
    let result = match command {
        AppCommand::Status => app::status(&store),
        AppCommand::List {
            offset,
            limit,
            project,
        } => app::list(&store, offset, limit, project.as_deref()),
        AppCommand::Get { doc_id } => app::get(&store, &doc_id),
        AppCommand::Search { query, mode } => app::search(&store, &query, &mode),
        AppCommand::Create {
            title,
            file,
            stdin,
            body,
        } => app::create(&store, &title, file.as_deref(), stdin, &body),
        AppCommand::Billing => app::billing(&store),
        AppCommand::Open { .. } | AppCommand::Mcp => unreachable!("handled above"),
    };
    match result {
        Ok(output) => emit_output(json_output, output),
        Err(err) => emit_error(json_output, err),
    }
}

pub(crate) fn run_feedback(command: FeedbackCommand, json_output: bool) -> ExitCode {
    let store = match crate::config::open_store() {
        Ok(store) => store,
        Err(err) => {
            return emit_error(
                json_output,
                CloudError::new("CLOUD_LOCAL_STORE", err.to_string()),
            )
        }
    };
    let result = match command {
        FeedbackCommand::Submit {
            kind,
            category,
            summary,
            details,
            body,
            file,
            stdin,
            consent_share_identity,
            consent_share_context,
            reference_sha256,
            span_start,
            span_end,
        } => {
            let reference = match (reference_sha256, span_start, span_end) {
                (None, None, None) => None,
                (Some(sha256), Some(span_start), Some(span_end)) => {
                    Some(feedback::FeedbackReference {
                        sha256,
                        span_start,
                        span_end,
                    })
                }
                _ => return emit_error(
                    json_output,
                    CloudError::new(
                        "INVALID_ARGUMENT",
                        "--reference-sha256, --span-start, and --span-end must be passed together.",
                    ),
                ),
            };
            feedback::submit(
                &store,
                kind.as_str(),
                &category,
                &summary,
                &details,
                &body,
                file.as_deref(),
                stdin,
                consent_share_identity,
                consent_share_context,
                reference,
            )
        }
        FeedbackCommand::List => feedback::list(&store),
    };
    match result {
        Ok(output) => emit_output(json_output, output),
        Err(err) => emit_error(json_output, err),
    }
}

/// Format 32 digest bytes as a Cloud KB document id: version 8 and RFC 4122 variant bits.
pub(crate) fn format_doc_uuid(bytes: &[u8; 32]) -> String {
    let mut bytes = *bytes;
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "doc_{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8],
        bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Stable Cloud KB document ID for an app-created note.
pub(crate) fn app_doc_id(title: &str, markdown: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(APP_DOC_ID_DOMAIN);
    hasher.update((title.len() as u32).to_be_bytes());
    hasher.update(title.as_bytes());
    hasher.update(markdown.as_bytes());
    let bytes: [u8; 32] = hasher.finalize().into();
    format_doc_uuid(&bytes)
}

/// Stable fingerprint for a Cloud account identity: API origin, issuer, and client id.
///
/// Tokens are fully opaque to this crate: no access token, refresh token, or ID
/// token bytes are hashed, compared, or stored here. The fingerprint binds only
/// the API origin, issuer, and client id, and deliberately omits any user
/// subject id. A different user signing in through the same client and issuer
/// therefore gets the same fingerprint, and reuses an existing ledger only
/// where the local data already matches that account.
pub(crate) fn account_fingerprint(api_origin: &str, issuer: &str, client_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ACCOUNT_FINGERPRINT_DOMAIN);
    for part in [api_origin, issuer, client_id] {
        hasher.update((part.len() as u32).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let bytes: [u8; 32] = hasher.finalize().into();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn emit_output(json_output: bool, output: CloudOutput) -> ExitCode {
    if json_output {
        println!("{}", output.payload);
    } else {
        println!("{}", crate::cli::clean_terminal(&output.text));
        for diagnostic in &output.diagnostics {
            let _ = writeln!(
                io::stderr(),
                "noesora: {}",
                crate::cli::clean_terminal(diagnostic)
            );
        }
    }
    output.exit
}

pub(crate) fn emit_error(json_output: bool, error: CloudError) -> ExitCode {
    if json_output {
        println!("{}", error.json());
    } else {
        let _ = writeln!(
            io::stderr(),
            "noesora: {}",
            crate::cli::clean_terminal(&error.message)
        );
    }
    ExitCode::from(2)
}

fn run_harness(
    json_output: bool,
    run: impl FnOnce(&Store) -> Result<CloudOutput, CloudError>,
) -> ExitCode {
    let result = crate::config::open_store()
        .map_err(|err| CloudError::new("CLOUD_LOCAL_STORE", err.to_string()))
        .and_then(|store| run(&store));
    match result {
        Ok(output) => emit_output(json_output, output),
        Err(err) => emit_error(json_output, err),
    }
}

/// Non-JSON `noesora status` hint. Absent metadata means no Cloud account.
pub(crate) fn status_hint(store: &Store) -> Option<String> {
    if local::account_exists(store) {
        None
    } else {
        Some(
            "Cloud: not connected. Run `noesora cloud connect` to sync this knowledge base."
                .to_owned(),
        )
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, TryRecvError};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use noesora_engine::Store;
    use serde_json::Value;

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct TempStore {
        pub(crate) store: Store,
        pub(crate) path: PathBuf,
    }

    impl TempStore {
        pub(crate) fn new() -> Self {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "noesora-cloud-test-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&path).expect("create unique test store home");
            let path = fs::canonicalize(path).expect("canonical test store home");
            let store = Store::open(&path).expect("open isolated Engine store");
            Self { store, path }
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Debug, Clone)]
    pub(crate) struct TestRequest {
        pub(crate) method: String,
        pub(crate) path: String,
        pub(crate) headers: BTreeMap<String, String>,
        pub(crate) body: Vec<u8>,
    }

    pub(crate) struct TestReply {
        pub(crate) status: u16,
        pub(crate) content_type: &'static str,
        pub(crate) body: Vec<u8>,
    }

    impl TestReply {
        pub(crate) fn json(value: Value) -> Self {
            Self::status_json(200, value)
        }

        pub(crate) fn status_json(status: u16, value: Value) -> Self {
            Self {
                status,
                content_type: "application/json",
                body: serde_json::to_vec(&value).expect("encode test response"),
            }
        }
    }

    pub(crate) struct TestServer {
        pub(crate) origin: String,
        requests: Arc<Mutex<Vec<TestRequest>>>,
        stop: mpsc::Sender<()>,
        handle: Option<JoinHandle<()>>,
    }

    impl TestServer {
        pub(crate) fn start(replies: Vec<TestReply>) -> Self {
            Self::start_with(move |_| replies)
        }

        pub(crate) fn start_with(build: impl FnOnce(&str) -> Vec<TestReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test HTTP listener");
            listener
                .set_nonblocking(true)
                .expect("use nonblocking test listener");
            let origin = format!(
                "http://{}",
                listener.local_addr().expect("test listener address")
            );
            let replies = build(&origin);
            let requests = Arc::new(Mutex::new(Vec::new()));
            let collected = Arc::clone(&requests);
            let (stop, stop_rx) = mpsc::channel::<()>();
            let handle = thread::spawn(move || {
                for reply in replies {
                    let stream = loop {
                        match stop_rx.try_recv() {
                            Ok(()) | Err(TryRecvError::Disconnected) => return,
                            Err(TryRecvError::Empty) => {}
                        }
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => return,
                        }
                    };
                    let _ = stream.set_nonblocking(false);
                    let request = read_request(&stream);
                    collected.lock().expect("test request lock").push(request);
                    write_reply(stream, &reply);
                }
            });
            Self {
                origin,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        pub(crate) fn finish(mut self) -> Vec<TestRequest> {
            let _ = self.stop.send(());
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            self.requests.lock().expect("test request lock").clone()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn read_request(stream: &TcpStream) -> TestRequest {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut reader = BufReader::new(stream.try_clone().expect("clone test stream"));
        let mut first = String::new();
        reader.read_line(&mut first).expect("read request line");
        let mut parts = first.split_whitespace();
        let method = parts.next().expect("request method").to_owned();
        let path = parts.next().expect("request path").to_owned();
        let mut headers = BTreeMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request header");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("read request body");
        TestRequest {
            method,
            path,
            headers,
            body,
        }
    }

    fn write_reply(mut stream: TcpStream, reply: &TestReply) {
        let reason = match reply.status {
            200 => "OK",
            201 => "Created",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            409 => "Conflict",
            _ => "Test Response",
        };
        write!(
            stream,
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.status,
            reason,
            reply.content_type,
            reply.body.len()
        )
        .expect("write test response header");
        stream
            .write_all(&reply.body)
            .expect("write test response body");
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn decode_component(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut output = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'+' => {
                    output.push(b' ');
                    index += 1;
                }
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                    match u8::from_str_radix(hex, 16) {
                        Ok(byte) => {
                            output.push(byte);
                            index += 3;
                        }
                        Err(_) => {
                            output.push(bytes[index]);
                            index += 1;
                        }
                    }
                }
                byte => {
                    output.push(byte);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&output).into_owned()
    }

    pub(crate) fn fields(encoded: &str) -> BTreeMap<String, String> {
        encoded
            .split('&')
            .filter(|part| !part.is_empty())
            .map(|part| {
                let (name, value) = part.split_once('=').unwrap_or((part, ""));
                (decode_component(name), decode_component(value))
            })
            .collect()
    }

    pub(crate) fn form_fields(body: &[u8]) -> BTreeMap<String, String> {
        fields(&String::from_utf8_lossy(body))
    }

    pub(crate) fn query_fields(path: &str) -> BTreeMap<String, String> {
        path.split_once('?')
            .map(|(_, query)| fields(query))
            .unwrap_or_default()
    }
}
