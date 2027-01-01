use std::process::ExitCode;

use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{json, Value};
use uuid::Uuid;

use super::agent::{
    invalid_reply, require_schema, required_list, required_str, AgentStore, OsAgentStore,
};
use super::{api::CloudApi, auth, run_harness, CloudError, CloudOutput};

const TASK_SCHEMA: &str = "noesora.memory-harness.task/v1";

#[derive(Args)]
pub(crate) struct TaskArgs {
    /// Auto uses a registered agent for the signed-in account when available, otherwise the human.
    #[arg(long, global = true, value_enum, default_value = "auto")]
    auth: AuthMode,
    #[command(subcommand)]
    action: TaskCommand,
}

#[derive(Clone, Copy, ValueEnum)]
enum AuthMode {
    Auto,
    Agent,
    Human,
}

#[derive(Subcommand)]
enum TaskCommand {
    /// List tasks visible to the selected identity.
    List {
        /// Start after this task ID.
        #[arg(long)]
        after: Option<String>,
    },
    /// Show task details and the current epoch.
    Show { task_id: String },
    /// Create a task, optionally assigning it to an agent.
    Create {
        #[arg(long)]
        project: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        body: Option<String>,
        #[arg(long, value_name = "AGENT_ID")]
        assignee: Option<String>,
        #[command(flatten)]
        mutation: Mutation,
    },
    /// Claim a task and receive a lease and epoch (agent only).
    Claim {
        task_id: String,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        lease_seconds: Option<u64>,
        #[command(flatten)]
        mutation: Mutation,
    },
    /// Extend the current lease (agent only).
    Renew {
        task_id: String,
        #[arg(long)]
        epoch: u64,
        #[arg(long)]
        lease_seconds: Option<u64>,
        #[command(flatten)]
        mutation: Mutation,
    },
    /// Complete a task with a summary and optional citations (agent only).
    Complete {
        task_id: String,
        #[arg(long)]
        epoch: u64,
        #[arg(long)]
        summary: String,
        /// One citation as a JSON object; repeat for multiple citations.
        #[arg(long, value_name = "JSON", value_parser = parse_citation)]
        citation: Vec<Value>,
        /// Citations as a JSON array; individual --citation values are appended.
        #[arg(long, value_name = "JSON", value_parser = parse_citations)]
        citations_json: Option<CitationArray>,
        #[command(flatten)]
        mutation: Mutation,
    },
    /// Request human approval for a task revision (agent only).
    ApproveRequest {
        task_id: String,
        #[arg(long)]
        epoch: u64,
        #[arg(long)]
        scope: String,
        /// Canonical sha256: digest of the revision.
        #[arg(long)]
        revision_hash: String,
        #[arg(long)]
        summary: String,
        #[arg(long, value_name = "RFC3339")]
        expires_at: String,
        #[command(flatten)]
        mutation: Mutation,
    },
}

#[derive(Args)]
struct Mutation {
    /// Supply the same key and arguments to replay this request safely.
    #[arg(long, value_name = "KEY")]
    idempotency_key: Option<String>,
}

#[derive(Clone)]
struct CitationArray(Vec<Value>);

impl Mutation {
    fn key(self) -> String {
        self.idempotency_key
            .unwrap_or_else(|| Uuid::new_v4().to_string())
    }
}

impl TaskCommand {
    fn agent_only(&self) -> bool {
        !matches!(
            self,
            Self::List { .. } | Self::Show { .. } | Self::Create { .. }
        )
    }
}

pub(crate) fn run(args: TaskArgs, json_output: bool) -> ExitCode {
    run_harness(json_output, |store| {
        let account = auth::load_account(store)?;
        let origin = account
            .as_ref()
            .map(|account| account.api_origin.clone())
            .unwrap_or_else(|| auth::selected_origin(None));
        execute(args, &CloudApi::new(&origin)?, &OsAgentStore, || {
            let account = account.as_ref().ok_or_else(auth::login_required)?;
            auth::access_token_for(&auth::OsCredentialStore, account)
        })
    })
}

pub(super) fn execute(
    args: TaskArgs,
    api: &CloudApi,
    credentials: &dyn AgentStore,
    human_token: impl FnOnce() -> Result<String, CloudError>,
) -> Result<CloudOutput, CloudError> {
    let agent_only = args.action.agent_only();
    let (scope, token) = match args.auth {
        AuthMode::Human if agent_only => return Err(CloudError::new(
            "AGENT_AUTH_REQUIRED", "This task command requires agent authentication. Use --auth agent and run `noesora agent register` if needed.",
        )),
        AuthMode::Human => ("me", human_token()?),
        mode => match credentials.load(api.origin())? {
            Some(credential) => {
                let account_id = credential.account_id.as_deref().ok_or_else(agent_account_mismatch)?;
                let token = human_token()?;
                if api.human_account_id(&token)? != account_id {
                    return Err(agent_account_mismatch());
                }
                ("agent", credential.token)
            }
            None if agent_only || matches!(mode, AuthMode::Agent) => return Err(CloudError::new(
                "AGENT_LOGIN_REQUIRED", "No agent token is stored for this Cloud origin. Run `noesora agent register` first.",
            )),
            None => ("me", human_token()?),
        },
    };
    let result = request(args.action, api, scope, &token);
    result.map_err(|mut err| {
        match err.http_status {
            Some(401) if scope == "agent" => {
                err.code = "AUTHENTICATION_REQUIRED".to_owned();
                err.message = "The agent token is invalid or revoked. Run `noesora agent register` to obtain a new token.".to_owned();
            }
            Some(409) => {
                err.message.push_str(" Check the current task state and epoch with `noesora task show` before retrying.");
            }
            _ => {}
        }
        err
    })
}

fn agent_account_mismatch() -> CloudError {
    CloudError::new(
        "AGENT_ACCOUNT_MISMATCH",
        "The stored agent credential is not bound to the signed-in Cloud account. Run `noesora agent register` to register an agent for this account.",
    )
}

fn request(
    command: TaskCommand,
    api: &CloudApi,
    scope: &str,
    token: &str,
) -> Result<CloudOutput, CloudError> {
    let tasks = ["v1", scope, "tasks"];
    let (command, task_id, operation, body, key, status) = match command {
        TaskCommand::List { after } => {
            let reply =
                api.harness_request(Method::GET, &tasks, after.as_deref(), token, None, 200)?;
            require_schema(&reply, "noesora.memory-harness.task-list/v1")?;
            let rows = required_list(&reply, "tasks")?;
            let text = if rows.is_empty() {
                "No tasks found.".to_owned()
            } else {
                rows.iter()
                    .map(task_line)
                    .collect::<Result<Vec<_>, _>>()?
                    .join("\n")
            };
            return Ok(CloudOutput::success("task list", reply, text));
        }
        TaskCommand::Show { task_id } => {
            let reply = api.harness_request(
                Method::GET,
                &["v1", scope, "tasks", &task_id],
                None,
                token,
                None,
                200,
            )?;
            let mut text = task_line(&reply)?;
            for (label, key) in [
                ("Assignee", "assignee_agent_id"),
                ("Run", "claimed_run_id"),
                ("Lease expires", "lease_expires_at"),
                ("Body", "body"),
                ("Result", "result_summary"),
            ] {
                if let Some(value) = reply[key].as_str().filter(|value| !value.is_empty()) {
                    text.push_str(&format!("\n{label}: {value}"));
                }
            }
            if let Some(citations) = reply["result_citations"]
                .as_array()
                .filter(|items| !items.is_empty())
            {
                text.push_str(&format!("\nCitations: {}", json!(citations)));
            }
            return Ok(CloudOutput::success("task show", reply, text));
        }
        TaskCommand::Create {
            project,
            title,
            body,
            assignee,
            mutation,
        } => {
            let mut request = json!({
                "schema": "noesora.memory-harness.task-create-request/v1", "project": project, "title": title,
            });
            add_optional(&mut request, "body", body);
            add_optional(&mut request, "assignee_agent_id", assignee);
            ("task create", None, None, request, mutation.key(), 201)
        }
        TaskCommand::Claim {
            task_id,
            run_id,
            lease_seconds,
            mutation,
        } => {
            let key = mutation.key();
            let mut body = json!({
                "schema": "noesora.memory-harness.task-claim-request/v1",
                "run_id": run_id.unwrap_or_else(|| format!("run_{}", super::local::hash_name(key.as_bytes()))),
            });
            add_optional(&mut body, "lease_seconds", lease_seconds);
            ("task claim", Some(task_id), Some("claim"), body, key, 200)
        }
        TaskCommand::Renew {
            task_id,
            epoch,
            lease_seconds,
            mutation,
        } => {
            let mut body =
                json!({"schema": "noesora.memory-harness.task-renew-request/v1", "epoch": epoch});
            add_optional(&mut body, "lease_seconds", lease_seconds);
            (
                "task renew",
                Some(task_id),
                Some("renew"),
                body,
                mutation.key(),
                200,
            )
        }
        TaskCommand::Complete {
            task_id,
            epoch,
            summary,
            citation,
            citations_json,
            mutation,
        } => {
            let mut citations = citations_json.map_or_else(Vec::new, |array| array.0);
            citations.extend(citation);
            let body = json!({
                "schema": "noesora.memory-harness.task-complete-request/v1", "epoch": epoch,
                "result_summary": summary, "citations": citations,
            });
            (
                "task complete",
                Some(task_id),
                Some("complete"),
                body,
                mutation.key(),
                200,
            )
        }
        TaskCommand::ApproveRequest {
            task_id,
            epoch,
            scope,
            revision_hash,
            summary,
            expires_at,
            mutation,
        } => {
            let body = json!({
                "schema": "noesora.memory-harness.approval-request/v1", "epoch": epoch, "scope": scope,
                "revision_hash": revision_hash, "summary": summary, "expires_at": expires_at,
            });
            (
                "task approve-request",
                Some(task_id),
                Some("approvals"),
                body,
                mutation.key(),
                201,
            )
        }
    };
    let mut path = tasks.to_vec();
    path.extend(task_id.as_deref());
    path.extend(operation);
    let reply = api.harness_request(
        Method::POST,
        &path,
        None,
        token,
        Some((Some(&key), &body)),
        status,
    )?;
    let text = if operation == Some("approvals") {
        require_schema(&reply, "noesora.memory-harness.approval/v1")?;
        format!(
            "Approval {} for task {} ({}).",
            required_str(&reply, "approval_id")?,
            required_str(&reply, "task_id")?,
            required_str(&reply, "status")?
        )
    } else {
        let mut text = task_line(&reply)?;
        if let Some(expires) = reply["lease_expires_at"].as_str() {
            text.push_str(&format!("\nLease expires: {expires}"));
        }
        text
    };
    Ok(CloudOutput::success(command, reply, text))
}

fn task_line(reply: &Value) -> Result<String, CloudError> {
    require_schema(reply, TASK_SCHEMA)?;
    let epoch = reply["epoch"].as_u64().ok_or_else(invalid_reply)?;
    Ok(format!(
        "{}  [{}] {} — {} (epoch {epoch})",
        required_str(reply, "task_id")?,
        required_str(reply, "project")?,
        required_str(reply, "title")?,
        required_str(reply, "state")?,
    ))
}

fn add_optional(body: &mut Value, field: &str, value: Option<impl serde::Serialize>) {
    if let Some(value) = value {
        body[field] = json!(value);
    }
}

fn parse_citation(arg: &str) -> Result<Value, &'static str> {
    let value: Value = serde_json::from_str(arg).map_err(|_| "expected a JSON citation object")?;
    if !value.is_object() {
        return Err("expected a JSON citation object");
    }
    Ok(value)
}

fn parse_citations(arg: &str) -> Result<CitationArray, &'static str> {
    let values: Vec<Value> =
        serde_json::from_str(arg).map_err(|_| "expected a JSON array of citation objects")?;
    if !values.iter().all(Value::is_object) {
        return Err("expected a JSON array of citation objects");
    }
    Ok(CitationArray(values))
}
