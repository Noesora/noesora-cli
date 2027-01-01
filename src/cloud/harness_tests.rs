use std::cell::RefCell;
use std::collections::HashMap;

use clap::Parser;
use serde_json::{json, Value};

use super::agent::{self, AgentCommand, AgentCredential, AgentStore};
use super::api::CloudApi;
use super::auth::{self, CredentialStore, MemoryCredentialStore};
use super::task::{self, TaskArgs};
use super::test_support::{TempStore, TestReply, TestServer};
use super::{CloudError, CloudOutput};

const AGENT: &str = "agt_18783267-d327-4b9d-bfa7-1705f2f9f26d";
const DEVICE: &str = "dev_23c98da4-c8db-4700-9f17-da282e60fba5";
const TASK: &str = "tsk_c57c1604-a3d7-440f-b387-c9bf0175aaf8";
const APPROVAL: &str = "apr_d119991f-8c1b-4a26-bef4-a439fe3d0cc0";
const TOKEN: &str = "test-agent-token-01234567890123456789012345";
const HUMAN: &str = "test-human-token";
const ACCOUNT: &str = "user_registered";
const EXPIRES: &str = "2027-01-02T00:00:00Z";
const REVISION: &str = "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

#[derive(Default)]
pub(super) struct MemoryAgentStore(RefCell<HashMap<String, AgentCredential>>);

impl AgentStore for MemoryAgentStore {
    fn load(&self, origin: &str) -> Result<Option<AgentCredential>, CloudError> {
        Ok(self.0.borrow().get(origin).cloned())
    }

    fn save(&self, credential: &AgentCredential) -> Result<(), CloudError> {
        self.0
            .borrow_mut()
            .insert(credential.api_origin.clone(), credential.clone());
        Ok(())
    }

    fn remove(&self, origin: &str) -> Result<(), CloudError> {
        self.0.borrow_mut().remove(origin);
        Ok(())
    }
}

fn install_agent(credentials: &MemoryAgentStore, origin: &str, agent_id: &str) {
    credentials
        .save(&AgentCredential {
            api_origin: origin.to_owned(),
            account_id: Some(ACCOUNT.to_owned()),
            agent_id: agent_id.to_owned(),
            device_id: DEVICE.to_owned(),
            token: TOKEN.to_owned(),
        })
        .unwrap();
}

fn agent_view() -> Value {
    json!({"agent_id": AGENT, "label": "Build agent", "harness": "codex", "runtime_version": "0.1",
        "device_id": DEVICE, "status": "active", "created_at": EXPIRES, "updated_at": EXPIRES, "revoked_at": null})
}

fn device_view() -> Value {
    json!({"device_id": DEVICE, "name": "devbox", "platform": "test/arch",
        "created_at": EXPIRES, "last_seen_at": null, "revoked_at": null})
}

fn register_command() -> AgentCommand {
    AgentCommand::Register {
        label: "Build agent".into(),
        harness: "codex".into(),
        runtime_version: Some("0.1".into()),
        device_name: Some("devbox".into()),
        device_platform: Some("test/arch".into()),
    }
}

fn registration(token: &str) -> TestReply {
    TestReply::status_json(
        201,
        json!({
            "schema": "noesora.memory-harness.agent-registration/v1", "agent": agent_view(), "device": device_view(), "token": token,
        }),
    )
}

fn agent_list(active: bool) -> TestReply {
    TestReply::json(json!({
        "schema": "noesora.memory-harness.agent-list/v1",
        "agents": if active { vec![agent_view()] } else { vec![] },
        "devices": if active { vec![device_view()] } else { vec![] },
    }))
}

fn no_content() -> TestReply {
    TestReply {
        status: 204,
        content_type: "",
        body: vec![],
    }
}

fn identity(user_id: &str) -> TestReply {
    TestReply::json(json!({"schema": "noesora.identity/v1", "user_id": user_id, "org_id": null}))
}

#[test]
fn agent_registration_lists_and_revokes_only_the_matching_local_credential() {
    let server = TestServer::start(vec![
        identity(ACCOUNT),
        registration(TOKEN),
        agent_list(true),
        no_content(),
        no_content(),
        agent_list(false),
    ]);
    let api = CloudApi::new(&server.origin).unwrap();
    let credentials = MemoryAgentStore::default();
    let other_origin = "https://other.example";
    let other_agent = "agt_00000000-0000-0000-0000-000000000001";
    install_agent(&credentials, other_origin, AGENT);
    let register = agent::execute(register_command(), &api, HUMAN, &credentials).unwrap();
    let saved = credentials.load(api.origin()).unwrap().unwrap();
    assert_eq!(saved.account_id.as_deref(), Some(ACCOUNT));
    assert_eq!(
        (
            saved.agent_id.as_str(),
            saved.device_id.as_str(),
            saved.api_origin.as_str()
        ),
        (AGENT, DEVICE, api.origin())
    );
    assert!(saved.token == TOKEN);
    assert!(register.text.contains("Token stored in the OS keyring."));
    assert_eq!(register.payload["token_stored_in_keyring"], true);
    assert!(register.payload.get("token").is_none());
    assert!(!register.text.contains(TOKEN) && !register.payload.to_string().contains(TOKEN));
    let list = agent::execute(AgentCommand::List, &api, HUMAN, &credentials).unwrap();
    assert_eq!(list.payload["agents"], json!([agent_view()]));
    assert_eq!(list.payload["devices"], json!([device_view()]));
    assert!(list.text.contains("Build agent"));
    let revoke = |id: &str| {
        agent::execute(
            AgentCommand::Revoke {
                agent_id: id.into(),
            },
            &api,
            HUMAN,
            &credentials,
        )
        .unwrap()
    };
    revoke(other_agent);
    assert!(credentials.load(api.origin()).unwrap().is_some());
    assert_eq!(revoke(AGENT).payload["revoked"], true);
    assert!(credentials.load(api.origin()).unwrap().is_none());
    assert!(credentials.load(other_origin).unwrap().is_some());
    let empty = agent::execute(AgentCommand::List, &api, HUMAN, &credentials).unwrap();
    assert_eq!(empty.text, "No registered agents.");
    let requests = server.finish();
    assert_eq!(
        requests
            .iter()
            .map(|req| (req.method.as_str(), req.path.as_str()))
            .collect::<Vec<_>>(),
        [
            ("GET", "/v1/me"),
            ("POST", "/v1/me/agents"),
            ("GET", "/v1/me/agents"),
            ("DELETE", &format!("/v1/me/agents/{other_agent}")),
            ("DELETE", &format!("/v1/me/agents/{AGENT}")),
            ("GET", "/v1/me/agents"),
        ]
    );
    assert!(requests
        .iter()
        .all(|req| req.headers["authorization"] == format!("Bearer {HUMAN}")));
    assert_eq!(
        serde_json::from_slice::<Value>(&requests[1].body).unwrap(),
        json!({
            "schema": "noesora.memory-harness.agent-registration-request/v1", "label": "Build agent",
            "harness": "codex", "runtime_version": "0.1", "device": {"name": "devbox", "platform": "test/arch"},
        })
    );
}

#[test]
fn invalid_registration_response_does_not_store_or_surface_a_token() {
    let server = TestServer::start(vec![identity(ACCOUNT), registration("invalid-test-token")]);
    let api = CloudApi::new(&server.origin).unwrap();
    let credentials = MemoryAgentStore::default();
    let error = agent::execute(register_command(), &api, HUMAN, &credentials).unwrap_err();
    assert_eq!(error.code, "CLOUD_INTEGRITY");
    assert!(!error.json().to_string().contains("invalid-test-token"));
    assert!(credentials.load(api.origin()).unwrap().is_none());
}

#[derive(Parser)]
struct ParsedTask {
    #[command(flatten)]
    task: TaskArgs,
}

fn run_task(
    api: &CloudApi,
    credentials: &MemoryAgentStore,
    args: &[&str],
    human: impl FnOnce() -> Result<String, CloudError>,
) -> Result<CloudOutput, CloudError> {
    let parsed =
        ParsedTask::try_parse_from(std::iter::once("task").chain(args.iter().copied())).unwrap();
    task::execute(parsed.task, api, credentials, human)
}

fn task_view(state: &str, epoch: u64) -> Value {
    json!({
        "schema": "noesora.memory-harness.task/v1", "task_id": TASK, "project": "cli", "title": "Ship commands",
        "state": state, "epoch": epoch, "body": "Build the commands", "assignee_agent_id": AGENT,
        "creator_kind": "human", "creator_id": "user_test", "claimed_by_agent_id": null, "claimed_run_id": null,
        "lease_expires_at": null, "result_summary": null, "result_citations": [], "created_at": EXPIRES, "updated_at": EXPIRES,
    })
}

fn task_list(tasks: Vec<Value>) -> TestReply {
    TestReply::json(json!({"schema": "noesora.memory-harness.task-list/v1", "tasks": tasks}))
}

#[test]
fn tasks_use_the_scoped_api_and_replay_claim_with_an_identical_body() {
    let open = task_view("open", 0);
    let mut claimed = task_view("in_progress", 1);
    claimed["lease_expires_at"] = json!(EXPIRES);
    let approval = json!({"schema": "noesora.memory-harness.approval/v1", "approval_id": APPROVAL,
        "task_id": TASK, "status": "pending", "requester_kind": "agent", "requester_id": AGENT,
        "scope": "deploy", "revision_hash": REVISION, "summary": "Ready", "expires_at": EXPIRES,
        "decided_by_user_id": null, "decision_note": null, "created_at": EXPIRES, "decided_at": null,
    });
    let server = TestServer::start(vec![
        TestReply::status_json(201, open.clone()),
        TestReply::json(open.clone()),
        identity(ACCOUNT),
        task_list(vec![open.clone()]),
        identity(ACCOUNT),
        task_list(vec![]),
        identity(ACCOUNT),
        TestReply::json(claimed.clone()),
        identity(ACCOUNT),
        TestReply::json(claimed.clone()),
        identity(ACCOUNT),
        TestReply::json(claimed),
        identity(ACCOUNT),
        TestReply::json(task_view("done", 1)),
        identity(ACCOUNT),
        TestReply::status_json(201, approval),
        identity(ACCOUNT),
        TestReply::json(task_view("done", 1)),
    ]);
    let api = CloudApi::new(&server.origin).unwrap();
    let credentials = MemoryAgentStore::default();
    let human = || Ok(HUMAN.to_owned());
    let create = run_task(
        &api,
        &credentials,
        &[
            "create",
            "--project",
            "cli",
            "--title",
            "Ship commands",
            "--body",
            "Build the commands",
            "--assignee",
            AGENT,
        ],
        human,
    )
    .unwrap();
    assert_eq!(create.payload["assignee_agent_id"], AGENT);
    install_agent(&credentials, api.origin(), AGENT);
    let show = run_task(
        &api,
        &credentials,
        &["show", TASK, "--auth", "human"],
        human,
    )
    .unwrap();
    assert!(show.text.contains("Body: Build the commands"));
    let run = |args: &[&str]| run_task(&api, &credentials, args, human).unwrap();
    let list = run(&["list"]);
    assert_eq!(list.payload["tasks"][0], open);
    assert!(list.text.contains("Ship commands"));
    assert_eq!(
        run(&["--auth", "agent", "list", "--after", TASK]).text,
        "No tasks found."
    );
    let claim_args = [
        "claim",
        TASK,
        "--lease-seconds",
        "120",
        "--idempotency-key",
        "replay-claim",
    ];
    let claim = run(&claim_args);
    assert_eq!(claim.payload["epoch"], 1);
    assert!(claim.text.contains(&format!("Lease expires: {EXPIRES}")));
    assert_eq!(claim.payload, run(&claim_args).payload);
    run(&["renew", TASK, "--epoch", "1"]);
    let memory = json!({"kind": "memory", "doc_id": "doc_98c59e69-0681-4ddd-8c59-5bbd852f074d",
        "doc_sha256": REVISION, "locator": "project.md", "span_start": 0, "span_end": 25});
    let citation = json!({"kind": "task", "task_id": TASK, "event_seq": 3});
    run(&[
        "complete",
        TASK,
        "--epoch",
        "1",
        "--summary",
        "Finished",
        "--citations-json",
        &json!([memory]).to_string(),
        "--citation",
        &citation.to_string(),
    ]);
    let approval = run(&[
        "approve-request",
        TASK,
        "--epoch",
        "1",
        "--scope",
        "deploy",
        "--revision-hash",
        REVISION,
        "--summary",
        "Ready",
        "--expires-at",
        EXPIRES,
    ]);
    assert_eq!(approval.payload["approval_id"], APPROVAL);
    assert!(approval.text.contains("pending"));
    run(&[
        "complete",
        TASK,
        "--epoch",
        "1",
        "--summary",
        "No citations",
    ]);
    let (identities, requests): (Vec<_>, Vec<_>) = server
        .finish()
        .into_iter()
        .partition(|req| req.path == "/v1/me");
    assert_eq!(identities.len(), 8);
    assert!(identities.iter().all(
        |req| req.method == "GET" && req.headers["authorization"] == format!("Bearer {HUMAN}")
    ));
    assert_eq!(
        requests
            .iter()
            .map(|req| (req.method.as_str(), req.path.as_str()))
            .collect::<Vec<_>>(),
        [
            ("POST", "/v1/me/tasks"),
            ("GET", &format!("/v1/me/tasks/{TASK}")),
            ("GET", "/v1/agent/tasks"),
            ("GET", &format!("/v1/agent/tasks?after={TASK}")),
            ("POST", &format!("/v1/agent/tasks/{TASK}/claim")),
            ("POST", &format!("/v1/agent/tasks/{TASK}/claim")),
            ("POST", &format!("/v1/agent/tasks/{TASK}/renew")),
            ("POST", &format!("/v1/agent/tasks/{TASK}/complete")),
            ("POST", &format!("/v1/agent/tasks/{TASK}/approvals")),
            ("POST", &format!("/v1/agent/tasks/{TASK}/complete")),
        ]
    );
    for (index, req) in requests.iter().enumerate() {
        assert!(
            req.headers["authorization"]
                == format!("Bearer {}", if index < 2 { HUMAN } else { TOKEN })
        );
    }
    let body = |index: usize| serde_json::from_slice::<Value>(&requests[index].body).unwrap();
    assert_eq!(
        body(0),
        json!({"schema": "noesora.memory-harness.task-create-request/v1",
        "project": "cli", "title": "Ship commands", "assignee_agent_id": AGENT, "body": "Build the commands"})
    );
    assert_eq!(
        body(4)["schema"],
        "noesora.memory-harness.task-claim-request/v1"
    );
    assert_eq!(body(4)["lease_seconds"], 120);
    assert!(body(4)["run_id"].as_str().unwrap().starts_with("run_"));
    assert_eq!(requests[4].body, requests[5].body);
    assert_eq!(requests[4].headers["idempotency-key"], "replay-claim");
    assert_eq!(requests[5].headers["idempotency-key"], "replay-claim");
    assert_eq!(
        body(6),
        json!({"schema": "noesora.memory-harness.task-renew-request/v1", "epoch": 1})
    );
    assert_eq!(
        body(7),
        json!({"schema": "noesora.memory-harness.task-complete-request/v1", "epoch": 1,
        "result_summary": "Finished", "citations": [memory, citation]})
    );
    assert_eq!(
        body(8),
        json!({"schema": "noesora.memory-harness.approval-request/v1", "epoch": 1,
        "scope": "deploy", "revision_hash": REVISION, "summary": "Ready", "expires_at": EXPIRES})
    );
    assert_eq!(body(9)["citations"], json!([]));
    let generated: std::collections::HashSet<_> = [0, 6, 7, 8, 9]
        .iter()
        .map(|&i| uuid::Uuid::parse_str(&requests[i].headers["idempotency-key"]).unwrap())
        .collect();
    assert_eq!(generated.len(), 5);
}

#[test]
fn task_auth_and_conflict_errors_guide_recovery_without_fallback() {
    let server = TestServer::start(vec![
        identity(ACCOUNT),
        TestReply::status_json(
            409,
            json!({"schema": "noesora.error/v1", "code": "OBJECT_ID_CONFLICT", "message": "The task epoch is stale."}),
        ),
        identity(ACCOUNT),
        TestReply::status_json(
            401,
            json!({"schema": "noesora.error/v1", "code": "AUTHENTICATION_REQUIRED", "message": "Authentication is required."}),
        ),
    ]);
    let api = CloudApi::new(&server.origin).unwrap();
    let credentials = MemoryAgentStore::default();
    let run = |args: &[&str]| {
        run_task(&api, &credentials, args, || {
            panic!("must not try human auth")
        })
        .unwrap_err()
    };
    let missing = run(&["claim", TASK]);
    assert_eq!(missing.code, "AGENT_LOGIN_REQUIRED");
    assert!(missing.message.contains("noesora agent register"));
    assert_eq!(
        run(&["list", "--auth", "agent"]).code,
        "AGENT_LOGIN_REQUIRED"
    );
    assert_eq!(
        run(&["claim", TASK, "--auth", "human"]).code,
        "AGENT_AUTH_REQUIRED"
    );
    install_agent(&credentials, api.origin(), AGENT);
    let run =
        |args: &[&str]| run_task(&api, &credentials, args, || Ok(HUMAN.to_owned())).unwrap_err();
    let stale = run(&["renew", TASK, "--epoch", "0"]);
    let revoked = run(&["list"]);
    assert_eq!(stale.json()["http_status"], 409);
    assert_eq!(stale.code, "OBJECT_ID_CONFLICT");
    assert!(
        stale.message.contains("epoch is stale") && stale.message.contains("noesora task show")
    );
    assert_eq!(revoked.json()["http_status"], 401);
    assert_eq!(revoked.code, "AUTHENTICATION_REQUIRED");
    assert!(
        revoked.message.contains("invalid or revoked")
            && revoked.message.contains("noesora agent register")
    );
    assert!(!revoked.message.contains(TOKEN));
    assert_eq!(
        super::emit_error(true, stale),
        std::process::ExitCode::from(2)
    );
    assert_eq!(
        super::emit_error(false, revoked),
        std::process::ExitCode::from(2)
    );
    assert_eq!(server.finish().len(), 4);
}

#[test]
fn stale_agent_binding_never_sends_a_task_request_for_a_different_account() {
    let server = TestServer::start((0..5).map(|_| identity("user_other")).collect());
    let api = CloudApi::new(&server.origin).unwrap();
    let credentials = MemoryAgentStore::default();
    install_agent(&credentials, api.origin(), AGENT);
    for args in [
        &["list"][..],
        &["show", TASK],
        &["create", "--project", "cli", "--title", "new"],
        &["list", "--auth", "agent"],
        &["claim", TASK],
    ] {
        let error = run_task(&api, &credentials, args, || Ok(HUMAN.to_owned())).unwrap_err();
        assert_eq!(error.code, "AGENT_ACCOUNT_MISMATCH");
        assert!(error.message.contains("noesora agent register"));
    }

    let error = run_task(&api, &credentials, &["list"], || {
        Err(super::auth::login_required())
    })
    .unwrap_err();
    assert_eq!(error.code, "CLOUD_LOGIN_REQUIRED");

    let legacy: AgentCredential = serde_json::from_value(json!({
        "api_origin": api.origin(), "agent_id": AGENT, "device_id": DEVICE, "token": TOKEN
    }))
    .unwrap();
    credentials.save(&legacy).unwrap();
    let error = run_task(&api, &credentials, &["list"], || {
        panic!("unbound credentials must be rejected immediately")
    })
    .unwrap_err();
    assert_eq!(error.code, "AGENT_ACCOUNT_MISMATCH");

    let requests = server.finish();
    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(
        |req| req.path == "/v1/me" && req.headers["authorization"] == format!("Bearer {HUMAN}")
    ));
}

#[test]
fn cloud_logout_attempts_agent_revocation_before_oauth_and_always_clears_local_agent() {
    for (reply, expected) in [
        (no_content(), "revoked"),
        (
            TestReply::status_json(503, json!({"code": "SERVICE_UNAVAILABLE"})),
            "failed",
        ),
    ] {
        let server = TestServer::start(vec![reply, TestReply::status_json(503, json!({}))]);
        let temp = TempStore::new();
        let account = auth::test_account(&server.origin);
        let human = MemoryCredentialStore::default();
        auth::save_account(&temp.store, &account).unwrap();
        human
            .save(
                &server.origin,
                &auth::test_tokens(&account, HUMAN, u64::MAX, None),
            )
            .unwrap();
        let agents = MemoryAgentStore::default();
        install_agent(&agents, &server.origin, AGENT);
        install_agent(&agents, "https://other.example", AGENT);

        let result = auth::logout_with(&temp.store, &human, &agents, true).unwrap();
        assert!(agents.load(&server.origin).unwrap().is_none());
        assert!(human.load(&server.origin).unwrap().is_none());
        assert!(agents.load("https://other.example").unwrap().is_some());
        assert_eq!(result.payload["agent_remote_revocation"], expected);
        if expected == "failed" {
            let warning = result.payload["agent_revocation_warning"].as_str().unwrap();
            assert!(warning.contains("remote revocation was not confirmed"));
            assert_eq!(result.diagnostics, [warning]);
        } else {
            assert!(result.diagnostics.is_empty());
        }
        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "DELETE");
        assert_eq!(requests[0].path, format!("/v1/me/agents/{AGENT}"));
        assert!(requests[0].headers["authorization"] == format!("Bearer {HUMAN}"));
        assert_eq!(requests[1].path, "/.well-known/openid-configuration");
    }
}

#[test]
fn cloud_logout_without_a_human_token_still_clears_local_agent_and_warns() {
    let server = TestServer::start(vec![]);
    let temp = TempStore::new();
    auth::save_account(&temp.store, &auth::test_account(&server.origin)).unwrap();
    let agents = MemoryAgentStore::default();
    install_agent(&agents, &server.origin, AGENT);
    let result = auth::logout_with(
        &temp.store,
        &MemoryCredentialStore::default(),
        &agents,
        true,
    )
    .unwrap();
    assert!(agents.load(&server.origin).unwrap().is_none());
    assert_eq!(result.payload["agent_remote_revocation"], "unavailable");
    assert!(result.diagnostics[0].contains("remote revocation was not confirmed"));
    assert!(server.finish().is_empty());
}
