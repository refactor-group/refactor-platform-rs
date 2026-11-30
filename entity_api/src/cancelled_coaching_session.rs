//! Records of deleted coaching sessions. Written by the session deletes in
//! [`crate::coaching_session`], in their transaction, so a deleted session's id answers
//! "cancelled" rather than "not found".

use super::error::Error;
use entity::cancelled_coaching_sessions::{ActiveModel, Column, Entity, Model, Reason};
use entity::{coaching_relationships, coaching_sessions, Id};
use sea_orm::{entity::prelude::*, ActiveValue::Set};

/// Records each of `sessions` as gone for `reason`.
pub(crate) async fn record(
    db: &impl ConnectionTrait,
    sessions: &[coaching_sessions::Model],
    reason: Reason,
) -> Result<(), Error> {
    if sessions.is_empty() {
        return Ok(());
    }
    let now = chrono::Utc::now().into();
    Entity::insert_many(sessions.iter().map(|session| ActiveModel {
        coaching_session_id: Set(session.id),
        coaching_relationship_id: Set(session.coaching_relationship_id),
        coaching_session_series_id: Set(session.coaching_session_series_id),
        reason: Set(reason),
        cancelled_at: Set(now),
    }))
    .exec_without_returning(db)
    .await?;
    Ok(())
}

/// The record of session `id`, if the session was deleted.
pub async fn find_by_id(db: &impl ConnectionTrait, id: Id) -> Result<Option<Model>, Error> {
    Ok(Entity::find_by_id(id).one(db).await?)
}

/// The record of session `id` with its relationship, if the session was deleted.
pub async fn find_by_id_with_coaching_relationship(
    db: &impl ConnectionTrait,
    id: Id,
) -> Result<Option<(Model, coaching_relationships::Model)>, Error> {
    Ok(find_by_ids_with_coaching_relationship(db, &[id])
        .await?
        .into_iter()
        .next())
}

/// The records among `ids`, each with its relationship, in one query. Ids of sessions never
/// deleted are left out.
pub async fn find_by_ids_with_coaching_relationship(
    db: &impl ConnectionTrait,
    ids: &[Id],
) -> Result<Vec<(Model, coaching_relationships::Model)>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(Entity::find()
        .filter(Column::CoachingSessionId.is_in(ids.iter().copied()))
        .find_also_related(coaching_relationships::Entity)
        .all(db)
        .await?
        .into_iter()
        .filter_map(|(record, relationship)| relationship.map(|r| (record, r)))
        .collect())
}
