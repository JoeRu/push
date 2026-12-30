use std::cell::RefCell;
use std::collections::VecDeque;

use a2a::{Artifact, StreamResponse, TaskStatus, TaskStatusUpdateEvent};
use a2a_server::{
    AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore, StaticAgentCard,
};
use futures_util::stream::{self, BoxStream, StreamExt};

use super::*;

// ---------------------------------------------------------------------------
// Scripted fake for the run loop
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Fake {
    send: RefCell<Option<Result<SendMessageResponse, A2AError>>>,
    polls: RefCell<VecDeque<Result<Task, A2AError>>>,
    sent: RefCell<Vec<SendMessageRequest>>,
    cancelled: RefCell<Vec<String>>,
}

impl Fake {
    fn new(
        send: Result<SendMessageResponse, A2AError>,
        polls: Vec<Result<Task, A2AError>>,
    ) -> Self {
        Self {
            send: RefCell::new(Some(send)),
            polls: RefCell::new(polls.into()),
            ..Default::default()
        }
    }
}

impl Remote for Fake {
    async fn send(&self, req: SendMessageRequest) -> Result<SendMessageResponse, A2AError> {
        self.sent.borrow_mut().push(req);
        self.send.borrow_mut().take().expect("send called once")
    }

    async fn get(&self, _task_id: &str) -> Result<Task, A2AError> {
        let next = self.polls.borrow_mut().pop_front();
        match next {
            Some(result) => result,
            None => std::future::pending().await,
        }
    }

    async fn cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.cancelled.borrow_mut().push(task_id.to_string());
        Ok(task(TaskState::Canceled, None, vec![]))
    }
}

fn task(state: TaskState, status_text: Option<&str>, artifacts: Vec<&str>) -> Task {
    Task {
        id: "task-1".into(),
        context_id: "ctx".into(),
        status: TaskStatus {
            state,
            message: status_text.map(|text| Message::new(Role::Agent, vec![Part::text(text)])),
            timestamp: None,
        },
        artifacts: (!artifacts.is_empty()).then(|| {
            artifacts
                .into_iter()
                .enumerate()
                .map(|(i, text)| Artifact {
                    artifact_id: format!("a{i}"),
                    name: None,
                    description: None,
                    parts: vec![Part::text(text)],
                    metadata: None,
                    extensions: None,
                })
                .collect()
        }),
        history: None,
        metadata: None,
    }
}

async fn drive_fake(fake: &Fake, timeout: Duration) -> RunResult {
    let mut opts = parse_run_args(&["https://agent.example"]).unwrap();
    opts.skill = Some("research".to_string());
    drive(
        fake,
        "run-1",
        "hello",
        &opts,
        timeout,
        Duration::from_millis(10),
    )
    .await
}

#[tokio::test]
async fn completed_task_after_polling_returns_artifact_text() {
    let fake = Fake::new(
        Ok(SendMessageResponse::Task(task(
            TaskState::Submitted,
            None,
            vec![],
        ))),
        vec![
            Ok(task(TaskState::Working, None, vec![])),
            Err(A2AError::internal("connection reset")),
            Ok(task(
                TaskState::Completed,
                Some("ignored"),
                vec!["one", "two"],
            )),
        ],
    );
    let result = drive_fake(&fake, Duration::from_secs(5)).await;
    assert_eq!(result.status, RunStatus::Succeeded);
    assert_eq!(result.reply, "one\n\ntwo");
    assert_eq!(result.remote_task_id.as_deref(), Some("task-1"));
    assert_eq!(result.remote_state.as_deref(), Some("TASK_STATE_COMPLETED"));

    let sent = fake.sent.borrow();
    let request = &sent[0];
    assert_eq!(request.message.text(), Some("hello"));
    assert!(request.message.context_id.is_some());
    assert_eq!(
        request.configuration.as_ref().unwrap().return_immediately,
        Some(true)
    );
    let metadata = request.message.metadata.as_ref().unwrap();
    assert_eq!(metadata["push.run_id"], "run-1");
    assert_eq!(metadata["push.skill"], "research");
}

#[tokio::test]
async fn direct_message_reply_succeeds_without_polling() {
    let fake = Fake::new(
        Ok(SendMessageResponse::Message(Message::new(
            Role::Agent,
            vec![Part::text("hi there")],
        ))),
        vec![],
    );
    let result = drive_fake(&fake, Duration::from_secs(5)).await;
    assert_eq!(result.status, RunStatus::Succeeded);
    assert_eq!(result.reply, "hi there");
    assert!(result.remote_task_id.is_none());
}

#[tokio::test]
async fn interrupted_and_failed_states_map_to_stable_codes() {
    for (state, status, code) in [
        (
            TaskState::AuthRequired,
            RunStatus::Failed,
            "remote_auth_required",
        ),
        (TaskState::Failed, RunStatus::Failed, "remote_failed"),
        (TaskState::Rejected, RunStatus::Rejected, "remote_rejected"),
        (
            TaskState::Canceled,
            RunStatus::Cancelled,
            "remote_cancelled",
        ),
    ] {
        let fake = Fake::new(
            Ok(SendMessageResponse::Task(task(
                state.clone(),
                Some("need more"),
                vec![],
            ))),
            vec![],
        );
        let result = drive_fake(&fake, Duration::from_secs(5)).await;
        assert_eq!(result.status, status, "{state:?}");
        assert_eq!(result.error.as_deref(), Some(code), "{state:?}");
        assert_eq!(result.reply, "need more");
    }
}

#[tokio::test]
async fn timeout_cancels_remote_task() {
    let fake = Fake::new(
        Ok(SendMessageResponse::Task(task(
            TaskState::Working,
            None,
            vec![],
        ))),
        vec![],
    );
    let result = drive_fake(&fake, Duration::from_millis(100)).await;
    assert_eq!(result.status, RunStatus::TimedOut);
    assert_eq!(result.error.as_deref(), Some("timed_out"));
    assert_eq!(*fake.cancelled.borrow(), vec!["task-1".to_string()]);
}

#[tokio::test]
async fn unauthorized_send_is_not_retried() {
    let fake = Fake::new(
        Err(A2AError::internal("HTTP 401 Unauthorized: nope")),
        vec![],
    );
    let result = drive_fake(&fake, Duration::from_secs(5)).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(result.error.as_deref(), Some("remote_unauthorized"));
    assert_eq!(fake.sent.borrow().len(), 1);
}

#[tokio::test]
async fn missing_task_while_polling_is_final() {
    let fake = Fake::new(
        Ok(SendMessageResponse::Task(task(
            TaskState::Working,
            None,
            vec![],
        ))),
        vec![Err(A2AError::task_not_found("task-1"))],
    );
    let result = drive_fake(&fake, Duration::from_secs(5)).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(result.error.as_deref(), Some("remote_error"));
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

#[test]
fn card_url_appends_well_known_path_and_requires_secure_scheme() {
    assert_eq!(
        card_url("https://agent.example.com").unwrap().as_str(),
        "https://agent.example.com/.well-known/agent-card.json"
    );
    assert_eq!(
        card_url("https://agent.example.com/a2a/").unwrap().as_str(),
        "https://agent.example.com/a2a/.well-known/agent-card.json"
    );
    assert_eq!(
        card_url("https://x.example/card.json").unwrap().as_str(),
        "https://x.example/card.json"
    );
    assert!(card_url("http://127.0.0.1:8080").is_ok());
    assert!(card_url("http://[::1]:8080").is_ok());
    assert!(card_url("http://localhost").is_ok());
    assert!(card_url("http://agent.example.com").is_err());
    assert!(card_url("ftp://agent.example.com").is_err());
}

fn card_json(interfaces: &[&str]) -> AgentCard {
    serde_json::from_value(serde_json::json!({
        "name": "Test",
        "description": "test agent",
        "version": "1",
        "supportedInterfaces": interfaces
            .iter()
            .map(|url| serde_json::json!({"url": url, "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}))
            .collect::<Vec<_>>(),
        "capabilities": {},
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": [{"id": "research", "name": "Research", "description": "d", "tags": []}],
    }))
    .unwrap()
}

#[test]
fn credentials_are_only_sent_to_the_card_origin() {
    let origin = Url::parse("https://agent.example.com/.well-known/agent-card.json").unwrap();
    let card = card_json(&[
        "https://agent.example.com/rpc",
        "https://other.example.com/rpc",
    ]);

    let kept = prepare_card(card.clone(), &origin, true, None).unwrap();
    assert_eq!(kept.supported_interfaces.len(), 1);
    assert!(kept.supported_interfaces[0]
        .url
        .starts_with("https://agent.example.com"));

    let kept = prepare_card(card, &origin, false, None).unwrap();
    assert_eq!(kept.supported_interfaces.len(), 2);

    let elsewhere = card_json(&["https://other.example.com/rpc"]);
    let (code, _) = prepare_card(elsewhere, &origin, true, None).unwrap_err();
    assert_eq!(code, "insecure_endpoint");
}

#[test]
fn insecure_interfaces_and_unknown_skills_are_rejected() {
    let origin = Url::parse("https://agent.example.com/card.json").unwrap();
    let (code, _) = prepare_card(
        card_json(&["http://agent.example.com/rpc"]),
        &origin,
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(code, "insecure_endpoint");

    let (code, _) = prepare_card(
        card_json(&["https://agent.example.com/rpc"]),
        &origin,
        false,
        Some("nope"),
    )
    .unwrap_err();
    assert_eq!(code, "unknown_skill");
}

#[test]
fn non_text_parts_become_placeholders() {
    let mut file = Part::raw(vec![1, 2, 3]);
    file.filename = Some("report.pdf".into());
    file.media_type = Some("application/pdf".into());
    let text = parts_text(&[Part::text("see"), file]);
    assert_eq!(text, "see\n[file: report.pdf, application/pdf, 3 bytes]");
}

#[test]
fn oversized_reply_fails_instead_of_truncating() {
    let result = reply_result(
        "r",
        RunStatus::Succeeded,
        None,
        "x".repeat(MAX_REPLY_BYTES + 1),
    );
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(result.error.as_deref(), Some("output_too_large"));
    assert!(result.reply.is_empty());
}

#[test]
fn parses_run_arguments() {
    let opts = parse_run_args(&[
        "https://a.example",
        "--token-env",
        "TOKEN",
        "--skill",
        "research",
        "--timeout",
        "2m",
        "--poll-interval",
        "500ms",
    ])
    .unwrap();
    assert_eq!(opts.card_url, "https://a.example");
    assert_eq!(opts.token_env.as_deref(), Some("TOKEN"));
    assert_eq!(opts.skill.as_deref(), Some("research"));
    assert_eq!(opts.timeout, Some(Duration::from_secs(120)));
    assert_eq!(opts.poll_interval, Some(Duration::from_millis(500)));

    assert!(parse_run_args(&[]).is_err());
    assert!(parse_run_args(&["https://a", "--timeout"]).is_err());
    assert!(parse_run_args(&["https://a", "--timeout", "0s"]).is_err());
    assert!(parse_run_args(&["https://a", "--bogus"]).is_err());
    assert!(parse_run_args(&["https://a", "https://b"]).is_err());
}

#[tokio::test]
async fn empty_and_oversized_prompts_are_rejected_before_any_request() {
    let opts = parse_run_args(&["http://127.0.0.1:9"]).unwrap();
    let result = run(&opts, "  \n").await;
    assert_eq!(result.error.as_deref(), Some("invalid_prompt"));
    let result = run(&opts, &"x".repeat(MAX_PROMPT_BYTES + 1)).await;
    assert_eq!(result.error.as_deref(), Some("prompt_too_large"));
}

// ---------------------------------------------------------------------------
// End to end against the reference A2A server on loopback
// ---------------------------------------------------------------------------

/// Echoes the prompt back as an artifact, or never finishes if the prompt is
/// "hang".
struct EchoAgent;

impl AgentExecutor for EchoAgent {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let prompt = ctx
            .message
            .as_ref()
            .and_then(|message| message.text().map(str::to_string))
            .unwrap_or_default();
        let status = |state| TaskStatus {
            state,
            message: None,
            timestamp: Some(chrono::Utc::now()),
        };
        let initial = Ok(StreamResponse::Task(Task {
            id: ctx.task_id.clone(),
            context_id: ctx.context_id.clone(),
            status: status(TaskState::Working),
            artifacts: None,
            history: None,
            metadata: None,
        }));
        if prompt == "hang" {
            return stream::iter([initial]).chain(stream::pending()).boxed();
        }
        let artifact = Ok(StreamResponse::ArtifactUpdate(
            a2a::TaskArtifactUpdateEvent {
                task_id: ctx.task_id.clone(),
                context_id: ctx.context_id.clone(),
                artifact: Artifact {
                    artifact_id: "answer".into(),
                    name: None,
                    description: None,
                    parts: vec![Part::text(format!("echo: {prompt}"))],
                    metadata: None,
                    extensions: None,
                },
                append: None,
                last_chunk: Some(true),
                metadata: None,
            },
        ));
        let done = Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: ctx.task_id,
            context_id: ctx.context_id,
            status: status(TaskState::Completed),
            metadata: None,
        }));
        stream::iter([initial, artifact, done]).boxed()
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::iter([Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: ctx.task_id,
            context_id: ctx.context_id,
            status: TaskStatus {
                state: TaskState::Canceled,
                message: None,
                timestamp: Some(chrono::Utc::now()),
            },
            metadata: None,
        }))])
        .boxed()
    }
}

async fn spawn_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let card = card_json(&[&format!("{base}/rpc")]);
    let handler = Arc::new(DefaultRequestHandler::new(
        EchoAgent,
        InMemoryTaskStore::new(),
    ));
    let app = a2a_server::agent_card::agent_card_router(Arc::new(StaticAgentCard::new(card)))
        .nest("/rpc", a2a_server::jsonrpc::jsonrpc_router(handler));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn end_to_end_echo_against_reference_server() {
    let base = spawn_server().await;
    let opts = parse_run_args(&[&base, "--poll-interval", "20ms", "--skill", "research"]).unwrap();
    let result = run(&opts, "ping").await;
    assert_eq!(result.status, RunStatus::Succeeded, "{result:?}");
    assert_eq!(result.reply, "echo: ping");
    assert_eq!(result.agent.as_deref(), Some("Test"));
    assert_eq!(result.remote_state.as_deref(), Some("TASK_STATE_COMPLETED"));
}

#[tokio::test]
async fn end_to_end_timeout_against_reference_server() {
    let base = spawn_server().await;
    let opts = parse_run_args(&[&base, "--poll-interval", "20ms", "--timeout", "300ms"]).unwrap();
    let result = run(&opts, "hang").await;
    assert_eq!(result.status, RunStatus::TimedOut, "{result:?}");
    assert!(result.remote_task_id.is_some());
}

#[tokio::test]
async fn missing_token_env_is_rejected() {
    let opts = parse_run_args(&[
        "http://127.0.0.1:9",
        "--token-env",
        "PUSH_A2A_TEST_TOKEN_THAT_IS_NOT_SET",
    ])
    .unwrap();
    let result = run(&opts, "hi").await;
    assert_eq!(result.status, RunStatus::Rejected);
    assert_eq!(result.error.as_deref(), Some("missing_credential"));
}

#[test]
fn peer_defaults_fill_only_unset_flags() {
    let mut cfg = crate::test_support::test_config();
    cfg.a2a_peers.insert(
        "reviewer".into(),
        crate::config::A2aPeerConfig {
            url: "https://review.example.com".into(),
            description: "Review".into(),
            token_env: Some("REVIEW_TOKEN".into()),
            skill: Some("review".into()),
            timeout: Some("5m".into()),
            poll_interval: None,
        },
    );
    let mut opts = parse_run_args(&["reviewer", "--timeout", "1m"]).unwrap();
    assert!(is_peer_name(&opts.card_url));
    opts.resolve_peer(&cfg).unwrap();
    assert_eq!(opts.card_url, "https://review.example.com");
    assert_eq!(opts.token_env.as_deref(), Some("REVIEW_TOKEN"));
    assert_eq!(opts.skill.as_deref(), Some("review"));
    assert_eq!(opts.timeout, Some(Duration::from_secs(60)), "flag wins");
    assert_eq!(opts.poll_interval, None);

    let mut unknown = parse_run_args(&["nobody"]).unwrap();
    let error = unknown.resolve_peer(&cfg).unwrap_err().to_string();
    assert!(error.contains("configured peers: reviewer"), "{error}");
    assert!(!is_peer_name("https://x.example"));
}

#[tokio::test]
async fn input_required_keeps_polling_until_the_task_finishes() {
    let fake = Fake::new(
        Ok(SendMessageResponse::Task(task(
            TaskState::InputRequired,
            None,
            vec![],
        ))),
        vec![Ok(task(TaskState::Completed, None, vec!["done"]))],
    );
    let result = drive_fake(&fake, Duration::from_secs(5)).await;
    assert_eq!(result.status, RunStatus::Succeeded, "{result:?}");
    assert_eq!(result.reply, "done");
}

#[tokio::test]
async fn no_wait_returns_after_send_without_polling() {
    let fake = Fake::new(
        Ok(SendMessageResponse::Task(task(
            TaskState::Working,
            None,
            vec![],
        ))),
        vec![],
    );
    let mut opts =
        parse_run_args(&["https://agent.example", "--no-wait", "--message-id", "m-9"]).unwrap();
    opts.skill = None;
    let result = drive(
        &fake,
        "run-1",
        "hello",
        &opts,
        Duration::from_secs(5),
        Duration::from_millis(10),
    )
    .await;
    assert_eq!(result.status, RunStatus::Accepted);
    assert!(result.succeeded());
    assert_eq!(result.remote_state.as_deref(), Some("TASK_STATE_WORKING"));
}

#[test]
fn task_args_need_target_and_task_id() {
    let (opts, task) = parse_task_args("status", &["peer", "t-1", "--token-env", "T"]).unwrap();
    assert_eq!(opts.card_url, "peer");
    assert_eq!(task, "t-1");
    assert_eq!(opts.token_env.as_deref(), Some("T"));
    assert!(parse_task_args("cancel", &["peer"]).is_err());
    assert!(parse_task_args("cancel", &["peer", "t", "--bogus"]).is_err());
}
