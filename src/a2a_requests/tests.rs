use super::*;
use crate::test_support::temp_path;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn allowed() -> Vec<String> {
    vec![
        "deploy-app".into(),
        "logs-app".into(),
        "testserver-app-end".into(),
    ]
}

fn db() -> TaskDb {
    TaskDb::open(temp_path("a2a-requests")).unwrap()
}

fn new(action: &str) -> NewRequest {
    NewRequest {
        action: action.into(),
        commit: None,
        source: None,
        hours: None,
    }
}

#[test]
fn field_formats_are_strict() {
    let a = allowed();
    assert!(new("deploy-app").validate(&a).is_ok());
    assert!(new("other").validate(&a).is_err(), "not in the allowlist");
    let mut r = new("deploy-app");
    r.commit = Some(SHA.to_uppercase());
    assert!(r.validate(&a).is_err(), "upper-case hex");
    r.commit = Some(SHA[..39].into());
    assert!(r.validate(&a).is_err());
    r.commit = Some(SHA.into());
    r.source = Some("Gate".into());
    assert!(r.validate(&a).is_err());
    r.source = Some("gate".into());
    r.hours = Some(169);
    assert!(r.validate(&a).is_err());
    r.hours = Some(168);
    assert!(r.validate(&a).is_ok());
}

#[test]
fn one_open_request_per_action_not_per_bot() {
    let db = db();
    let first = db.create_request(&new("deploy-app"), 1).unwrap();
    assert!(db.create_request(&new("deploy-app"), 2).is_err());
    // Another action is independent, e.g. the matching "end" action.
    db.create_request(&new("testserver-app-end"), 3).unwrap();
    db.answer_request(&allowed(), &first, "done", None, 4)
        .unwrap();
    db.create_request(&new("deploy-app"), 5).unwrap();
}

#[test]
fn transitions_are_idempotent_and_final_states_stay() {
    let db = db();
    let a = allowed();
    let id = db.create_request(&new("deploy-app"), 1).unwrap();
    assert_eq!(
        db.answer_request(&a, &id, "asked", None, 2).unwrap().state,
        "asked"
    );
    assert_eq!(
        db.answer_request(&a, &id, "asked", None, 3).unwrap().state,
        "asked"
    );
    assert_eq!(
        db.answer_request(&a, &id, "pending", None, 3),
        Err(AnswerError::InvalidState)
    );
    assert_eq!(
        db.answer_request(&a, &id, "running", None, 4)
            .unwrap()
            .state,
        "running"
    );
    assert_eq!(
        db.answer_request(&a, &id, "declined", None, 5),
        Err(AnswerError::Transition)
    );
    let refused = db
        .answer_request(&a, &id, "refused", Some("outdated"), 6)
        .unwrap();
    assert_eq!(refused.reason.as_deref(), Some("outdated"));
    assert_eq!(
        db.answer_request(&a, &id, "refused", Some("outdated"), 7)
            .unwrap()
            .state,
        "refused"
    );
    assert_eq!(
        db.answer_request(&a, &id, "done", None, 8),
        Err(AnswerError::FinalState)
    );
    assert_eq!(
        db.answer_request(&a, "nope", "done", None, 8),
        Err(AnswerError::UnknownRequest)
    );
    assert_eq!(
        db.answer_request(&a, &id, "done", Some("free text"), 9),
        Err(AnswerError::InvalidReason)
    );
}

#[test]
fn listing_is_open_by_default_newest_first_and_drops_bad_rows() {
    let db = db();
    let a = allowed();
    let old = db.create_request(&new("deploy-app"), 1).unwrap();
    db.answer_request(&a, &old, "done", None, 2).unwrap();
    let open = db.create_request(&new("logs-app"), 3).unwrap();
    db.conn
        .execute(
            "INSERT INTO a2a_requests (id, action, state, created_ms, updated_ms)
             VALUES ('not-a-uuid', 'deploy-app', 'pending', 9, 9)",
            [],
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO a2a_requests (id, action, commit_sha, state, created_ms, updated_ms)
             VALUES (?1, 'testserver-app-end', 'run this command', 'pending', 8, 8)",
            [uuid::Uuid::new_v4().to_string()],
        )
        .unwrap();
    let listed = db.list_requests(&a, false, 10).unwrap();
    assert_eq!(
        listed.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        [open.as_str()]
    );
    let all = db.list_requests(&a, true, 10).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, open, "newest first");
    assert!(all[0].created.ends_with('Z'));
    // Finished requests older than 7 days are not listed.
    let later = 10 + FINAL_WINDOW.as_millis() as i64;
    assert_eq!(db.list_requests(&a, true, later).unwrap().len(), 1);
    // An action removed from the config is no longer shown.
    assert!(db
        .list_requests(&["deploy-app".into()], false, 10)
        .unwrap()
        .is_empty());
}

#[test]
fn pending_expires_after_a_day_but_asked_and_running_never() {
    let db = db();
    let a = allowed();
    let pending = db.create_request(&new("deploy-app"), 0).unwrap();
    let running = db.create_request(&new("logs-app"), 0).unwrap();
    db.answer_request(&a, &running, "running", None, 1).unwrap();
    let day = PENDING_TIMEOUT.as_millis() as i64;
    assert_eq!(db.expire_pending_requests(day - 1).unwrap(), 0);
    assert_eq!(db.expire_pending_requests(day).unwrap(), 1);
    let expired = db.request(&a, &pending).unwrap().unwrap();
    assert_eq!(
        (expired.state.as_str(), expired.reason.as_deref()),
        ("expired", Some("timeout"))
    );
    assert_eq!(db.request(&a, &running).unwrap().unwrap().state, "running");
}

#[test]
fn owner_drop_and_notices() {
    let db = db();
    let a = allowed();
    let mut req = new("deploy-app");
    req.commit = Some(SHA.into());
    let id = db.create_request(&req, 1).unwrap();
    let notices = db.request_notices(&a).unwrap();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0].text.contains("deploy-app (commit 0123456789ab)"),
        "{notices:?}"
    );
    db.clear_request_notice(&id, NoticeKind::New).unwrap();
    assert!(db.request_notices(&a).unwrap().is_empty());
    db.answer_request(&a, &id, "asked", None, 2).unwrap();
    assert!(
        db.request_notices(&a).unwrap().is_empty(),
        "no notice for open states"
    );
    assert!(db.drop_request(&id, 3).unwrap());
    assert!(!db.drop_request(&id, 4).unwrap(), "final states stay");
    let notices = db.request_notices(&a).unwrap();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0].text.ends_with("expired (dropped)"),
        "{notices:?}"
    );
}
