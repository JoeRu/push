//! Delegated A2A tasks inside the gateway (`[a2a_server] delivery = "owner"`).
//!
//! A task runs as a job in the owner's primary conversation, through the same
//! per-conversation queue as chat messages. Its reply is recorded and
//! delivered like any assistant reply; the A2A caller only ever sees the
//! task's state in `push.db`. See `docs/a2a/delegated-tasks.md`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, Notify};
use tracing::{error, info, warn};

use crate::a2a_tasks::{reason, short_id, TaskDb, TaskState};
use crate::util::now_ms;

/// Work handed from the A2A listener to the owner's gateway loop.
#[derive(Debug)]
pub(crate) enum Command {
    Enqueue { task_id: String, prompt: String },
}

/// Shared state between the listener, the gateway loop and the workers.
pub(crate) struct DelegatedRuntime {
    db: Mutex<TaskDb>,
    cancels: Mutex<HashMap<String, Arc<Notify>>>,
    completions: Mutex<HashMap<i64, String>>,
    next_row: AtomicI64,
    pub(crate) owner_channel: String,
    pub(crate) owner_target: String,
    pub(crate) waiting_timeout: Duration,
    /// Allowed outbox actions; empty = outbox off.
    pub(crate) requests: Vec<String>,
}

/// Fixed text in front of the caller's prompt. It tells the agent where the
/// task comes from and how to report state; it is not shown to the caller.
pub(crate) fn delegated_prompt(task_id: &str, prompt: &str) -> String {
    format!(
        "[Delegated task {} from an A2A caller. Reply to the owner in this chat; the caller never sees your reply. \
If you need the owner's decision before you can finish, ask in your reply and run `push a2a task waiting`. \
If you opened a pull request for this task, run `push a2a task pr <owner/repo> <number>`.]\n\n{prompt}",
        short_id(task_id)
    )
}

pub(crate) fn accepted_notice(task_id: &str, prompt: &str) -> String {
    format!("📨 Delegated task ({}):\n\n{prompt}", short_id(task_id))
}

impl DelegatedRuntime {
    pub(crate) fn new(
        db: TaskDb,
        owner_channel: String,
        owner_target: String,
        waiting_timeout: Duration,
    ) -> Self {
        Self {
            db: Mutex::new(db),
            cancels: Mutex::default(),
            completions: Mutex::default(),
            // Synthetic, negative row ids keep delegated jobs apart from
            // channel rows and their cursors, also across restarts.
            next_row: AtomicI64::new(-(now_ms().max(1) * 1000)),
            owner_channel,
            owner_target,
            waiting_timeout,
            requests: Vec::new(),
        }
    }

    pub(crate) fn with_requests(mut self, requests: Vec<String>) -> Self {
        self.requests = requests;
        self
    }

    pub(crate) fn db(&self) -> std::sync::MutexGuard<'_, TaskDb> {
        self.db.lock().unwrap()
    }

    pub(crate) fn next_row_id(&self) -> i64 {
        self.next_row.fetch_sub(1, Ordering::Relaxed)
    }

    pub(crate) fn is_owner(&self, channel: &str, target: &str) -> bool {
        channel == self.owner_channel && target == self.owner_target
    }

    pub(crate) fn cancel_handle(&self, task_id: &str) -> Arc<Notify> {
        self.cancels
            .lock()
            .unwrap()
            .entry(task_id.to_string())
            .or_default()
            .clone()
    }

    /// Stops a running task. `notify_one` keeps a permit, so a cancel that
    /// arrives just before the run starts still stops it.
    pub(crate) fn signal_cancel(&self, task_id: &str) {
        self.cancel_handle(task_id).notify_one();
    }

    fn drop_cancel_handle(&self, task_id: &str) {
        self.cancels.lock().unwrap().remove(task_id);
    }

    pub(crate) fn record_completion(&self, row_id: i64, label: &str) {
        self.completions
            .lock()
            .unwrap()
            .insert(row_id, label.to_string());
    }

    /// Called by the worker before a delegated job runs. False means the task
    /// was canceled or failed while queued and must not start.
    pub(crate) fn start(&self, task_id: &str) -> bool {
        match self.db().mark_started(task_id, now_ms()) {
            Ok(started) => started,
            Err(error) => {
                error!("a2a: could not mark task {task_id} started: {error:#}");
                false
            }
        }
    }

    /// Called by the worker after a delegated job, with how it completed.
    pub(crate) fn settle_run(&self, task_id: &str, row_id: i64) {
        let label = self.completions.lock().unwrap().remove(&row_id);
        self.drop_cancel_handle(task_id);
        let db = self.db();
        let now = now_ms();
        let result = match label.as_deref() {
            Some("completed" | "command" | "recovered_outbound") => {
                db.settle_turn(task_id, now).map(|state| state.is_some())
            }
            Some("timeout") => db.finish(task_id, TaskState::Failed, Some(reason::TIMEOUT), now),
            Some("interrupted") => db.finish(task_id, TaskState::Canceled, None, now),
            Some(_) => db.finish(task_id, TaskState::Failed, Some(reason::AGENT_ERROR), now),
            None => db.finish(
                task_id,
                TaskState::Failed,
                Some(reason::DELIVERY_FAILED),
                now,
            ),
        };
        match result {
            Ok(_) => {
                let state = db
                    .get(task_id)
                    .ok()
                    .flatten()
                    .map_or("unknown", |task| task.state.as_str());
                info!("a2a: task {task_id} is {state}");
            }
            Err(error) => error!("a2a: could not settle task {task_id}: {error:#}"),
        }
    }

    /// Called after a chat turn in the owner's conversation finished: a task
    /// that waited for the owner is now answered.
    /// Only a message that arrived after the task started waiting counts as
    /// the owner's answer; older queued messages did not see the question.
    pub(crate) fn settle_owner_turn(&self, received_ms: i64) {
        let db = self.db();
        let waiting = match db.active() {
            Ok(Some(task))
                if task.state == TaskState::Waiting && received_ms >= task.updated_ms =>
            {
                task
            }
            Ok(_) => return,
            Err(error) => {
                warn!("a2a: could not read active task: {error:#}");
                return;
            }
        };
        match db.settle_turn(&waiting.id, now_ms()) {
            Ok(Some(state)) => info!("a2a: task {} is {}", waiting.id, state.as_str()),
            Ok(None) => {}
            Err(error) => error!("a2a: could not settle task {}: {error:#}", waiting.id),
        }
    }
}

/// Owner-side bookkeeping that is not tied to a job: pending notices,
/// waiting timeouts and pruning. Runs every `interval` until `shutdown`.
pub(crate) async fn maintain<F, Fut>(
    runtime: Arc<DelegatedRuntime>,
    interval: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut send_notice: F,
) where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = shutdown.changed() => return,
        }
        if *shutdown.borrow() {
            return;
        }
        let notices = {
            let db = runtime.db();
            let now = now_ms();
            if let Err(error) = db.expire_waiting(now, runtime.waiting_timeout) {
                warn!("a2a: waiting timeout check failed: {error:#}");
            }
            if let Err(error) = db.prune(now) {
                warn!("a2a: pruning old tasks failed: {error:#}");
            }
            if let Err(error) = db.expire_pending_requests(now) {
                warn!("a2a: outbox timeout check failed: {error:#}");
            }
            db.pending_notices().unwrap_or_else(|error| {
                warn!("a2a: reading pending notices failed: {error:#}");
                Vec::new()
            })
        };
        let request_notices = if runtime.requests.is_empty() {
            Vec::new()
        } else {
            runtime
                .db()
                .request_notices(&runtime.requests)
                .unwrap_or_else(|error| {
                    warn!("a2a: reading outbox notices failed: {error:#}");
                    Vec::new()
                })
        };
        for notice in request_notices {
            if send_notice(notice.text.clone()).await {
                if let Err(error) = runtime.db().clear_request_notice(&notice.id, notice.kind) {
                    warn!("a2a: clearing outbox notice failed: {error:#}");
                }
            } else {
                warn!("a2a: outbox notice not delivered; will retry");
                break;
            }
        }
        for (task_id, notice) in notices {
            if send_notice(notice.text(&task_id)).await {
                if let Err(error) = runtime.db().clear_notice(&task_id) {
                    warn!("a2a: clearing notice for {task_id} failed: {error:#}");
                }
            } else {
                warn!("a2a: owner notice for task {task_id} not delivered; will retry");
                break;
            }
        }
    }
}

/// Resolves `pending()` forever when there is no receiver.
pub(crate) async fn recv_command(
    commands: &mut Option<mpsc::Receiver<Command>>,
) -> Option<Command> {
    match commands {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

pub(crate) fn mark_failed(runtime: &DelegatedRuntime, task_id: &str, why: &str) -> Result<()> {
    runtime
        .db()
        .finish(task_id, TaskState::Failed, Some(why), now_ms())?;
    Ok(())
}
