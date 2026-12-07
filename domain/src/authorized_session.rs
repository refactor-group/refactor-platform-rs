//! Login sessions as stored, for counting who is signed in.

use sea_orm::DatabaseConnection;

use crate::error::Error;

pub use entity_api::authorized_session::{StoredSession, TABLE};

/// Up to `limit` unexpired login sessions with ids after `after`, in id order; see
/// [`entity_api::authorized_session::find_unexpired_page`].
pub async fn unexpired_page(
    db: &DatabaseConnection,
    after: Option<&str>,
    limit: u64,
) -> Result<Vec<StoredSession>, Error> {
    Ok(entity_api::authorized_session::find_unexpired_page(db, after, limit).await?)
}
