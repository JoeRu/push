//! Outbox: typed requests from the assistant to its A2A dispatcher.
//!
//! The agent files a request (`push a2a request <action> ...`); the dispatcher
//! lists open requests and sets their state over the A2A listener. Push only
//! records requests and tells the owner; it never acts on them. There is no
//! free text anywhere, and every value is checked again on output because the
//! agent's user can write to `push.db`. See `docs/a2a/delegated-tasks.md`.

use std::time::Duration;

use anyhow::{bail, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::a2a_tasks::{short_id, TaskDb};

/// A request nobody answered becomes `expired` after this long.
pub(crate) const PENDING_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// `ListRequests {"include_final": true}` shows finished requests this long.
pub(crate) const FINAL_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub(crate) const MAX_LISTED: usize = 50;

pub(crate) const OPEN_STATES: [&str; 3] = ["pending", "asked", "running"];
pub(crate) const FINAL_STATES: [&str; 5] = ["declined", "done", "failed", "expired", "refused"];
pub(crate) const REASONS: [&str; 9] = [
    "not_allowed",
    "invalid",
    "limit",
    "outdated",
    "timeout",
    "dropped",
    "owner_declined",
    "dispatcher_error",
    "action_failed",
];

pub(crate) fn is_action(value: &str) -> bool {
    (1..=40).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn is_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn is_source(value: &str) -> bool {
    (1..=20).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_lowercase())
}

pub(crate) fn is_hours(value: i64) -> bool {
    (1..=168).contains(&value)
}

fn is_state(value: &str) -> bool {
    OPEN_STATES.contains(&value) || FINAL_STATES.contains(&value)
}

fn is_final(state: &str) -> bool {
    FINAL_STATES.contains(&state)
}

/// Allowed dispatcher transitions. Setting the current state again is
/// handled by the caller as an idempotent no-op.
fn may_move(from: &str, to: &str) -> bool {
    match from {
        "pending" => to != "pending",
        "asked" => !matches!(to, "pending" | "asked"),
        "running" => matches!(to, "done" | "failed" | "expired" | "refused"),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewRequest {
    pub action: String,
    pub commit: Option<String>,
    pub source: Option<String>,
    pub hours: Option<i64>,
}

impl NewRequest {
    pub(crate) fn validate(&self, allowed: &[String]) -> Result<()> {
        if !is_action(&self.action) || !allowed.iter().any(|a| a == &self.action) {
            bail!(
                "action {:?} is not allowed; allowed: {}",
                self.action,
                allowed.join(", ")
            );
        }
        if self.commit.as_deref().is_some_and(|c| !is_commit(c)) {
            bail!("--commit must be 40 lower-case hex digits");
        }
        if self.source.as_deref().is_some_and(|s| !is_source(s)) {
            bail!("--source must be 1 to 20 lower-case letters");
        }
        if self.hours.is_some_and(|h| !is_hours(h)) {
            bail!("--hours must be between 1 and 168");
        }
        Ok(())
    }
}

/// One request as the dispatcher and the CLI see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RequestView {
    pub id: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hours: Option<i64>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created: String,
    pub updated: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AnswerError {
    UnknownRequest,
    InvalidState,
    InvalidReason,
    FinalState,
    Transition,
}

impl AnswerError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::UnknownRequest => "request_not_found",
            Self::InvalidState => "invalid_state",
            Self::InvalidReason => "invalid_reason",
            Self::FinalState => "request_final",
            Self::Transition => "invalid_transition",
        }
    }
}

/// An owner notice about a request, rendered with only checked fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestNotice {
    pub id: String,
    pub kind: NoticeKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    New,
    Final,
}

fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

struct Raw {
    id: String,
    action: String,
    commit: Option<String>,
    source: Option<String>,
    hours: Option<i64>,
    state: String,
    reason: Option<String>,
    created_ms: i64,
    updated_ms: i64,
}

const COLUMNS: &str =
    "id, action, commit_sha, source, hours, state, reason, created_ms, updated_ms";

fn raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<Raw> {
    Ok(Raw {
        id: row.get(0)?,
        action: row.get(1)?,
        commit: row.get(2)?,
        source: row.get(3)?,
        hours: row.get(4)?,
        state: row.get(5)?,
        reason: row.get(6)?,
        created_ms: row.get(7)?,
        updated_ms: row.get(8)?,
    })
}

impl Raw {
    /// Checks every field again; `None` for a row that is not well-formed.
    fn checked(self, allowed: &[String]) -> Option<RequestView> {
        let ok = uuid::Uuid::parse_str(&self.id).is_ok()
            && is_action(&self.action)
            && allowed.iter().any(|a| a == &self.action)
            && self.commit.as_deref().is_none_or(is_commit)
            && self.source.as_deref().is_none_or(is_source)
            && self.hours.is_none_or(is_hours)
            && is_state(&self.state)
            && self.reason.as_deref().is_none_or(|r| REASONS.contains(&r));
        ok.then(|| RequestView {
            id: self.id,
            action: self.action,
            commit: self.commit,
            source: self.source,
            hours: self.hours,
            state: self.state,
            reason: self.reason,
            created: rfc3339(self.created_ms),
            updated: rfc3339(self.updated_ms),
        })
    }
}

fn describe(view: &RequestView) -> String {
    let mut fields = Vec::new();
    if let Some(commit) = &view.commit {
        fields.push(format!("commit {}", &commit[..12]));
    }
    if let Some(source) = &view.source {
        fields.push(format!("source {source}"));
    }
    if let Some(hours) = view.hours {
        fields.push(format!("hours {hours}"));
    }
    if fields.is_empty() {
        view.action.clone()
    } else {
        format!("{} ({})", view.action, fields.join(", "))
    }
}

impl TaskDb {
    /// Stores a new request. Fails if one for the same action is still open.
    pub(crate) fn create_request(&self, request: &NewRequest, now_ms: i64) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let inserted = self.conn.execute(
            "INSERT INTO a2a_requests
                 (id, action, commit_sha, source, hours, state, notice_new, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 1, ?6, ?6)",
            params![
                id,
                request.action,
                request.commit,
                request.source,
                request.hours,
                now_ms
            ],
        );
        match inserted {
            Ok(_) => Ok(id),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                bail!("a request for {} is already open", request.action)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Checked requests, newest first. Bad rows are dropped and counted.
    pub(crate) fn list_requests(
        &self,
        allowed: &[String],
        include_final: bool,
        now_ms: i64,
    ) -> Result<Vec<RequestView>> {
        let since = now_ms - FINAL_WINDOW.as_millis() as i64;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM a2a_requests
              WHERE state IN ('pending', 'asked', 'running')
                 OR (?1 AND updated_ms >= ?2)
              ORDER BY created_ms DESC, id"
        ))?;
        let rows = stmt
            .query_map(params![include_final, since], raw)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let total = rows.len();
        let views = rows
            .into_iter()
            .filter_map(|row| row.checked(allowed))
            .collect::<Vec<_>>();
        if views.len() < total {
            tracing::warn!(
                "a2a: dropped {} malformed outbox request row(s)",
                total - views.len()
            );
        }
        Ok(views.into_iter().take(MAX_LISTED).collect())
    }

    /// The dispatcher's answer. Idempotent for the current state.
    pub(crate) fn answer_request(
        &self,
        allowed: &[String],
        id: &str,
        state: &str,
        reason: Option<&str>,
        now_ms: i64,
    ) -> std::result::Result<RequestView, AnswerError> {
        if !is_state(state) || state == "pending" {
            return Err(AnswerError::InvalidState);
        }
        if reason.is_some_and(|r| !REASONS.contains(&r)) {
            return Err(AnswerError::InvalidReason);
        }
        let current = self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM a2a_requests WHERE id = ?1"),
                [id],
                raw,
            )
            .optional()
            .map_err(|_| AnswerError::UnknownRequest)?
            .and_then(|row| row.checked(allowed))
            .ok_or(AnswerError::UnknownRequest)?;
        if current.state == state {
            return Ok(current);
        }
        if is_final(&current.state) {
            return Err(AnswerError::FinalState);
        }
        if !may_move(&current.state, state) {
            return Err(AnswerError::Transition);
        }
        let notice_final = i64::from(is_final(state));
        self.conn
            .execute(
                "UPDATE a2a_requests
                    SET state = ?2, reason = ?3, updated_ms = ?4,
                        notice_final = MAX(notice_final, ?5)
                  WHERE id = ?1 AND state = ?6",
                params![id, state, reason, now_ms, notice_final, current.state],
            )
            .map_err(|_| AnswerError::UnknownRequest)?;
        self.request(allowed, id)
            .ok()
            .flatten()
            .ok_or(AnswerError::UnknownRequest)
    }

    pub(crate) fn request(&self, allowed: &[String], id: &str) -> Result<Option<RequestView>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM a2a_requests WHERE id = ?1"),
                [id],
                raw,
            )
            .optional()?
            .and_then(|row| row.checked(allowed)))
    }

    /// `push a2a request drop <id>`: the owner's way out.
    pub(crate) fn drop_request(&self, id: &str, now_ms: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE a2a_requests
                SET state = 'expired', reason = 'dropped', notice_final = 1, updated_ms = ?2
              WHERE id = ?1 AND state IN ('pending', 'asked', 'running')",
            params![id, now_ms],
        )? == 1)
    }

    /// Requests still `pending` after [`PENDING_TIMEOUT`] expire.
    pub(crate) fn expire_pending_requests(&self, now_ms: i64) -> Result<usize> {
        let cutoff = now_ms - PENDING_TIMEOUT.as_millis() as i64;
        Ok(self.conn.execute(
            "UPDATE a2a_requests
                SET state = 'expired', reason = 'timeout', notice_final = 1, updated_ms = ?1
              WHERE state = 'pending' AND created_ms <= ?2",
            params![now_ms, cutoff],
        )?)
    }

    /// Owner notices still to send, oldest first. Only checked rows.
    pub(crate) fn request_notices(&self, allowed: &[String]) -> Result<Vec<RequestNotice>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS}, notice_new, notice_final FROM a2a_requests
              WHERE notice_new = 1 OR notice_final = 1 ORDER BY updated_ms"
        ))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((raw(row)?, row.get::<_, i64>(9)?, row.get::<_, i64>(10)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut notices = Vec::new();
        for (row, new, final_) in rows {
            let Some(view) = row.checked(allowed) else {
                continue;
            };
            let short = short_id(&view.id).to_string();
            if new == 1 {
                notices.push(RequestNotice {
                    id: view.id.clone(),
                    kind: NoticeKind::New,
                    text: format!("📤 New request {short}: {}", describe(&view)),
                });
            }
            if final_ == 1 && is_final(&view.state) {
                let reason = view
                    .reason
                    .as_deref()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default();
                notices.push(RequestNotice {
                    id: view.id.clone(),
                    kind: NoticeKind::Final,
                    text: format!(
                        "📤 Request {short} {}: {}{reason}",
                        describe(&view),
                        view.state
                    ),
                });
            }
        }
        Ok(notices)
    }

    pub(crate) fn clear_request_notice(&self, id: &str, kind: NoticeKind) -> Result<()> {
        let column = match kind {
            NoticeKind::New => "notice_new",
            NoticeKind::Final => "notice_final",
        };
        self.conn.execute(
            &format!("UPDATE a2a_requests SET {column} = 0 WHERE id = ?1"),
            [id],
        )?;
        Ok(())
    }
}

/// Parses `push a2a request <action> [--commit ..] [--source ..] [--hours ..]`.
pub(crate) fn parse_args(args: &[&str]) -> Result<NewRequest> {
    let Some((action, mut rest)) = args.split_first() else {
        bail!("usage: push a2a request <action> [--commit <sha>] [--source <word>] [--hours <n>]");
    };
    let mut request = NewRequest {
        action: (*action).to_string(),
        commit: None,
        source: None,
        hours: None,
    };
    while let Some((flag, tail)) = rest.split_first() {
        let Some((value, tail)) = tail.split_first() else {
            bail!("{flag} needs a value");
        };
        match *flag {
            "--commit" if request.commit.is_none() => request.commit = Some((*value).to_string()),
            "--source" if request.source.is_none() => request.source = Some((*value).to_string()),
            "--hours" if request.hours.is_none() => {
                request.hours = Some(
                    value
                        .parse()
                        .map_err(|_| anyhow::anyhow!("--hours must be a number"))?,
                )
            }
            _ => bail!("unexpected argument {flag}"),
        }
        rest = tail;
    }
    if !is_action(&request.action) {
        bail!("action must be 1 to 40 of a-z, 0-9 and -");
    }
    Ok(request)
}

pub(crate) enum CliOutput {
    Created(String),
    List(Vec<RequestView>),
    Dropped(String),
}

pub(crate) fn cli(
    cfg: &crate::config::Config,
    command: &crate::A2aRequestCommand,
) -> Result<CliOutput> {
    let allowed = cfg
        .a2a_server
        .as_ref()
        .filter(|server| !server.requests.is_empty())
        .map(|server| server.requests.clone())
        .ok_or_else(|| anyhow::anyhow!("the outbox is off; set [a2a_server] requests"))?;
    let db = TaskDb::open(&cfg.paths.database)?;
    let now = crate::util::now_ms();
    Ok(match command {
        crate::A2aRequestCommand::Create(request) => {
            request.validate(&allowed)?;
            CliOutput::Created(db.create_request(request, now)?)
        }
        crate::A2aRequestCommand::List => CliOutput::List(db.list_requests(&allowed, true, now)?),
        crate::A2aRequestCommand::Drop(id) => {
            if !db.drop_request(id, now)? {
                bail!("no open request {id}");
            }
            CliOutput::Dropped(id.clone())
        }
    })
}

/// `ListRequests` and `AnswerRequest` on the A2A JSON-RPC path.
pub(crate) mod rpc {
    use std::sync::Arc;

    use axum::body::{to_bytes, Body};
    use axum::extract::{Request, State};
    use axum::middleware::Next;
    use axum::response::{IntoResponse, Response};
    use serde_json::{json, Value};

    use crate::gateway::delegated::DelegatedRuntime;

    const MAX_BODY: usize = 64 * 1024;
    const INVALID_PARAMS: i64 = -32602;
    const APP_ERROR: i64 = -32000;

    pub(crate) async fn route(
        State(runtime): State<Arc<DelegatedRuntime>>,
        request: Request,
        next: Next,
    ) -> Response {
        if runtime.requests.is_empty() || request.method() != axum::http::Method::POST {
            return next.run(request).await;
        }
        let (parts, body) = request.into_parts();
        let Ok(bytes) = to_bytes(body, MAX_BODY).await else {
            return axum::http::StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
        let method = parsed
            .as_ref()
            .and_then(|v| v.get("method"))
            .and_then(Value::as_str)
            .map(str::to_string);
        match (method.as_deref(), parsed) {
            (Some(method @ ("ListRequests" | "AnswerRequest")), Some(body)) => {
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                let params = body.get("params").cloned().unwrap_or(Value::Null);
                let result = handle(&runtime, method, &params);
                let reply = match result {
                    Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": message },
                    }),
                };
                axum::Json(reply).into_response()
            }
            _ => {
                next.run(Request::from_parts(parts, Body::from(bytes)))
                    .await
            }
        }
    }

    pub(crate) fn handle(
        runtime: &DelegatedRuntime,
        method: &str,
        params: &Value,
    ) -> Result<Value, (i64, &'static str)> {
        let now = crate::util::now_ms();
        let allowed = &runtime.requests;
        match method {
            "ListRequests" => {
                let include_final = match params.get("include_final") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => return Err((INVALID_PARAMS, "invalid_params")),
                };
                let rows = runtime
                    .db()
                    .list_requests(allowed, include_final, now)
                    .map_err(|_| (APP_ERROR, "internal"))?;
                Ok(json!({ "requests": rows }))
            }
            "AnswerRequest" => {
                let field = |name| params.get(name).and_then(Value::as_str);
                let (Some(id), Some(state)) = (field("id"), field("state")) else {
                    return Err((INVALID_PARAMS, "invalid_params"));
                };
                let reason = match params.get("reason") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(r)) => Some(r.as_str()),
                    Some(_) => return Err((INVALID_PARAMS, "invalid_reason")),
                };
                let view = runtime
                    .db()
                    .answer_request(allowed, id, state, reason, now)
                    .map_err(|error| {
                        let code = match error {
                            super::AnswerError::InvalidState
                            | super::AnswerError::InvalidReason => INVALID_PARAMS,
                            _ => APP_ERROR,
                        };
                        (code, error.code())
                    })?;
                Ok(serde_json::to_value(view).expect("plain fields serialize"))
            }
            _ => Err((INVALID_PARAMS, "unknown_method")),
        }
    }
}

#[cfg(test)]
#[path = "a2a_requests/tests.rs"]
mod tests;
