//! Cloud OAuth authorization, keyring credential binding, refresh, and logout.

use std::fs::{self, File, OpenOptions};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use keyring::{Entry, Error as KeyringError};
use noesora_engine::Store;
use reqwest::blocking::{Client, Response};
use reqwest::header::ACCEPT;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::agent::{self, AgentStore, OsAgentStore};
use super::api::{self, CloudApi, CLI_OAUTH_CLIENT_ID, ORG_READ_SCOPE};
use super::{local, loopback};
use super::{CloudError, CloudOutput, API_ORIGIN_ENV, DEFAULT_API_ORIGIN};
use crate::progress;

const KEYRING_SERVICE: &str = "noesora-cli-cloud";
pub(crate) const ACCOUNT_SCHEMA: &str = "noesora.cloud-account/v1";
pub(crate) const CREDENTIAL_SCHEMA: &str = "noesora.cloud-credential/v1";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const REFRESH_GRANT: &str = "refresh_token";
const KB_WRITE_SCOPE: &str = "kb:write";
const LEGACY_KB_WRITE_SCOPE: &str = "user:kb:write";
const OFFLINE_ACCESS_SCOPE: &str = "offline_access";
const REFRESH_SKEW_SECONDS: u64 = 60;
const STATUS_BILLING_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const STATUS_BILLING_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloudAccountV1 {
    pub(crate) schema: String,
    pub(crate) api_origin: String,
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oauth_resource: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredTokensV1 {
    pub(crate) schema: String,
    pub(crate) api_origin: String,
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    pub(crate) access_token: String,
    pub(crate) refresh_token: Option<String>,
    pub(crate) access_expires_at: u64,
    pub(crate) refresh_expires_at: Option<u64>,
    pub(crate) token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) granted_scopes: Option<Vec<String>>,
}

pub(crate) trait CredentialStore: Send + Sync {
    fn load(&self, api_origin: &str) -> Result<Option<StoredTokensV1>, CloudError>;
    fn save(&self, api_origin: &str, tokens: &StoredTokensV1) -> Result<(), CloudError>;
    fn remove(&self, api_origin: &str) -> Result<(), CloudError>;
    fn lock_rotation(&self, api_origin: &str) -> Result<Box<dyn RotationLock + '_>, CloudError>;
}

pub(crate) trait RotationLock {}

impl RotationLock for File {}

pub(crate) struct OsCredentialStore;

impl CredentialStore for OsCredentialStore {
    fn load(&self, api_origin: &str) -> Result<Option<StoredTokensV1>, CloudError> {
        let entry = keyring_entry(api_origin)?;
        let secret = match entry.get_password() {
            Ok(secret) => secret,
            Err(KeyringError::NoEntry) => return Ok(None),
            Err(_) => return Err(secure_storage_error()),
        };
        let tokens: StoredTokensV1 = serde_json::from_str(&secret).map_err(|_| {
            CloudError::new(
                "CLOUD_CREDENTIAL_INVALID",
                "The OS keyring contains an invalid Cloud credential. Run `noesora cloud logout` then `noesora cloud connect`.",
            )
        })?;
        validate_stored_tokens(&tokens)?;
        if tokens.api_origin != api_origin {
            return Err(CloudError::new(
                "CLOUD_CREDENTIAL_MISMATCH",
                "The OS keyring credential belongs to a different Cloud origin. Run `noesora cloud logout` then `noesora cloud connect`.",
            ));
        }
        Ok(Some(tokens))
    }

    fn save(&self, api_origin: &str, tokens: &StoredTokensV1) -> Result<(), CloudError> {
        validate_stored_tokens(tokens)?;
        let value = serde_json::to_string(tokens).map_err(|_| {
            CloudError::new(
                "CLOUD_SECURE_STORAGE_UNAVAILABLE",
                "Could not encode the Cloud credential for OS keyring storage.",
            )
        })?;
        keyring_entry(api_origin)?
            .set_password(&value)
            .map_err(|_| secure_storage_error())
    }

    fn remove(&self, api_origin: &str) -> Result<(), CloudError> {
        match keyring_entry(api_origin)?.delete_credential() {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(_) => Err(secure_storage_error()),
        }
    }

    fn lock_rotation(&self, api_origin: &str) -> Result<Box<dyn RotationLock + '_>, CloudError> {
        let directory = std::env::home_dir()
            .ok_or_else(rotation_lock_error)?
            .join(".noesora")
            .join("oauth-locks");
        fs::create_dir_all(&directory).map_err(|_| rotation_lock_error())?;
        let path = directory.join(local::hash_name(api_origin.as_bytes()));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path).map_err(|_| rotation_lock_error())?;
        file.lock().map_err(|_| rotation_lock_error())?;
        Ok(Box::new(file))
    }
}

fn rotation_lock_error() -> CloudError {
    CloudError::new(
        "CLOUD_LOCAL_IO",
        "Could not lock the Cloud OAuth credential. Check permissions on ~/.noesora/oauth-locks and retry.",
    )
}

fn keyring_entry(api_origin: &str) -> Result<Entry, CloudError> {
    let username = local::hash_name(api_origin.as_bytes());
    Entry::new(KEYRING_SERVICE, &username).map_err(|_| secure_storage_error())
}

fn secure_storage_error() -> CloudError {
    CloudError::new(
        "CLOUD_SECURE_STORAGE_UNAVAILABLE",
        "The operating system keyring is unavailable. Unlock the OS keyring, then run `noesora cloud connect` again. No credential was written to a file or environment variable.",
    )
}

fn validate_stored_tokens(tokens: &StoredTokensV1) -> Result<(), CloudError> {
    if tokens.schema != CREDENTIAL_SCHEMA
        || tokens.api_origin.is_empty()
        || tokens.issuer.is_empty()
        || tokens.client_id.is_empty()
        || tokens.access_token.is_empty()
        || tokens.token_type != "Bearer"
    {
        return Err(CloudError::new(
            "CLOUD_CREDENTIAL_INVALID",
            "The OS keyring Cloud credential is invalid. Run `noesora cloud logout` then `noesora cloud connect`.",
        ));
    }
    Ok(())
}

fn validate_binding(account: &CloudAccountV1, tokens: &StoredTokensV1) -> Result<(), CloudError> {
    if tokens.api_origin != account.api_origin
        || tokens.issuer != account.issuer
        || tokens.client_id != account.client_id
    {
        return Err(CloudError::new(
            "CLOUD_CREDENTIAL_MISMATCH",
            "The OS keyring Cloud credential does not match the stored account metadata. Run `noesora cloud logout` then `noesora cloud connect`.",
        ));
    }
    Ok(())
}

pub(crate) fn load_account(store: &Store) -> Result<Option<CloudAccountV1>, CloudError> {
    let Some(bytes) = local::read_account_bytes(store)? else {
        return Ok(None);
    };
    let account: CloudAccountV1 = serde_json::from_slice(&bytes).map_err(|_| {
        CloudError::new(
            "CLOUD_ACCOUNT_INVALID",
            "Cloud account metadata is malformed. Run `noesora cloud logout` then `noesora cloud connect` to rebuild it.",
        )
    })?;
    validate_account(&account)?;
    Ok(Some(account))
}

fn validate_account(account: &CloudAccountV1) -> Result<(), CloudError> {
    let origin = api::parse_origin(&account.api_origin).map_err(|_| {
        CloudError::new(
            "CLOUD_ACCOUNT_INVALID",
            "Cloud account metadata has an invalid API origin. Run `noesora cloud logout` then `noesora cloud connect` to rebuild it.",
        )
    })?;
    if account.schema != ACCOUNT_SCHEMA
        || origin.as_str().trim_end_matches('/') != account.api_origin
        || parse_issuer(&account.issuer).is_err()
        || account.client_id.trim().is_empty()
        || account.oauth_resource.as_ref().is_some_and(|resource| {
            account.client_id != CLI_OAUTH_CLIENT_ID
                || account.issuer != account.api_origin
                || !api::endpoint_is_secure(resource)
        })
    {
        return Err(CloudError::new(
            "CLOUD_ACCOUNT_INVALID",
            "Cloud account metadata does not match the supported account schema. Run `noesora cloud logout` then `noesora cloud connect` to rebuild it.",
        ));
    }
    Ok(())
}

pub(crate) fn save_account(store: &Store, account: &CloudAccountV1) -> Result<(), CloudError> {
    let bytes = serde_json::to_vec(account).map_err(|_| {
        CloudError::new("CLOUD_LOCAL_IO", "Could not encode Cloud account metadata. Retry the command; if it repeats, run `noesora cloud logout` then `noesora cloud connect`.")
    })?;
    local::write_account_bytes(store, &bytes)
}

pub(crate) fn selected_origin(api_origin: Option<&str>) -> String {
    api_origin
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(API_ORIGIN_ENV)
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_API_ORIGIN.to_owned())
}

pub(crate) fn connect(store: &Store, api_origin: Option<&str>) -> Result<CloudOutput, CloudError> {
    let origin = selected_origin(api_origin);
    connect_with(store, &origin, &OsCredentialStore, loopback::open_browser)
}

fn connect_with(
    store: &Store,
    origin: &str,
    credentials: &dyn CredentialStore,
    authorize: impl FnOnce(&Url),
) -> Result<CloudOutput, CloudError> {
    progress::stage("auth", "requesting CLI authorization metadata");
    let api = connection_api(store, origin, credentials)?;
    let metadata = api.get_auth_metadata()?.cli_oauth.ok_or_else(|| {
        CloudError::new(
            "CLOUD_OAUTH_UNAVAILABLE",
            "The selected Cloud API does not advertise Noesora CLI OAuth.",
        )
    })?;
    let authorization = loopback::Authorization::begin(&metadata)?;
    progress::finish("auth", "browser authorization ready");
    progress::stage("browser-wait", "waiting for browser approval");
    authorize(&authorization.url);
    let code = authorization.wait()?;
    let token = request_oauth_token(
        &metadata.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &metadata.client_id),
            ("code", &code),
            ("code_verifier", &authorization.verifier),
            ("redirect_uri", &authorization.redirect_uri),
            ("resource", &metadata.resource),
        ],
        "CLOUD_AUTH_FAILED",
        "Cloud rejected the authorization code. Run `noesora cloud connect` again.",
    )?;
    progress::finish("browser-wait", "authorization approved");
    let api_origin = api.origin();
    let account = CloudAccountV1 {
        schema: ACCOUNT_SCHEMA.to_owned(),
        api_origin: api_origin.to_owned(),
        issuer: metadata.issuer,
        client_id: metadata.client_id,
        oauth_resource: Some(metadata.resource),
    };
    let stored = persist_connected(store, credentials, &account, token)?;
    let granted_scopes = &stored.granted_scopes;
    let mut payload = json!({
        "connected": true,
        "api_origin": api_origin,
        "issuer": account.issuer,
        "client_id": account.client_id,
        "granted_scopes": granted_scopes,
        "sync": null,
        "mcp": {"command": "noesora", "args": ["cloud", "mcp"]},
    });
    let mut text = format!(
        "Connected to Noesora Cloud at {api_origin}.\nGranted scopes: {}",
        scopes_text(granted_scopes.as_deref())
    );
    if !granted_scopes.as_deref().is_some_and(has_kb_write) {
        let warning = format!(
            "Cloud KB sync is not ready: {}",
            kb_write_warning(granted_scopes.is_some())
        );
        payload["warning"] = json!(warning);
        text.push_str(&format!("\nWarning: {warning}"));
    }
    let summary = if granted_scopes.as_deref().is_some_and(has_kb_write) {
        Some(initial_sync(store, &account, &stored.access_token)?)
    } else {
        None
    };
    if let Some(summary) = &summary {
        payload["sync"] = serde_json::to_value(summary).map_err(|_| {
            CloudError::new("CLOUD_LOCAL_IO", "Could not encode the Cloud sync summary.")
        })?;
        text.push('\n');
        text.push_str(&super::sync::summary_text(summary));
    }
    text.push_str(
        "\nCloud MCP (read-only, stdio) host config:\n{\"mcpServers\":{\"noesora-cloud\":{\"command\":\"noesora\",\"args\":[\"cloud\",\"mcp\"]}}}",
    );
    let mut output = CloudOutput::success("cloud connect", payload, text);
    if let Some(summary) = &summary {
        if summary.failed > 0 {
            output.payload["error"] = json!(format!(
                "Cloud connected, but {} record(s) failed to sync.",
                summary.failed
            ));
            output.payload["code"] = json!("CLOUD_SYNC_INCOMPLETE");
            output.payload["ok"] = json!(false);
            output.exit = ExitCode::from(2);
        }
        output.diagnostics = super::sync::diagnostics(summary);
        output
            .diagnostics
            .extend(summary.state_error.iter().cloned());
        output
            .diagnostics
            .extend(summary.ledger_diagnostics.iter().cloned());
    }
    Ok(output)
}

fn initial_sync(
    store: &Store,
    account: &CloudAccountV1,
    token: &str,
) -> Result<super::sync::SyncSummary, CloudError> {
    progress::stage("initial-sync", "starting initial one-way sync");
    match super::sync::sync_with_token(store, account, token) {
        Ok(summary) => {
            progress::finish(
                "initial-sync",
                format!(
                    "{} records: {} created, {} updated, {} unchanged, {} failed",
                    summary.records,
                    summary.created,
                    summary.updated,
                    summary.unchanged,
                    summary.failed
                ),
            );
            Ok(summary)
        }
        Err(error) => {
            progress::finish("initial-sync", "failed");
            Err(CloudError::new(
                error.code,
                format!(
                    "Cloud connected, but the initial sync could not start: {}",
                    error.message
                ),
            ))
        }
    }
}

fn scopes_text(scopes: Option<&[String]>) -> String {
    match scopes {
        None => "(not reported)".to_owned(),
        Some([]) => "(none)".to_owned(),
        Some(scopes) => scopes.join(" "),
    }
}

pub(crate) fn has_kb_write(scopes: &[String]) -> bool {
    scopes
        .iter()
        .any(|scope| matches!(scope.as_str(), KB_WRITE_SCOPE | LEGACY_KB_WRITE_SCOPE))
}

pub(crate) fn kb_write_warning(scopes_reported: bool) -> String {
    let problem = if scopes_reported {
        "Missing OAuth scope kb:write."
    } else {
        "OAuth scope kb:write could not be verified."
    };
    format!("{problem} Run `noesora cloud logout`, then `noesora cloud connect` and approve Cloud KB write access.")
}

/// Public details of a started device grant. Never includes the device code.
pub(crate) struct DeviceGrantInfo {
    pub(crate) verification_uri: String,
    pub(crate) verification_uri_complete: Option<String>,
    pub(crate) user_code: String,
    pub(crate) interval: u64,
    pub(crate) expires_in: u64,
}

/// An in-progress OAuth device grant. The device code stays in process memory
/// only and is never serialized, printed, or returned to callers.
pub(crate) struct DeviceGrantSession {
    pub(crate) account: CloudAccountV1,
    oauth: OAuthMetadata,
    device: DeviceAuthorization,
    started: Instant,
    interval: Duration,
}

impl DeviceGrantSession {
    pub(crate) fn info(&self) -> DeviceGrantInfo {
        DeviceGrantInfo {
            verification_uri: self.device.verification_uri.clone(),
            verification_uri_complete: self.device.verification_uri_complete.clone(),
            user_code: self.device.user_code.clone(),
            interval: self.device.interval,
            expires_in: self.device.expires_in,
        }
    }

    pub(crate) fn instructions(&self) -> String {
        device_instructions(&self.device)
    }
}

pub(crate) enum DeviceGrantPoll {
    Pending { retry_after_seconds: u64 },
    Complete { account: CloudAccountV1 },
}

fn connection_api(
    store: &Store,
    origin: &str,
    credentials: &dyn CredentialStore,
) -> Result<CloudApi, CloudError> {
    let api = CloudApi::new(origin)?;
    let api_origin = api.origin().to_owned();
    if let Some(account) = load_account(store)? {
        if account.api_origin != api_origin {
            return Err(CloudError::new(
                "CLOUD_ORIGIN_MISMATCH",
                "Log out of the stored Cloud origin before switching Cloud origins.",
            ));
        }
        if credentials.load(&api_origin)?.is_some() {
            return Err(CloudError::new(
                "CLOUD_ALREADY_CONNECTED",
                "Cloud is already connected. Run `noesora cloud sync` to update, or `noesora cloud logout` first.",
            ));
        }
    }
    Ok(api)
}

/// Start the legacy read-only device grant for Cloud MCP.
pub(crate) fn begin_device_grant(
    store: &Store,
    origin: &str,
    credentials: &dyn CredentialStore,
) -> Result<DeviceGrantSession, CloudError> {
    let api = connection_api(store, origin, credentials)?;
    let metadata = api.get_auth_metadata()?;
    let account = CloudAccountV1 {
        schema: ACCOUNT_SCHEMA.to_owned(),
        api_origin: api.origin().to_owned(),
        issuer: metadata.issuer,
        client_id: metadata.client_id.ok_or_else(|| {
            CloudError::new(
                "CLOUD_OAUTH_UNAVAILABLE",
                "Cloud MCP device sign-in is unavailable. Run `noesora cloud connect` instead.",
            )
        })?,
        oauth_resource: None,
    };
    validate_account(&account)?;
    let oauth = discover_oauth(&account.issuer)?;
    let device = request_device_authorization(&oauth, &account.client_id, &account.api_origin)?;
    let interval = Duration::from_secs(device.interval);
    Ok(DeviceGrantSession {
        account,
        oauth,
        device,
        started: Instant::now(),
        interval,
    })
}

/// Exchange the device code until the grant completes, the call budget runs
/// out, or the grant expires. A zero budget makes a single attempt.
pub(crate) fn poll_device_grant<S, N>(
    session: &mut DeviceGrantSession,
    store: &Store,
    credentials: &dyn CredentialStore,
    budget: Duration,
    mut sleep: S,
    mut now: N,
) -> Result<DeviceGrantPoll, CloudError>
where
    S: FnMut(Duration),
    N: FnMut() -> Instant,
{
    let budget_deadline = now().checked_add(budget);
    let device_deadline = session
        .started
        .checked_add(Duration::from_secs(session.device.expires_in))
        .ok_or_else(|| {
            CloudError::new(
                "CLOUD_INTEGRITY",
                "OAuth device authorization expiry is out of range.",
            )
        })?;
    loop {
        if now() >= device_deadline {
            return Err(device_expired());
        }
        match exchange_device_token(&session.oauth, &session.account.client_id, &session.device)? {
            DeviceExchange::Token(token) => {
                persist_connected(store, credentials, &session.account, token)?;
                return Ok(DeviceGrantPoll::Complete {
                    account: session.account.clone(),
                });
            }
            DeviceExchange::Pending => {}
            DeviceExchange::SlowDown => {
                session.interval = session.interval.saturating_add(Duration::from_secs(5));
                crate::progress::retry("device-wait", "slow_down", Some(session.interval));
            }
        }
        let current = now();
        let next_attempt = current
            .checked_add(session.interval)
            .unwrap_or(device_deadline);
        if next_attempt >= device_deadline {
            return Err(device_expired());
        }
        if budget_deadline.is_some_and(|limit| next_attempt >= limit) {
            return Ok(DeviceGrantPoll::Pending {
                retry_after_seconds: session.interval.as_secs(),
            });
        }
        let mut wait = session.interval;
        if let Some(limit) = budget_deadline {
            wait = wait.min(limit.saturating_duration_since(current));
        }
        let wait = wait.min(device_deadline.saturating_duration_since(current));
        crate::progress::tick(
            "device-wait",
            format!(
                "waiting for browser approval; next check in {}s",
                wait.as_secs()
            ),
        );
        sleep(wait);
    }
}

/// Build the stored credential, save the account sidecar, then bind the
/// credential; a credential-save failure removes the sidecar again.
fn persist_connected(
    store: &Store,
    credentials: &dyn CredentialStore,
    account: &CloudAccountV1,
    response: TokenResponse,
) -> Result<StoredTokensV1, CloudError> {
    let stored = stored_tokens(
        &account.api_origin,
        &account.issuer,
        &account.client_id,
        response,
    )?;
    save_account(store, account)?;
    // A fresh connect starts with empty ledgers: the account fingerprint has no
    // user identity, so a re-connect after switching accounts must never reuse
    // a ledger and skip syncing.
    let _ = super::sync::clear_sync_state(store);
    let _ = super::brain_state::clear(store);
    if let Err(error) = credentials.save(&account.api_origin, &stored) {
        let _ = local::remove_account(store);
        return Err(error);
    }
    Ok(stored)
}

pub(crate) fn status(store: &Store) -> Result<CloudOutput, CloudError> {
    status_with(store, &OsCredentialStore)
}

fn sync_status_lines<L: std::fmt::Display, P: std::fmt::Display>(
    last_sync: Option<&L>,
    pending_records: Option<&P>,
) -> String {
    match (last_sync, pending_records) {
        (Some(last), Some(pending)) => format!("Last sync: {last}\nPending records: {pending}"),
        (Some(last), None) => format!("Last sync: {last}"),
        (None, Some(pending)) => format!("Last sync: never\nPending records: {pending}"),
        (None, None) => "Last sync: never".to_owned(),
    }
}

fn status_with(
    store: &Store,
    credentials: &dyn CredentialStore,
) -> Result<CloudOutput, CloudError> {
    status_with_fetch(store, credentials, |api, token| {
        api.get_billing_overview(token)
    })
}

fn status_with_fetch<F>(
    store: &Store,
    credentials: &dyn CredentialStore,
    fetch_billing: F,
) -> Result<CloudOutput, CloudError>
where
    F: Fn(&CloudApi, &str) -> Result<Value, CloudError>,
{
    let sync_state = super::sync::sync_state_info(store);
    let staged_line = sync_state
        .staged
        .as_ref()
        .map_or_else(|| "unavailable".to_owned(), ToString::to_string);
    let sync_line = sync_status_lines(
        sync_state.last_sync.as_ref(),
        sync_state.pending_records.as_ref(),
    );
    let sync_line = format!("{sync_line}\nStaged changes: {staged_line}");
    let Some(account) = load_account(store)? else {
        return Ok(CloudOutput::success(
            "cloud status",
            json!({
                "connected": false,
                "api_origin": null,
                "issuer": null,
                "client_id": null,
                "granted_scopes": null,
                "last_sync": sync_state.last_sync,
                "pending_records": sync_state.pending_records,
                "staged": sync_state.staged,
            }),
            format!(
                "Cloud: not connected. Run `noesora cloud connect` to sync this knowledge base.\n{sync_line}"
            ),
        ));
    };
    let tokens = credentials.load(&account.api_origin)?;
    let connected = match &tokens {
        Some(tokens) => {
            validate_binding(&account, tokens)?;
            true
        }
        None => false,
    };
    let refreshed = tokens
        .clone()
        .and_then(|tokens| refresh_if_needed(credentials, &account, tokens).ok());
    let billing_summary = refreshed.as_ref().and_then(|tokens| {
        fetch_status_billing(&account, &tokens.access_token, &fetch_billing).ok()
    });
    let granted_scopes = refreshed
        .or(tokens)
        .and_then(|tokens| tokens.granted_scopes);
    let text = if connected {
        let mut text = format!(
            "Cloud: connected to {}.\nIssuer: {}\nClient: {}\nGranted scopes: {}\n{}",
            account.api_origin,
            account.issuer,
            account.client_id,
            scopes_text(granted_scopes.as_deref()),
            sync_line
        );
        if !granted_scopes.as_deref().is_some_and(has_kb_write) {
            text.push_str(&format!(
                "\nWarning: {}",
                kb_write_warning(granted_scopes.is_some())
            ));
        }
        if let Some(summary) = billing_summary {
            text.push('\n');
            text.push_str(&summary);
        }
        text
    } else {
        format!(
            "Cloud: not connected. Run `noesora cloud connect` to sign in and sync this knowledge base.\n{sync_line}"
        )
    };
    Ok(CloudOutput::success(
        "cloud status",
        json!({
            "connected": connected,
            "api_origin": account.api_origin,
            "issuer": account.issuer,
            "client_id": account.client_id,
            "granted_scopes": granted_scopes,
            "kb_write": granted_scopes.as_deref().map(has_kb_write),
            "last_sync": sync_state.last_sync,
            "pending_records": sync_state.pending_records,
            "staged": sync_state.staged,
        }),
        text,
    ))
}

fn fetch_status_billing<F>(
    account: &CloudAccountV1,
    token: &str,
    fetch_billing: &F,
) -> Result<String, CloudError>
where
    F: Fn(&CloudApi, &str) -> Result<Value, CloudError>,
{
    let api = CloudApi::new_with_timeouts(
        &account.api_origin,
        STATUS_BILLING_CONNECT_TIMEOUT,
        STATUS_BILLING_TIMEOUT,
    )?;
    let value = fetch_billing(&api, token)?;
    super::app::format_billing_status(&value)
}

pub(crate) fn logout(store: &Store) -> Result<CloudOutput, CloudError> {
    logout_with(store, &OsCredentialStore, &OsAgentStore, true)
}

pub(super) fn logout_with(
    store: &Store,
    credentials: &dyn CredentialStore,
    agents: &dyn AgentStore,
    attempt_revocation: bool,
) -> Result<CloudOutput, CloudError> {
    let Some(account) = load_account(store)? else {
        let _ = super::sync::clear_sync_state(store);
        let _ = super::brain_state::clear(store);
        return Ok(CloudOutput::success(
            "cloud logout",
            json!({"connected": false, "remote_revocation": "not_attempted"}),
            "Cloud: not connected.",
        ));
    };
    let (agent_revocation, agent_warning) =
        logout_agent(&account, credentials, agents, attempt_revocation)?;
    let _rotation_lock = account
        .oauth_resource
        .as_ref()
        .and_then(|_| credentials.lock_rotation(&account.api_origin).ok());
    // A corrupted credential must not prevent logout from removing it.
    let tokens = credentials.load(&account.api_origin).ok().flatten();
    let mut remote_revocation = "not_attempted";
    if attempt_revocation {
        if let Some(tokens) = &tokens {
            if validate_binding(&account, tokens).is_ok() {
                remote_revocation = if account.oauth_resource.is_some() {
                    let endpoint = format!("{}/oauth/revoke", account.issuer);
                    let (token, hint) = match tokens.refresh_token.as_deref() {
                        Some(refresh) => (refresh, "refresh_token"),
                        None => (tokens.access_token.as_str(), "access_token"),
                    };
                    if revoke_token(&endpoint, &account.client_id, token, hint).is_ok() {
                        "requested"
                    } else {
                        "failed"
                    }
                } else {
                    revoke_legacy_tokens(&account, tokens)
                };
            }
        }
    }
    credentials.remove(&account.api_origin)?;
    local::remove_account(store)?;
    let _ = super::sync::clear_sync_state(store);
    let _ = super::brain_state::clear(store);
    let mut output = CloudOutput::success(
        "cloud logout",
        json!({
            "connected": false,
            "remote_revocation": remote_revocation,
            "local_records_retained": true,
        }),
        "Cloud credential and account metadata removed. Local records were not changed.",
    );
    output.payload["agent_remote_revocation"] = json!(agent_revocation);
    if let Some(warning) = agent_warning {
        output.payload["agent_revocation_warning"] = json!(warning);
        output.diagnostics.push(warning.to_owned());
    }
    Ok(output)
}

fn revoke_legacy_tokens(account: &CloudAccountV1, tokens: &StoredTokensV1) -> &'static str {
    match discover_oauth(&account.issuer) {
        Ok(oauth) => match oauth.revocation_endpoint.as_deref() {
            Some(endpoint) => {
                let mut all_ok = true;
                if let Some(refresh) = tokens.refresh_token.as_deref() {
                    all_ok &= revoke_token(endpoint, &account.client_id, refresh, "refresh_token")
                        .is_ok();
                }
                all_ok &= revoke_token(
                    endpoint,
                    &account.client_id,
                    &tokens.access_token,
                    "access_token",
                )
                .is_ok();
                if all_ok {
                    "requested"
                } else {
                    "failed"
                }
            }
            None => "unsupported",
        },
        Err(_) => "unavailable",
    }
}

fn logout_agent(
    account: &CloudAccountV1,
    credentials: &dyn CredentialStore,
    agents: &dyn AgentStore,
    attempt_revocation: bool,
) -> Result<(&'static str, Option<&'static str>), CloudError> {
    let origin = &account.api_origin;
    let revocation = match agents.load(origin) {
        Ok(None) => return Ok(("not_needed", None)),
        Ok(Some(agent)) if attempt_revocation => match access_token_for(credentials, account) {
            Ok(token) => match CloudApi::new(origin)
                .and_then(|api| agent::revoke_remote(&api, &token, &agent.agent_id))
            {
                Ok(()) => "revoked",
                Err(_) => "failed",
            },
            Err(_) => "unavailable",
        },
        Ok(Some(_)) | Err(_) => "unavailable",
    };
    agents.remove(origin)?;
    let warning = (revocation != "revoked").then_some(
        "The local agent credential was removed, but remote revocation was not confirmed. Sign in and use `noesora agent list` and `noesora agent revoke` to revoke the agent.",
    );
    Ok((revocation, warning))
}

pub(crate) fn authenticated_token(store: &Store) -> Result<(CloudAccountV1, String), CloudError> {
    let account = load_account(store)?.ok_or_else(login_required)?;
    let token = access_token_for(&OsCredentialStore, &account)?;
    Ok((account, token))
}

pub(crate) fn access_token_for(
    credentials: &dyn CredentialStore,
    account: &CloudAccountV1,
) -> Result<String, CloudError> {
    let tokens = credentials
        .load(&account.api_origin)?
        .ok_or_else(login_required)?;
    let tokens = refresh_if_needed(credentials, account, tokens)?;
    Ok(tokens.access_token)
}

pub(crate) fn stored_credentials(
    credentials: &dyn CredentialStore,
    account: &CloudAccountV1,
) -> Result<Option<StoredTokensV1>, CloudError> {
    let tokens = credentials.load(&account.api_origin)?;
    if let Some(tokens) = &tokens {
        validate_binding(account, tokens)?;
    }
    Ok(tokens)
}

pub(crate) fn access_token_expired(tokens: &StoredTokensV1) -> bool {
    tokens.access_expires_at <= unix_now()
}

pub(super) fn login_required() -> CloudError {
    CloudError::new(
        "CLOUD_LOGIN_REQUIRED",
        "Cloud is not connected. Run `noesora cloud connect` first.",
    )
}

fn refresh_if_needed(
    credentials: &dyn CredentialStore,
    account: &CloudAccountV1,
    tokens: StoredTokensV1,
) -> Result<StoredTokensV1, CloudError> {
    validate_binding(account, &tokens)?;
    let mut now = unix_now();
    if tokens.access_expires_at > now.saturating_add(REFRESH_SKEW_SECONDS) {
        return Ok(tokens);
    }
    // Reusing a rotated refresh token revokes the entire grant. Another process
    // may have completed a refresh while this one was waiting for the lock.
    let _rotation_lock;
    let tokens = if account.oauth_resource.is_some() {
        _rotation_lock = credentials.lock_rotation(&account.api_origin)?;
        let latest = stored_credentials(credentials, account)?.ok_or_else(login_required)?;
        now = unix_now();
        if latest.access_expires_at > now.saturating_add(REFRESH_SKEW_SECONDS) {
            return Ok(latest);
        }
        latest
    } else {
        tokens
    };
    let refresh = tokens
        .refresh_token
        .as_deref()
        .filter(|refresh| !refresh.is_empty())
        .ok_or_else(|| {
            CloudError::new(
                "CLOUD_TOKEN_EXPIRED",
                "Cloud access expired and no refresh token is stored. Run `noesora cloud connect` again.",
            )
        })?;
    if tokens
        .refresh_expires_at
        .is_some_and(|expires| expires <= now)
    {
        return Err(CloudError::new(
            "CLOUD_TOKEN_EXPIRED",
            "Cloud refresh expired. Run `noesora cloud connect` again.",
        ));
    }
    let endpoint = if account.oauth_resource.is_some() {
        format!("{}/oauth/token", account.issuer)
    } else {
        discover_oauth(&account.issuer)?.token_endpoint
    };
    let refreshed = request_refresh_token(
        &endpoint,
        &account.client_id,
        refresh,
        account.oauth_resource.as_deref(),
    )?;
    let old_refresh = tokens.refresh_token.clone();
    let old_refresh_expiry = tokens.refresh_expires_at;
    let mut updated = stored_tokens(
        &account.api_origin,
        &account.issuer,
        &account.client_id,
        refreshed,
    )?;
    if updated.refresh_token.is_none() {
        updated.refresh_token = old_refresh;
    }
    if updated.refresh_expires_at.is_none() {
        updated.refresh_expires_at = old_refresh_expiry;
    }
    if updated.granted_scopes.is_none() {
        updated.granted_scopes = tokens.granted_scopes;
    }
    validate_binding(account, &updated)?;
    credentials.save(&account.api_origin, &updated)?;
    Ok(updated)
}

#[derive(Clone)]
struct OAuthMetadata {
    device_authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: Option<String>,
}

struct DeviceAuthorization {
    // Process memory only. Never serialized, printed, or included in diagnostics.
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    interval: u64,
}

struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    refresh_expires_in: Option<u64>,
    token_type: String,
    granted_scopes: Option<Vec<String>>,
}

fn stored_tokens(
    api_origin: &str,
    issuer: &str,
    client_id: &str,
    response: TokenResponse,
) -> Result<StoredTokensV1, CloudError> {
    if !response.token_type.eq_ignore_ascii_case("bearer")
        || response.access_token.is_empty()
        || response.expires_in == 0
    {
        return Err(CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth token response did not contain a usable bearer token.",
        ));
    }
    let now = unix_now();
    Ok(StoredTokensV1 {
        schema: CREDENTIAL_SCHEMA.to_owned(),
        api_origin: api_origin.to_owned(),
        issuer: issuer.to_owned(),
        client_id: client_id.to_owned(),
        access_token: response.access_token,
        refresh_token: response.refresh_token,
        access_expires_at: now.saturating_add(response.expires_in),
        refresh_expires_at: response
            .refresh_expires_in
            .map(|seconds| now.saturating_add(seconds)),
        token_type: "Bearer".to_owned(),
        granted_scopes: response.granted_scopes,
    })
}

fn discover_oauth(issuer: &str) -> Result<OAuthMetadata, CloudError> {
    let issuer_url = parse_issuer(issuer)?;
    let discovery = discovery_url(&issuer_url);
    let response = oauth_http_client()?
        .get(discovery)
        .header(ACCEPT, "application/json")
        .send()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_OFFLINE",
                "OAuth discovery metadata could not be reached.",
            )
        })?;
    if !response.status().is_success() {
        return Err(CloudError::new(
            "OAUTH_METADATA_UNAVAILABLE",
            "OAuth discovery metadata request failed.",
        ));
    }
    let value: Value = response.json().map_err(|_| {
        CloudError::new("CLOUD_INTEGRITY", "OAuth discovery metadata was malformed.")
    })?;
    let object = value.as_object().ok_or_else(|| {
        CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth discovery metadata is not an object.",
        )
    })?;
    let issuer_value = string_field(object, "issuer", "OAuth discovery")?;
    let device_endpoint = string_field(object, "device_authorization_endpoint", "OAuth discovery")?;
    let token_endpoint = string_field(object, "token_endpoint", "OAuth discovery")?;
    let grants = object
        .get("grant_types_supported")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CloudError::new(
                "OAUTH_DEVICE_GRANT_UNSUPPORTED",
                "OAuth discovery metadata does not advertise supported grant types.",
            )
        })?;
    if issuer_value != issuer
        || !grants
            .iter()
            .any(|grant| grant.as_str() == Some(DEVICE_GRANT))
    {
        return Err(CloudError::new(
            "OAUTH_DEVICE_GRANT_UNSUPPORTED",
            "OAuth issuer or device grant metadata did not match.",
        ));
    }
    if !api::endpoint_is_secure(&device_endpoint) || !api::endpoint_is_secure(&token_endpoint) {
        return Err(CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth metadata contained a non-TLS or non-loopback endpoint.",
        ));
    }
    let revocation_endpoint = object
        .get("revocation_endpoint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if revocation_endpoint
        .as_deref()
        .is_some_and(|endpoint| !api::endpoint_is_secure(endpoint))
    {
        return Err(CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth metadata contained an insecure revocation endpoint.",
        ));
    }
    Ok(OAuthMetadata {
        device_authorization_endpoint: device_endpoint,
        token_endpoint,
        revocation_endpoint,
    })
}

fn discovery_url(issuer: &Url) -> Url {
    let mut url = issuer.clone();
    let path = issuer.path().trim_end_matches('/');
    url.set_path(&format!("{path}/.well-known/openid-configuration"));
    url.set_query(None);
    url.set_fragment(None);
    url
}

fn parse_issuer(value: &str) -> Result<Url, CloudError> {
    let url = Url::parse(value)
        .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "OAuth issuer is malformed."))?;
    let loopback = url
        .host_str()
        .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]"));
    if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth issuer must be a secure absolute URI.",
        ));
    }
    Ok(url)
}

fn request_device_authorization(
    oauth: &OAuthMetadata,
    client_id: &str,
    resource: &str,
) -> Result<DeviceAuthorization, CloudError> {
    let scope = [ORG_READ_SCOPE, OFFLINE_ACCESS_SCOPE].join(" ");
    let response = oauth_http_client()?
        .post(&oauth.device_authorization_endpoint)
        .header(ACCEPT, "application/json")
        .form(&[
            ("client_id", client_id),
            ("scope", scope.as_str()),
            ("resource", resource),
        ])
        .send()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_OFFLINE",
                "OAuth device authorization endpoint could not be reached.",
            )
        })?;
    if !response.status().is_success() {
        return Err(oauth_response_error(response));
    }
    let value: Value = response.json().map_err(|_| {
        CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth device authorization response was malformed.",
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth device authorization response is not an object.",
        )
    })?;
    let device_code = string_field(object, "device_code", "device authorization")?;
    let user_code = string_field(object, "user_code", "device authorization")?;
    let verification_uri = string_field(object, "verification_uri", "device authorization")?;
    let verification_uri_complete = object
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let expires_in = object
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            CloudError::new(
                "CLOUD_INTEGRITY",
                "OAuth device authorization expiry is invalid.",
            )
        })?;
    let interval = match object.get("interval") {
        None | Some(Value::Null) => 5,
        Some(value) => value.as_u64().ok_or_else(|| {
            CloudError::new("CLOUD_INTEGRITY", "OAuth polling interval is invalid.")
        })?,
    };
    if !api::endpoint_is_secure(&verification_uri)
        || verification_uri_complete
            .as_deref()
            .is_some_and(|uri| !api::endpoint_is_secure(uri))
    {
        return Err(CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth verification URI is not a TLS provider URI.",
        ));
    }
    Ok(DeviceAuthorization {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        expires_in,
        interval,
    })
}

fn device_instructions(device: &DeviceAuthorization) -> String {
    let mut text = format!(
        "Noesora Cloud sign-in\nVerification URI: {}\nUser code: {}",
        device.verification_uri, device.user_code
    );
    if let Some(complete) = &device.verification_uri_complete {
        text.push_str(&format!("\nVerification URI complete: {complete}"));
    }
    text.push_str("\nEnter the user code above if prompted. Tokens are not printed.");
    text
}

enum DeviceExchange {
    Token(TokenResponse),
    Pending,
    SlowDown,
}

/// One device-code exchange at the token endpoint. Errors are final OAuth
/// failures; `Pending` and `SlowDown` mean the caller should poll again.
fn exchange_device_token(
    oauth: &OAuthMetadata,
    client_id: &str,
    device: &DeviceAuthorization,
) -> Result<DeviceExchange, CloudError> {
    let response = oauth_http_client()?
        .post(&oauth.token_endpoint)
        .header(ACCEPT, "application/json")
        .form(&[
            ("grant_type", DEVICE_GRANT),
            ("device_code", device.device_code.as_str()),
            ("client_id", client_id),
        ])
        .send()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_OFFLINE",
                "OAuth token endpoint could not be reached; no token success was assumed.",
            )
        })?;
    match token_endpoint_response(response)? {
        Ok(token) => Ok(DeviceExchange::Token(token)),
        Err(code) if code == "authorization_pending" => Ok(DeviceExchange::Pending),
        Err(code) if code == "slow_down" => Ok(DeviceExchange::SlowDown),
        Err(code) if code == "access_denied" => Err(CloudError::new(
            "OAUTH_ACCESS_DENIED",
            "Cloud device authorization was denied.",
        )),
        Err(code) if code == "expired_token" => Err(device_expired()),
        Err(_) => Err(CloudError::new(
            "OAUTH_TOKEN_FAILED",
            "OAuth device authorization failed.",
        )),
    }
}

fn device_expired() -> CloudError {
    CloudError::new(
        "OAUTH_DEVICE_EXPIRED",
        "The device authorization code expired before authorization completed.",
    )
}

fn request_refresh_token(
    endpoint: &str,
    client_id: &str,
    refresh_token: &str,
    resource: Option<&str>,
) -> Result<TokenResponse, CloudError> {
    let mut form = vec![
        ("grant_type", REFRESH_GRANT),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if let Some(resource) = resource {
        form.push(("resource", resource));
    }
    request_oauth_token(
        endpoint,
        &form,
        "CLOUD_TOKEN_EXPIRED",
        "Cloud refresh was rejected. Run `noesora cloud connect` again.",
    )
}

fn request_oauth_token(
    endpoint: &str,
    form: &[(&str, &str)],
    rejection_code: &str,
    rejection_message: &str,
) -> Result<TokenResponse, CloudError> {
    let response = oauth_http_client()?
        .post(endpoint)
        .header(ACCEPT, "application/json")
        .form(form)
        .send()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_OFFLINE",
                "OAuth token endpoint could not be reached.",
            )
        })?;
    match token_endpoint_response(response)? {
        Ok(token) => Ok(token),
        Err(_) => Err(CloudError::new(rejection_code, rejection_message)),
    }
}

fn token_endpoint_response(
    response: Response,
) -> Result<Result<TokenResponse, String>, CloudError> {
    let success = response.status().is_success();
    let value: Value = response
        .json()
        .map_err(|_| CloudError::new("CLOUD_INTEGRITY", "OAuth token response was malformed."))?;
    let object = value.as_object().ok_or_else(|| {
        CloudError::new("CLOUD_INTEGRITY", "OAuth token response is not an object.")
    })?;
    if !success || object.contains_key("error") {
        return Ok(Err(object
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("oauth_error")
            .to_owned()));
    }
    let access_token = string_field(object, "access_token", "token response")?;
    let token_type = string_field(object, "token_type", "token response")?;
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(CloudError::new(
            "CLOUD_INTEGRITY",
            "OAuth token response did not contain a bearer token.",
        ));
    }
    let expires_in = object
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            CloudError::new("CLOUD_INTEGRITY", "OAuth access token expiry is invalid.")
        })?;
    let refresh_token = object
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let refresh_expires_in = object
        .get("refresh_expires_in")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0);
    let granted_scopes = object
        .get("scope")
        .and_then(Value::as_str)
        .and_then(|scope| {
            scope
                .split_ascii_whitespace()
                .map(|scope| api::is_oauth_scope(scope).then(|| scope.to_owned()))
                .collect()
        });
    Ok(Ok(TokenResponse {
        access_token,
        refresh_token,
        expires_in,
        refresh_expires_in,
        token_type,
        granted_scopes,
    }))
}

fn revoke_token(
    endpoint: &str,
    client_id: &str,
    token: &str,
    hint: &str,
) -> Result<(), CloudError> {
    let response = oauth_http_client()?
        .post(endpoint)
        .form(&[
            ("token", token),
            ("client_id", client_id),
            ("token_type_hint", hint),
        ])
        .send()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_OFFLINE",
                "OAuth revocation endpoint could not be reached.",
            )
        })?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(CloudError::new(
            "OAUTH_REVOCATION_FAILED",
            "OAuth provider did not confirm token revocation.",
        ))
    }
}

fn oauth_http_client() -> Result<Client, CloudError> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("noesora/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| {
            CloudError::new(
                "CLOUD_CLIENT_FAILED",
                "Could not initialize the OAuth HTTPS client.",
            )
        })
}

fn oauth_response_error(response: Response) -> CloudError {
    let status = response.status().as_u16();
    let value: Result<Value, _> = response.json();
    let code = value
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .filter(|error| !error.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "OAUTH_DEVICE_AUTHORIZATION_FAILED".to_owned());
    CloudError::new(code, "OAuth device authorization request failed.").with_http(status)
}

fn string_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<String, CloudError> {
    object
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            CloudError::new(
                "CLOUD_INTEGRITY",
                format!("{context} metadata omitted a valid {field}."),
            )
        })
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryCredentialStore(
    std::sync::Mutex<std::collections::HashMap<String, StoredTokensV1>>,
    std::sync::Mutex<()>,
);

#[cfg(test)]
impl RotationLock for std::sync::MutexGuard<'_, ()> {}

#[cfg(test)]
pub(crate) fn test_account(api_origin: &str) -> CloudAccountV1 {
    CloudAccountV1 {
        schema: ACCOUNT_SCHEMA.to_owned(),
        api_origin: api_origin.to_owned(),
        issuer: api_origin.to_owned(),
        client_id: "fixture-public-client".to_owned(),
        oauth_resource: None,
    }
}

#[cfg(test)]
pub(crate) fn test_tokens(
    account: &CloudAccountV1,
    access_token: &str,
    access_expires_at: u64,
    refresh_token: Option<&str>,
) -> StoredTokensV1 {
    StoredTokensV1 {
        schema: CREDENTIAL_SCHEMA.to_owned(),
        api_origin: account.api_origin.clone(),
        issuer: account.issuer.clone(),
        client_id: account.client_id.clone(),
        access_token: access_token.to_owned(),
        refresh_token: refresh_token.map(str::to_owned),
        access_expires_at,
        refresh_expires_at: Some(u64::MAX),
        token_type: "Bearer".to_owned(),
        granted_scopes: None,
    }
}

#[cfg(test)]
impl CredentialStore for MemoryCredentialStore {
    fn load(&self, api_origin: &str) -> Result<Option<StoredTokensV1>, CloudError> {
        Ok(self
            .0
            .lock()
            .expect("memory credential lock")
            .get(api_origin)
            .cloned())
    }

    fn save(&self, api_origin: &str, tokens: &StoredTokensV1) -> Result<(), CloudError> {
        self.0
            .lock()
            .expect("memory credential lock")
            .insert(api_origin.to_owned(), tokens.clone());
        Ok(())
    }

    fn remove(&self, api_origin: &str) -> Result<(), CloudError> {
        self.0
            .lock()
            .expect("memory credential lock")
            .remove(api_origin);
        Ok(())
    }

    fn lock_rotation(&self, _api_origin: &str) -> Result<Box<dyn RotationLock + '_>, CloudError> {
        Ok(Box::new(self.1.lock().expect("memory rotation lock")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::test_support::{form_fields, TempStore, TestReply, TestServer};
    use std::cell::Cell;
    use std::fs;

    fn auth_metadata(origin: &str) -> Value {
        json!({
            "schema": "noesora.auth-metadata/v1",
            "issuer": origin,
            "client_id": "fixture-public-client",
            "api_origin": origin,
            "required_scopes": ["user:org:read"],
        })
    }

    const CLI_SCOPES: &str = "mcp:connect kb:read kb:write kb:skills:read kb:skills:write kb:delete kb:skills:export kb:skills:import brain:read brain:write";

    fn cli_auth_metadata(origin: &str) -> Value {
        let scopes = CLI_SCOPES.split_ascii_whitespace().collect::<Vec<_>>();
        json!({
            "schema": "noesora.auth-metadata/v1",
            "issuer": "https://accounts.example.invalid",
            "client_id": null,
            "api_origin": origin,
            "required_scopes": ["user:org:read"],
            "sync_scopes": ["user:org:read", "user:kb:write"],
            "cli_oauth": {
                "issuer": origin,
                "client_id": "noesora-cli",
                "authorization_endpoint": format!("{origin}/oauth/authorize"),
                "token_endpoint": format!("{origin}/oauth/token"),
                "revocation_endpoint": format!("{origin}/oauth/revoke"),
                "resource": format!("{origin}/granular-mcp"),
                "scopes_supported": scopes,
                "default_scopes": scopes,
                "redirect_uri_pattern": "http://127.0.0.1:<port>/callback",
                "code_challenge_methods_supported": ["S256"],
            }
        })
    }

    fn callback(
        authorize: &Url,
        state_override: Option<&str>,
        key: &str,
        value: &str,
    ) -> std::thread::JoinHandle<(u16, String)> {
        let query: std::collections::HashMap<_, _> = authorize.query_pairs().collect();
        let mut redirect = Url::parse(&query["redirect_uri"]).unwrap();
        assert_eq!(redirect.host_str(), Some("127.0.0.1"));
        assert!(redirect.port().is_some());
        assert_eq!(redirect.path(), "/callback");
        redirect
            .query_pairs_mut()
            .append_pair("state", state_override.unwrap_or(&query["state"]))
            .append_pair(key, value);
        std::thread::spawn(move || {
            let response = oauth_http_client().unwrap().get(redirect).send().unwrap();
            (response.status().as_u16(), response.text().unwrap())
        })
    }

    fn approve(authorize: &Url) {
        let _ = callback(authorize, None, "code", "fixture-authorization-code");
    }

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

    fn offline_billing(_api: &CloudApi, _token: &str) -> Result<Value, CloudError> {
        Err(CloudError::new("CLOUD_OFFLINE", "offline"))
    }

    fn token_reply() -> Value {
        json!({
            "access_token": "fixture-access-token",
            "refresh_token": "fixture-refresh-token",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_expires_in": 7200,
            "scope": "mcp:connect kb:read kb:write",
        })
    }

    #[test]
    fn pkce_grant_requests_contract_scopes_and_stores_bound_tokens_in_keyring() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use sha2::{Digest, Sha256};

        let temp = TempStore::new();
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(cli_auth_metadata(origin)),
                TestReply::json(token_reply()),
            ]
        });
        let origin = server.origin.clone();
        let credentials = MemoryCredentialStore::default();
        let mut authorization_url = None;
        let mut browser = None;
        let output = connect_with(&temp.store, &origin, &credentials, |url| {
            authorization_url = Some(url.clone());
            browser = Some(callback(url, None, "code", "fixture-authorization-code"));
        })
        .expect("complete PKCE flow");
        let (status, html) = browser.unwrap().join().unwrap();
        assert_eq!(status, 200);
        assert!(html.contains("Return to your terminal"));
        assert!(!html.contains("fixture-authorization-code"));
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["command"], "cloud connect");
        assert_eq!(output.payload["connected"], true);
        assert_eq!(output.payload["api_origin"], origin);
        assert_eq!(output.payload["sync"]["records"], 0);
        assert_eq!(output.payload["sync"]["failed"], 0);
        assert_eq!(
            output.payload["granted_scopes"],
            json!(["mcp:connect", "kb:read", "kb:write"])
        );
        assert!(output.payload.get("warning").is_none());
        assert!(output.text.contains("Connected to Noesora Cloud"));
        assert!(output
            .text
            .contains("Granted scopes: mcp:connect kb:read kb:write\n"));
        assert!(output.text.contains("mcpServers"));
        assert!(output.text.contains("\"cloud\",\"mcp\""));

        let stored = credentials
            .load(&origin)
            .expect("load memory credential")
            .expect("credential saved after login");
        assert_eq!(stored.access_token, "fixture-access-token");
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("fixture-refresh-token")
        );
        assert_eq!(stored.api_origin, origin);
        assert_eq!(stored.issuer, origin);
        assert_eq!(stored.client_id, "noesora-cli");
        let account = load_account(&temp.store)
            .expect("load account")
            .expect("account sidecar exists");
        assert_eq!(account.api_origin, origin);
        assert_eq!(account.issuer, origin);
        assert_eq!(account.client_id, "noesora-cli");
        assert_eq!(
            account.oauth_resource,
            Some(format!("{origin}/granular-mcp"))
        );
        let sidecar = fs::read_to_string(temp.store.root().join("cloud/account.json"))
            .expect("read account sidecar");
        assert!(sidecar.contains("noesora-cli"));
        assert!(!sidecar.contains("fixture-access-token"));
        assert!(!sidecar.contains("fixture-refresh-token"));
        assert!(!sidecar.contains("private-device-code"));
        assert!(!sidecar.contains("fixture-authorization-code"));

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/auth/metadata");
        let url = authorization_url.unwrap();
        assert_eq!(url.origin().ascii_serialization(), origin);
        assert_eq!(url.path(), "/oauth/authorize");
        let query = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(query["client_id"], "noesora-cli");
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["scope"], CLI_SCOPES);
        assert_eq!(query["resource"], format!("{origin}/granular-mcp"));
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(query["state"].as_bytes())
                .unwrap()
                .len(),
            32
        );
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/oauth/token");
        let form = form_fields(&requests[1].body);
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "fixture-authorization-code");
        assert_eq!(form["client_id"], query["client_id"]);
        assert_eq!(form["redirect_uri"], query["redirect_uri"]);
        assert_eq!(form["resource"], query["resource"]);
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(&form["code_verifier"])
                .unwrap()
                .len(),
            32
        );
        assert_ne!(form["code_verifier"], query["state"]);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
            query["code_challenge"]
        );
        assert!(!form.contains_key("client_secret"));
        assert!(!sidecar.contains(&form["code_verifier"]));
    }

    #[test]
    fn connect_warns_when_kb_write_was_not_confirmed() {
        for (scope, expected_scopes, expected_text) in [
            (
                Some(json!("mcp:connect kb:read kb:delete kb:write:other")),
                json!(["mcp:connect", "kb:read", "kb:delete", "kb:write:other"]),
                "mcp:connect kb:read kb:delete kb:write:other",
            ),
            (Some(json!("")), json!([]), "(none)"),
            (None, Value::Null, "(not reported)"),
            (
                Some(json!(["user:kb:write"])),
                Value::Null,
                "(not reported)",
            ),
        ] {
            let temp = TempStore::new();
            let server = TestServer::start_with(|origin| {
                let mut token = token_reply();
                if let Some(scope) = scope {
                    token["scope"] = scope;
                } else {
                    token.as_object_mut().unwrap().remove("scope");
                }
                vec![
                    TestReply::json(cli_auth_metadata(origin)),
                    TestReply::json(token),
                ]
            });
            let credentials = MemoryCredentialStore::default();
            let output = connect_with(&temp.store, &server.origin, &credentials, approve)
                .expect("the OAuth connection should still succeed");
            assert_eq!(output.payload["connected"], true);
            assert_eq!(output.payload["granted_scopes"], expected_scopes);
            assert!(output
                .text
                .contains(&format!("Granted scopes: {expected_text}\n")));
            let warning = output.payload["warning"].as_str().expect("scope warning");
            assert!(output.text.contains(&format!("Warning: {warning}")));
            for part in [
                "Cloud KB sync is not ready",
                "kb:write",
                "`noesora cloud logout`, then `noesora cloud connect`",
            ] {
                assert!(warning.contains(part), "{warning}");
            }
            assert!(output.payload["sync"].is_null());
            assert_eq!(server.finish().len(), 2);
        }
    }

    #[test]
    fn connect_rejects_missing_org_read_or_malformed_metadata_scopes() {
        for scopes in [
            json!(["user:kb:write"]),
            json!(["user:org:read", "user:kb:read user:kb:write"]),
        ] {
            let temp = TempStore::new();
            let server = TestServer::start_with(|origin| {
                let mut metadata = auth_metadata(origin);
                metadata["required_scopes"] = scopes;
                vec![TestReply::json(metadata)]
            });
            let credentials = MemoryCredentialStore::default();
            let error = match connect_with(&temp.store, &server.origin, &credentials, |_| {}) {
                Err(error) => error,
                Ok(_) => panic!("invalid auth metadata scopes must fail"),
            };
            assert_eq!(error.code, "CLOUD_INTEGRITY");
            assert_eq!(server.finish().len(), 1);
        }
    }

    #[test]
    fn connect_progress_reports_stages_without_secrets() {
        let temp = TempStore::new();
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(cli_auth_metadata(origin)),
                TestReply::json(token_reply()),
            ]
        });
        let credentials = MemoryCredentialStore::default();
        let progress_buffer = crate::progress::test_support::configure(
            crate::progress::ProgressMode::Always,
            false,
            false,
            true,
            false,
        );
        let output = connect_with(&temp.store, &server.origin, &credentials, approve)
            .expect("connect with progress");
        let log = progress_buffer.text();
        crate::progress::reset();

        assert_eq!(output.exit, ExitCode::SUCCESS);
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["connected"], true);
        for expected in [
            "• auth:",
            "browser-wait",
            "✓ browser-wait",
            "initial-sync",
            "✓ initial-sync",
            "records",
        ] {
            assert!(
                log.contains(expected),
                "progress log missing {expected:?}:\n{log}"
            );
        }
        for secret in [
            "fixture-authorization-code",
            "fixture-access-token",
            "fixture-refresh-token",
            "code_challenge",
            "redirect_uri",
            "://",
        ] {
            assert!(
                !log.contains(secret),
                "progress log leaked {secret:?}:\n{log}"
            );
        }
        assert_eq!(server.finish().len(), 2);
    }

    #[test]
    fn device_poll_honors_slow_down_interval_before_success() {
        let server = TestServer::start({
            let token = json!({
                "access_token": "fixture-token",
                "refresh_token": "fixture-refresh",
                "token_type": "Bearer",
                "expires_in": 3600,
            });
            vec![
                TestReply::status_json(400, json!({"error": "authorization_pending"})),
                TestReply::status_json(400, json!({"error": "slow_down"})),
                TestReply::status_json(400, json!({"error": "authorization_pending"})),
                TestReply::json(token),
            ]
        });
        let origin = server.origin.clone();
        let oauth = OAuthMetadata {
            device_authorization_endpoint: format!("{origin}/oauth/device_authorization"),
            token_endpoint: format!("{origin}/oauth/token"),
            revocation_endpoint: None,
        };
        let device = DeviceAuthorization {
            device_code: "private-device-code".to_owned(),
            user_code: "ABCD-EFGH".to_owned(),
            verification_uri: format!("{origin}/device"),
            verification_uri_complete: None,
            expires_in: 100,
            interval: 1,
        };
        let elapsed = Cell::new(Duration::ZERO);
        let started = Instant::now();
        let mut sleep = |duration: Duration| {
            elapsed.set(elapsed.get().saturating_add(duration));
        };
        let mut now = || started + elapsed.get();
        let mut session = DeviceGrantSession {
            account: test_account(&origin),
            oauth,
            interval: Duration::from_secs(device.interval),
            device,
            started,
        };
        let temp = TempStore::new();
        let credentials = MemoryCredentialStore::default();
        let result = poll_device_grant(
            &mut session,
            &temp.store,
            &credentials,
            Duration::from_secs(60),
            &mut sleep,
            &mut now,
        )
        .expect("pending then slow_down then token");
        assert!(matches!(result, DeviceGrantPoll::Complete { .. }));
        let token = credentials.load(&origin).unwrap().unwrap();
        assert_eq!(token.access_token, "fixture-token");
        assert_eq!(elapsed.get(), Duration::from_secs(13));
        let requests = server.finish();
        assert_eq!(requests.len(), 4);
        for request in &requests {
            assert_eq!(request.path, "/oauth/token");
            let form = form_fields(&request.body);
            assert_eq!(form["grant_type"], DEVICE_GRANT);
            assert_eq!(form["client_id"], "fixture-public-client");
            assert_eq!(form["device_code"], "private-device-code");
        }
    }

    #[test]
    fn device_grant_expires_without_polling_after_the_deadline() {
        let server = TestServer::start(vec![]);
        let origin = server.origin.clone();
        let oauth = OAuthMetadata {
            device_authorization_endpoint: format!("{origin}/oauth/device_authorization"),
            token_endpoint: format!("{origin}/oauth/token"),
            revocation_endpoint: None,
        };
        let device = DeviceAuthorization {
            device_code: "private-device-code".to_owned(),
            user_code: "ABCD-EFGH".to_owned(),
            verification_uri: format!("{origin}/device"),
            verification_uri_complete: None,
            expires_in: 1,
            interval: 5,
        };
        let elapsed = Cell::new(Duration::ZERO);
        let started = Instant::now();
        let mut sleep = |duration: Duration| {
            elapsed.set(elapsed.get().saturating_add(duration));
        };
        let mut now = || started + Duration::from_secs(1) + elapsed.get();
        let mut session = DeviceGrantSession {
            account: test_account(&origin),
            oauth,
            interval: Duration::from_secs(device.interval),
            device,
            started,
        };
        let temp = TempStore::new();
        let credentials = MemoryCredentialStore::default();
        let error = match poll_device_grant(
            &mut session,
            &temp.store,
            &credentials,
            Duration::from_secs(60),
            &mut sleep,
            &mut now,
        ) {
            Err(error) => error,
            Ok(_) => panic!("device authorization must expire before the first poll"),
        };
        assert_eq!(error.code, "OAUTH_DEVICE_EXPIRED");
        assert_eq!(elapsed.get(), Duration::ZERO);
        assert!(server.finish().is_empty());
    }

    #[test]
    fn device_poll_reports_access_denied() {
        let server = TestServer::start(vec![TestReply::status_json(
            400,
            json!({"error": "access_denied"}),
        )]);
        let origin = server.origin.clone();
        let oauth = OAuthMetadata {
            device_authorization_endpoint: format!("{origin}/oauth/device_authorization"),
            token_endpoint: format!("{origin}/oauth/token"),
            revocation_endpoint: None,
        };
        let device = DeviceAuthorization {
            device_code: "private-device-code".to_owned(),
            user_code: "ABCD-EFGH".to_owned(),
            verification_uri: format!("{origin}/device"),
            verification_uri_complete: None,
            expires_in: 60,
            interval: 0,
        };
        let started = Instant::now();
        let elapsed = Cell::new(Duration::ZERO);
        let mut sleep = |duration: Duration| {
            elapsed.set(elapsed.get().saturating_add(duration));
        };
        let mut now = || started + elapsed.get();
        let mut session = DeviceGrantSession {
            account: test_account(&origin),
            oauth,
            interval: Duration::from_secs(device.interval),
            device,
            started,
        };
        let temp = TempStore::new();
        let credentials = MemoryCredentialStore::default();
        let error = match poll_device_grant(
            &mut session,
            &temp.store,
            &credentials,
            Duration::from_secs(60),
            &mut sleep,
            &mut now,
        ) {
            Err(error) => error,
            Ok(_) => panic!("denied authorization must fail"),
        };
        assert_eq!(error.code, "OAUTH_ACCESS_DENIED");
        assert_eq!(server.finish().len(), 1);
    }

    #[test]
    fn pkce_rejects_mismatched_state_and_denial_before_token_exchange() {
        for (state, param, value, expected_error) in [
            (
                Some("wrong-state"),
                "code",
                "fixture-code",
                "OAUTH_STATE_MISMATCH",
            ),
            (None, "error", "access_denied", "OAUTH_ACCESS_DENIED"),
            (None, "code", "", "OAUTH_CALLBACK_INVALID"),
        ] {
            let temp = TempStore::new();
            let credentials = MemoryCredentialStore::default();
            let server =
                TestServer::start_with(|origin| vec![TestReply::json(cli_auth_metadata(origin))]);
            let mut browser = None;
            let result = connect_with(&temp.store, &server.origin, &credentials, |url| {
                browser = Some(callback(url, state, param, value));
            });
            assert_eq!(result.err().unwrap().code, expected_error);
            let (status, html) = browser.unwrap().join().unwrap();
            assert_eq!(status, 400);
            assert!(html.contains("Authorization was not completed"));
            assert!(credentials.load(&server.origin).unwrap().is_none());
            assert!(load_account(&temp.store).unwrap().is_none());
            assert_eq!(server.finish().len(), 1);
        }
    }

    #[test]
    fn pkce_connect_does_not_fall_back_to_device_auth() {
        let temp = TempStore::new();
        let credentials = MemoryCredentialStore::default();
        let server = TestServer::start_with(|origin| vec![TestReply::json(auth_metadata(origin))]);
        let result = connect_with(&temp.store, &server.origin, &credentials, |_| {
            panic!("must not open the browser without CLI OAuth metadata");
        });
        assert_eq!(result.err().unwrap().code, "CLOUD_OAUTH_UNAVAILABLE");
        assert_eq!(server.finish().len(), 1);
    }

    fn cli_test_account(origin: &str) -> CloudAccountV1 {
        CloudAccountV1 {
            client_id: CLI_OAUTH_CLIENT_ID.to_owned(),
            oauth_resource: Some(format!("{origin}/granular-mcp")),
            ..test_account(origin)
        }
    }

    #[test]
    fn pkce_refresh_serializes_rotation_and_persists_the_new_grant() {
        let server = TestServer::start(vec![TestReply::json(json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "mcp:connect kb:read",
        }))]);
        let account = cli_test_account(&server.origin);
        let credentials = MemoryCredentialStore::default();
        let mut expired = test_tokens(&account, "old-access", 0, Some("old-refresh"));
        expired.granted_scopes = Some(vec!["kb:read".to_owned(), "kb:write".to_owned()]);
        credentials.save(&account.api_origin, &expired).unwrap();
        // Both callers loaded the same expired credential before either refreshed it.
        for _ in 0..2 {
            let refreshed = refresh_if_needed(&credentials, &account, expired.clone()).unwrap();
            assert_eq!(refreshed.access_token, "new-access");
            assert_eq!(refreshed.refresh_token.as_deref(), Some("new-refresh"));
            assert_eq!(
                refreshed.granted_scopes.unwrap(),
                ["mcp:connect", "kb:read"]
            );
        }
        assert_eq!(
            access_token_for(&credentials, &account).unwrap(),
            "new-access"
        );
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/oauth/token");
        assert_eq!(requests[0].method, "POST");
        let form = form_fields(&requests[0].body);
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["client_id"], CLI_OAUTH_CLIENT_ID);
        assert_eq!(form["resource"], account.oauth_resource.unwrap());
        assert_eq!(form["refresh_token"], "old-refresh");
        assert!(!form.contains_key("client_secret"));
    }

    #[test]
    fn pkce_logout_revokes_best_effort_and_clears_credentials() {
        for (status, refresh, expected) in
            [(200, Some("refresh"), "requested"), (503, None, "failed")]
        {
            let temp = TempStore::new();
            let server = TestServer::start(vec![TestReply::status_json(status, json!({}))]);
            let credentials = MemoryCredentialStore::default();
            let account = cli_test_account(&server.origin);
            save_account(&temp.store, &account).unwrap();
            credentials
                .save(
                    &account.api_origin,
                    &test_tokens(&account, "access", u64::MAX, refresh),
                )
                .unwrap();
            let output = logout_with(
                &temp.store,
                &credentials,
                &super::super::harness_tests::MemoryAgentStore::default(),
                true,
            )
            .unwrap();
            assert_eq!(output.payload["remote_revocation"], expected);
            assert!(!output.payload["connected"].as_bool().unwrap());
            assert!(credentials.load(&account.api_origin).unwrap().is_none());
            assert!(load_account(&temp.store).unwrap().is_none());
            let requests = server.finish();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[0].path, "/oauth/revoke");
            let form = form_fields(&requests[0].body);
            assert_eq!(form["client_id"], CLI_OAUTH_CLIENT_ID);
            assert_eq!(form["token"], refresh.unwrap_or("access"));
            assert!(!form.contains_key("client_secret"));
        }
    }

    #[test]
    fn status_reports_granted_scopes_and_missing_write_access() {
        let temp = TempStore::new();
        let account = cli_test_account("https://api.noesora.xyz");
        save_account(&temp.store, &account).unwrap();
        let credentials = MemoryCredentialStore::default();
        for (scopes, write, scopes_text) in [
            (
                Some(vec!["kb:read", "kb:write", "brain:read"]),
                Some(true),
                "kb:read kb:write brain:read",
            ),
            (
                Some(vec!["kb:read", "kb:delete"]),
                Some(false),
                "kb:read kb:delete",
            ),
            (Some(vec![]), Some(false), "(none)"),
            (None, None, "(not reported)"),
        ] {
            let mut tokens = test_tokens(&account, "access", u64::MAX, None);
            tokens.granted_scopes = scopes
                .clone()
                .map(|scopes| scopes.into_iter().map(str::to_owned).collect());
            credentials.save(&account.api_origin, &tokens).unwrap();
            let result = status_with_fetch(&temp.store, &credentials, offline_billing).unwrap();
            assert_eq!(result.payload["granted_scopes"], json!(scopes));
            assert_eq!(result.payload["kb_write"], json!(write));
            assert!(result
                .text
                .contains(&format!("Granted scopes: {scopes_text}")));
            assert_eq!(
                result.text.contains("noesora cloud connect"),
                write != Some(true)
            );
        }
    }

    #[test]
    fn refresh_near_expiry_uses_refresh_token_and_client_id_and_updates_keyring() {
        let account = test_account("http://127.0.0.1:1");
        let credentials = MemoryCredentialStore::default();
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(discovery_metadata(origin)),
                TestReply::json(json!({
                    "access_token": "refreshed-access",
                    "refresh_token": "replacement-refresh",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_expires_in": 7200,
                })),
            ]
        });
        let mut account = account;
        account.api_origin = server.origin.clone();
        account.issuer = server.origin.clone();
        credentials
            .save(
                &account.api_origin,
                &test_tokens(&account, "old-access", unix_now() - 1, Some("old-refresh")),
            )
            .expect("seed expired access token");
        let token = access_token_for(&credentials, &account).expect("refresh near expiry");
        assert_eq!(token, "refreshed-access");
        let updated = credentials
            .load(&account.api_origin)
            .expect("load credential")
            .expect("credential exists");
        assert_eq!(updated.access_token, "refreshed-access");
        assert_eq!(
            updated.refresh_token.as_deref(),
            Some("replacement-refresh")
        );
        assert!(updated.access_expires_at > unix_now() + 3000);
        assert_eq!(updated.api_origin, account.api_origin);
        assert_eq!(updated.client_id, account.client_id);
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/.well-known/openid-configuration");
        assert_eq!(requests[1].path, "/oauth/token");
        let form = form_fields(&requests[1].body);
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], "old-refresh");
        assert_eq!(form["client_id"], "fixture-public-client");
        assert!(!form.contains_key("device_code"));
    }

    #[test]
    fn credential_must_match_account_issuer_and_client_before_refresh() {
        let server = TestServer::start(vec![]);
        let account = test_account(&server.origin);
        let credentials = MemoryCredentialStore::default();
        let mut tokens = test_tokens(&account, "old-access", unix_now() - 1, Some("old-refresh"));
        tokens.issuer = "https://other-issuer.invalid".to_owned();
        credentials
            .save(&account.api_origin, &tokens)
            .expect("seed mismatched credential");
        let error = access_token_for(&credentials, &account)
            .expect_err("mismatched binding must be rejected before refresh");
        assert_eq!(error.code, "CLOUD_CREDENTIAL_MISMATCH");
        assert!(
            error.message.contains("noesora cloud logout"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("noesora cloud connect"),
            "{}",
            error.message
        );
        assert!(server.finish().is_empty());
    }

    #[test]
    fn logout_removes_account_and_keyring_token_and_keeps_local_records() {
        let temp = TempStore::new();
        let account = test_account("https://api.noesora.xyz");
        let credentials = MemoryCredentialStore::default();
        save_account(&temp.store, &account).expect("save account");
        credentials
            .save(
                &account.api_origin,
                &test_tokens(&account, "access", u64::MAX - 1, Some("refresh")),
            )
            .expect("seed credential");
        let record = temp
            .store
            .write_record(&noesora_engine::RecordInput {
                title: "Keep local".to_owned(),
                body: "Local records survive logout.".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "local".to_owned(),
                files: Vec::new(),
            })
            .expect("write local note");
        assert!(!record.id.is_empty());
        let cloud_dir = temp.store.root().join("cloud");
        fs::create_dir_all(&cloud_dir).unwrap();
        fs::write(cloud_dir.join("sync-state.json"), b"{}").unwrap();
        fs::write(cloud_dir.join("brain-sync-state.json"), b"{}").unwrap();
        let connected = status_with_fetch(&temp.store, &credentials, offline_billing)
            .expect("status while connected");
        assert_eq!(connected.payload["connected"], true);
        let output = logout_with(
            &temp.store,
            &credentials,
            &super::super::harness_tests::MemoryAgentStore::default(),
            false,
        )
        .expect("logout");
        assert_eq!(output.payload["connected"], false);
        assert!(credentials.load(&account.api_origin).unwrap().is_none());
        assert!(load_account(&temp.store).unwrap().is_none());
        assert!(!temp.store.root().join("cloud/account.json").exists());
        assert!(!cloud_dir.join("sync-state.json").exists());
        assert!(!cloud_dir.join("brain-sync-state.json").exists());
        assert_eq!(temp.store.status().unwrap().records, 1);
        let disconnected = status_with_fetch(&temp.store, &credentials, offline_billing)
            .expect("status after logout");
        assert_eq!(disconnected.payload["connected"], false);
        assert_eq!(disconnected.payload["api_origin"], Value::Null);
    }

    #[test]
    fn status_connected_reports_sync_state_and_pending_record() {
        let temp = TempStore::new();
        let account = test_account("https://api.noesora.xyz");
        let credentials = MemoryCredentialStore::default();
        save_account(&temp.store, &account).expect("save account");
        credentials
            .save(
                &account.api_origin,
                &test_tokens(&account, "access", u64::MAX - 1, Some("refresh")),
            )
            .expect("seed credential");
        let record = temp
            .store
            .write_record(&noesora_engine::RecordInput {
                title: "Unsynced local record".to_owned(),
                body: "One local record is pending sync.".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "local".to_owned(),
                files: Vec::new(),
            })
            .expect("write local note");
        assert!(!record.id.is_empty());

        // No sync ledger yet: last_sync is None while pending is Some(1).
        let never = status_with_fetch(&temp.store, &credentials, offline_billing)
            .expect("status before first sync");
        assert_eq!(never.payload["connected"], true);
        assert_eq!(never.payload["last_sync"], Value::Null);
        assert_eq!(never.payload["pending_records"], 1);
        // Offline billing is omitted silently: no plan or storage lines appear.
        assert!(!never.text.contains("Plan:"), "{}", never.text);
        assert!(!never.text.contains("Storage:"), "{}", never.text);
        assert!(
            never.text.contains("Last sync: never\nPending records: 1"),
            "{}",
            never.text
        );

        let last_sync = "2026-12-28T00:00:00Z";
        let cloud_dir = temp.store.root().join("cloud");
        fs::create_dir_all(&cloud_dir).expect("create cloud sidecar folder");
        fs::write(
            cloud_dir.join("sync-state.json"),
            format!(
                r#"{{"schema":"noesora.cloud-sync-state/v1","last_sync":"{last_sync}","records":{{}}}}"#
            ),
        )
        .expect("write sync ledger");

        let synced = status_with_fetch(&temp.store, &credentials, offline_billing)
            .expect("status after sync ledger");
        assert_eq!(synced.payload["connected"], true);
        assert_eq!(synced.payload["last_sync"], last_sync);
        assert_eq!(synced.payload["pending_records"], 1);
        assert!(
            synced
                .text
                .contains(&format!("Last sync: {last_sync}\nPending records: 1")),
            "{}",
            synced.text
        );
    }

    fn billing_overview_payload() -> Value {
        json!({
            "schema": "noesora.billing-overview/v1",
            "plan": {
                "id": "personal-pro",
                "name": "Personal Cloud Pro",
                "access": "paid",
                "live_billing": true,
            },
            "usage": {
                "documents": 2,
                "chunks": 3,
                "markdown_bytes": 1260,
                "used_bytes": 1536,
                "limit_bytes": 1048576,
            },
            "payment_method": null,
            "credits": [],
            "invoices": [],
        })
    }

    fn connected_status_fixture(origin: &str) -> (TempStore, MemoryCredentialStore) {
        let temp = TempStore::new();
        let account = test_account(origin);
        let credentials = MemoryCredentialStore::default();
        save_account(&temp.store, &account).expect("save account");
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
            .expect("seed credential");
        (temp, credentials)
    }

    #[test]
    fn status_connected_appends_plan_and_storage_from_billing() {
        let server = TestServer::start(vec![TestReply::json(billing_overview_payload())]);
        let (temp, credentials) = connected_status_fixture(&server.origin);
        let output = status_with(&temp.store, &credentials).expect("status with billing");
        assert_eq!(output.payload["connected"], true);
        assert_eq!(
            output.payload["api_origin"].as_str(),
            Some(server.origin.as_str())
        );
        assert!(output.payload.get("plan").is_none());
        assert!(
            output
                .text
                .contains("Plan: Personal Cloud Pro (paid, live billing on)"),
            "{}",
            output.text
        );
        assert!(
            output.text.contains("Storage: 1.5 KB / 1 MB (0.1%)"),
            "{}",
            output.text
        );
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/me/billing");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }

    #[test]
    fn status_connected_reports_free_plan_and_100_mb_storage() {
        let server = TestServer::start(vec![TestReply::json(json!({
            "schema": "noesora.billing-overview/v1",
            "plan": {
                "id": "free",
                "name": "Free",
                "access": "free",
                "live_billing": true,
            },
            "usage": {
                "documents": 2,
                "chunks": 3,
                "markdown_bytes": 1260,
                "used_bytes": 1536,
                "limit_bytes": 104857600,
            },
            "payment_method": null,
            "credits": [],
            "invoices": [],
        }))]);
        let (temp, credentials) = connected_status_fixture(&server.origin);
        let output = status_with(&temp.store, &credentials).expect("status with billing");
        assert_eq!(output.payload["connected"], true);
        assert!(
            output.text.contains("Plan: Free (free, live billing on)"),
            "{}",
            output.text
        );
        assert!(
            output.text.contains("Storage: 1.5 KB / 100 MB (0%)"),
            "{}",
            output.text
        );
        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/me/billing");
    }

    #[test]
    fn status_omits_billing_on_http_error_or_malformed_payload() {
        let server = TestServer::start(vec![
            TestReply::status_json(
                503,
                json!({
                    "schema": "noesora.error/v1",
                    "code": "SERVICE_UNAVAILABLE",
                    "message": "Billing usage is temporarily unavailable.",
                }),
            ),
            TestReply::json({
                let mut value = billing_overview_payload();
                value["plan"]["id"] = json!("personal-enterprise");
                value
            }),
            TestReply::json({
                let mut value = billing_overview_payload();
                value["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove("limit_bytes");
                value
            }),
        ]);
        let (temp, credentials) = connected_status_fixture(&server.origin);
        for _ in 0..3 {
            let output = status_with(&temp.store, &credentials).expect("status without billing");
            assert_eq!(output.payload["connected"], true);
            assert!(
                output.text.contains("Cloud: connected to"),
                "{}",
                output.text
            );
            assert!(!output.text.contains("Plan:"), "{}", output.text);
            assert!(!output.text.contains("Storage:"), "{}", output.text);
        }
        assert_eq!(server.finish().len(), 3);
    }

    #[test]
    fn status_without_account_appends_sync_lines() {
        let temp = TempStore::new();
        let credentials = MemoryCredentialStore::default();
        temp.store
            .write_record(&noesora_engine::RecordInput {
                title: "Unsynced local record".to_owned(),
                body: "One local record is pending sync.".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "local".to_owned(),
                files: Vec::new(),
            })
            .expect("write local note");
        let last_sync = "2026-12-28T00:00:00Z";
        let cloud_dir = temp.store.root().join("cloud");
        fs::create_dir_all(&cloud_dir).expect("create cloud sidecar folder");
        fs::write(
            cloud_dir.join("sync-state.json"),
            format!(
                r#"{{"schema":"noesora.cloud-sync-state/v1","last_sync":"{last_sync}","records":{{}}}}"#
            ),
        )
        .expect("write sync ledger");

        let status = status_with_fetch(&temp.store, &credentials, offline_billing)
            .expect("status without account");
        assert_eq!(status.payload["connected"], false);
        assert_eq!(status.payload["last_sync"], last_sync);
        assert_eq!(status.payload["pending_records"], 1);
        assert!(
            status.text.ends_with(&format!(
                "Cloud: not connected. Run `noesora cloud connect` to sync this knowledge base.\nLast sync: {last_sync}\nPending records: 1\nStaged changes: 1 dirty (1 added, 0 modified, 0 deleted locally)"
            )),
            "{}",
            status.text
        );
    }

    #[test]
    fn device_instructions_include_both_links_and_code_but_not_device_code() {
        let device = DeviceAuthorization {
            device_code: "private-device-code".to_owned(),
            user_code: "ABCD-EFGH".to_owned(),
            verification_uri: "https://example.invalid/device".to_owned(),
            verification_uri_complete: Some(
                "https://example.invalid/device?user_code=ABCD-EFGH".to_owned(),
            ),
            expires_in: 60,
            interval: 5,
        };
        let text = device_instructions(&device);
        assert!(text.contains("Enter the user code above if prompted."));
        assert!(text.contains("https://example.invalid/device"));
        assert!(text.contains("ABCD-EFGH"));
        assert!(text.contains("https://example.invalid/device?user_code=ABCD-EFGH"));
        assert!(!text.contains("private-device-code"));
    }

    #[test]
    fn connect_runs_initial_sync_for_local_records() {
        let temp = TempStore::new();
        let written = temp
            .store
            .write_record(&noesora_engine::RecordInput {
                title: "Initial sync note".to_owned(),
                body: "Synced by connect.".to_owned(),
                kind: "note".to_owned(),
                status: "open".to_owned(),
                project: "local".to_owned(),
                files: Vec::new(),
            })
            .expect("write local note");
        let server = TestServer::start_with(|origin| {
            vec![
                TestReply::json(cli_auth_metadata(origin)),
                TestReply::json(token_reply()),
                TestReply::status_json(201, json!({})),
            ]
        });
        let credentials = MemoryCredentialStore::default();
        let output = connect_with(&temp.store, &server.origin, &credentials, approve)
            .expect("connect and initial sync");
        assert_eq!(output.exit, ExitCode::SUCCESS);
        assert_eq!(output.payload["ok"], true);
        assert_eq!(output.payload["sync"]["records"], 1);
        assert_eq!(output.payload["sync"]["created"], 1);
        assert_eq!(output.payload["sync"]["unchanged"], 0);
        assert_eq!(output.payload["sync"]["failed"], 0);
        assert!(output
            .text
            .contains("1 records, 1 created, 0 updated, 0 unchanged, 0 failed"));
        let state = super::super::sync::sync_state_info(&temp.store);
        assert!(state.last_sync.is_some());
        assert_eq!(state.pending_records, Some(0));
        let ledger: Value = serde_json::from_slice(
            &fs::read(temp.store.root().join("cloud/sync-state.json")).expect("ledger file"),
        )
        .expect("ledger JSON");
        assert_eq!(ledger["schema"], "noesora.cloud-sync-state/v2");
        assert_eq!(
            ledger["account"],
            super::super::account_fingerprint(&server.origin, &server.origin, "noesora-cli")
        );
        assert!(ledger["records"].get(&written.id).is_some());
        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        let put = requests.last().expect("initial sync PUT");
        assert_eq!(put.method, "PUT");
        assert_eq!(
            put.path,
            format!(
                "/v1/me/kb/documents/{}",
                super::super::sync::doc_id_for_record(&written.id)
            )
        );
        let body: Value = serde_json::from_slice(&put.body).expect("PUT body");
        assert_eq!(body["title"], "Initial sync note");
        assert_eq!(
            body["markdown"],
            fs::read_to_string(&written.path).expect("canonical record markdown")
        );
    }

    #[test]
    fn connect_rejects_auth_metadata_for_another_origin_before_browser_auth() {
        let temp = TempStore::new();
        let server = TestServer::start_with(|origin| {
            vec![TestReply::json(json!({
                "schema": "noesora.auth-metadata/v1",
                "issuer": origin,
                "client_id": "fixture-public-client",
                "api_origin": "https://other-origin.invalid",
                "required_scopes": ["user:org:read"],
            }))]
        });
        let credentials = MemoryCredentialStore::default();
        let error = match connect_with(&temp.store, &server.origin, &credentials, |_| {
            panic!("must not open the browser for invalid metadata")
        }) {
            Err(error) => error,
            Ok(_) => panic!("mismatched auth metadata must fail"),
        };
        assert_eq!(error.code, "CLOUD_INTEGRITY");
        assert_eq!(server.finish().len(), 1);
        assert!(load_account(&temp.store).unwrap().is_none());
    }
}
