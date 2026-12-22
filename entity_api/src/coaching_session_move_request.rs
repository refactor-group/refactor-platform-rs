//! Requests to move a coaching session to a new start time.
//!
//! A session holds at most one pending request, which a unique index enforces. A request
//! leaves `pending` once: answered (`accepted`, `declined`), taken back (`withdrawn`), or
//! overtaken by a change to its session (`lapsed`).

use std::collections::HashMap;

use chrono::{NaiveDateTime, Utc};
use sea_orm::sea_query::{Query, SimpleExpr};
use sea_orm::{
    entity::prelude::*,
    ActiveValue::{NotSet, Set},
    Condition, ConnectionTrait, EntityName, Order, QueryOrder, QuerySelect,
};

use crate::coaching_session_move_requests::{ActiveModel, Column, Entity, Status};
use crate::error::{check_text_length, not_found, Error};
use crate::{coaching_sessions, Id};

pub use crate::coaching_session_move_requests::Model;

/// Longest note a requester may write, in characters. Mirrors the `note VARCHAR(500)` bound.
pub const MAX_NOTE_LEN: usize = 500;

/// Records `requester_id`'s pending request to move `coaching_session_id` to `requested_start`.
///
/// # Errors
///
/// `TextTooLong` when `note` is over `MAX_NOTE_LEN` characters; `SystemError` when the session
/// already holds a pending request.
pub async fn create(
    db: &impl ConnectionTrait,
    coaching_session_id: Id,
    requester_id: Id,
    requested_start: NaiveDateTime,
    note: Option<String>,
) -> Result<Model, Error> {
    note.as_deref()
        .map_or(Ok(()), |note| check_text_length("note", note, MAX_NOTE_LEN))?;
    let now = Utc::now();
    Ok(ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(coaching_session_id),
        requester_id: Set(requester_id),
        requested_start: Set(requested_start),
        note: Set(note),
        status: Set(Status::Pending),
        answered_by_user_id: Set(None),
        answered_at: Set(None),
        requester_seen_at: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await?)
}

/// The request `id`, its row locked until the caller's transaction ends.
///
/// # Errors
///
/// `RecordNotFound` when there is none.
pub async fn find_by_id_for_update(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    crate::query::find_by_id_for_update::<Entity>(db, id).await
}

/// The pending requests of `session_ids`, at most one each, their rows locked until the
/// caller's transaction ends.
pub async fn find_pending_for_update(
    db: &impl ConnectionTrait,
    session_ids: &[Id],
) -> Result<Vec<Model>, Error> {
    if session_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(Entity::find()
        .filter(Column::CoachingSessionId.is_in(session_ids.iter().copied()))
        .filter(Column::Status.eq(Status::Pending))
        .lock_exclusive()
        .all(db)
        .await?)
}

/// Moves `request` to `status`. An accept or decline also records `answered_by` and when.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists.
pub async fn set_status(
    db: &impl ConnectionTrait,
    request: Model,
    status: Status,
    answered_by: Option<Id>,
) -> Result<Model, Error> {
    let now: DateTimeWithTimeZone = Utc::now().into();
    let (answered_by_user_id, answered_at) =
        if matches!(status, Status::Accepted | Status::Declined) {
            (Set(answered_by), Set(Some(now)))
        } else {
            (NotSet, NotSet)
        };
    Entity::update_many()
        .set(ActiveModel {
            status: Set(status),
            answered_by_user_id,
            answered_at,
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(Column::Id.eq(request.id))
        .exec_with_returning(db)
        .await?
        .into_iter()
        .next()
        .ok_or_else(not_found)
}

/// Lapses the pending requests of `session_ids` and returns the rows it changed.
pub async fn lapse_pending_for_sessions(
    db: &impl ConnectionTrait,
    session_ids: &[Id],
) -> Result<Vec<Model>, Error> {
    lapse_pending(
        db,
        Column::CoachingSessionId.is_in(session_ids.iter().copied()),
    )
    .await
}

/// Lapses the pending requests on every session of `coaching_relationship_id` and returns the
/// rows it changed.
pub async fn lapse_pending_for_relationship(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
) -> Result<Vec<Model>, Error> {
    let sessions = Query::select()
        .column(coaching_sessions::Column::Id)
        .from(coaching_sessions::Entity.table_ref())
        .and_where(coaching_sessions::Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .to_owned();
    lapse_pending(db, Column::CoachingSessionId.in_subquery(sessions)).await
}

/// Lapses the pending requests whose session `sessions` selects, in one write.
async fn lapse_pending(
    db: &impl ConnectionTrait,
    sessions: SimpleExpr,
) -> Result<Vec<Model>, Error> {
    Ok(Entity::update_many()
        .set(ActiveModel {
            status: Set(Status::Lapsed),
            updated_at: Set(Utc::now().into()),
            ..Default::default()
        })
        .filter(Column::Status.eq(Status::Pending))
        .filter(sessions)
        .exec_with_returning(db)
        .await?)
}

/// Records that the requester saw how request `id` was answered. Keeps the first time seen.
pub async fn mark_seen(db: &impl ConnectionTrait, id: Id) -> Result<(), Error> {
    let now: DateTimeWithTimeZone = Utc::now().into();
    Entity::update_many()
        .set(ActiveModel {
            requester_seen_at: Set(Some(now)),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(Column::Id.eq(id))
        .filter(Column::RequesterSeenAt.is_null())
        .exec(db)
        .await?;
    Ok(())
}

/// The request `viewer_id` should see on each of `sessions`, by session id, in one query.
///
/// A session's pending request, whoever made it, unless the session has started and nobody
/// can answer it any more; otherwise `viewer_id`'s own latest request on it when that was
/// declined and they have not seen the answer. Sessions with neither are absent.
pub async fn find_for_readers<'a>(
    db: &impl ConnectionTrait,
    sessions: impl IntoIterator<Item = &'a coaching_sessions::Model>,
    viewer_id: Id,
) -> Result<HashMap<Id, Model>, Error> {
    let now = Utc::now().naive_utc();
    let started: HashMap<Id, bool> = sessions
        .into_iter()
        .map(|session| (session.id, session.has_started(now)))
        .collect();
    if started.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = Entity::find()
        .filter(Column::CoachingSessionId.is_in(started.keys().copied()))
        .filter(
            Condition::any()
                .add(Column::Status.eq(Status::Pending))
                .add(Column::RequesterId.eq(viewer_id)),
        )
        .order_by(Column::CreatedAt, Order::Asc)
        .order_by(Column::Id, Order::Asc)
        .all(db)
        .await?;

    // Oldest first, so each session keeps the viewer's latest request.
    let latest_own: HashMap<Id, Model> = rows
        .iter()
        .filter(|request| request.requester_id == viewer_id)
        .map(|request| (request.coaching_session_id, request.clone()))
        .collect();
    let unseen_declines = latest_own.into_values().filter(|request| {
        request.status == Status::Declined && request.requester_seen_at.is_none()
    });
    let answerable = rows.into_iter().filter(|request| {
        request.status == Status::Pending
            && started.get(&request.coaching_session_id) == Some(&false)
    });

    // Pending comes last, so it wins over a decline on the same session.
    Ok(unseen_declines
        .chain(answerable)
        .map(|request| (request.coaching_session_id, request))
        .collect())
}
