//! Which sessions were ever sent the suggested actions email.

use chrono::Utc;
use sea_orm::{ActiveValue::Set, ConnectionTrait, EntityTrait, TryInsertResult};

use crate::coaching_session_suggested_actions_emails::{ActiveModel, Entity};
use crate::error::Error;
use crate::Id;

/// Claims the session's one suggested actions email; true when this call took it, false when
/// it was taken before.
pub async fn claim(db: &impl ConnectionTrait, coaching_session_id: Id) -> Result<bool, Error> {
    let claimed = Entity::insert(ActiveModel {
        coaching_session_id: Set(coaching_session_id),
        created_at: Set(Utc::now().into()),
    })
    .on_conflict_do_nothing()
    .exec_without_returning(db)
    .await?;
    Ok(matches!(claimed, TryInsertResult::Inserted(rows) if rows > 0))
}
