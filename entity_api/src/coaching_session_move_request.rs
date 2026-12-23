//! Requests to move a coaching session to a new start time.
//!
//! A session holds at most one pending request, which a unique index enforces. A request
//! leaves `pending` once: answered (`accepted`, `declined`), taken back (`withdrawn`), or
//! overtaken by a change to its session (`lapsed`).

use std::collections::HashMap;

use chrono::{NaiveDateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Expr, Query, SimpleExpr};
use sea_orm::{
    entity::prelude::*, ActiveValue::Set, Condition, ConnectionTrait, EntityName, ExprTrait,
    JoinType, Order, QueryOrder, QuerySelect,
};

use crate::coaching_relationship::seat_is_member;
use crate::coaching_relationship_kind::Seat;
use crate::coaching_session::not_started;
use crate::coaching_session_move_requests::{ActiveModel, Column, Entity, Relation, Status};
use crate::coaching_session_pending_reschedule::is_unannounced;
use crate::error::{check_text_length, only_updated, Error};
use crate::{coaching_sessions, lease, Id};

pub use crate::coaching_session_move_requests::{Model, Pending};

/// Longest note on a request or its decline, in characters. Mirrors the `VARCHAR(500)` bound.
pub const MAX_NOTE_LEN: usize = 500;

/// Records `requester_id`'s pending request to move `session` to `requested_start`, noting
/// when `session` starts now. A blank `note` is stored as null.
///
/// # Errors
///
/// `TextTooLong` when `note` is over `MAX_NOTE_LEN` characters; `SystemError` when the session
/// already holds a pending request.
pub async fn create(
    db: &impl ConnectionTrait,
    session: &coaching_sessions::Model,
    requester_id: Id,
    requested_start: NaiveDateTime,
    note: Option<String>,
) -> Result<Model, Error> {
    let note = checked_note(note)?;
    let now = Utc::now();
    Ok(ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session.id),
        requester_id: Set(requester_id),
        requested_start: Set(requested_start),
        session_start_at_request: Set(session.date),
        note: Set(note),
        status: Set(Status::Pending),
        answered_by_user_id: Set(None),
        answered_at: Set(None),
        answer_note: Set(None),
        requester_seen_at: Set(None),
        coach_notified_at: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await?)
}

/// The request `id`.
///
/// # Errors
///
/// `RecordNotFound` when there is none.
pub async fn find_by_id(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    crate::query::find_by_id::<Entity>(db, id).await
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
) -> Result<Vec<Pending>, Error> {
    if session_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(Entity::find()
        .filter(Column::CoachingSessionId.is_in(session_ids.iter().copied()))
        .filter(Column::Status.eq(Status::Pending))
        .lock_exclusive()
        .all(db)
        .await?
        .into_iter()
        .filter_map(|request| Pending::verify(request).ok())
        .collect())
}

/// Marks `request` `withdrawn`.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists or is no longer pending.
pub async fn withdraw(db: &impl ConnectionTrait, request: Pending) -> Result<Model, Error> {
    write(
        db,
        request,
        ActiveModel {
            status: Set(Status::Withdrawn),
            ..Default::default()
        },
    )
    .await
}

/// Marks `requests` `accepted` by `answered_by`, now, in one write, and returns the rows it
/// changed.
pub async fn accept_all(
    db: &impl ConnectionTrait,
    requests: Vec<Pending>,
    answered_by: Option<Id>,
) -> Result<Vec<Model>, Error> {
    end_each(db, requests, answered(Status::Accepted, answered_by)).await
}

/// Marks `request` `declined` by `answered_by`, now, with `note`. A blank `note` is stored as
/// null.
///
/// # Errors
///
/// `TextTooLong` when `note` is over `MAX_NOTE_LEN` characters; `RecordNotFound` when the
/// request no longer exists or is no longer pending.
pub async fn decline(
    db: &impl ConnectionTrait,
    request: Pending,
    answered_by: Id,
    note: Option<String>,
) -> Result<Model, Error> {
    let answer_note = checked_note(note)?;
    let changes = ActiveModel {
        answer_note: Set(answer_note),
        ..answered(Status::Declined, Some(answered_by))
    };
    write(db, request, changes).await
}

/// The changes that answer a request with `status` by `answered_by`, now.
fn answered(status: Status, answered_by: Option<Id>) -> ActiveModel {
    ActiveModel {
        status: Set(status),
        answered_by_user_id: Set(answered_by),
        answered_at: Set(Some(Utc::now().into())),
        ..Default::default()
    }
}

/// Writes `changes` to `request` and returns the row.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists or is no longer pending.
async fn write(
    db: &impl ConnectionTrait,
    request: Pending,
    changes: ActiveModel,
) -> Result<Model, Error> {
    end_each(db, vec![request], changes)
        .await
        .and_then(only_updated)
}

/// Writes `changes` to each of `requests` still pending, in one write, and returns the rows it
/// changed.
async fn end_each(
    db: &impl ConnectionTrait,
    requests: Vec<Pending>,
    changes: ActiveModel,
) -> Result<Vec<Model>, Error> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    update_pending(
        db,
        Column::Id.is_in(requests.iter().map(|request| request.id)),
        changes,
    )
    .await
}

/// Writes `changes` to the requests `which` selects that are still pending, in one write,
/// stamping `updated_at`, and returns the rows it changed. Every write to a pending request
/// goes through here, so none changes a request that has already ended.
async fn update_pending(
    db: &impl ConnectionTrait,
    which: SimpleExpr,
    changes: ActiveModel,
) -> Result<Vec<Model>, Error> {
    Ok(Entity::update_many()
        .set(ActiveModel {
            updated_at: Set(Utc::now().into()),
            ..changes
        })
        .filter(Column::Status.eq(Status::Pending))
        .filter(which)
        .exec_with_returning(db)
        .await?)
}

/// Up to `limit` pending requests whose coach is owed an email at `now`, oldest first: made at
/// least `settle` ago and owed by [`is_coach_notice_owed`]'s rule.
pub async fn find_due_coach_notices(
    db: &impl ConnectionTrait,
    now: NaiveDateTime,
    settle: TimeDelta,
    limit: u64,
) -> Result<Vec<Id>, Error> {
    Ok(owed_coach_notices(now)
        .filter(Column::CreatedAt.lte(lease::utc(now - settle)))
        .order_by(Column::CreatedAt, Order::Asc)
        .order_by(Column::Id, Order::Asc)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await?)
}

/// Whether request `id`'s coach is owed an email at `now`: it is pending, the coach not yet
/// emailed, its requested start still ahead, on a session that hasn't started and has no
/// schedule change participants haven't been told, with both participants still in the
/// relationship's organization.
pub async fn is_coach_notice_owed(
    db: &impl ConnectionTrait,
    id: Id,
    now: NaiveDateTime,
) -> Result<bool, Error> {
    Ok(owed_coach_notices(now)
        .filter(Column::Id.eq(id))
        .into_tuple::<Id>()
        .one(db)
        .await?
        .is_some())
}

/// The ids of the requests whose coach is owed an email at `now`, by
/// [`is_coach_notice_owed`]'s rule.
fn owed_coach_notices(now: NaiveDateTime) -> Select<Entity> {
    Entity::find()
        .select_only()
        .column(Column::Id)
        .join(JoinType::InnerJoin, Relation::CoachingSessions.def())
        .join(
            JoinType::InnerJoin,
            coaching_sessions::Relation::CoachingRelationships.def(),
        )
        .filter(Column::Status.eq(Status::Pending))
        .filter(Column::CoachNotifiedAt.is_null())
        .filter(requested_time_ahead(now))
        .filter(not_started(now))
        .filter(
            is_unannounced(Expr::col((
                coaching_sessions::Entity,
                coaching_sessions::Column::Id,
            )))
            .not(),
        )
        .filter(seat_is_member(Seat::CoachId))
        .filter(seat_is_member(Seat::CoacheeId))
}

/// Requests whose requested start hasn't passed by `now`, naive UTC: the query form of
/// [`Model::requested_time_passed`], negated.
fn requested_time_ahead(now: NaiveDateTime) -> SimpleExpr {
    Column::RequestedStart.gt(now)
}

/// Records that the coach was emailed about `request`, now.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists, is no longer pending, or its coach was
/// already emailed.
pub async fn mark_coach_notified(
    db: &impl ConnectionTrait,
    request: &Pending,
) -> Result<(), Error> {
    update_pending(
        db,
        Column::Id
            .eq(request.id)
            .and(Column::CoachNotifiedAt.is_null()),
        ActiveModel {
            coach_notified_at: Set(Some(Utc::now().into())),
            ..Default::default()
        },
    )
    .await
    .and_then(only_updated)
    .map(drop)
}

/// `note` as stored: null when blank, otherwise as sent.
///
/// # Errors
///
/// `TextTooLong` on `note` when it is over `MAX_NOTE_LEN` characters.
fn checked_note(note: Option<String>) -> Result<Option<String>, Error> {
    let Some(note) = note.filter(|note| !note.trim().is_empty()) else {
        return Ok(None);
    };
    check_text_length("note", &note, MAX_NOTE_LEN)?;
    Ok(Some(note))
}

/// Whether a lapse is told to its requester.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lapse {
    /// Shown to the requester until they mark it seen.
    Told,
    /// Marked seen as it lapses, so the requester is never shown it.
    Silent,
}

/// Lapses `requests` as `lapse` says and returns the rows it changed.
pub async fn lapse(
    db: &impl ConnectionTrait,
    requests: Vec<Pending>,
    lapse: Lapse,
) -> Result<Vec<Model>, Error> {
    end_each(db, requests, lapsed(lapse)).await
}

/// Silently lapses the pending requests on every session of `coaching_relationship_id` and
/// returns the rows it changed.
pub async fn lapse_pending_for_relationship(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
) -> Result<Vec<Model>, Error> {
    let sessions = Query::select()
        .column(coaching_sessions::Column::Id)
        .from(coaching_sessions::Entity.table_ref())
        .and_where(coaching_sessions::Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .to_owned();
    update_pending(
        db,
        Column::CoachingSessionId.in_subquery(sessions),
        lapsed(Lapse::Silent),
    )
    .await
}

/// The changes that lapse a request, marking it seen now when `lapse` is silent.
fn lapsed(lapse: Lapse) -> ActiveModel {
    ActiveModel {
        status: Set(Status::Lapsed),
        requester_seen_at: Set((lapse == Lapse::Silent).then_some(Utc::now().into())),
        ..Default::default()
    }
}

/// Records that the requester saw how request `id` ended. Keeps the first time seen; changes
/// nothing unless the request was accepted, declined or lapsed.
pub async fn mark_seen(db: &impl ConnectionTrait, id: Id) -> Result<(), Error> {
    let now: DateTimeWithTimeZone = Utc::now().into();
    Entity::update_many()
        .set(ActiveModel {
            requester_seen_at: Set(Some(now)),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(Column::Id.eq(id))
        .filter(Column::Status.is_in(Status::TOLD_TO_REQUESTER))
        .filter(Column::RequesterSeenAt.is_null())
        .exec(db)
        .await?;
    Ok(())
}

/// For each of `sessions`, the request `viewer_id` should see, keyed by session id, in one query.
///
/// A session's pending request, whoever made it, unless the session has started and nobody
/// can answer it any more; otherwise `viewer_id`'s own latest request on it when it still
/// tells them how it ended ([`Model::tells_requester`]). Sessions with neither are absent.
pub async fn find_shown_to<'a>(
    db: &impl ConnectionTrait,
    viewer_id: Id,
    sessions: impl IntoIterator<Item = &'a coaching_sessions::Model>,
) -> Result<HashMap<Id, Model>, Error> {
    let now = Utc::now().naive_utc();
    let sessions: HashMap<Id, &coaching_sessions::Model> = sessions
        .into_iter()
        .map(|session| (session.id, session))
        .collect();
    if sessions.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = Entity::find()
        .filter(Column::CoachingSessionId.is_in(sessions.keys().copied()))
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
    let endings = latest_own.into_values().filter(|request| {
        sessions
            .get(&request.coaching_session_id)
            .is_some_and(|session| request.tells_requester(session))
    });
    let answerable = rows.into_iter().filter(|request| {
        request.status == Status::Pending
            && sessions
                .get(&request.coaching_session_id)
                .is_some_and(|session| !session.has_started(now))
    });

    // Pending comes last, so it wins over an ending on the same session.
    Ok(endings
        .chain(answerable)
        .map(|request| (request.coaching_session_id, request))
        .collect())
}
