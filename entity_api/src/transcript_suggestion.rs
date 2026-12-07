use entity::transcript_suggestion::{
    ActiveModel, Column, CreatedEntityType, Entity, Model, Status,
};
use entity::transcript_suggestion_target::Target;
use entity::Id;
use log::debug;
use sea_orm::{
    entity::prelude::*, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, Order,
    QueryOrder, QuerySelect,
};

use super::error::{EntityApiErrorKind, Error};

/// Inserts suggestions in one statement, returned in input order; an empty batch is a no-op.
pub async fn create_batch<C: ConnectionTrait>(
    db: &C,
    rows: Vec<ActiveModel>,
) -> Result<Vec<Model>, Error> {
    debug!("Inserting {} transcript suggestions", rows.len());

    if rows.is_empty() {
        return Ok(vec![]);
    }

    let ids: Vec<Id> = rows
        .iter()
        .filter_map(|r| r.id.try_as_ref().copied())
        .collect();
    let mut inserted = Entity::insert_many(rows).exec_with_returning(db).await?;
    // RETURNING order is not guaranteed, so restore input order by id.
    inserted.sort_by_key(|m| ids.iter().position(|id| *id == m.id));
    Ok(inserted)
}

/// The suggestion with `id`; a `RecordNotFound` error when there is none.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: Id) -> Result<Model, Error> {
    Entity::find_by_id(id).one(db).await?.ok_or_else(|| Error {
        source: None,
        error_kind: EntityApiErrorKind::RecordNotFound,
    })
}

/// The suggestions transcript analysis `transcript_analysis_id` stored that still wait for
/// review, oldest first.
pub async fn find_pending_by_analysis<C: ConnectionTrait>(
    db: &C,
    transcript_analysis_id: Id,
) -> Result<Vec<Model>, Error> {
    Ok(Entity::find()
        .filter(Column::TranscriptAnalysisId.eq(transcript_analysis_id))
        .filter(in_status(Status::Pending))
        .order_by(Column::CreatedAt, Order::Asc)
        .order_by(Column::Id, Order::Asc)
        .all(db)
        .await?)
}

/// Suggestions of a session, target and status, oldest first, at most `limit`.
///
/// A suggestion that already created an entity counts as accepted, so it is never listed as
/// pending or dismissed even when its status says so.
pub async fn find_by_session<C: ConnectionTrait>(
    db: &C,
    coaching_session_id: Id,
    target: Target,
    status: Status,
    limit: u64,
) -> Result<Vec<Model>, Error> {
    Ok(Entity::find()
        .filter(Column::CoachingSessionId.eq(coaching_session_id))
        .filter(Column::Target.eq(target))
        .filter(in_status(status))
        .order_by(Column::CreatedAt, Order::Asc)
        .order_by(Column::Id, Order::Asc)
        .limit(limit)
        .all(db)
        .await?)
}

/// Suggestions in `status`, where one that already created an entity counts as accepted.
fn in_status(status: Status) -> Condition {
    let condition = Condition::all().add(Column::Status.eq(status));
    match status {
        Status::Accepted => condition,
        Status::Pending | Status::Dismissed => condition.add(Column::CreatedEntityId.is_null()),
    }
}

/// Moves a suggestion `from` one status `to` another in one conditional UPDATE.
///
/// Returns `None` when the row is not in `from`, or when accepting a suggestion that already
/// created an entity; both guard against a second entity. Restoring to pending clears who
/// resolved it. Only accepting writes the created entity and its type, so the link survives
/// other moves.
pub async fn transition<C: ConnectionTrait>(
    db: &C,
    id: Id,
    from: Status,
    to: Status,
    actor: Id,
    created: Option<(CreatedEntityType, Id)>,
    now: DateTimeWithTimeZone,
) -> Result<Option<Model>, Error> {
    let resolution = match to {
        Status::Pending => ActiveModel {
            resolved_by: Set(None),
            resolved_at: Set(None),
            ..Default::default()
        },
        Status::Accepted => ActiveModel {
            resolved_by: Set(Some(actor)),
            resolved_at: Set(Some(now)),
            created_entity_type: Set(created.map(|(kind, _)| kind)),
            created_entity_id: Set(created.map(|(_, id)| id)),
            ..Default::default()
        },
        Status::Dismissed => ActiveModel {
            resolved_by: Set(Some(actor)),
            resolved_at: Set(Some(now)),
            ..Default::default()
        },
    };

    let update = Entity::update_many()
        .set(ActiveModel {
            status: Set(to),
            updated_at: Set(now),
            ..resolution
        })
        .filter(Column::Id.eq(id))
        .filter(Column::Status.eq(from));
    let update = match to {
        Status::Accepted => update.filter(Column::CreatedEntityId.is_null()),
        Status::Pending | Status::Dismissed => update,
    };

    Ok(update.exec_with_returning(db).await?.into_iter().next())
}
