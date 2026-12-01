use crate::coaching_session::unless_cancelled;
use crate::error::Error;
use crate::Id;
use entity_api::coaching_session_view;
use sea_orm::DatabaseConnection;

pub use entity_api::coaching_session_view::MarkViewed;

/// Marks session `coaching_session_id` viewed by `user_id`. A session deleted under the write
/// is its 410.
pub async fn mark_viewed(
    db: &DatabaseConnection,
    coaching_session_id: Id,
    user_id: Id,
) -> Result<MarkViewed, Error> {
    let marked = coaching_session_view::mark_viewed(db, coaching_session_id, user_id).await;
    unless_cancelled(db, coaching_session_id, marked).await
}
