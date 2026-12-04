use chrono::{NaiveDate, NaiveDateTime};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult};

use super::{claim, complete, release, Claimed, Model, Target};
use crate::coaching_session_pending_reschedule::Released;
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
        user_id: Id::new_v4(),
        target: Target::Session(Id::new_v4()),
        claim_id: Id::new_v4(),
    }
}

#[tokio::test]
async fn claim_sql_is_unchanged() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();

    claim(&db, at_noon(), Id::new_v4(), 10)
        .await
        .expect("the claim runs");

    insta::assert_snapshot!("claim_sql", sql(db));
}

#[tokio::test]
async fn complete_sql_is_unchanged() {
    let db = writing(1);

    assert!(complete(&db, &claimed()).await.expect("the row completes"));

    insta::assert_snapshot!("complete_sql", sql(db));
}

/// Both statements: the release holds, so the give-up runs.
#[tokio::test]
async fn release_sql_is_unchanged() {
    let db = writing(2);

    let released = release(&db, &claimed()).await.expect("the row is released");
    assert_eq!(released, Released::GaveUp);

    insta::assert_snapshot!("release_sql", sql(db));
}
