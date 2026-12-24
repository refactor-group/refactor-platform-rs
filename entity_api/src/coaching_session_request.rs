//! Requests for a new coaching session in a relationship.
//!
//! A relationship holds at most one pending request, which a unique index enforces. A request
//! leaves `pending` once: answered (`accepted`, `declined`), taken back (`withdrawn`), or
//! overtaken (`lapsed`) when the coach schedules another time or the relationship changes kind.

use chrono::{NaiveDateTime, TimeDelta, Utc};
use sea_orm::{
    entity::prelude::*, ActiveValue::Set, Condition, ConnectionTrait, ExprTrait, JoinType, Order,
    QueryOrder, QuerySelect, QueryTrait, SelectTwo,
};
use serde::Serialize;
use utoipa::ToSchema;

use crate::coaching_relationship::{accessible_to, both_seats_are_members, organization_archived};
use crate::coaching_relationships::{self, Visibility};
use crate::coaching_session_requests::{ActiveModel, Column, Entity, Relation};
use crate::duration::Duration;
use crate::error::Error;
use crate::request::{
    self, answerable, answered, checked_note, lapsed, unseen_ending, update_pending, write, Lapse,
    Table,
};
use crate::requests::Status;
use crate::Id;

pub use crate::coaching_session_requests::{Model, Pending};

/// Longest note on a request or its decline, in characters. Mirrors the `VARCHAR(500)` bound.
pub const MAX_NOTE_LEN: usize = 500;

/// A session request as its readers see it, with its relationship's organization.
#[derive(Clone, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::coaching_session_request::SessionRequest)]
pub struct View {
    pub id: Id,
    pub coaching_relationship_id: Id,
    /// The relationship's organization.
    pub organization_id: Id,
    /// Who asked for the session.
    pub requester_id: Id,
    /// The start asked for, naive UTC like a session's `date`.
    pub requested_start: NaiveDateTime,
    /// The length of the session asked for, in minutes: the coach's default length when asked.
    #[schema(minimum = 1, maximum = 480)]
    pub duration_minutes: i16,
    /// What the requester wrote, at most 500 characters; null when none or blank.
    pub note: Option<String>,
    /// What the coach wrote when declining, at most 500 characters; null when none or blank,
    /// and on every other status.
    pub answer_note: Option<String>,
    /// One of `pending`, waiting for the coach to answer; `accepted`, a session was scheduled
    /// at the requested start; `declined`, the coach turned it down; `withdrawn`, the requester
    /// took it back or replaced it with a newer request; or `lapsed`, the coach scheduled
    /// another time instead, or the relationship changed kind.
    pub status: Status,
    /// The session that settled the request: on `accepted`, the one at the requested start; on
    /// `lapsed`, the one the coach scheduled at another time. Null on every other status, and on
    /// an accepted or lapsed request whose session was later deleted.
    pub coaching_session_id: Option<Id>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTimeWithTimeZone,
}

impl View {
    /// `request` as its readers see it, in a relationship of `organization_id`.
    pub fn new(request: Model, organization_id: Id) -> Self {
        Self {
            id: request.id,
            coaching_relationship_id: request.coaching_relationship_id,
            organization_id,
            requester_id: request.requester_id,
            requested_start: request.requested_start,
            duration_minutes: request.duration_minutes,
            note: request.note,
            answer_note: request.answer_note,
            status: request.status,
            coaching_session_id: request.coaching_session_id,
            created_at: request.created_at,
        }
    }
}

/// Records `requester_id`'s pending request for a session of `duration` at `requested_start`
/// in relationship `coaching_relationship_id`. A blank `note` is stored as null.
///
/// # Errors
///
/// `TextTooLong` when `note` is over `MAX_NOTE_LEN` characters; `SystemError` when the
/// relationship already holds a pending request.
pub async fn create(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
    requester_id: Id,
    requested_start: NaiveDateTime,
    duration: Duration,
    note: Option<String>,
) -> Result<Model, Error> {
    let note = checked_note(note, MAX_NOTE_LEN)?;
    let now = Utc::now();
    Ok(ActiveModel {
        id: Set(Id::new_v4()),
        coaching_relationship_id: Set(coaching_relationship_id),
        requester_id: Set(requester_id),
        requested_start: Set(requested_start),
        duration_minutes: Set(duration.minutes()),
        note: Set(note),
        status: Set(Status::Pending),
        coaching_session_id: Set(None),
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

/// The pending request of `coaching_relationship_id`, if any, its row locked until the
/// caller's transaction ends.
pub async fn find_pending_for_update(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
) -> Result<Option<Pending>, Error> {
    request::find_pending_for_update::<Entity>(
        db,
        Column::CoachingRelationshipId.eq(coaching_relationship_id),
    )
    .await
    .map(|pending| pending.into_iter().next())
}

/// The requests `viewer` is shown at `now`, oldest first, in one query: the pending requests
/// still ahead in relationships they may read, either side, and their own accepted, declined
/// or lapsed requests they have not marked seen. `organization_id` narrows to one organization.
pub async fn find_shown_to(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
    organization_id: Option<Id>,
    now: NaiveDateTime,
) -> Result<Vec<View>, Error> {
    Ok(with_organization()
        .filter(accessible_to(viewer))
        .apply_if(organization_id, |query, organization_id| {
            query.filter(coaching_relationships::Column::OrganizationId.eq(organization_id))
        })
        .filter(
            Condition::any()
                .add(answerable::<Entity>(now))
                .add(unseen_endings_of(viewer.user_id)),
        )
        .order_by(Column::CreatedAt, Order::Asc)
        .order_by(Column::Id, Order::Asc)
        .all(db)
        .await?
        .into_iter()
        .filter_map(view)
        .collect())
}

/// Requests read with their relationship.
fn with_organization() -> SelectTwo<Entity, coaching_relationships::Entity> {
    Entity::find()
        .select_also(coaching_relationships::Entity)
        .join(JoinType::InnerJoin, Relation::CoachingRelationships.def())
}

/// A request read with its relationship, as its readers see it.
fn view((request, relationship): (Model, Option<coaching_relationships::Model>)) -> Option<View> {
    relationship.map(|relationship| View::new(request, relationship.organization_id))
}

/// `requester_id`'s requests that ended in a way they are told of and have not marked seen.
fn unseen_endings_of(requester_id: Id) -> Condition {
    Condition::all()
        .add(Column::RequesterId.eq(requester_id))
        .add(unseen_ending::<Entity>())
}

/// Marks `request` `withdrawn`.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists or is no longer pending.
pub async fn withdraw(db: &impl ConnectionTrait, request: Pending) -> Result<Model, Error> {
    request::withdraw::<Entity>(db, request).await
}

/// Marks `request` `accepted` by `answered_by`, now, with `coaching_session_id`, the session
/// scheduled at the requested start.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists or is no longer pending.
pub async fn accept(
    db: &impl ConnectionTrait,
    request: Pending,
    answered_by: Id,
    coaching_session_id: Id,
) -> Result<Model, Error> {
    let changes = settled_by(Status::Accepted, answered_by, coaching_session_id);
    write::<Entity>(db, request, changes).await
}

/// Lapses `request`, told to its requester, because `answered_by` scheduled
/// `coaching_session_id` at another time.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists or is no longer pending.
pub async fn lapse_scheduled(
    db: &impl ConnectionTrait,
    request: Pending,
    answered_by: Id,
    coaching_session_id: Id,
) -> Result<Model, Error> {
    let changes = settled_by(Status::Lapsed, answered_by, coaching_session_id);
    write::<Entity>(db, request, changes).await
}

/// The changes that end a request with `status` by `answered_by` scheduling
/// `coaching_session_id`, now.
fn settled_by(status: Status, answered_by: Id, coaching_session_id: Id) -> ActiveModel {
    ActiveModel {
        coaching_session_id: Set(Some(coaching_session_id)),
        ..answered::<Entity>(status, Some(answered_by))
    }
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
    request::decline::<Entity>(db, request, answered_by, note, MAX_NOTE_LEN).await
}

/// Silently lapses the pending request of `coaching_relationship_id` and returns the rows it
/// changed.
pub async fn lapse_pending_for_relationship(
    db: &impl ConnectionTrait,
    coaching_relationship_id: Id,
) -> Result<Vec<Model>, Error> {
    update_pending::<Entity>(
        db,
        Column::CoachingRelationshipId.eq(coaching_relationship_id),
        lapsed::<Entity>(Lapse::Silent),
    )
    .await
}

/// Up to `limit` pending requests whose coach is owed an email at `now`, oldest first: made at
/// least `settle` ago and owed by [`is_coach_notice_owed`]'s rule.
pub async fn find_due_coach_notices(
    db: &impl ConnectionTrait,
    now: NaiveDateTime,
    settle: TimeDelta,
    limit: u64,
) -> Result<Vec<Id>, Error> {
    request::find_due_coach_notices::<Entity>(db, now, settle, limit).await
}

/// Whether request `id`'s coach is owed an email at `now`: it is pending, the coach not yet
/// emailed, its requested start still ahead, with both participants still in the
/// relationship's organization and that organization not archived.
pub async fn is_coach_notice_owed(
    db: &impl ConnectionTrait,
    id: Id,
    now: NaiveDateTime,
) -> Result<bool, Error> {
    request::is_coach_notice_owed::<Entity>(db, id, now).await
}

/// Records request `id`'s coach handled now: emailed, or never to be.
///
/// # Errors
///
/// `RecordNotFound` when the request no longer exists, is no longer pending, or its coach was
/// already recorded.
pub async fn mark_coach_notified(db: &impl ConnectionTrait, id: Id) -> Result<(), Error> {
    request::mark_coach_notified::<Entity>(db, id).await
}

/// Records that the requester saw how request `id` ended. Keeps the first time seen; changes
/// nothing unless the request was accepted, declined or lapsed.
pub async fn mark_seen(db: &impl ConnectionTrait, id: Id) -> Result<(), Error> {
    request::mark_seen::<Entity>(db, id).await
}

impl Table for Entity {
    fn id_column() -> Column {
        Column::Id
    }

    fn status_column() -> Column {
        Column::Status
    }

    fn updated_at_column() -> Column {
        Column::UpdatedAt
    }

    fn answered_by_column() -> Column {
        Column::AnsweredByUserId
    }

    fn answered_at_column() -> Column {
        Column::AnsweredAt
    }

    fn answer_note_column() -> Column {
        Column::AnswerNote
    }

    fn requester_seen_at_column() -> Column {
        Column::RequesterSeenAt
    }

    fn requested_start_column() -> Column {
        Column::RequestedStart
    }

    fn created_at_column() -> Column {
        Column::CreatedAt
    }

    fn coach_notified_at_column() -> Column {
        Column::CoachNotifiedAt
    }

    fn coach_notice_rule(query: Select<Entity>, _now: NaiveDateTime) -> Select<Entity> {
        query
            .join(JoinType::InnerJoin, Relation::CoachingRelationships.def())
            .filter(both_seats_are_members())
            .filter(organization_archived().not())
    }
}
