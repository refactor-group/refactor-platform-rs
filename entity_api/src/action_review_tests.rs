use super::*;
use entity::status::Status;
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

fn action() -> actions::Model {
    let now: DateTimeWithTimeZone = Utc::now().into();
    actions::Model {
        id: Id::new_v4(),
        coaching_session_id: Id::new_v4(),
        goal_id: None,
        user_id: Id::new_v4(),
        body: Some("Read the chapter".to_owned()),
        due_by: None,
        status: Status::NotStarted,
        status_changed_at: now,
        created_at: now,
        updated_at: now,
    }
}

// Postgres row locks can't be seen in SQLite, so the lock is pinned here: a write to the action
// must not land between reading its `updated_at` and moving the marker.
#[tokio::test]
async fn mark_reviewed_reads_the_action_under_a_row_lock_before_writing_the_marker() {
    let action = action();
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![action.clone()]])
        .append_query_results(vec![Vec::<action_reviews::Model>::new()])
        .append_exec_results(vec![MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    mark_reviewed(&db, action.id, Id::new_v4(), None)
        .await
        .expect("the review is marked");

    let log = db.into_transaction_log();
    let [transaction] = log.as_slice() else {
        panic!("expected one transaction, got {log:?}");
    };
    let statements: Vec<&str> = transaction
        .statements()
        .iter()
        .map(|s| s.sql.as_str())
        .filter(|sql| sql.starts_with("SELECT") || sql.starts_with("INSERT"))
        .collect();
    let [lock, _marker_read, write] = statements.as_slice() else {
        panic!("expected a locked read, a marker read and a write, got {statements:?}");
    };
    assert!(
        lock.contains(r#"FROM "refactor_platform"."actions""#) && lock.ends_with("FOR UPDATE"),
        "{lock}"
    );
    assert!(
        write.starts_with(r#"INSERT INTO "refactor_platform"."action_reviews""#),
        "{write}"
    );
}

fn at(text: &str) -> DateTimeWithTimeZone {
    DateTimeWithTimeZone::parse_from_rfc3339(text).expect("a valid RFC 3339 timestamp")
}

#[test]
fn a_full_precision_version_does_not_cover_a_later_one_in_the_same_millisecond() {
    let shown = at("2026-12-09T12:00:00.123400Z");
    let current = at("2026-12-09T12:00:00.123900Z");

    assert_eq!(version_shown(shown, current), shown);
    assert_eq!(
        version_shown(at("2026-12-09T12:00:00.123Z"), current),
        current
    );
}
