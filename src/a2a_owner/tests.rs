use std::time::Duration;

use super::*;
use crate::a2a::{self as client, RunStatus};
use crate::a2a_tasks::{Notice, TaskDb};
use crate::config::{A2aDelivery, A2aServerConfig};

const TOKEN: &str = "owner-test-token-0123456789";
const TOKEN_ENV: &str = "PUSH_A2A_OWNER_TEST_TOKEN";

struct Harness {
    base: String,
    runtime: Arc<DelegatedRuntime>,
    commands: mpsc::Receiver<Command>,
}

fn server_config(bind: &str) -> A2aServerConfig {
    A2aServerConfig {
        bind: bind.to_string(),
        public_url: None,
        token_env: TOKEN_ENV.to_string(),
        allow_remote_bind: false,
        name: Some("Owner Push".into()),
        description: None,
        timeout: None,
        max_concurrent: None,
        delivery: A2aDelivery::Owner,
        pr_link_repos: vec!["owner/repo".into()],
        waiting_timeout: None,
        requests: Vec::new(),
    }
}

async fn spawn(owner_known: bool) -> Harness {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let cfg = server_config(&addr);
    let settings =
        crate::a2a_server::settings(&cfg, |name| (name == TOKEN_ENV).then(|| TOKEN.to_string()))
            .unwrap();
    let db = TaskDb::open(crate::test_support::temp_path("a2a-owner")).unwrap();
    if owner_known {
        db.set_owner_thread("telegram", "42", "telegram:dm:42", 1)
            .unwrap();
    }
    let runtime = Arc::new(
        DelegatedRuntime::new(db, "telegram".into(), "42".into(), Duration::from_secs(60))
            .with_requests(vec!["deploy-app".into()]),
    );
    let (tx, rx) = mpsc::channel(8);
    let app = router(
        &settings,
        OwnerHandler::new(runtime.clone(), tx, cfg.pr_link_repos.clone()),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Harness {
        base: format!("http://{addr}"),
        runtime,
        commands: rx,
    }
}

fn opts(base: &str, extra: &[&str]) -> client::RunOptions {
    std::env::set_var(TOKEN_ENV, TOKEN);
    let mut args = vec![base, "--token-env", TOKEN_ENV, "--no-wait"];
    args.extend_from_slice(extra);
    client::parse_run_args(&args).unwrap()
}

fn task_opts(base: &str) -> client::RunOptions {
    std::env::set_var(TOKEN_ENV, TOKEN);
    client::parse_task_args("status", &[base, "x", "--token-env", TOKEN_ENV])
        .unwrap()
        .0
}

#[tokio::test]
async fn no_wait_returns_the_task_id_and_queues_one_run() {
    let mut h = spawn(true).await;
    let result = client::run(&opts(&h.base, &["--message-id", "m-1"]), "deploy the docs").await;
    assert_eq!(result.status, RunStatus::Accepted, "{result:?}");
    let task_id = result.remote_task_id.clone().unwrap();
    let Command::Enqueue {
        task_id: queued,
        prompt,
    } = h.commands.recv().await.unwrap();
    assert_eq!(queued, task_id);
    assert_eq!(prompt, "deploy the docs");

    // A retry with the same messageId after a lost answer: same task, no run.
    let again = client::run(&opts(&h.base, &["--message-id", "m-1"]), "deploy the docs").await;
    assert_eq!(again.remote_task_id.as_deref(), Some(task_id.as_str()));
    assert!(h.commands.try_recv().is_err(), "no second run");

    let status = client::task_op(&task_opts(&h.base), &task_id, false).await;
    assert_eq!(status.state, Some("working"));
}

#[tokio::test]
async fn second_task_is_rejected_as_busy() {
    let h = spawn(true).await;
    let first = client::run(&opts(&h.base, &[]), "one").await;
    assert_eq!(first.status, RunStatus::Accepted);
    let second = client::run(&opts(&h.base, &[]), "two").await;
    assert_eq!(second.status, RunStatus::Rejected, "{second:?}");
    assert_eq!(second.error.as_deref(), Some("remote_rejected"));
    assert!(second.reply.is_empty());
}

#[tokio::test]
async fn unknown_owner_conversation_is_rejected_as_not_ready() {
    let mut h = spawn(false).await;
    let result = client::run(&opts(&h.base, &[]), "hello").await;
    assert_eq!(result.status, RunStatus::Rejected, "{result:?}");
    let status = client::task_op(&task_opts(&h.base), &result.remote_task_id.unwrap(), false).await;
    assert_eq!(status.reason.as_deref(), Some(reason::NOT_READY));
    assert!(h.commands.try_recv().is_err());
}

#[tokio::test]
async fn caller_sees_state_reason_and_pr_link_only() {
    let mut h = spawn(true).await;
    let result = client::run(&opts(&h.base, &[]), "open a PR").await;
    let task_id = result.remote_task_id.unwrap();
    h.commands.recv().await.unwrap();
    {
        let db = h.runtime.db();
        db.mark_started(&task_id, now_ms()).unwrap();
        db.set_pr(&task_id, "owner/repo", 7, now_ms()).unwrap();
        db.mark_waiting(&task_id, now_ms()).unwrap();
        db.settle_turn(&task_id, now_ms()).unwrap();
    }
    let http = reqwest::Client::new();
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "GetTask", "params": {"id": task_id}
    });
    let raw: serde_json::Value = http
        .post(format!("{}{RPC_PATH}", h.base))
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("A2A-Version", a2a::VERSION)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let task = &raw["result"];
    assert_eq!(task["status"]["state"], "TASK_STATE_INPUT_REQUIRED");
    assert!(task["status"].get("message").is_none(), "{task}");
    assert!(task.get("artifacts").is_none() && task.get("history").is_none());
    assert_eq!(
        task["metadata"]["pr"]["url"],
        "https://github.com/owner/repo/pull/7"
    );
    let status = client::task_op(&task_opts(&h.base), &task_id, false).await;
    assert_eq!(status.state, Some("waiting"));
}

#[test]
fn pr_link_needs_an_allowed_repo() {
    let mut task = crate::a2a_tasks::TaskRow {
        id: "t".into(),
        message_id: "m".into(),
        context_id: "c".into(),
        state: State::Completed,
        reason: None,
        waiting_marked: false,
        pr_repo: Some("other/repo".into()),
        pr_number: Some(1),
        created_ms: 0,
        started_ms: None,
        updated_ms: 0,
    };
    assert!(pr_link(&["owner/repo".into()], &task).is_none());
    task.pr_repo = Some("owner/repo".into());
    assert!(pr_link(&["owner/repo".into()], &task).is_some());
}

#[tokio::test]
async fn cancel_queued_task_never_starts_and_notifies_the_owner() {
    let mut h = spawn(true).await;
    let task_id = client::run(&opts(&h.base, &[]), "later")
        .await
        .remote_task_id
        .unwrap();
    h.commands.recv().await.unwrap();
    let canceled = client::task_op(&task_opts(&h.base), &task_id, true).await;
    assert_eq!(canceled.state, Some("canceled"), "{canceled:?}");
    assert!(
        !h.runtime.start(&task_id),
        "a canceled queued task must not start"
    );
    assert_eq!(
        h.runtime.db().pending_notices().unwrap(),
        vec![(task_id.clone(), Notice::Canceled)]
    );
    let again = client::task_op(&task_opts(&h.base), &task_id, true).await;
    assert_eq!(again.error.as_deref(), Some("task_not_cancelable"));
}

#[tokio::test]
async fn cancel_running_task_signals_the_worker() {
    let mut h = spawn(true).await;
    let task_id = client::run(&opts(&h.base, &[]), "long")
        .await
        .remote_task_id
        .unwrap();
    h.commands.recv().await.unwrap();
    assert!(h.runtime.start(&task_id));
    let stop = h.runtime.cancel_handle(&task_id);
    let canceled = client::task_op(&task_opts(&h.base), &task_id, true).await;
    assert_eq!(
        canceled.state,
        Some("working"),
        "canceled only once the run ended"
    );
    tokio::time::timeout(Duration::from_secs(1), stop.notified())
        .await
        .expect("running task is told to stop");
    assert!(h.runtime.db().pending_notices().unwrap().is_empty());
}

#[tokio::test]
async fn every_protocol_call_requires_the_token() {
    let h = spawn(true).await;
    let http = reqwest::Client::new();
    for (method, params) in [
        (
            "SendMessage",
            serde_json::json!({"message": {"messageId": "m", "role": "ROLE_USER", "parts": [{"text": "hi"}]}}),
        ),
        ("GetTask", serde_json::json!({"id": "x"})),
        ("CancelTask", serde_json::json!({"id": "x"})),
    ] {
        let body =
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        for auth in [None, Some("Bearer wrong-token-xxxxxxxxxxxx")] {
            let mut request = http.post(format!("{}{RPC_PATH}", h.base)).json(&body);
            if let Some(auth) = auth {
                request = request.header("Authorization", auth);
            }
            assert_eq!(
                request.send().await.unwrap().status(),
                401,
                "{method} {auth:?}"
            );
        }
    }
    assert!(
        h.runtime.db().active().unwrap().is_none(),
        "nothing was admitted"
    );
}

#[test]
fn unknown_reasons_never_reach_the_caller() {
    assert_eq!(known_reason("busy"), Some("busy"));
    assert_eq!(known_reason("run this command"), None);
}

async fn rpc(
    base: &str,
    token: &str,
    method: &str,
    params: serde_json::Value,
) -> (u16, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("{base}{RPC_PATH}"))
        .header("Authorization", format!("Bearer {token}"))
        .header("A2A-Version", a2a::VERSION)
        .json(&serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

#[tokio::test]
async fn dispatcher_lists_and_answers_requests_on_the_a2a_path() {
    let h = spawn(true).await;
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let request = crate::a2a_requests::NewRequest {
        action: "deploy-app".into(),
        commit: Some(sha.into()),
        source: None,
        hours: None,
    };
    let id = h.runtime.db().create_request(&request, now_ms()).unwrap();

    let (status, _) = rpc(&h.base, "wrong", "ListRequests", serde_json::json!({})).await;
    assert_eq!(status, 401, "bearer check comes first");

    let (_, listed) = rpc(&h.base, TOKEN, "ListRequests", serde_json::json!({})).await;
    let rows = listed["result"]["requests"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["id"], id.as_str());
    assert_eq!(rows[0]["commit"], sha);
    assert_eq!(rows[0]["state"], "pending");
    assert!(rows[0].get("source").is_none());

    let answer = serde_json::json!({"id": id, "state": "running"});
    let (_, running) = rpc(&h.base, TOKEN, "AnswerRequest", answer.clone()).await;
    assert_eq!(running["result"]["state"], "running", "{running}");
    let (_, again) = rpc(&h.base, TOKEN, "AnswerRequest", answer).await;
    assert_eq!(again["result"]["state"], "running", "idempotent");
    let (_, bad) = rpc(
        &h.base,
        TOKEN,
        "AnswerRequest",
        serde_json::json!({"id": id, "state": "done", "reason": "see https://example.com"}),
    )
    .await;
    assert_eq!(bad["error"]["message"], "invalid_reason");
    let (_, unknown) = rpc(
        &h.base,
        TOKEN,
        "AnswerRequest",
        serde_json::json!({"id": "x", "state": "done"}),
    )
    .await;
    assert_eq!(unknown["error"]["message"], "request_not_found");

    // Other methods still reach the A2A handler.
    let (_, task) = rpc(&h.base, TOKEN, "GetTask", serde_json::json!({"id": "nope"})).await;
    assert!(task["error"].is_object(), "{task}");
    assert_ne!(task["error"]["message"], "unknown_method");
}
