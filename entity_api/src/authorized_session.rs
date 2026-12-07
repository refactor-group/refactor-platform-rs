//! The login sessions table, owned by `tower-sessions-sqlx-store`, which creates and
//! writes it. The web layer names it when configuring the store; the active-users count
//! reads it here.

use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};

use super::error::Error;

/// The table `tower-sessions-sqlx-store` keeps sessions in, in the `refactor_platform`
/// schema.
pub const TABLE: &str = "authorized_sessions";

/// One stored session: its id and its `data` as the store wrote it.
pub struct StoredSession {
    pub id: String,
    pub data: Vec<u8>,
}

/// Up to `limit` unexpired sessions with ids after `after`, in id order. Pass the last id
/// of one page as `after` for the next; a page shorter than `limit` is the last.
///
/// # Errors
///
/// Propagates any database error from the query.
pub async fn find_unexpired_page(
    db: &impl ConnectionTrait,
    after: Option<&str>,
    limit: u64,
) -> Result<Vec<StoredSession>, Error> {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(
                "SELECT id, data FROM refactor_platform.{TABLE} \
                 WHERE expiry_date > now() AND ($1::text IS NULL OR id > $1) \
                 ORDER BY id LIMIT $2"
            ),
            [Value::String(after.map(str::to_string)), limit.into()],
        ))
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            Ok(StoredSession {
                id: row.try_get("", "id")?,
                data: row.try_get("", "data")?,
            })
        })
        .collect::<Result<_, sea_orm::DbErr>>()?)
}
