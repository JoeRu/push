use super::*;
use crate::test_support::temp_path;

fn db() -> TaskDb {
    TaskDb::open(temp_path("a2a-tasks")).unwrap()
}

fn admit(db: &mut TaskDb, id: &str, message: &str, now: i64) -> Admission {
    db.admit(id, message, "ctx", now).unwrap()
}

#[test]
fn same_message_id_returns_existing_task() {
    let mut db = db();
    assert!(matches!(
        admit(&mut db, "t1", "m1", 1),
        Admission::Inserted(_)
    ));
    match admit(&mut db, "t2", "m1", 2) {
        Admission::Existing(task) => assert_eq!(task.id, "t1"),
        other => panic!("{other:?}"),
    }
    assert!(db.get("t2").unwrap().is_none());
}

#[test]
fn second_task_is_busy_while_one_is_active() {
    let mut db = db();
    admit(&mut db, "t1", "m1", 1);
    assert_eq!(admit(&mut db, "t2", "m2", 2), Admission::Busy);
    db.settle_turn("t1", 3).unwrap();
    assert!(matches!(
        admit(&mut db, "t2", "m2", 4),
        Admission::Inserted(_)
    ));
}

#[test]
fn waiting_mark_turns_completion_into_waiting_and_keeps_the_slot() {
    let mut db = db();
    admit(&mut db, "t1", "m1", 1);
    assert!(
        db.current_for_agent().unwrap().is_none(),
        "queued task is not current"
    );
    assert!(db.mark_started("t1", 2).unwrap());
    assert_eq!(db.current_for_agent().unwrap().unwrap().id, "t1");
    db.mark_waiting("t1", 3).unwrap();
    assert_eq!(db.settle_turn("t1", 4).unwrap(), Some(TaskState::Waiting));
    assert_eq!(admit(&mut db, "t2", "m2", 5), Admission::Busy);
    // The owner's next turn without a new mark completes it.
    assert_eq!(db.settle_turn("t1", 6).unwrap(), Some(TaskState::Completed));
    assert_eq!(db.settle_turn("t1", 7).unwrap(), None);
}

#[test]
fn waiting_timeout_fails_with_notice() {
    let mut db = db();
    admit(&mut db, "t1", "m1", 0);
    db.mark_started("t1", 0).unwrap();
    db.mark_waiting("t1", 0).unwrap();
    db.settle_turn("t1", 1_000).unwrap();
    assert_eq!(db.expire_waiting(1_500, Duration::from_secs(1)).unwrap(), 0);
    assert_eq!(db.expire_waiting(2_000, Duration::from_secs(1)).unwrap(), 1);
    let task = db.get("t1").unwrap().unwrap();
    assert_eq!(task.state, TaskState::Failed);
    assert_eq!(task.reason.as_deref(), Some(reason::TIMEOUT));
    assert_eq!(
        db.pending_notices().unwrap(),
        vec![("t1".to_string(), Notice::WaitingTimeout)]
    );
}

#[test]
fn restart_fails_active_tasks_once_and_never_restarts_them() {
    let mut db = db();
    admit(&mut db, "t1", "m1", 1);
    db.mark_started("t1", 2).unwrap();
    assert_eq!(db.interrupt_active(3).unwrap(), 1);
    assert_eq!(db.interrupt_active(4).unwrap(), 0);
    let task = db.get("t1").unwrap().unwrap();
    assert_eq!(task.state, TaskState::Failed);
    assert_eq!(task.reason.as_deref(), Some(reason::INTERRUPTED));
    assert!(
        !db.mark_started("t1", 5).unwrap(),
        "a failed task must not start"
    );
    assert_eq!(db.pending_notices().unwrap().len(), 1);
    db.clear_notice("t1").unwrap();
    assert!(db.pending_notices().unwrap().is_empty());
}

#[test]
fn cancel_queued_running_and_waiting() {
    let mut db = db();
    admit(&mut db, "q", "m1", 1);
    let before = db.cancel("q", 2).unwrap().unwrap();
    assert_eq!(before.started_ms, None);
    assert!(
        !db.mark_started("q", 3).unwrap(),
        "canceled queued task never starts"
    );
    assert_eq!(
        db.pending_notices().unwrap(),
        vec![("q".to_string(), Notice::Canceled)]
    );
    db.clear_notice("q").unwrap();

    admit(&mut db, "r", "m2", 4);
    db.mark_started("r", 5).unwrap();
    db.cancel("r", 6).unwrap();
    assert_eq!(
        db.get("r").unwrap().unwrap().state,
        TaskState::Working,
        "running: canceled only after the processes ended"
    );
    assert!(
        db.pending_notices().unwrap().is_empty(),
        "running: the stop reply is the notice"
    );
    assert!(db.finish("r", TaskState::Canceled, None, 7).unwrap());
    assert!(db.cancel("missing", 8).unwrap().is_none());
}

#[test]
fn pr_link_is_stored_on_the_current_task() {
    let mut db = db();
    admit(&mut db, "t1", "m1", 1);
    db.mark_started("t1", 2).unwrap();
    db.set_pr("t1", "owner/repo", 42, 3).unwrap();
    let task = db.get("t1").unwrap().unwrap();
    assert_eq!(task.pr_repo.as_deref(), Some("owner/repo"));
    assert_eq!(task.pr_number, Some(42));
}

#[test]
fn prune_keeps_recent_and_active_tasks() {
    let mut db = db();
    admit(&mut db, "old", "m1", 0);
    db.finish("old", TaskState::Completed, None, 0).unwrap();
    admit(&mut db, "active", "m2", 0);
    let now = RETENTION.as_millis() as i64 + 1;
    assert_eq!(db.prune(now).unwrap(), 1);
    assert!(db.get("active").unwrap().is_some());
}

#[test]
fn owner_thread_round_trips() {
    let db = db();
    assert_eq!(db.owner_thread("telegram", "42").unwrap(), None);
    db.set_owner_thread("telegram", "42", "telegram:dm:42", 1)
        .unwrap();
    db.set_owner_thread("telegram", "42", "telegram:dm:42:x", 2)
        .unwrap();
    assert_eq!(
        db.owner_thread("telegram", "42").unwrap().as_deref(),
        Some("telegram:dm:42:x")
    );
}

#[test]
fn schema_14_database_keeps_history_after_upgrade() {
    let path = temp_path("a2a-migrate");
    {
        let mut history = crate::history::History::open(&path).unwrap();
        history
            .record_inbound("telegram", "telegram:dm:1", "evt-1", "keep me")
            .unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE a2a_tasks; DROP TABLE a2a_owner_threads; PRAGMA user_version = 14;",
    )
    .unwrap();
    drop(conn);
    let mut db = TaskDb::open(&path).unwrap();
    assert!(matches!(
        db.admit("t1", "m1", "c", 1).unwrap(),
        Admission::Inserted(_)
    ));
    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 15);
    let kept: String = conn
        .query_row(
            "SELECT content FROM messages WHERE channel_event_id = 'evt-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, "keep me");
    let _ = std::fs::remove_file(path);
}
