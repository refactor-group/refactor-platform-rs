//! Records of cancelled series. Written by [`crate::coaching_session_series::delete`], in its
//! transaction, so a cancelled series' id answers "cancelled" rather than "not found".

use super::error::Error;
use entity::cancelled_coaching_session_series::{ActiveModel, Entity};

pub use entity::cancelled_coaching_session_series::Model;
use entity::{coaching_relationships, coaching_session_series, Id};
use sea_orm::{entity::prelude::*, ActiveValue::Set};

/// Records `series` as cancelled.
pub(crate) async fn record(
    db: &impl ConnectionTrait,
    series: &coaching_session_series::Model,
) -> Result<(), Error> {
    Entity::insert(ActiveModel {
        coaching_session_series_id: Set(series.id),
        coaching_relationship_id: Set(series.coaching_relationship_id),
        cancelled_at: Set(chrono::Utc::now().into()),
    })
    .exec_without_returning(db)
    .await?;
    Ok(())
}

/// The record of series `id` with its relationship, if the series was cancelled.
pub async fn find_by_id_with_coaching_relationship(
    db: &impl ConnectionTrait,
    id: Id,
) -> Result<Option<(Model, coaching_relationships::Model)>, Error> {
    Ok(Entity::find_by_id(id)
        .find_also_related(coaching_relationships::Entity)
        .one(db)
        .await?
        .and_then(|(record, relationship)| relationship.map(|r| (record, r))))
}
