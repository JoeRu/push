//! A2A listener for owner delivery (`[a2a_server] delivery = "owner"`).
//!
//! Runs inside the gateway. A caller hands over a task and gets its id at
//! once; the task runs in the owner's primary conversation and the reply goes
//! to the owner's chat. The caller only ever sees the task state, a fixed
//! machine reason, and a PR link the server builds itself. No agent-written
//! text leaves through this listener: not in tasks, not in errors.

use std::collections::HashMap;
use std::sync::Arc;

use a2a::{
    A2AError, AgentCard, CancelTaskRequest, DeleteTaskPushNotificationConfigRequest,
    GetExtendedAgentCardRequest, GetTaskPushNotificationConfigRequest, GetTaskRequest,
    ListTaskPushNotificationConfigsRequest, ListTaskPushNotificationConfigsResponse,
    ListTasksRequest, ListTasksResponse, Part, SendMessageRequest, SendMessageResponse,
    StreamResponse, SubscribeToTaskRequest, Task, TaskPushNotificationConfig, TaskState,
    TaskStatus,
};
use a2a_server::{RequestHandler, ServiceParams, StaticAgentCard};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};

use crate::a2a_server::{agent_card_with, require_bearer, settings, RPC_PATH};
use crate::a2a_tasks::{reason, Admission, TaskRow, TaskState as State};
use crate::config::Config;
use crate::gateway::delegated::{Command, DelegatedRuntime};
use crate::util::now_ms;

const MAX_MESSAGE_ID_BYTES: usize = 200;

pub(crate) struct OwnerHandler {
    runtime: Arc<DelegatedRuntime>,
    commands: mpsc::Sender<Command>,
    pr_link_repos: Vec<String>,
}

impl OwnerHandler {
    pub(crate) fn new(
        runtime: Arc<DelegatedRuntime>,
        commands: mpsc::Sender<Command>,
        pr_link_repos: Vec<String>,
    ) -> Self {
        Self {
            runtime,
            commands,
            pr_link_repos,
        }
    }

    fn view(&self, task: &TaskRow) -> Task {
        let mut metadata = HashMap::new();
        if let Some(why) = task.reason.as_deref().and_then(known_reason) {
            metadata.insert("reason".to_string(), Value::String(why.to_string()));
        }
        if let Some(pr) = pr_link(&self.pr_link_repos, task) {
            metadata.insert("pr".to_string(), pr);
        }
        Task {
            id: task.id.clone(),
            context_id: task.context_id.clone(),
            status: TaskStatus {
                state: a2a_state(task.state),
                message: None,
                timestamp: chrono::DateTime::from_timestamp_millis(task.updated_ms),
            },
            artifacts: None,
            history: None,
            metadata: (!metadata.is_empty()).then_some(metadata),
        }
    }
}

/// The database is writable by the agent's user, so only the fixed reasons
/// ever reach the caller.
pub(crate) fn known_reason(value: &str) -> Option<&'static str> {
    [
        reason::BUSY,
        reason::INVALID,
        reason::NOT_READY,
        reason::INTERRUPTED,
        reason::TIMEOUT,
        reason::AGENT_ERROR,
        reason::DELIVERY_FAILED,
    ]
    .into_iter()
    .find(|known| *known == value)
}

fn a2a_state(state: State) -> TaskState {
    match state {
        State::Working => TaskState::Working,
        State::Waiting => TaskState::InputRequired,
        State::Completed => TaskState::Completed,
        State::Failed => TaskState::Failed,
        State::Rejected => TaskState::Rejected,
        State::Canceled => TaskState::Canceled,
    }
}

/// Builds the only extra field. The repo must be on the allowlist; the URL
/// comes from the slug and number, never from agent text.
pub(crate) fn pr_link(allowed: &[String], task: &TaskRow) -> Option<Value> {
    let repo = task.pr_repo.as_ref()?;
    let number = task.pr_number?;
    if !allowed.iter().any(|allowed| allowed == repo) || !crate::config::is_repo_slug(repo) {
        return None;
    }
    Some(json!({
        "repo": repo,
        "number": number,
        "url": format!("https://github.com/{repo}/pull/{number}"),
    }))
}

/// A task that is not stored: busy, invalid, or not ready.
fn transient_rejection(context_id: String, why: &str) -> Task {
    let mut metadata = HashMap::new();
    metadata.insert("reason".to_string(), Value::String(why.to_string()));
    Task {
        id: uuid::Uuid::new_v4().to_string(),
        context_id,
        status: TaskStatus {
            state: TaskState::Rejected,
            message: None,
            timestamp: chrono::DateTime::from_timestamp_millis(now_ms()),
        },
        artifacts: None,
        history: None,
        metadata: Some(metadata),
    }
}

fn internal() -> A2AError {
    A2AError::internal("internal error")
}

#[async_trait]
impl RequestHandler for OwnerHandler {
    async fn send_message(
        &self,
        _params: &ServiceParams,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        let message = req.message;
        let context_id = message
            .context_id
            .clone()
            .filter(|id| !id.trim().is_empty() && id.len() <= MAX_MESSAGE_ID_BYTES)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let message_id = message.message_id.trim().to_string();
        if message_id.is_empty() || message_id.len() > MAX_MESSAGE_ID_BYTES {
            return Ok(SendMessageResponse::Task(transient_rejection(
                context_id,
                reason::INVALID,
            )));
        }
        let prompt = message
            .parts
            .iter()
            .filter_map(Part::as_text)
            .collect::<Vec<_>>()
            .join("\n");
        if prompt.trim().is_empty()
            || prompt.len() > crate::a2a::MAX_PROMPT_BYTES
            || message.task_id.is_some()
        {
            return Ok(SendMessageResponse::Task(transient_rejection(
                context_id,
                reason::INVALID,
            )));
        }
        let runtime = &self.runtime;
        let known_owner = runtime
            .db()
            .owner_thread(&runtime.owner_channel, &runtime.owner_target)
            .map_err(|_| internal())?
            .is_some();
        let task_id = uuid::Uuid::new_v4().to_string();
        let admission = runtime
            .db()
            .admit(&task_id, &message_id, &context_id, now_ms())
            .map_err(|_| internal())?;
        let task = match admission {
            Admission::Existing(task) => {
                tracing::info!("a2a: repeated message; returning task {}", task.id);
                return Ok(SendMessageResponse::Task(self.view(&task)));
            }
            Admission::Busy => {
                tracing::info!("a2a: task rejected, another delegated task is active");
                return Ok(SendMessageResponse::Task(transient_rejection(
                    context_id,
                    reason::BUSY,
                )));
            }
            Admission::Inserted(task) => task,
        };
        if !known_owner {
            // Admission happened first so a retried messageId stays stable.
            tracing::warn!("a2a: owner conversation unknown; send one message to the bot first");
            let _ =
                runtime
                    .db()
                    .finish(&task.id, State::Rejected, Some(reason::NOT_READY), now_ms());
            return Ok(SendMessageResponse::Task(self.refreshed(&task.id)?));
        }
        if self
            .commands
            .send(Command::Enqueue {
                task_id: task.id.clone(),
                prompt,
            })
            .await
            .is_err()
        {
            let _ =
                runtime
                    .db()
                    .finish(&task.id, State::Failed, Some(reason::AGENT_ERROR), now_ms());
            return Ok(SendMessageResponse::Task(self.refreshed(&task.id)?));
        }
        tracing::info!("a2a: task {} accepted", task.id);
        Ok(SendMessageResponse::Task(self.view(&task)))
    }

    async fn send_streaming_message(
        &self,
        _params: &ServiceParams,
        _req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        Err(A2AError::unsupported_operation(
            "streaming is not supported",
        ))
    }

    async fn get_task(
        &self,
        _params: &ServiceParams,
        req: GetTaskRequest,
    ) -> Result<Task, A2AError> {
        self.refreshed(&req.id)
    }

    async fn list_tasks(
        &self,
        _params: &ServiceParams,
        _req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        Err(A2AError::unsupported_operation(
            "listing tasks is not supported",
        ))
    }

    async fn cancel_task(
        &self,
        _params: &ServiceParams,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        let before = self
            .runtime
            .db()
            .cancel(&req.id, now_ms())
            .map_err(|_| internal())?
            .ok_or_else(|| A2AError::task_not_found(&req.id))?;
        if !before.state.is_active() {
            return Err(A2AError::task_not_cancelable(&req.id));
        }
        if before.state == State::Working && before.started_ms.is_some() {
            self.runtime.signal_cancel(&req.id);
        }
        tracing::info!("a2a: task {} canceled by the caller", req.id);
        self.refreshed(&req.id)
    }

    async fn subscribe_to_task(
        &self,
        _params: &ServiceParams,
        _req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        Err(A2AError::unsupported_operation(
            "subscriptions are not supported",
        ))
    }

    async fn create_push_config(
        &self,
        _params: &ServiceParams,
        _req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        Err(A2AError::push_notification_not_supported())
    }

    async fn get_push_config(
        &self,
        _params: &ServiceParams,
        _req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        Err(A2AError::push_notification_not_supported())
    }

    async fn list_push_configs(
        &self,
        _params: &ServiceParams,
        _req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        Err(A2AError::push_notification_not_supported())
    }

    async fn delete_push_config(
        &self,
        _params: &ServiceParams,
        _req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        Err(A2AError::push_notification_not_supported())
    }

    async fn get_extended_agent_card(
        &self,
        _params: &ServiceParams,
        _req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        Err(A2AError::extended_card_not_configured())
    }
}

impl OwnerHandler {
    #[cfg(test)]
    pub(crate) fn view_for_test(&self, task: &TaskRow) -> Task {
        self.view(task)
    }

    fn refreshed(&self, id: &str) -> Result<Task, A2AError> {
        let task = self
            .runtime
            .db()
            .get(id)
            .map_err(|_| internal())?
            .ok_or_else(|| A2AError::task_not_found(id))?;
        Ok(self.view(&task))
    }
}

pub(crate) fn router(
    settings: &crate::a2a_server::ServerSettings,
    handler: OwnerHandler,
) -> axum::Router {
    let token_hash: Arc<[u8; 32]> = Arc::new(Sha256::digest(settings.token.as_bytes()).into());
    let runtime = handler.runtime.clone();
    let protected = axum::Router::new()
        .nest(
            RPC_PATH,
            a2a_server::jsonrpc::jsonrpc_router(Arc::new(handler)),
        )
        // Inside the bearer check: outbox methods first, A2A for the rest.
        .layer(axum::middleware::from_fn_with_state(
            runtime,
            crate::a2a_requests::rpc::route,
        ))
        .layer(axum::middleware::from_fn_with_state(
            token_hash,
            require_bearer,
        ));
    let card = agent_card_with(
        settings,
        "Accepts a task in plain text. The reply goes to the assistant's owner; callers only see the task state.",
    );
    a2a_server::agent_card::agent_card_router(Arc::new(StaticAgentCard::new(card))).merge(protected)
}

/// Starts the listener. An error here leaves the gateway running.
pub(crate) async fn serve(
    cfg: &Config,
    runtime: Arc<DelegatedRuntime>,
    commands: mpsc::Sender<Command>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let server_cfg = cfg.a2a_server.as_ref().context("no [a2a_server] section")?;
    let settings = settings(server_cfg, |name| std::env::var(name).ok())?;
    let app = router(
        &settings,
        OwnerHandler::new(runtime, commands, server_cfg.pr_link_repos.clone()),
    );
    let listener = tokio::net::TcpListener::bind(settings.bind)
        .await
        .with_context(|| format!("bind {}", settings.bind))?;
    tracing::info!(
        "a2a: accepting delegated tasks on {} (card: {}/.well-known/agent-card.json)",
        settings.bind,
        settings.public_url.as_str().trim_end_matches('/'),
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            while !*shutdown.borrow() {
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .context("A2A listener")
}

/// `push a2a task waiting|pr`: called by the agent during a delegated task.
/// Returns the task id it applied to.
pub(crate) fn agent_task_command(cfg: &Config, command: &crate::A2aTaskCommand) -> Result<String> {
    let server = cfg
        .a2a_server
        .as_ref()
        .filter(|server| server.delivery == crate::config::A2aDelivery::Owner)
        .context("delegated A2A tasks are not enabled ([a2a_server] delivery = \"owner\")")?;
    let db = crate::a2a_tasks::TaskDb::open(&cfg.paths.database)?;
    let task = db
        .current_for_agent()?
        .context("no delegated A2A task is running or waiting")?;
    match command {
        crate::A2aTaskCommand::Waiting => db.mark_waiting(&task.id, now_ms())?,
        crate::A2aTaskCommand::Pr { repo, number } => {
            if !server.pr_link_repos.iter().any(|allowed| allowed == repo) {
                anyhow::bail!("{repo} is not in [a2a_server] pr_link_repos");
            }
            db.set_pr(&task.id, repo, *number, now_ms())?;
        }
    }
    Ok(task.id)
}

#[cfg(test)]
#[path = "a2a_owner/tests.rs"]
mod tests;
