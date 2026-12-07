//! Helpers for tests that pin the SQL a function sends.

use chrono::{NaiveDate, NaiveDateTime};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult};

/// Noon on a fixed day.
pub(crate) fn at_noon() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 12, 1)
        .and_then(|day| day.and_hms_opt(12, 0, 0))
        .expect("valid test time")
}

/// A Postgres mock answering its statements with these rows affected, in order.
pub(crate) fn writing(rows_affected: &[u64]) -> DatabaseConnection {
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_results(rows_affected.iter().map(|&rows_affected| MockExecResult {
            last_insert_id: 0,
            rows_affected,
        }))
        .into_connection()
}

/// The SQL text of every statement `db` ran, one per line, without bound values.
pub(crate) fn sql(db: DatabaseConnection) -> String {
    db.into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| statement.sql.clone())
        .collect::<Vec<_>>()
        .join("\n")
}
