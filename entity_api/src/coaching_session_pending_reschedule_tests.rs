use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult};

use super::{claim_due, complete, release, Claimed, Completed, Model, Released, Schedule, Timing};
use crate::Id;

fn at_noon() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 12, 1)
        .and_then(|day| day.and_hms_opt(12, 0, 0))
        .expect("valid test time")
}

/// A Postgres mock answering its statements with these rows affected, in order.
fn writing(rows_affected: &[u64]) -> DatabaseConnection {
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_results(rows_affected.iter().map(|&rows_affected| MockExecResult {
            last_insert_id: 0,
            rows_affected,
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
        coaching_session_id: Id::new_v4(),
        claim_id: Id::new_v4(),
        revision: 0,
        announced: Schedule {
            date: at_noon(),
            duration_minutes: 60,
        },
    }
}

#[tokio::test]
async fn claim_due_sql_is_unchanged() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();
    let timing = Timing {
        settle: TimeDelta::seconds(60),
        settle_max: TimeDelta::seconds(300),
        lease: TimeDelta::seconds(120),
    };

    claim_due(&db, at_noon(), timing, Id::new_v4(), 10)
        .await
        .expect("the claim runs");

    insta::assert_snapshot!("claim_due_sql", sql(db));
}

/// Both statements: the settle misses, so the rebase runs.
#[tokio::test]
async fn complete_sql_is_unchanged() {
    let db = writing(&[0, 1]);
    let sent = claimed().announced;

    let completed = complete(&db, &claimed(), sent)
        .await
        .expect("the row completes");
    assert_eq!(completed, Completed::StillPending);

    insta::assert_snapshot!("complete_sql", sql(db));
}

/// Both statements: the release holds, so the give-up runs.
#[tokio::test]
async fn release_sql_is_unchanged() {
    let db = writing(&[1, 1]);

    let released = release(&db, &claimed()).await.expect("the row is released");
    assert_eq!(released, Released::GaveUp);

    insta::assert_snapshot!("release_sql", sql(db));
}

#[tokio::test]
async fn claim_due_locks_rows_with_skip_locked() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();
    let now = NaiveDate::from_ymd_opt(2026, 12, 1)
        .and_then(|day| day.and_hms_opt(12, 0, 0))
        .expect("valid test time");
    let timing = Timing {
        settle: TimeDelta::seconds(60),
        settle_max: TimeDelta::seconds(300),
        lease: TimeDelta::seconds(120),
    };

    let claimed = claim_due(&db, now, timing, Id::new_v4(), 10)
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
        subquery.contains(" LIMIT $") && subquery.contains(" FOR UPDATE SKIP LOCKED) AND "),
        "the subquery must lock its rows and skip locked ones: {subquery}"
    );
}
