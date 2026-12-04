use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult};

use super::{claim, fail, mark_sent, purge, release, supersede, Claimed, Model, New};
use crate::Id;

fn at_noon() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 12, 1)
        .and_then(|day| day.and_hms_opt(12, 0, 0))
        .expect("valid test time")
}

/// A Postgres mock answering each of `writes` statements with one row affected.
fn writing(writes: usize) -> DatabaseConnection {
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_results((0..writes).map(|_| MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }))
        .into_connection()
}

/// The SQL text of every statement `db` ran, one per line, without bound values.
fn sql(db: DatabaseConnection) -> String {
    db.into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| statement.sql.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

fn claimed() -> Claimed {
    Claimed {
        id: Id::new_v4(),
        kind: "session_scheduled".to_string(),
        attempts: 1,
        created_at: at_noon(),
        deadline: None,
        request: serde_json::Value::Null,
        claim_id: Id::new_v4(),
    }
}

#[tokio::test]
async fn claim_sql_is_unchanged() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();

    claim(&db, at_noon(), TimeDelta::minutes(5), 10, Id::new_v4())
        .await
        .expect("the claim runs");

    insta::assert_snapshot!("claim_sql", sql(db));
}

#[tokio::test]
async fn mark_sent_sql_is_unchanged() {
    let db = writing(1);

    mark_sent(&db, &claimed(), at_noon())
        .await
        .expect("the row is marked sent");

    insta::assert_snapshot!("mark_sent_sql", sql(db));
}

#[tokio::test]
async fn fail_sql_is_unchanged() {
    let db = writing(1);

    fail(&db, &claimed(), at_noon(), "rejected")
        .await
        .expect("the row fails");

    insta::assert_snapshot!("fail_sql", sql(db));
}

#[tokio::test]
async fn release_sql_is_unchanged() {
    let db = writing(1);

    release(&db, &claimed(), at_noon(), at_noon(), "timed out")
        .await
        .expect("the row is released");

    insta::assert_snapshot!("release_sql", sql(db));
}

#[tokio::test]
async fn supersede_sql_is_unchanged() {
    let db = writing(2);
    let row = New {
        kind: "session_scheduled".to_string(),
        subject_key: "session:1".to_string(),
        recipient_user_id: Id::new_v4(),
        request: serde_json::Value::Null,
        deadline: None,
    };

    supersede(&db, &row, at_noon(), "superseded")
        .await
        .expect("the conversation is superseded");

    insta::assert_snapshot!("supersede_sql", sql(db));
}

#[tokio::test]
async fn purge_sql_is_unchanged() {
    let db = writing(1);

    purge(&db, at_noon(), at_noon())
        .await
        .expect("finished rows are purged");

    insta::assert_snapshot!("purge_sql", sql(db));
}

#[tokio::test]
async fn claim_locks_rows_with_skip_locked() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();
    let now = NaiveDate::from_ymd_opt(2026, 12, 1)
        .and_then(|day| day.and_hms_opt(12, 0, 0))
        .expect("valid test time");

    let claimed = claim(&db, now, TimeDelta::minutes(5), 10, Id::new_v4())
        .await
        .expect("the claim runs");
    assert!(claimed.is_empty());

    let log = format!("{:?}", db.into_transaction_log());
    let (outer, subquery) = log
        .split_once(" IN (SELECT ")
        .expect("the claim selects its rows in a subquery");
    let subquery = subquery
        .split_once(" RETURNING ")
        .map(|(inner, _)| inner)
        .expect("the claim returns the rows it took");
    assert!(outer.contains("UPDATE "), "the claim is one update: {log}");
    assert!(
        subquery.contains(r#"FROM \"refactor_platform\".\"email_outbox\" AS \"older\""#),
        "the ordering check reads the schema's table: {subquery}"
    );
    assert!(
        subquery.contains(r#"ORDER BY \"created_at\" ASC, \"position\" ASC, \"id\" ASC LIMIT"#),
        "the claim takes rows in total order: {subquery}"
    );
    assert!(
        subquery.contains(" LIMIT $") && subquery.contains(" FOR UPDATE SKIP LOCKED) AND "),
        "the subquery must lock its rows and skip locked ones: {subquery}"
    );
}
