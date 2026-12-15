use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::blocking::{Client, Response};
use reqwest::header;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const STARTUP_PREFIX: &str = "noesora serve listening url=";

struct World {
    base: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
    session_id: String,
}

impl World {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "noesora-serve-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&base).expect("create exclusive fixture root");
        let base = fs::canonicalize(base).expect("canonical fixture root");
        let home = base.join("home");
        let cwd = base.join("different-working-directory");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();

        run_ok(&mut bin(&home, &cwd).args(["init"]), "init");
        let session_path = base.join("session.jsonl");
        omp_fixture(&session_path);
        let imported = bin(&home, &cwd)
            .args(["--json", "session", "import", "--client", "omp"])
            .arg(&session_path)
            .output()
            .expect("import test session");
        assert!(
            imported.status.success(),
            "fixture import failed: {}",
            String::from_utf8_lossy(&imported.stderr)
        );
        let report: Value = serde_json::from_slice(&imported.stdout).expect("import report JSON");
        let session_id = report["session_id"]
            .as_str()
            .expect("session identifier")
            .to_owned();

        Self {
            base,
            home,
            cwd,
            session_id,
        }
    }

    fn serve(&self, args: &[&str]) -> ServeProcess {
        ServeProcess::start(&self.home, &self.cwd, args)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

struct ServeProcess {
    child: Child,
    url: String,
    token: String,
}

impl ServeProcess {
    fn start(home: &Path, cwd: &Path, args: &[&str]) -> Self {
        let mut child = bin(home, cwd)
            .arg("serve")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn noesora serve");
        let stderr = child.stderr.take().expect("capture serve stderr");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let startup = lines
            .recv_timeout(STARTUP_TIMEOUT)
            .expect("serve startup line");
        let (url, token) = parse_startup(&startup);
        Self { child, url, token }
    }

    fn finish(mut self) {
        self.stop();
        let mut stdout = String::new();
        self.child
            .stdout
            .take()
            .expect("capture serve stdout")
            .read_to_string(&mut stdout)
            .expect("read serve stdout");
        assert!(stdout.is_empty(), "serve wrote protocol data to stdout");
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn parse_startup(line: &str) -> (String, String) {
    let startup = line.trim_end();
    let rest = startup
        .strip_prefix(STARTUP_PREFIX)
        .expect("serve startup line has the URL prefix");
    let (url, token) = rest
        .split_once(" bearer_token=")
        .expect("serve startup line has the bearer token field");
    assert!(url.starts_with("http://127.0.0.1:"));
    assert!(url.ends_with("/mcp"));
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    (url.to_owned(), token.to_owned())
}

fn bin(home: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_noesora"));
    command
        .env("NOESORA_HOME", home)
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .current_dir(cwd);
    command
}

fn run_ok(command: &mut Command, label: &str) {
    let output = command
        .output()
        .unwrap_or_else(|err| panic!("{label}: {err}"));
    assert!(
        output.status.success(),
        "{label} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn omp_fixture(path: &Path) {
    let timestamp = "2026-10-21T08:00:00.000Z";
    let events = [
        json!({"type":"session","version":3,"id":"serve-session","timestamp":timestamp,"cwd":"/projects/mcp"}),
        json!({"type":"message","id":"u1","timestamp":timestamp,"message":{"role":"user","content":[{"type":"text","text":"Where should application secrets be stored?"}]}}),
        json!({"type":"message","id":"a1","timestamp":timestamp,"message":{"role":"assistant","content":[{"type":"text","text":"Use a local operating system credential store for application secrets."}]}}),
    ];
    let bytes = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    fs::write(path, bytes).expect("write OMP session");
}

fn http_client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("build HTTP client")
}

fn initialize_body() -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":1,
        "method":"initialize",
        "params":{
            "protocolVersion":"2025-06-18",
            "capabilities":{},
            "clientInfo":{"name":"noesora-serve-test","version":"1"}
        }
    })
}

fn post(client: &Client, url: &str, token: Option<&str>, body: &Value) -> Response {
    let request = client
        .post(url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(body);
    let request = match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    request.send().expect("send HTTP MCP request")
}

fn rpc(client: &Client, url: &str, token: &str, body: Value) -> Value {
    let response = post(client, url, Some(token), &body);
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        content_type.contains("application/json"),
        "Streamable HTTP response was not JSON"
    );
    response.json().expect("JSON-RPC response")
}

fn rpc_call(client: &Client, url: &str, token: &str, name: &str, arguments: Value) -> Value {
    rpc(
        client,
        url,
        token,
        json!({
            "jsonrpc":"2.0",
            "id":2,
            "method":"tools/call",
            "params":{"name":name,"arguments":arguments}
        }),
    )
}

fn initialize_and_list(client: &Client, url: &str, token: &str) -> Value {
    let initialized = rpc(client, url, token, initialize_body());
    assert!(
        initialized["result"]["capabilities"]["tools"].is_object(),
        "initialize did not advertise tools"
    );
    rpc(
        client,
        url,
        token,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    )
}

fn tool_names(listed: &Value) -> Vec<String> {
    let mut names = listed["result"]["tools"]
        .as_array()
        .expect("tools list")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn stdio_search(world: &World) -> Value {
    let mut child = bin(&world.home, &world.cwd)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn noesora mcp");
    let stdout = child.stdout.take().expect("capture MCP stdout");
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut stdin = child.stdin.take().expect("capture MCP stdin");
    writeln!(stdin, "{}", initialize_body()).unwrap();
    stdin.flush().unwrap();
    lines
        .recv_timeout(READ_TIMEOUT)
        .expect("stdio initialize response");
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc":"2.0",
            "id":2,
            "method":"tools/call",
            "params":{
                "name":"search",
                "arguments":{"query":"application secrets","mode":"text"}
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let line = lines
        .recv_timeout(READ_TIMEOUT)
        .expect("stdio search response");
    let frame: Value = serde_json::from_str(&line).expect("stdio JSON-RPC frame");
    drop(stdin);
    let status = child.wait().expect("wait for stdio MCP");
    assert!(status.success(), "stdio MCP exited with {status}");
    frame["result"].clone()
}

fn assert_cited_session_text(home: &Path, hit: &Value) {
    assert_eq!(hit["type"], "session");
    let path = hit["path"]
        .as_str()
        .expect("session citation has a canonical path");
    let source_path = home.join("store").join(path);
    let source = fs::read(&source_path).expect("read canonical snapshot");
    let expected_hash = format!("sha256:{:x}", Sha256::digest(&source));
    assert_eq!(hit["hash"].as_str(), Some(expected_hash.as_str()));

    let span = hit["span"]
        .as_array()
        .expect("session citation has a canonical byte span");
    let [start, end] = span.as_slice() else {
        panic!("session citation span must have two offsets");
    };
    let start = start.as_u64().expect("citation start offset") as usize;
    let end = end.as_u64().expect("citation end offset") as usize;
    let mut event = source
        .get(start..end)
        .expect("citation span is within the canonical snapshot");
    event = event.strip_suffix(b"\n").unwrap_or(event);
    event = event.strip_suffix(b"\r").unwrap_or(event);
    let event: Value = serde_json::from_slice(event).expect("canonical event JSON");
    let pointer = hit["field"]
        .as_str()
        .expect("session citation has a JSON pointer");
    let source_text = event
        .pointer(pointer)
        .and_then(Value::as_str)
        .expect("JSON pointer selects source text");

    let text_span = hit["text_span"]
        .as_array()
        .expect("session citation has a decoded-text span");
    let [text_start, text_end] = text_span.as_slice() else {
        panic!("session text span must have two offsets");
    };
    let text_start = text_start.as_u64().expect("text start offset") as usize;
    let text_end = text_end.as_u64().expect("text end offset") as usize;
    let cited_text = hit["text"]
        .as_str()
        .expect("search hit includes cited text");
    assert_eq!(source_text.get(text_start..text_end), Some(cited_text));
    assert!(cited_text.contains("application secrets"));
}

#[test]
fn owner_serve_requires_bearer_and_matches_stdio_evidence() {
    let world = World::new();
    let server = world.serve(&[]);
    let client = http_client();
    let initialize = initialize_body();

    let missing = post(&client, &server.url, None, &initialize);
    assert_eq!(missing.status(), reqwest::StatusCode::UNAUTHORIZED);
    let wrong = post(&client, &server.url, Some("wrong-token"), &initialize);
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);

    let listed = initialize_and_list(&client, &server.url, &server.token);
    let names = tool_names(&listed);
    for expected in [
        "handoff",
        "note",
        "query",
        "search",
        "session_list",
        "session_read",
    ] {
        assert!(names.iter().any(|name| name == expected));
    }

    let bad_host = client
        .post(&server.url)
        .bearer_auth(&server.token)
        .header(header::HOST, "example.com")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&initialize)
        .send()
        .expect("send invalid-Host request");
    assert_eq!(bad_host.status(), reqwest::StatusCode::FORBIDDEN);
    let bad_origin = client
        .post(&server.url)
        .bearer_auth(&server.token)
        .header(header::ORIGIN, "https://example.com")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&initialize)
        .send()
        .expect("send invalid-Origin request");
    assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);
    let loopback_origin = client
        .post(&server.url)
        .bearer_auth(&server.token)
        .header(header::ORIGIN, "http://localhost:1")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&initialize)
        .send()
        .expect("send loopback-Origin request");
    assert_eq!(loopback_origin.status(), reqwest::StatusCode::OK);

    let frame = rpc_call(
        &client,
        &server.url,
        &server.token,
        "search",
        json!({"query":"application secrets","mode":"text"}),
    );
    let http_result = frame["result"].clone();
    assert_eq!(http_result["isError"], false);
    assert_eq!(http_result, stdio_search(&world));

    let evidence = &http_result["structuredContent"];
    assert_eq!(evidence["ok"], true);
    assert_eq!(evidence["refused"], false);
    assert_eq!(evidence["mode"], "text");
    let hit = &evidence["hits"][0];
    for field in [
        "id",
        "type",
        "title",
        "project",
        "client",
        "session_id",
        "message_id",
        "source_namespace",
        "external_id",
        "path",
        "span",
        "hash",
        "field",
        "text_span",
        "text",
    ] {
        assert!(!hit[field].is_null(), "missing citation field {field}");
    }
    assert_eq!(hit["session_id"], world.session_id);
    assert_eq!(hit["client"], "omp");
    assert_eq!(hit["source_namespace"], "legacy:omp");
    assert_eq!(hit["external_id"], "serve-session");
    assert_cited_session_text(&world.home, hit);
    server.finish();
}

#[test]
fn serve_uses_exact_mcp_path_and_bounds_request_body() {
    let world = World::new();
    let server = world.serve(&[]);
    let client = http_client();
    let initialize = initialize_body();

    for suffix in ["/", "/extra"] {
        let url = format!("{}{suffix}", server.url);
        let response = post(&client, &url, Some(&server.token), &initialize);
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    }

    let oversized = vec![b' '; 4 * 1024 * 1024 + 1];
    let response = client
        .post(&server.url)
        .bearer_auth(&server.token)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .body(oversized)
        .send()
        .expect("send oversized HTTP MCP request");
    assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    server.finish();
}

#[test]
fn managed_serve_preserves_read_only_memory_policy() {
    let world = World::new();
    let server = world.serve(&["--managed", "--project", "/projects/mcp"]);
    let client = http_client();

    let listed = initialize_and_list(&client, &server.url, &server.token);
    assert_eq!(
        tool_names(&listed),
        vec!["search", "session_list", "session_read"]
    );

    for (name, arguments) in [
        ("query", json!({"sql":"SELECT 1"})),
        ("note", json!({"title":"Denied note","body":"no write"})),
        (
            "handoff",
            json!({"title":"Denied handoff","goal":"no write"}),
        ),
    ] {
        let frame = rpc_call(&client, &server.url, &server.token, name, arguments);
        assert!(
            frame["error"].is_object() || frame["result"]["isError"] == true,
            "managed call to {name} was not denied"
        );
    }

    let scoped = rpc_call(
        &client,
        &server.url,
        &server.token,
        "search",
        json!({"query":"application secrets"}),
    );
    assert_eq!(scoped["result"]["isError"], false);
    assert_eq!(
        scoped["result"]["structuredContent"]["hits"][0]["project"],
        "/projects/mcp"
    );

    let widened = rpc_call(
        &client,
        &server.url,
        &server.token,
        "search",
        json!({"query":"application secrets","project":"/projects/other"}),
    );
    assert_eq!(widened["result"]["isError"], true);
    server.finish();
}
