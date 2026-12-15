use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use noesora_engine::Store;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};

use crate::{config, mcp::Noesora, memory_policy::MemoryPolicy};

const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone)]
struct BearerToken(String);

pub fn run(policy: MemoryPolicy, port: u16, json_output: bool) -> ExitCode {
    let store = match config::open_store() {
        Ok(store) => store,
        Err(err) => return crate::cli::fail(json_output, err),
    };
    if let Err(err) = config::require_json_safe_store(&store) {
        return crate::cli::fail(json_output, err);
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return crate::cli::fail(json_output, err),
    };
    match runtime.block_on(serve(store, policy, port)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => crate::cli::fail(json_output, err),
    }
}

async fn serve(store: Store, policy: MemoryPolicy, port: u16) -> Result<(), String> {
    let token = random_token()?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|err| err.to_string())?;
    let address = listener.local_addr().map_err(|err| err.to_string())?;

    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES)
        .with_allowed_hosts(["localhost", "127.0.0.1", "::1"])
        .with_allowed_origins([
            "http://localhost:*",
            "https://localhost:*",
            "http://127.0.0.1:*",
            "https://127.0.0.1:*",
            "http://[::1]:*",
            "https://[::1]:*",
        ]);
    let cancellation = config.cancellation_token.clone();
    let service: StreamableHttpService<Noesora, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Noesora::new(store.clone(), policy.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let router =
        Router::new()
            .route_service("/mcp", service)
            .layer(middleware::from_fn_with_state(
                BearerToken(token.clone()),
                authorize,
            ));

    let url = format!("http://{address}/mcp");
    writeln!(
        io::stderr(),
        "noesora serve listening url={url} bearer_token={token}"
    )
    .map_err(|err| err.to_string())?;

    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            cancellation.cancel();
        })
        .await
        .map_err(|err| err.to_string())
}

async fn authorize(State(expected): State<BearerToken>, request: Request, next: Next) -> Response {
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| bearer_matches(value, &expected.0));
    if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response()
    }
}

fn bearer_matches(value: &str, expected: &str) -> bool {
    let Some((scheme, presented)) = value.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_eq(presented.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| err.to_string())?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = String::with_capacity(64);
    for byte in bytes {
        token.push(HEX[usize::from(byte >> 4)] as char);
        token.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    Ok(token)
}

#[cfg(unix)]
async fn shutdown_signal() {
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
