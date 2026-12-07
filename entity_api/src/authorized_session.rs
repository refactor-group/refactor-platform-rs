//! The login sessions table, owned by `tower-sessions-sqlx-store`, which creates and
//! writes it. The web layer names it when configuring the store; the active-users count
//! reads it here.

use super::error::Error;

use sea_orm::{ConnectionTrait, DbBackend, Statement};

/// The table `tower-sessions-sqlx-store` keeps sessions in, in the `refactor_platform`
/// schema.
pub const TABLE: &str = "authorized_sessions";

/// The stored `data` of every session that has not expired, as the store wrote it.
///
/// # Errors
///
/// Propagates any database error from the query.
pub async fn find_unexpired_data(db: &impl ConnectionTrait) -> Result<Vec<Vec<u8>>, Error> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            format!("SELECT data FROM refactor_platform.{TABLE} WHERE expiry_date > now()"),
        ))
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get::<Vec<u8>>("", "data"))
        .collect::<Result<_, _>>()?)
}
