//! Durable state for delegated A2A tasks (`[a2a_server] delivery = "owner"`).
//!
//! The table lives in `push.db` (schema 15). It holds only machine state: the
//! prompt goes into the owner's conversation history like a chat message, and
//! no agent-written text is ever stored here. See `docs/a2a/delegated-tasks.md`.

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};

/// Finished tasks stay readable for status queries this long.
pub(crate) const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskState {
    Working,
    Waiting,
    Completed,
    Failed,
    Rejected,
    Canceled,
}

impl TaskState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Canceled => "canceled",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "working" => Self::Working,
            "waiting" => Self::Waiting,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "rejected" => Self::Rejected,
            "canceled" => Self::Canceled,
            other => bail!("unknown a2a task state {other:?}"),
        })
    }

    pub(crate) fn is_active(self) -> bool {
        matches!(self, Self::Working | Self::Waiting)
    }
}

/// Fixed machine reasons. Never free text.
pub(crate) mod reason {
    pub const BUSY: &str = "busy";
    pub const INVALID: &str = "invalid";
    pub const NOT_READY: &str = "not_ready";
    pub const INTERRUPTED: &str = "interrupted";
    pub const TIMEOUT: &str = "timeout";
    pub const AGENT_ERROR: &str = "agent_error";
    pub const DELIVERY_FAILED: &str = "delivery_failed";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskRow {
    pub id: String,
    pub message_id: String,
    pub context_id: String,
    pub state: TaskState,
    pub reason: Option<String>,
    pub waiting_marked: bool,
    pub pr_repo: Option<String>,
    pub pr_number: Option<u64>,
    pub created_ms: i64,
    pub started_ms: Option<i64>,
    pub updated_ms: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Inserted(TaskRow),
    /// The caller's `messageId` is already known: no new task.
    Existing(TaskRow),
    Busy,
}

/// Why an owner notice is pending. Rendered as fixed text by the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Notice {
    Interrupted,
    WaitingTimeout,
    Canceled,
}

impl Notice {
    fn as_i64(self) -> i64 {
        match self {
            Self::Interrupted => 1,
            Self::WaitingTimeout => 2,
            Self::Canceled => 3,
        }
    }

    fn from_i64(value: i64) -> Option<Self> {
        match value {
            1 => Some(Self::Interrupted),
            2 => Some(Self::WaitingTimeout),
            3 => Some(Self::Canceled),
            _ => None,
        }
    }

    pub(crate) fn text(self, task_id: &str) -> String {
        let short = short_id(task_id);
        match self {
            Self::Interrupted => format!(
                "A delegated task ({short}) was interrupted by a restart. It will not run again by itself."
            ),
            Self::WaitingTimeout => format!(
                "A delegated task ({short}) waited too long for your answer and was closed."
            ),
            Self::Canceled => format!("The caller canceled a delegated task ({short})."),
        }
    }
}

pub(crate) fn short_id(task_id: &str) -> &str {
    task_id.get(..8).unwrap_or(task_id)
}

pub(crate) struct TaskDb {
    pub(crate) conn: Connection,
}

const COLUMNS: &str = "id, message_id, context_id, state, reason, waiting_marked, pr_repo, \
                       pr_number, created_ms, started_ms, updated_ms";

fn row(row: &Row<'_>) -> rusqlite::Result<(TaskRow, String)> {
    let state: String = row.get(3)?;
    Ok((
        TaskRow {
            id: row.get(0)?,
            message_id: row.get(1)?,
            context_id: row.get(2)?,
            state: TaskState::Working,
            reason: row.get(4)?,
            waiting_marked: row.get::<_, i64>(5)? != 0,
            pr_repo: row.get(6)?,
            pr_number: row.get::<_, Option<i64>>(7)?.map(|n| n as u64),
            created_ms: row.get(8)?,
            started_ms: row.get(9)?,
            updated_ms: row.get(10)?,
        },
        state,
    ))
}

fn finish_row(raw: (TaskRow, String)) -> Result<TaskRow> {
    let (mut task, state) = raw;
    task.state = TaskState::parse(&state)?;
    Ok(task)
}

impl TaskDb {
    /// Opens `push.db`, running the canonical migration first.
    pub(crate) fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        crate::history::History::open(path)?;
        let conn = Connection::open(path)
            .with_context(|| format!("open a2a task database {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(Self { conn })
    }

    fn query_one(&self, filter: &str, args: impl rusqlite::Params) -> Result<Option<TaskRow>> {
        let sql = format!("SELECT {COLUMNS} FROM a2a_tasks WHERE {filter}");
        self.conn
            .query_row(&sql, args, row)
            .optional()?
            .map(finish_row)
            .transpose()
    }

    pub(crate) fn get(&self, id: &str) -> Result<Option<TaskRow>> {
        self.query_one("id = ?1", [id])
    }

    pub(crate) fn active(&self) -> Result<Option<TaskRow>> {
        self.query_one(
            "state IN ('working', 'waiting') ORDER BY created_ms LIMIT 1",
            [],
        )
    }

    /// Admits a new task atomically: same `messageId` returns the existing
    /// task, an active task makes the request busy.
    pub(crate) fn admit(
        &mut self,
        id: &str,
        message_id: &str,
        context_id: &str,
        now_ms: i64,
    ) -> Result<Admission> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                &format!("SELECT {COLUMNS} FROM a2a_tasks WHERE message_id = ?1"),
                [message_id],
                row,
            )
            .optional()?;
        if let Some(existing) = existing {
            return Ok(Admission::Existing(finish_row(existing)?));
        }
        let active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM a2a_tasks WHERE state IN ('working', 'waiting')",
            [],
            |row| row.get(0),
        )?;
        if active > 0 {
            return Ok(Admission::Busy);
        }
        tx.execute(
            "INSERT INTO a2a_tasks (id, message_id, context_id, state, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, 'working', ?4, ?4)",
            params![id, message_id, context_id, now_ms],
        )?;
        tx.commit()?;
        Ok(Admission::Inserted(
            self.get(id)?.context("read inserted a2a task")?,
        ))
    }

    /// Marks the run as started. False if the task is no longer `working`
    /// (for example canceled while queued); the run must then not start.
    pub(crate) fn mark_started(&self, id: &str, now_ms: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE a2a_tasks SET started_ms = ?2, updated_ms = ?2
             WHERE id = ?1 AND state = 'working'",
            params![id, now_ms],
        )? == 1)
    }

    /// Ends an active task with a terminal state. No-op if already terminal.
    pub(crate) fn finish(
        &self,
        id: &str,
        state: TaskState,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<bool> {
        debug_assert!(!state.is_active());
        Ok(self.conn.execute(
            "UPDATE a2a_tasks SET state = ?2, reason = ?3, waiting_marked = 0, updated_ms = ?4
             WHERE id = ?1 AND state IN ('working', 'waiting')",
            params![id, state.as_str(), reason, now_ms],
        )? == 1)
    }

    /// After a successful turn that belongs to the task (its own run, or the
    /// owner's next chat turn while it waits): `waiting` if the agent marked
    /// it, else `completed`. Returns the new state if the task was active.
    pub(crate) fn settle_turn(&self, id: &str, now_ms: i64) -> Result<Option<TaskState>> {
        let changed = self.conn.execute(
            "UPDATE a2a_tasks
                SET state = CASE WHEN waiting_marked = 1 THEN 'waiting' ELSE 'completed' END,
                    waiting_marked = 0, updated_ms = ?2
              WHERE id = ?1 AND state IN ('working', 'waiting')",
            params![id, now_ms],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(self.get(id)?.map(|task| task.state))
    }

    /// The task an agent's `push a2a task ...` command refers to: the running
    /// task, or the task waiting for the owner.
    pub(crate) fn current_for_agent(&self) -> Result<Option<TaskRow>> {
        self.query_one(
            "(state = 'working' AND started_ms IS NOT NULL) OR state = 'waiting'
             ORDER BY created_ms LIMIT 1",
            [],
        )
    }

    /// Does not touch `updated_ms`: for a waiting task it is the time it
    /// started waiting, which `settle_owner_turn` and the timeout rely on.
    pub(crate) fn mark_waiting(&self, id: &str, _now_ms: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE a2a_tasks SET waiting_marked = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub(crate) fn set_pr(&self, id: &str, repo: &str, number: u64, _now_ms: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE a2a_tasks SET pr_repo = ?2, pr_number = ?3 WHERE id = ?1",
            params![id, repo, number as i64],
        )?;
        Ok(())
    }

    /// At gateway start: every active task becomes `failed` (`interrupted`)
    /// with an owner notice pending. Nothing is restarted.
    pub(crate) fn interrupt_active(&self, now_ms: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE a2a_tasks
                SET state = 'failed', reason = ?3, waiting_marked = 0,
                    owner_notice_pending = ?2, updated_ms = ?1
              WHERE state IN ('working', 'waiting')",
            params![now_ms, Notice::Interrupted.as_i64(), reason::INTERRUPTED],
        )?)
    }

    /// Closes tasks that waited longer than `timeout`.
    pub(crate) fn expire_waiting(&self, now_ms: i64, timeout: Duration) -> Result<usize> {
        let cutoff = now_ms - timeout.as_millis() as i64;
        Ok(self.conn.execute(
            "UPDATE a2a_tasks
                SET state = 'failed', reason = ?4, owner_notice_pending = ?3,
                    updated_ms = ?1
              WHERE state = 'waiting' AND updated_ms <= ?2",
            params![
                now_ms,
                cutoff,
                Notice::WaitingTimeout.as_i64(),
                reason::TIMEOUT
            ],
        )?)
    }

    /// Cancels a task. Returns the task as it was before, or `None` if unknown.
    /// A queued or waiting task becomes `canceled` at once, with an owner
    /// notice. A running task is left `working`: the caller of this function
    /// stops the run, and the worker marks it `canceled` only after the agent's
    /// processes have ended. The stop reply in the chat is the notice.
    pub(crate) fn cancel(&self, id: &str, now_ms: i64) -> Result<Option<TaskRow>> {
        let Some(before) = self.get(id)? else {
            return Ok(None);
        };
        let running = before.state == TaskState::Working && before.started_ms.is_some();
        if before.state.is_active() && !running {
            self.conn.execute(
                "UPDATE a2a_tasks
                    SET state = 'canceled', reason = NULL, waiting_marked = 0,
                        owner_notice_pending = ?3, updated_ms = ?2
                  WHERE id = ?1 AND state IN ('working', 'waiting')",
                params![id, now_ms, Notice::Canceled.as_i64()],
            )?;
        }
        Ok(Some(before))
    }

    pub(crate) fn pending_notices(&self) -> Result<Vec<(String, Notice)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, owner_notice_pending FROM a2a_tasks
              WHERE owner_notice_pending != 0 ORDER BY updated_ms",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, kind)| Notice::from_i64(kind).map(|notice| (id, notice)))
            .collect())
    }

    pub(crate) fn clear_notice(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE a2a_tasks SET owner_notice_pending = 0 WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    pub(crate) fn prune(&self, now_ms: i64) -> Result<usize> {
        let cutoff = now_ms - RETENTION.as_millis() as i64;
        Ok(self.conn.execute(
            "DELETE FROM a2a_tasks
              WHERE state NOT IN ('working', 'waiting') AND owner_notice_pending = 0
                AND updated_ms <= ?1",
            [cutoff],
        )?)
    }

    /// Remembers which conversation the owner's primary chat belongs to.
    pub(crate) fn set_owner_thread(
        &self,
        channel: &str,
        target: &str,
        thread: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO a2a_owner_threads (channel, target, thread_key, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(channel, target) DO UPDATE SET
                 thread_key = excluded.thread_key, updated_ms = excluded.updated_ms",
            params![channel, target, thread, now_ms],
        )?;
        Ok(())
    }

    pub(crate) fn owner_thread(&self, channel: &str, target: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT thread_key FROM a2a_owner_threads WHERE channel = ?1 AND target = ?2",
                params![channel, target],
                |row| row.get(0),
            )
            .optional()?)
    }
}

#[cfg(test)]
#[path = "a2a_tasks/tests.rs"]
mod tests;
