use std::process::ExitCode;

use clap::Subcommand;
use keyring::{Entry, Error as KeyringError};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{api::CloudApi, auth, local, run_harness, CloudError, CloudOutput};

const KEYRING_SERVICE: &str = "noesora-cli-agent";

#[derive(Subcommand)]
pub(crate) enum AgentCommand {
    /// Register an agent and store its token in the OS keyring.
    Register {
        #[arg(long)]
        label: String,
        #[arg(long)]
        harness: String,
        #[arg(long)]
        runtime_version: Option<String>,
        /// Defaults to the local hostname.
        #[arg(long)]
        device_name: Option<String>,
        /// Defaults to the local OS and architecture.
        #[arg(long)]
        device_platform: Option<String>,
    },
    /// List your registered agents and devices.
    List,
    /// Revoke a registered agent, its device, and its token.
    Revoke { agent_id: String },
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AgentCredential {
    pub(super) api_origin: String,
    #[serde(default)]
    pub(super) account_id: Option<String>,
    pub(super) agent_id: String,
    pub(super) device_id: String,
    pub(super) token: String,
}

pub(super) trait AgentStore {
    fn load(&self, origin: &str) -> Result<Option<AgentCredential>, CloudError>;
    fn save(&self, credential: &AgentCredential) -> Result<(), CloudError>;
    fn remove(&self, origin: &str) -> Result<(), CloudError>;
}

pub(super) struct OsAgentStore;

impl AgentStore for OsAgentStore {
    fn load(&self, origin: &str) -> Result<Option<AgentCredential>, CloudError> {
        let secret = match keyring_entry(origin)?.get_password() {
            Ok(secret) => secret,
            Err(KeyringError::NoEntry) => return Ok(None),
            Err(_) => return Err(keyring_error()),
        };
        let credential: AgentCredential =
            serde_json::from_str(&secret).map_err(|_| invalid_credential())?;
        if credential.api_origin != origin
            || credential.agent_id.is_empty()
            || credential.device_id.is_empty()
            || !valid_token(&credential.token)
        {
            return Err(invalid_credential());
        }
        Ok(Some(credential))
    }

    fn save(&self, credential: &AgentCredential) -> Result<(), CloudError> {
        let secret = serde_json::to_string(credential).map_err(|_| keyring_error())?;
        keyring_entry(&credential.api_origin)?
            .set_password(&secret)
            .map_err(|_| keyring_error())
    }

    fn remove(&self, origin: &str) -> Result<(), CloudError> {
        match keyring_entry(origin)?.delete_credential() {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(_) => Err(keyring_error()),
        }
    }
}

fn keyring_entry(origin: &str) -> Result<Entry, CloudError> {
    Entry::new(KEYRING_SERVICE, &local::hash_name(origin.as_bytes())).map_err(|_| keyring_error())
}

fn keyring_error() -> CloudError {
    CloudError::new(
        "CLOUD_SECURE_STORAGE_UNAVAILABLE",
        "The OS keyring is unavailable. Unlock it and retry.",
    )
}

fn invalid_credential() -> CloudError {
    CloudError::new("AGENT_CREDENTIAL_INVALID", "The OS keyring contains an invalid agent credential. Run `noesora agent register` to replace it.")
}

fn valid_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(crate) fn run(command: AgentCommand, json_output: bool) -> ExitCode {
    run_harness(json_output, |store| {
        let (account, token) = auth::authenticated_token(store)?;
        execute(
            command,
            &CloudApi::new(&account.api_origin)?,
            &token,
            &OsAgentStore,
        )
    })
}

pub(super) fn execute(
    command: AgentCommand,
    api: &CloudApi,
    human_token: &str,
    credentials: &dyn AgentStore,
) -> Result<CloudOutput, CloudError> {
    let agents = ["v1", "me", "agents"];
    match command {
        AgentCommand::Register {
            label,
            harness,
            runtime_version,
            device_name,
            device_platform,
        } => {
            let mut body = json!({
                "schema": "noesora.memory-harness.agent-registration-request/v1",
                "label": label,
                "harness": harness,
                "device": {
                    "name": match device_name { Some(name) => name, None => hostname()? },
                    "platform": device_platform.unwrap_or_else(|| format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)),
                },
            });
            if let Some(version) = runtime_version {
                body["runtime_version"] = json!(version);
            }
            let account_id = api.human_account_id(human_token)?;
            let reply = api.harness_request(
                Method::POST,
                &agents,
                None,
                human_token,
                Some((None, &body)),
                201,
            )?;
            require_schema(&reply, "noesora.memory-harness.agent-registration/v1")?;
            let agent_id = required_str(&reply["agent"], "agent_id")?;
            let device_id = required_str(&reply["device"], "device_id")?;
            let token = required_str(&reply, "token")?;
            if reply["agent"]["device_id"] != device_id || !valid_token(token) {
                return Err(invalid_reply());
            }
            credentials.save(&AgentCredential {
                api_origin: api.origin().to_owned(),
                account_id: Some(account_id),
                agent_id: agent_id.to_owned(),
                device_id: device_id.to_owned(),
                token: token.to_owned(),
            }).map_err(|err| CloudError::new(
                err.code,
                format!("Agent {agent_id} was registered remotely, but its token could not be stored in the OS keyring. Unlock the keyring, revoke this agent, then register again."),
            ))?;
            Ok(CloudOutput::success(
                "agent register",
                json!({"schema": reply["schema"], "agent": reply["agent"], "device": reply["device"], "token_stored_in_keyring": true}),
                format!("Registered agent {agent_id} on device {device_id}. Token stored in the OS keyring."),
            ))
        }
        AgentCommand::List => {
            let reply = api.harness_request(Method::GET, &agents, None, human_token, None, 200)?;
            require_schema(&reply, "noesora.memory-harness.agent-list/v1")?;
            let agents = required_list(&reply, "agents")?;
            required_list(&reply, "devices")?;
            let text = if agents.is_empty() {
                "No registered agents.".to_owned()
            } else {
                agents
                    .iter()
                    .map(|agent| {
                        Ok(format!(
                            "{}  {}  [{}]  {}  ({})",
                            required_str(agent, "agent_id")?,
                            required_str(agent, "label")?,
                            required_str(agent, "harness")?,
                            required_str(agent, "status")?,
                            required_str(agent, "device_id")?,
                        ))
                    })
                    .collect::<Result<Vec<_>, CloudError>>()?
                    .join("\n")
            };
            Ok(CloudOutput::success("agent list", reply, text))
        }
        AgentCommand::Revoke { agent_id } => {
            revoke_remote(api, human_token, &agent_id)?;
            let clear = (|| {
                if credentials
                    .load(api.origin())?
                    .is_some_and(|local| local.agent_id == agent_id)
                {
                    credentials.remove(api.origin())?;
                }
                Ok(())
            })();
            clear.map_err(|err: CloudError| CloudError::new(err.code, format!(
                "Agent {agent_id} was revoked remotely, but the local agent credential could not be checked or removed. {}",
                err.message
            )))?;
            Ok(CloudOutput::success(
                "agent revoke",
                json!({"agent_id": agent_id, "revoked": true}),
                format!("Revoked agent {agent_id}."),
            ))
        }
    }
}

pub(super) fn revoke_remote(
    api: &CloudApi,
    human_token: &str,
    agent_id: &str,
) -> Result<(), CloudError> {
    api.harness_request(
        Method::DELETE,
        &["v1", "me", "agents", agent_id],
        None,
        human_token,
        None,
        204,
    )?;
    Ok(())
}

fn hostname() -> Result<String, CloudError> {
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").ok();
    #[cfg(not(windows))]
    let name = std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    name.map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            CloudError::new(
                "INVALID_ARGUMENT",
                "Could not determine the hostname. Pass --device-name.",
            )
        })
}

pub(super) fn require_schema(reply: &Value, schema: &str) -> Result<(), CloudError> {
    if reply["schema"] != schema {
        return Err(invalid_reply());
    }
    Ok(())
}

pub(super) fn required_str<'a>(reply: &'a Value, key: &str) -> Result<&'a str, CloudError> {
    reply[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid_reply)
}

pub(super) fn required_list<'a>(reply: &'a Value, key: &str) -> Result<&'a [Value], CloudError> {
    reply[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(invalid_reply)
}

pub(super) fn invalid_reply() -> CloudError {
    CloudError::new(
        "CLOUD_INTEGRITY",
        "Cloud returned an invalid Memory Harness response.",
    )
}
