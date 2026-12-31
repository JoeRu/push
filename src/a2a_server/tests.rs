use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::a2a::{self as client, RunStatus};

const TOKEN: &str = "test-token-0123456789";

/// Echoes the prompt's current message, records sessions, and can hang or
/// fail on request.
#[derive(Default)]
struct FakeRun {
    calls: Mutex<Vec<(String, bool)>>,
    counter: AtomicUsize,
}

impl AgentRun for Arc<FakeRun> {
    async fn run(
        &self,
        session_id: String,
        is_new: bool,
        instructions: String,
        prompt: String,
    ) -> Result<agent::RunOutput, RunError> {
        assert!(instructions.contains("Push-owned base policy"));
        self.calls
            .lock()
            .unwrap()
            .push((session_id.clone(), is_new));
        let message = crate::prompt::current_message(&prompt).unwrap_or_default();
        assert!(prompt.contains("remote_agent_request"));
        match message.as_str() {
            "hang" => std::future::pending().await,
            "fail" => Err(RunError::Failed("secret backend detail".into())),
            _ => Ok(agent::RunOutput {
                reply: format!("reply to {message}"),
                session_id: Some(session_id),
            }),
        }
    }

    fn initial_session_id(&self) -> String {
        format!("session-{}", self.counter.fetch_add(1, Ordering::SeqCst))
    }
}

fn config(bind: &str) -> A2aServerConfig {
    A2aServerConfig {
        bind: bind.to_string(),
        public_url: None,
        token_env: "TOKEN".to_string(),
        allow_remote_bind: false,
        name: Some("Test Push".into()),
        description: None,
        timeout: None,
        max_concurrent: Some(1),
        delivery: Default::default(),
        pr_link_repos: Vec::new(),
        waiting_timeout: None,
        requests: Vec::new(),
    }
}

fn lookup(name: &str) -> Option<String> {
    (name == "TOKEN").then(|| TOKEN.to_string())
}

#[test]
fn settings_require_loopback_token_and_secure_public_url() {
    let ok = settings(&config("127.0.0.1:8765"), lookup).unwrap();
    assert_eq!(ok.public_url.as_str(), "http://127.0.0.1:8765/");

    let err = settings(&config("0.0.0.0:8765"), lookup).unwrap_err();
    assert!(err.to_string().contains("not loopback"), "{err}");
    let mut remote = config("0.0.0.0:8765");
    remote.allow_remote_bind = true;
    remote.public_url = Some("https://push.example.com".into());
    assert!(settings(&remote, lookup).is_ok());

    let err = settings(&config("127.0.0.1:1"), |_| None).unwrap_err();
    assert!(err.to_string().contains("is not set"), "{err}");
    let err = settings(&config("127.0.0.1:1"), |_| Some("short".into())).unwrap_err();
    assert!(err.to_string().contains("at least"), "{err}");

    let mut plain = config("127.0.0.1:1");
    plain.public_url = Some("http://push.example.com".into());
    assert!(settings(&plain, lookup).is_err());

    let mut zero = config("127.0.0.1:1");
    zero.max_concurrent = Some(0);
    assert!(settings(&zero, lookup).is_err());
}

#[test]
fn card_advertises_public_url_and_bearer_auth() {
    let mut cfg = config("127.0.0.1:8765");
    cfg.public_url = Some("https://push.example.com/".into());
    let card = agent_card(&settings(&cfg, lookup).unwrap());
    assert_eq!(card.name, "Test Push");
    assert_eq!(card.supported_interfaces.len(), 1);
    assert_eq!(
        card.supported_interfaces[0].url,
        "https://push.example.com/a2a"
    );
    assert!(card.security_schemes.unwrap().contains_key("bearer"));
    assert_eq!(card.security_requirements.map(|r| r.len()), Some(1));
}

async fn spawn(fake: Arc<FakeRun>, max_concurrent: usize) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let mut cfg = config(&addr);
    cfg.max_concurrent = Some(max_concurrent);
    let settings = settings(&cfg, lookup).unwrap();
    let dir = tempdir();
    let composer = Composer::load(&dir, &dir).unwrap();
    let app = router(&settings, PushExecutor::new(fake, composer, max_concurrent));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn tempdir() -> String {
    let dir = std::env::temp_dir().join(format!("push-a2a-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_string_lossy().to_string()
}

fn opts(base: &str, timeout: &str) -> client::RunOptions {
    std::env::set_var("PUSH_A2A_SERVER_TEST_TOKEN", TOKEN);
    client::parse_run_args(&[
        base,
        "--token-env",
        "PUSH_A2A_SERVER_TEST_TOKEN",
        "--poll-interval",
        "20ms",
        "--timeout",
        timeout,
    ])
    .unwrap()
}

#[tokio::test]
async fn push_client_round_trips_through_push_server() {
    let fake = Arc::new(FakeRun::default());
    let base = spawn(fake.clone(), 2).await;
    let result = client::run(&opts(&base, "5s"), "hello there").await;
    assert_eq!(result.status, RunStatus::Succeeded, "{result:?}");
    assert_eq!(result.reply, "reply to hello there");
    assert_eq!(result.agent.as_deref(), Some("Test Push"));
    assert_eq!(fake.calls.lock().unwrap().len(), 1);
    assert!(
        fake.calls.lock().unwrap()[0].1,
        "first message starts a new session"
    );
}

#[tokio::test]
async fn protocol_calls_require_the_bearer_token_but_the_card_is_public() {
    let base = spawn(Arc::new(FakeRun::default()), 1).await;
    let http = reqwest::Client::new();
    let card = http
        .get(format!("{base}/.well-known/agent-card.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(card.status(), 200);

    let body =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "GetTask", "params": {"id": "x"}});
    for auth in [None, Some("Bearer wrong-token-xxxxxxxx"), Some(TOKEN)] {
        let mut request = http.post(format!("{base}{RPC_PATH}")).json(&body);
        if let Some(auth) = auth {
            request = request.header("Authorization", auth);
        }
        assert_eq!(request.send().await.unwrap().status(), 401, "{auth:?}");
    }

    // Without a token the Push client fails cleanly too.
    let mut no_token = opts(&base, "2s");
    no_token.token_env = None;
    let result = client::run(&no_token, "hi").await;
    assert_eq!(
        result.error.as_deref(),
        Some("remote_unauthorized"),
        "{result:?}"
    );
}

#[tokio::test]
async fn backend_failures_are_reported_without_detail() {
    let base = spawn(Arc::new(FakeRun::default()), 1).await;
    let result = client::run(&opts(&base, "5s"), "fail").await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    assert_eq!(result.error.as_deref(), Some("remote_failed"));
    assert_eq!(result.reply, "The agent run failed.");
    assert!(!result.reply.contains("secret"));
}

#[tokio::test]
async fn busy_server_rejects_and_client_timeout_cancels() {
    let fake = Arc::new(FakeRun::default());
    let base = spawn(fake.clone(), 1).await;
    let hanging_opts = opts(&base, "600ms");
    let busy_opts = opts(&base, "5s");
    let (timed_out, busy) = tokio::join!(client::run(&hanging_opts, "hang"), async {
        // Wait until the hanging run holds the only slot.
        for _ in 0..100 {
            if !fake.calls.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        client::run(&busy_opts, "hello").await
    });
    assert_eq!(busy.status, RunStatus::Rejected, "{busy:?}");
    assert_eq!(busy.error.as_deref(), Some("remote_rejected"));
    assert_eq!(timed_out.status, RunStatus::TimedOut, "{timed_out:?}");

    // Cancel released the slot, so the next request runs.
    let mut after = None;
    for _ in 0..50 {
        let result = client::run(&opts(&base, "5s"), "again").await;
        if result.succeeded() {
            after = Some(result);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        after.expect("slot released after cancel").reply,
        "reply to again"
    );
}
