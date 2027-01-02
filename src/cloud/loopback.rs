use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::Url;
use sha2::{Digest, Sha256};

use super::api::{CliOAuthMetadata, CLI_OAUTH_REDIRECT_URI_PATTERN};
use super::CloudError;

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(600);
const READ_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Authorization {
    listener: TcpListener,
    state: String,
    pub(super) verifier: String,
    pub(super) redirect_uri: String,
    pub(super) url: Url,
}

impl Authorization {
    pub(super) fn begin(metadata: &CliOAuthMetadata) -> Result<Self, CloudError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| listener_error())?;
        listener
            .set_nonblocking(true)
            .map_err(|_| listener_error())?;
        let address = listener.local_addr().map_err(|_| listener_error())?;
        let redirect_uri =
            CLI_OAUTH_REDIRECT_URI_PATTERN.replace("<port>", &address.port().to_string());
        let verifier = random_parameter()?;
        let state = random_parameter()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = Url::parse(&metadata.authorization_endpoint).map_err(|_| {
            CloudError::new(
                "CLOUD_INTEGRITY",
                "The CLI authorization endpoint is invalid.",
            )
        })?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &metadata.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("resource", &metadata.resource)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("scope", &metadata.default_scopes.join(" "));
        Ok(Self {
            listener,
            state,
            verifier,
            redirect_uri,
            url,
        })
    }

    pub(super) fn wait(&self) -> Result<String, CloudError> {
        let deadline = Instant::now() + CALLBACK_TIMEOUT;
        while Instant::now() < deadline {
            let mut stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
                Err(_) => return Err(listener_error()),
            };
            if stream.set_nonblocking(false).is_err() {
                continue;
            }
            let Ok(target) =
                callback_target(&mut stream, deadline.min(Instant::now() + READ_TIMEOUT))
            else {
                reply(&mut stream, "400 Bad Request", "Invalid request.");
                continue;
            };
            let Some(query) = target.strip_prefix("/callback?") else {
                reply(&mut stream, "404 Not Found", "Not found.");
                continue;
            };
            let result = callback_code(query, &self.state);
            if result.is_ok() {
                reply(
                    &mut stream,
                    "200 OK",
                    "Authorization received. Return to your terminal to continue.",
                );
            } else {
                reply(
                    &mut stream,
                    "400 Bad Request",
                    "Authorization was not completed. Return to your terminal.",
                );
            }
            return result;
        }
        Err(CloudError::new(
            "OAUTH_CALLBACK_TIMEOUT",
            "Timed out waiting for browser approval. Run `noesora cloud connect` again.",
        ))
    }
}

fn random_parameter() -> Result<String, CloudError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| {
        CloudError::new(
            "CLOUD_AUTH_FAILED",
            "Could not generate secure OAuth parameters.",
        )
    })?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn listener_error() -> CloudError {
    CloudError::new(
        "OAUTH_CALLBACK_FAILED",
        "Could not listen for the OAuth callback on 127.0.0.1.",
    )
}

fn callback_target(stream: &mut TcpStream, deadline: Instant) -> io::Result<String> {
    let mut buf = [0; 8192];
    let mut filled = 0;
    while filled < buf.len() {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            break;
        }
        stream.set_read_timeout(Some(timeout))?;
        let count = stream.read(&mut buf[filled..])?;
        if count == 0 {
            break;
        }
        filled += count;
        let mut headers = [httparse::EMPTY_HEADER; 48];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(&buf[..filled]) {
            Ok(httparse::Status::Complete(_)) if request.method == Some("GET") => {
                return Ok(request.path.unwrap_or_default().to_owned());
            }
            Ok(httparse::Status::Partial) => {}
            _ => break,
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

fn callback_code(query: &str, expected_state: &str) -> Result<String, CloudError> {
    let mut state = None;
    let mut code = None;
    let mut error = None;
    let invalid = || {
        CloudError::new(
            "OAUTH_CALLBACK_INVALID",
            "The OAuth callback was malformed.",
        )
    };
    let url = Url::parse(&format!("http://127.0.0.1/callback?{query}")).map_err(|_| invalid())?;
    for (key, value) in url.query_pairs() {
        let field = match key.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if field.replace(value.into_owned()).is_some() {
            return Err(invalid());
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(CloudError::new(
            "OAUTH_STATE_MISMATCH",
            "The OAuth callback did not match this sign-in request. Run `noesora cloud connect` again.",
        ));
    }
    match (code, error.as_deref()) {
        (Some(code), None) if !code.is_empty() => Ok(code),
        (None, Some("access_denied")) => Err(CloudError::new(
            "OAUTH_ACCESS_DENIED",
            "Cloud authorization was denied. Run `noesora cloud connect` to try again.",
        )),
        (None, Some(error)) if !error.is_empty() => Err(CloudError::new(
            "OAUTH_AUTHORIZATION_FAILED",
            "Cloud authorization failed. Run `noesora cloud connect` to try again.",
        )),
        _ => Err(invalid()),
    }
}

fn reply(stream: &mut TcpStream, status: &str, message: &str) {
    let body =
        format!("<!doctype html><meta charset=utf-8><title>Noesora Cloud</title><p>{message}</p>");
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

pub(super) fn open_browser(url: &Url) {
    eprintln!("Open this URL in a browser on this machine to authorize Noesora Cloud:\n{url}");
    #[cfg(target_os = "windows")]
    let (program, args) = ("explorer.exe", vec![url.to_string()]);
    #[cfg(not(target_os = "windows"))]
    let (program, args) = super::app::opener_program_and_args(url.as_str());
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}
