//! Login sessions as stored, for counting who is signed in.

use sea_orm::DatabaseConnection;

use crate::error::Error;

pub use entity_api::authorized_session::TABLE;

/// The stored `data` of every unexpired login session.
pub async fn unexpired_data(db: &DatabaseConnection) -> Result<Vec<Vec<u8>>, Error> {
    Ok(entity_api::authorized_session::find_unexpired_data(db).await?)
}
