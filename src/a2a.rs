//! Outbound A2A client: send one prompt to a remote A2A agent and wait for its
//! final reply.
//!
//! Push only makes outbound requests here. It never opens a listening socket
//! and polls `GetTask` instead of receiving push-notification webhooks. See
//! `docs/a2a/design.md`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use a2a::{
    A2AError, AgentCard, CancelTaskRequest, GetTaskRequest, Message, Part, PartContent, Role,
    SendMessageConfiguration, SendMessageRequest, SendMessageResponse, Task, TaskState,
};
use a2a_client::auth::AuthInterceptor;
use a2a_client::{A2AClient, A2AClientFactory, Transport};
use reqwest::Url;
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

pub(crate) const MAX_PROMPT_BYTES: usize = 64 * 1024;
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_CARD_BYTES: usize = 256 * 1024;
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(30);
const CARD_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const WELL_KNOWN_CARD_PATH: &str = ".well-known/agent-card.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOptions {
    pub card_url: String,
    pub token_env: Option<String>,
    pub skill: Option<String>,
    /// Explicit `--timeout`; otherwise the peer's or the default.
    pub timeout: Option<Duration>,
    pub poll_interval: Option<Duration>,
    /// `--no-wait`: return as soon as the remote accepted the task.
    pub no_wait: bool,
    /// `--message-id`: a caller-chosen A2A messageId, so a retry after a lost
    /// answer returns the same task instead of starting a second one.
    pub message_id: Option<String>,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// A target that is not a URL is a peer name from `[a2a_peers]`.
pub(crate) fn is_peer_name(target: &str) -> bool {
    !target.contains("://")
}

impl RunOptions {
    /// Fill in a named peer's URL and defaults. Command-line flags win.
    pub(crate) fn resolve_peer(&mut self, cfg: &crate::config::Config) -> anyhow::Result<()> {
        let name = self.card_url.clone();
        let peer = cfg.a2a_peers.get(&name).ok_or_else(|| {
            let known = cfg.a2a_peers.keys().cloned().collect::<Vec<_>>().join(", ");
            anyhow::anyhow!(
                "unknown A2A peer {name:?}; configured peers: {}",
                if known.is_empty() { "none" } else { &known }
            )
        })?;
        self.card_url = peer.url.clone();
        if self.token_env.is_none() {
            self.token_env = peer.token_env.clone();
        }
        if self.skill.is_none() {
            self.skill = peer.skill.clone();
        }
        if self.timeout.is_none() {
            self.timeout = peer
                .timeout
                .as_deref()
                .map(humantime::parse_duration)
                .transpose()?;
        }
        if self.poll_interval.is_none() {
            self.poll_interval = peer
                .poll_interval
                .as_deref()
                .map(humantime::parse_duration)
                .transpose()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunStatus {
    Succeeded,
    /// `--no-wait`: the remote accepted the task; it is still running.
    Accepted,
    Rejected,
    Failed,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RunResult {
    pub run_id: String,
    pub agent: Option<String>,
    pub runtime: &'static str,
    pub status: RunStatus,
    pub reply: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_state: Option<String>,
}

impl RunResult {
    fn new(run_id: &str, status: RunStatus) -> Self {
        Self {
            run_id: run_id.to_string(),
            agent: None,
            runtime: "a2a",
            status,
            reply: String::new(),
            error: None,
            message: None,
            remote_task_id: None,
            remote_state: None,
        }
    }

    fn failure(run_id: &str, status: RunStatus, code: &str, message: impl Into<String>) -> Self {
        let mut result = Self::new(run_id, status);
        result.error = Some(code.to_string());
        result.message = Some(message.into());
        result
    }

    pub(crate) fn succeeded(&self) -> bool {
        matches!(self.status, RunStatus::Succeeded | RunStatus::Accepted)
    }
}

/// The calls Push needs from an A2A client. Kept small so the SDK can be
/// swapped (for the `a2a` CLI or hand-written types) without touching the run
/// loop, and so the loop can be tested with a scripted fake.
pub(crate) trait Remote {
    fn send(
        &self,
        req: SendMessageRequest,
    ) -> impl Future<Output = Result<SendMessageResponse, A2AError>>;
    fn get(&self, task_id: &str) -> impl Future<Output = Result<Task, A2AError>>;
    fn cancel(&self, task_id: &str) -> impl Future<Output = Result<Task, A2AError>>;
}

impl Remote for A2AClient<Box<dyn Transport>> {
    async fn send(&self, req: SendMessageRequest) -> Result<SendMessageResponse, A2AError> {
        self.send_message(&req).await
    }

    async fn get(&self, task_id: &str) -> Result<Task, A2AError> {
        self.get_task(&GetTaskRequest {
            id: task_id.to_string(),
            history_length: Some(1),
            tenant: None,
        })
        .await
    }

    async fn cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        self.cancel_task(&CancelTaskRequest {
            id: task_id.to_string(),
            metadata: None,
            tenant: None,
        })
        .await
    }
}

/// Resolve the card, connect, and run one prompt to a terminal result.
pub(crate) async fn run(opts: &RunOptions, prompt: &str) -> RunResult {
    let run_id = uuid::Uuid::new_v4().to_string();
    if let Err((code, message)) = validate_prompt(prompt) {
        return RunResult::failure(&run_id, RunStatus::Rejected, code, message);
    }
    let (client, agent) = match connect(opts).await {
        Ok(connected) => connected,
        Err((status, code, message)) => return RunResult::failure(&run_id, status, code, message),
    };
    let mut result = drive(
        &client,
        &run_id,
        prompt,
        opts,
        opts.timeout.unwrap_or(DEFAULT_TIMEOUT),
        opts.poll_interval.unwrap_or(DEFAULT_POLL_INTERVAL),
    )
    .await;
    result.agent = Some(agent);
    result
}

type ConnectError = (RunStatus, &'static str, String);

/// Fetches and checks the card, then builds a client with the credential.
async fn connect(
    opts: &RunOptions,
) -> Result<(A2AClient<Box<dyn Transport>>, String), ConnectError> {
    let token = match &opts.token_env {
        None => None,
        Some(name) => match std::env::var(name) {
            Ok(value) if !value.trim().is_empty() => Some(value),
            _ => {
                return Err((
                    RunStatus::Rejected,
                    "missing_credential",
                    format!("environment variable {name} is not set"),
                ))
            }
        },
    };
    let card_url = card_url(&opts.card_url)
        .map_err(|message| (RunStatus::Rejected, "invalid_card_url", message))?;
    let card = fetch_card(&card_url)
        .await
        .map_err(|message| (RunStatus::Failed, "remote_unreachable", message))?;
    let card = prepare_card(card, &card_url, token.is_some(), opts.skill.as_deref())
        .map_err(|(code, message)| (RunStatus::Rejected, code, message))?;
    let mut builder = A2AClientFactory::builder()
        .preferred_bindings(vec!["JSONRPC".to_string(), "HTTP+JSON".to_string()]);
    if let Some(token) = token {
        builder = builder.with_interceptor(Arc::new(AuthInterceptor::bearer(token)));
    }
    let client = builder
        .build()
        .create_from_card(&card)
        .await
        .map_err(|error| {
            (
                RunStatus::Failed,
                "unsupported_card",
                format!("no usable A2A interface: {}", error.message),
            )
        })?;
    Ok((client, card.name))
}

/// Result of `push a2a status` and `push a2a cancel`: only the state, a
/// machine reason and a PR link, never remote text.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct TaskResult {
    pub task_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl TaskResult {
    pub(crate) fn ok(&self) -> bool {
        self.error.is_none()
    }

    fn failure(task_id: &str, code: &str, message: impl Into<String>) -> Self {
        Self {
            task_id: task_id.to_string(),
            state: None,
            reason: None,
            pr: None,
            error: Some(code.to_string()),
            message: Some(message.into()),
        }
    }

    pub(crate) fn from_task(task: &Task) -> Self {
        let field = |name: &str| {
            task.metadata
                .as_ref()
                .and_then(|meta| meta.get(name))
                .cloned()
        };
        Self {
            task_id: task.id.clone(),
            state: Some(short_state(&task.status.state)),
            reason: field("reason").and_then(|value| value.as_str().map(str::to_string)),
            pr: field("pr"),
            error: None,
            message: None,
        }
    }
}

/// `push a2a status` (`cancel = false`) and `push a2a cancel`.
pub(crate) async fn task_op(opts: &RunOptions, task_id: &str, cancel: bool) -> TaskResult {
    let (client, _) = match connect(opts).await {
        Ok(connected) => connected,
        Err((_, code, message)) => return TaskResult::failure(task_id, code, message),
    };
    task_op_with(&client, task_id, cancel).await
}

pub(crate) async fn task_op_with(remote: &impl Remote, task_id: &str, cancel: bool) -> TaskResult {
    let result = if cancel {
        remote.cancel(task_id).await
    } else {
        remote.get(task_id).await
    };
    match result {
        Ok(task) => TaskResult::from_task(&task),
        Err(error) => {
            let code = if is_unauthorized(&error) {
                "remote_unauthorized"
            } else if error.code == a2a::error_code::TASK_NOT_FOUND {
                "task_not_found"
            } else if error.code == a2a::error_code::TASK_NOT_CANCELABLE {
                "task_not_cancelable"
            } else {
                "remote_error"
            };
            TaskResult::failure(task_id, code, error.message)
        }
    }
}

/// Lowercase state names for `status`, `cancel` and `--no-wait`.
pub(crate) fn short_state(state: &TaskState) -> &'static str {
    match state {
        TaskState::Unspecified => "unspecified",
        TaskState::Submitted => "submitted",
        TaskState::Working => "working",
        TaskState::InputRequired => "waiting",
        TaskState::Completed => "completed",
        TaskState::Failed => "failed",
        TaskState::Rejected => "rejected",
        TaskState::Canceled => "canceled",
        TaskState::AuthRequired => "auth_required",
    }
}

fn validate_prompt(prompt: &str) -> Result<(), (&'static str, String)> {
    if prompt.trim().is_empty() {
        return Err(("invalid_prompt", "prompt on standard input is empty".into()));
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err((
            "prompt_too_large",
            format!("prompt exceeds {MAX_PROMPT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// Accept either a full card URL or an agent base URL.
pub(crate) fn card_url(input: &str) -> Result<Url, String> {
    let mut url = Url::parse(input.trim()).map_err(|error| format!("invalid URL: {error}"))?;
    if !is_allowed_endpoint(&url) {
        return Err("card URL must use https (http is allowed only for loopback hosts)".into());
    }
    if !url.path().ends_with(".json") {
        let path = format!(
            "{}/{WELL_KNOWN_CARD_PATH}",
            url.path().trim_end_matches('/')
        );
        url.set_path(&path);
    }
    Ok(url)
}

pub(crate) fn is_allowed_endpoint(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host_str() {
            Some("localhost") => true,
            Some(host) => host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()),
            None => false,
        },
        _ => false,
    }
}

async fn fetch_card(url: &Url) -> Result<AgentCard, String> {
    let client = reqwest::Client::builder()
        .timeout(CARD_FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("HTTP client: {error}"))?;
    let mut response = client
        .get(url.clone())
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| format!("fetch agent card: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "agent card fetch returned HTTP {}",
            response.status()
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("read agent card: {error}"))?
    {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_CARD_BYTES {
            return Err(format!("agent card exceeds {MAX_CARD_BYTES} bytes"));
        }
    }
    serde_json::from_slice(&body).map_err(|error| format!("invalid agent card: {error}"))
}

/// Keep only interfaces Push may use: secure endpoints, and when a credential
/// will be sent, endpoints on the card's own origin.
pub(crate) fn prepare_card(
    mut card: AgentCard,
    card_url: &Url,
    has_credential: bool,
    skill: Option<&str>,
) -> Result<AgentCard, (&'static str, String)> {
    if let Some(skill) = skill {
        if !card.skills.iter().any(|candidate| candidate.id == skill) {
            return Err((
                "unknown_skill",
                format!("agent card has no skill {skill:?}"),
            ));
        }
    }
    let total = card.supported_interfaces.len();
    card.supported_interfaces.retain(|iface| {
        let Ok(url) = Url::parse(&iface.url) else {
            return false;
        };
        is_allowed_endpoint(&url) && (!has_credential || url.origin() == card_url.origin())
    });
    if card.supported_interfaces.is_empty() {
        let message = if total == 0 {
            "agent card lists no interfaces".to_string()
        } else if has_credential {
            "no interface is on the card's origin over a secure scheme; refusing to send credentials elsewhere".to_string()
        } else {
            "no interface uses https (or http on loopback)".to_string()
        };
        return Err(("insecure_endpoint", message));
    }
    Ok(card)
}

/// Send one message and poll until the task ends or the timeout expires.
pub(crate) async fn drive(
    remote: &impl Remote,
    run_id: &str,
    prompt: &str,
    opts: &RunOptions,
    timeout: Duration,
    poll_interval: Duration,
) -> RunResult {
    let skill = opts.skill.as_deref();
    let deadline = Instant::now() + timeout;
    let mut message = Message::new(Role::User, vec![Part::text(prompt)]);
    if let Some(message_id) = &opts.message_id {
        message.message_id = message_id.clone();
    }
    message.context_id = Some(uuid::Uuid::new_v4().to_string());
    let mut metadata =
        HashMap::from([("push.run_id".to_string(), Value::String(run_id.to_string()))]);
    if let Some(skill) = skill {
        metadata.insert("push.skill".to_string(), Value::String(skill.to_string()));
    }
    message.metadata = Some(metadata);
    let request = SendMessageRequest {
        message,
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: Some(vec!["text/plain".to_string()]),
            task_push_notification_config: None,
            history_length: Some(1),
            return_immediately: Some(true),
        }),
        metadata: None,
        tenant: None,
    };

    // SendMessage is never retried: the remote may already be working on it.
    let mut task = match tokio::time::timeout_at(deadline, remote.send(request)).await {
        Err(_) => {
            return RunResult::failure(
                run_id,
                RunStatus::TimedOut,
                "timed_out",
                "timed out waiting for SendMessage",
            )
        }
        Ok(Err(error)) => return error_result(run_id, &error),
        Ok(Ok(SendMessageResponse::Message(message))) => {
            return reply_result(
                run_id,
                RunStatus::Succeeded,
                None,
                parts_text(&message.parts),
            )
        }
        Ok(Ok(SendMessageResponse::Task(task))) => task,
    };

    if opts.no_wait {
        if let Some(result) = finished(run_id, &task) {
            if !matches!(task.status.state, TaskState::Completed) {
                return result;
            }
        }
        let mut result = RunResult::new(run_id, RunStatus::Accepted);
        result.remote_task_id = Some(task.id.clone());
        result.remote_state = Some(state_name(&task.status.state).to_string());
        return result;
    }

    let mut interval = poll_interval.max(Duration::from_millis(10));
    loop {
        if let Some(result) = finished(run_id, &task) {
            return result;
        }
        if Instant::now() + interval >= deadline {
            tokio::time::sleep_until(deadline).await;
            let _ = tokio::time::timeout(CANCEL_TIMEOUT, remote.cancel(&task.id)).await;
            let mut result = RunResult::failure(
                run_id,
                RunStatus::TimedOut,
                "timed_out",
                "remote task did not finish before the timeout; cancel requested",
            );
            result.remote_task_id = Some(task.id.clone());
            result.remote_state = Some(state_name(&task.status.state).to_string());
            return result;
        }
        tokio::time::sleep(interval).await;
        interval = (interval * 2).min(MAX_POLL_INTERVAL);
        // Polling is read-only, so transient failures are retried until the
        // deadline. Authorization and missing-task errors are final.
        match tokio::time::timeout_at(deadline, remote.get(&task.id)).await {
            Ok(Ok(next)) => task = next,
            Ok(Err(error)) if is_fatal(&error) => {
                let mut result = error_result(run_id, &error);
                result.remote_task_id = Some(task.id.clone());
                return result;
            }
            Ok(Err(error)) => {
                tracing::debug!(error = %error.message, "A2A GetTask failed; retrying");
            }
            Err(_) => {}
        }
    }
}

fn finished(run_id: &str, task: &Task) -> Option<RunResult> {
    let (status, code) = match task.status.state {
        TaskState::Completed => (RunStatus::Succeeded, None),
        TaskState::Failed => (RunStatus::Failed, Some("remote_failed")),
        TaskState::Rejected => (RunStatus::Rejected, Some("remote_rejected")),
        TaskState::Canceled => (RunStatus::Cancelled, Some("remote_cancelled")),
        TaskState::AuthRequired => (RunStatus::Failed, Some("remote_auth_required")),
        // Waiting for the remote's owner is not final: keep polling.
        TaskState::Unspecified
        | TaskState::Submitted
        | TaskState::Working
        | TaskState::InputRequired => return None,
    };
    let reply = if status == RunStatus::Succeeded {
        task_reply(task)
    } else {
        task.status
            .message
            .as_ref()
            .map(|message| parts_text(&message.parts))
            .unwrap_or_default()
    };
    let mut result = reply_result(run_id, status, code, reply);
    result.remote_task_id = Some(task.id.clone());
    result.remote_state = Some(state_name(&task.status.state).to_string());
    Some(result)
}

fn reply_result(run_id: &str, status: RunStatus, code: Option<&str>, reply: String) -> RunResult {
    if reply.len() > MAX_REPLY_BYTES {
        return RunResult::failure(
            run_id,
            RunStatus::Failed,
            "output_too_large",
            format!("remote reply exceeds {MAX_REPLY_BYTES} bytes"),
        );
    }
    let mut result = RunResult::new(run_id, status);
    result.error = code.map(str::to_string);
    result.reply = reply;
    result
}

/// Text of all artifacts, falling back to the final status message and then
/// to the last agent message in history.
fn task_reply(task: &Task) -> String {
    let from_artifacts = task
        .artifacts
        .iter()
        .flatten()
        .map(|artifact| parts_text(&artifact.parts))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !from_artifacts.is_empty() {
        return from_artifacts;
    }
    if let Some(message) = &task.status.message {
        let text = parts_text(&message.parts);
        if !text.is_empty() {
            return text;
        }
    }
    task.history
        .iter()
        .flatten()
        .rev()
        .find(|message| message.role == Role::Agent)
        .map(|message| parts_text(&message.parts))
        .unwrap_or_default()
}

/// Join text parts; describe non-text parts without fetching them.
fn parts_text(parts: &[Part]) -> String {
    parts
        .iter()
        .map(|part| match &part.content {
            PartContent::Text(text) => text.clone(),
            PartContent::Raw(bytes) => placeholder("file", part, Some(bytes.len())),
            PartContent::Url(_) => placeholder("link", part, None),
            PartContent::Data(value) => {
                serde_json::to_string(value).unwrap_or_else(|_| "[data]".to_string())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn placeholder(kind: &str, part: &Part, size: Option<usize>) -> String {
    let mut fields = vec![part.filename.clone().unwrap_or_else(|| "unnamed".into())];
    if let Some(media) = &part.media_type {
        fields.push(media.clone());
    }
    if let Some(size) = size {
        fields.push(format!("{size} bytes"));
    }
    format!("[{kind}: {}]", fields.join(", "))
}

fn is_unauthorized(error: &A2AError) -> bool {
    error.message.contains("HTTP 401") || error.message.contains("HTTP 403")
}

fn is_fatal(error: &A2AError) -> bool {
    is_unauthorized(error) || error.code == a2a::error_code::TASK_NOT_FOUND
}

fn error_result(run_id: &str, error: &A2AError) -> RunResult {
    let code = if is_unauthorized(error) {
        "remote_unauthorized"
    } else if error.code == a2a::error_code::INTERNAL_ERROR {
        "remote_unreachable"
    } else {
        "remote_error"
    };
    RunResult::failure(run_id, RunStatus::Failed, code, error.message.clone())
}

fn state_name(state: &TaskState) -> &'static str {
    match state {
        TaskState::Unspecified => "TASK_STATE_UNSPECIFIED",
        TaskState::Submitted => "TASK_STATE_SUBMITTED",
        TaskState::Working => "TASK_STATE_WORKING",
        TaskState::Completed => "TASK_STATE_COMPLETED",
        TaskState::Failed => "TASK_STATE_FAILED",
        TaskState::Canceled => "TASK_STATE_CANCELED",
        TaskState::InputRequired => "TASK_STATE_INPUT_REQUIRED",
        TaskState::Rejected => "TASK_STATE_REJECTED",
        TaskState::AuthRequired => "TASK_STATE_AUTH_REQUIRED",
    }
}

/// Parse `a2a run` arguments (after the subcommand words).
pub(crate) fn parse_run_args(args: &[&str]) -> anyhow::Result<RunOptions> {
    let mut card_url = None;
    let mut opts = RunOptions {
        card_url: String::new(),
        token_env: None,
        skill: None,
        timeout: None,
        poll_interval: None,
        no_wait: false,
        message_id: None,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut value = |flag: &str| {
            iter.next()
                .map(|value| value.to_string())
                .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))
        };
        match *arg {
            "--token-env" => opts.token_env = Some(value("--token-env")?),
            "--skill" => opts.skill = Some(value("--skill")?),
            "--timeout" => opts.timeout = Some(parse_duration("--timeout", &value("--timeout")?)?),
            "--poll-interval" => {
                opts.poll_interval = Some(parse_duration(
                    "--poll-interval",
                    &value("--poll-interval")?,
                )?)
            }
            "--no-wait" => opts.no_wait = true,
            "--message-id" => {
                let id = value("--message-id")?;
                if id.trim().is_empty() || id.len() > 200 {
                    anyhow::bail!("--message-id must be 1 to 200 bytes");
                }
                opts.message_id = Some(id);
            }
            flag if flag.starts_with("--") => anyhow::bail!("unknown a2a run option {flag}"),
            url if card_url.is_none() => card_url = Some(url.to_string()),
            extra => anyhow::bail!("unexpected argument {extra:?}"),
        }
    }
    opts.card_url =
        card_url.ok_or_else(|| anyhow::anyhow!("a2a run requires a peer name or card URL"))?;
    Ok(opts)
}

/// Parse `a2a status|cancel <peer|card-url> <task-id> [--token-env NAME]`.
pub(crate) fn parse_task_args(
    command: &str,
    args: &[&str],
) -> anyhow::Result<(RunOptions, String)> {
    let mut positional = Vec::new();
    let mut token_env = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match *arg {
            "--token-env" => {
                token_env = Some(
                    iter.next()
                        .ok_or_else(|| anyhow::anyhow!("--token-env requires a value"))?
                        .to_string(),
                )
            }
            flag if flag.starts_with("--") => {
                anyhow::bail!("unknown a2a {command} option {flag}")
            }
            value => positional.push(value.to_string()),
        }
    }
    let [target, task_id] = <[String; 2]>::try_from(positional).map_err(|_| {
        anyhow::anyhow!("a2a {command} requires a peer name or card URL and a task id")
    })?;
    if task_id.trim().is_empty() {
        anyhow::bail!("task id cannot be empty");
    }
    Ok((
        RunOptions {
            card_url: target,
            token_env,
            skill: None,
            timeout: None,
            poll_interval: None,
            no_wait: false,
            message_id: None,
        },
        task_id,
    ))
}

fn parse_duration(flag: &str, value: &str) -> anyhow::Result<Duration> {
    let duration =
        humantime::parse_duration(value).map_err(|error| anyhow::anyhow!("{flag}: {error}"))?;
    if duration.is_zero() {
        anyhow::bail!("{flag} must be positive");
    }
    Ok(duration)
}

#[cfg(test)]
mod tests;
