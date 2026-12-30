//! Inbound A2A endpoint: `push a2a serve`.
//!
//! This is the one Push command that opens a listening socket. It is opt-in
//! (`[a2a_server]` plus running the command), binds loopback by default, and
//! requires a bearer token on every protocol call. Each remote message runs
//! the configured agent unattended, like a job, and the final reply goes back
//! to the caller only. See `docs/a2a/design.md`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use a2a::{
    A2AError, AgentCard, Artifact, Message, Part, Role, StreamResponse, Task,
    TaskArtifactUpdateEvent, TaskState, TaskStatus, TaskStatusUpdateEvent,
};
use a2a_server::{
    AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore, StaticAgentCard,
};
use anyhow::{bail, Context, Result};
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, BoxStream, StreamExt};
use reqwest::Url;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::agent::{self, RunError, Runner};
use crate::config::{A2aServerConfig, Config};
use crate::prompt::Composer;

pub(crate) const RPC_PATH: &str = "/a2a";
const MIN_TOKEN_BYTES: usize = 16;
const MAX_PROMPT_BYTES: usize = crate::a2a::MAX_PROMPT_BYTES;

/// Everything needed to run one remote request through the agent runtime.
pub(crate) trait AgentRun: Send + Sync + 'static {
    fn run(
        &self,
        session_id: String,
        is_new: bool,
        instructions: String,
        prompt: String,
    ) -> impl std::future::Future<Output = Result<agent::RunOutput, RunError>> + Send;
    fn initial_session_id(&self) -> String;
}

/// The real runtime: the configured agent, run unattended in the assistant
/// root with the same trust rules as a job.
pub(crate) struct RuntimeRun {
    runner: Runner,
    work_dir: String,
    timeout: Duration,
    trust_project_resources: bool,
}

impl AgentRun for RuntimeRun {
    async fn run(
        &self,
        session_id: String,
        is_new: bool,
        instructions: String,
        prompt: String,
    ) -> Result<agent::RunOutput, RunError> {
        let images: [PathBuf; 0] = [];
        let request = agent::Request {
            session_id: &session_id,
            is_new,
            work_dir: &self.work_dir,
            instructions: &instructions,
            prompt: &prompt,
            images: &images,
        };
        self.runner
            .run_unattended(request, self.timeout, self.trust_project_resources)
            .await
    }

    fn initial_session_id(&self) -> String {
        self.runner.initial_session_id()
    }
}

/// Validated server settings.
#[derive(Debug, Clone)]
pub(crate) struct ServerSettings {
    pub bind: SocketAddr,
    pub public_url: Url,
    pub token: String,
    pub name: String,
    pub description: String,
    pub max_concurrent: usize,
}

pub(crate) fn settings(
    cfg: &A2aServerConfig,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<ServerSettings> {
    let bind: SocketAddr = cfg
        .bind
        .parse()
        .with_context(|| format!("[a2a_server] bind {:?} is not a socket address", cfg.bind))?;
    if !bind.ip().is_loopback() && !cfg.allow_remote_bind {
        bail!(
            "[a2a_server] bind {bind} is not loopback; put a TLS reverse proxy in front and keep the loopback bind, or set allow_remote_bind = true"
        );
    }
    let token = lookup(&cfg.token_env)
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .with_context(|| format!("[a2a_server] token_env {} is not set", cfg.token_env))?;
    if token.len() < MIN_TOKEN_BYTES {
        bail!(
            "[a2a_server] token in {} must be at least {MIN_TOKEN_BYTES} bytes",
            cfg.token_env
        );
    }
    let public_url = cfg
        .public_url
        .clone()
        .unwrap_or_else(|| format!("http://{bind}"));
    let public_url = Url::parse(public_url.trim_end_matches('/'))
        .with_context(|| format!("[a2a_server] public_url {public_url:?} is invalid"))?;
    if !crate::a2a::is_allowed_endpoint(&public_url) {
        bail!("[a2a_server] public_url must use https (http only for loopback hosts)");
    }
    if cfg.max_concurrent() == 0 || cfg.max_concurrent() > 32 {
        bail!("[a2a_server] max_concurrent must be between 1 and 32");
    }
    Ok(ServerSettings {
        bind,
        public_url,
        token,
        name: cfg.name.clone().unwrap_or_else(|| "Push assistant".to_string()),
        description: cfg.description.clone().unwrap_or_else(|| {
            "Personal assistant reachable through Push. Accepts text requests and returns one final text reply.".to_string()
        }),
        max_concurrent: cfg.max_concurrent(),
    })
}

pub(crate) fn agent_card(settings: &ServerSettings) -> AgentCard {
    agent_card_with(
        settings,
        "Send a request in plain text; the assistant replies with one final answer.",
    )
}

pub(crate) fn agent_card_with(settings: &ServerSettings, skill_description: &str) -> AgentCard {
    let rpc_url = format!(
        "{}{RPC_PATH}",
        settings.public_url.as_str().trim_end_matches('/')
    );
    serde_json::from_value(serde_json::json!({
        "name": settings.name,
        "description": settings.description,
        "version": env!("CARGO_PKG_VERSION"),
        "supportedInterfaces": [
            {"url": rpc_url, "protocolBinding": "JSONRPC", "protocolVersion": a2a::VERSION}
        ],
        "capabilities": {"streaming": false, "pushNotifications": false},
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": [{
            "id": "assistant",
            "name": "Assistant",
            "description": skill_description,
            "tags": ["assistant"],
        }],
        "securitySchemes": {
            "bearer": {"httpAuthSecurityScheme": {"scheme": "Bearer"}}
        },
        "securityRequirements": [{"schemes": {"bearer": {"list": []}}}],
    }))
    .expect("static agent card is valid")
}

/// Build the HTTP app: a public Agent Card plus a token-protected JSON-RPC
/// endpoint.
pub(crate) fn router<R: AgentRun>(
    settings: &ServerSettings,
    executor: PushExecutor<R>,
) -> axum::Router {
    let handler = Arc::new(DefaultRequestHandler::new(
        executor,
        InMemoryTaskStore::new(),
    ));
    let token_hash: Arc<[u8; 32]> = Arc::new(Sha256::digest(settings.token.as_bytes()).into());
    let protected = axum::Router::new()
        .nest(RPC_PATH, a2a_server::jsonrpc::jsonrpc_router(handler))
        .layer(axum::middleware::from_fn_with_state(
            token_hash,
            require_bearer,
        ));
    a2a_server::agent_card::agent_card_router(Arc::new(StaticAgentCard::new(agent_card(settings))))
        .merge(protected)
}

pub(crate) async fn require_bearer(
    State(expected): State<Arc<[u8; 32]>>,
    request: Request,
    next: Next,
) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|token| <[u8; 32]>::from(Sha256::digest(token.trim().as_bytes())));
    // Comparing fixed-size digests keeps the check independent of token length
    // and content position.
    let ok = presented.is_some_and(|digest| {
        digest
            .iter()
            .zip(expected.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    });
    if ok {
        next.run(request).await
    } else {
        tracing::warn!("a2a: rejected request without a valid bearer token");
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response()
    }
}

/// Runs remote messages through the agent. One backend session per A2A
/// `contextId`, kept in memory for the life of the process.
pub(crate) struct PushExecutor<R> {
    run: Arc<R>,
    composer: Arc<Composer>,
    slots: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<String, String>>>,
    running: Arc<Mutex<HashMap<String, tokio::task::AbortHandle>>>,
}

impl<R: AgentRun> PushExecutor<R> {
    pub(crate) fn new(run: R, composer: Composer, max_concurrent: usize) -> Self {
        Self {
            run: Arc::new(run),
            composer: Arc::new(composer),
            slots: Arc::new(Semaphore::new(max_concurrent)),
            sessions: Arc::default(),
            running: Arc::default(),
        }
    }
}

fn status_event(
    task_id: &str,
    context_id: &str,
    state: TaskState,
    text: Option<String>,
) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        status: TaskStatus {
            state,
            message: text.map(|text| {
                let mut message = Message::new(Role::Agent, vec![Part::text(text)]);
                message.task_id = Some(task_id.to_string());
                message.context_id = Some(context_id.to_string());
                message
            }),
            timestamp: Some(chrono::Utc::now()),
        },
        metadata: None,
    })
}

fn initial_task(
    task_id: &str,
    context_id: &str,
    state: TaskState,
    text: Option<String>,
) -> StreamResponse {
    let StreamResponse::StatusUpdate(update) = status_event(task_id, context_id, state, text)
    else {
        unreachable!()
    };
    StreamResponse::Task(Task {
        id: task_id.to_string(),
        context_id: context_id.to_string(),
        status: update.status,
        artifacts: None,
        history: None,
        metadata: None,
    })
}

impl<R: AgentRun> AgentExecutor for PushExecutor<R> {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let (task_id, context_id) = (ctx.task_id.clone(), ctx.context_id.clone());
        let text = ctx
            .message
            .as_ref()
            .map(|message| {
                message
                    .parts
                    .iter()
                    .filter_map(Part::as_text)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            let reason = if text.trim().is_empty() {
                "Push accepts text parts only, and the message had no text.".to_string()
            } else {
                format!("Message text exceeds {MAX_PROMPT_BYTES} bytes.")
            };
            return stream::iter([Ok(initial_task(
                &task_id,
                &context_id,
                TaskState::Rejected,
                Some(reason),
            ))])
            .boxed();
        }
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            tracing::info!("a2a: rejected task {task_id}: all worker slots busy");
            return stream::iter([Ok(initial_task(
                &task_id,
                &context_id,
                TaskState::Rejected,
                Some("Push is busy with other remote requests; try again later.".to_string()),
            ))])
            .boxed();
        };

        let (session_id, is_new) = match self.sessions.lock().unwrap().get(&context_id) {
            Some(session) => (session.clone(), false),
            None => (self.run.initial_session_id(), true),
        };
        let prompt = self.composer.remote_request(&context_id, &text);
        let run = self.run.clone();
        let job = tokio::spawn(async move {
            let _permit = permit;
            run.run(
                session_id.clone(),
                is_new,
                prompt.instructions,
                prompt.content,
            )
            .await
            .map(|output| (output.session_id.unwrap_or(session_id), output.reply))
        });
        self.running
            .lock()
            .unwrap()
            .insert(task_id.clone(), job.abort_handle());
        tracing::info!("a2a: task {task_id} started (context {context_id}, new session: {is_new})");

        let sessions = self.sessions.clone();
        let running = self.running.clone();
        let started = initial_task(&task_id, &context_id, TaskState::Working, None);
        let finish = async move {
            let outcome = job.await;
            running.lock().unwrap().remove(&task_id);
            let events = match outcome {
                Ok(Ok((session, reply))) => {
                    sessions.lock().unwrap().insert(context_id.clone(), session);
                    tracing::info!("a2a: task {task_id} completed");
                    vec![
                        StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                            task_id: task_id.clone(),
                            context_id: context_id.clone(),
                            artifact: Artifact {
                                artifact_id: "reply".to_string(),
                                name: Some("reply".to_string()),
                                description: None,
                                parts: vec![Part::text(reply)],
                                metadata: None,
                                extensions: None,
                            },
                            append: None,
                            last_chunk: Some(true),
                            metadata: None,
                        }),
                        status_event(&task_id, &context_id, TaskState::Completed, None),
                    ]
                }
                Ok(Err(error)) => {
                    let reason = match error {
                        RunError::Timeout => "The agent timed out.".to_string(),
                        // Backend detail stays in the local log; the caller
                        // gets a generic reason.
                        RunError::Failed(detail) | RunError::SessionMissing(detail) => {
                            tracing::warn!("a2a: task {task_id} failed: {detail}");
                            if sessions.lock().unwrap().remove(&context_id).is_some() {
                                tracing::info!("a2a: dropped session for context {context_id}");
                            }
                            "The agent run failed.".to_string()
                        }
                    };
                    vec![status_event(
                        &task_id,
                        &context_id,
                        TaskState::Failed,
                        Some(reason),
                    )]
                }
                Err(_) => vec![status_event(
                    &task_id,
                    &context_id,
                    TaskState::Canceled,
                    None,
                )],
            };
            stream::iter(events.into_iter().map(Ok))
        };
        stream::iter([Ok(started)])
            .chain(stream::once(finish).flatten())
            .boxed()
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        if let Some(handle) = self.running.lock().unwrap().remove(&ctx.task_id) {
            // Dropping the run future kills the agent process (kill_on_drop).
            handle.abort();
            tracing::info!("a2a: task {} cancelled by caller", ctx.task_id);
        }
        stream::iter([Ok(status_event(
            &ctx.task_id,
            &ctx.context_id,
            TaskState::Canceled,
            None,
        ))])
        .boxed()
    }
}

/// `push a2a serve`: run until Ctrl-C or SIGTERM.
pub(crate) async fn serve(cfg: &Config) -> Result<()> {
    let server_cfg = cfg
        .a2a_server
        .as_ref()
        .context("no [a2a_server] section in config; see docs/reference/cli.md")?;
    let settings = settings(server_cfg, |name| std::env::var(name).ok())?;
    let timeout = match &server_cfg.timeout {
        Some(value) => humantime::parse_duration(value).context("[a2a_server] timeout")?,
        None => cfg.run_timeout_dur()?,
    };
    let backend = cfg.agent_backend()?;
    let work_dir = std::fs::canonicalize(&cfg.assistant_root)
        .with_context(|| format!("resolve assistant_root {}", cfg.assistant_root))?;
    cfg.backend_context_dir()
        .context("prepare assistant context")?;
    let work_dir = work_dir.to_string_lossy().to_string();
    let composer = Composer::load(&cfg.assistant_dir, &work_dir)
        .context("load assistant identity")?
        .with_a2a_peers(cfg);
    let run = RuntimeRun {
        runner: Runner::for_backend(backend, cfg),
        work_dir,
        timeout,
        trust_project_resources: true,
    };
    let app = router(
        &settings,
        PushExecutor::new(run, composer, settings.max_concurrent),
    );
    let listener = tokio::net::TcpListener::bind(settings.bind)
        .await
        .with_context(|| format!("bind {}", settings.bind))?;
    tracing::info!(
        "a2a: serving {} on {} (card: {}/.well-known/agent-card.json, agent: {}, timeout: {})",
        settings.name,
        settings.bind,
        settings.public_url.as_str().trim_end_matches('/'),
        backend.as_str(),
        humantime::format_duration(timeout),
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("A2A server")
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}

#[cfg(test)]
mod tests;
