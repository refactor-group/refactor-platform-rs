//! Claims on the reminders that an assignee's open actions are due, one row per
//! (action, assignee). See `domain::jobs::action_due_reminder` for when one is owed.

use chrono::{Duration, NaiveTime, Utc};
use entity::action_due_reminders::{ActiveModel, Column, Entity, Model};
use entity::{
    actions, actions_users, coaching_relationships, coaching_sessions, goals, status::Status,
    users, Id,
};
use sea_orm::{
    entity::prelude::*,
    sea_query::{Expr, OnConflict, Query},
    ActiveValue::Set,
    ConnectionTrait, ExprTrait, FromQueryResult, JoinType, QueryOrder, QuerySelect,
};

use crate::error::Error;
use crate::user_role::is_member;

/// How far past `now` a due date can be and still be owed a reminder now: the reminder goes
/// out the day before, so nothing due more than two days out can be due yet.
const HORIZON: Duration = Duration::hours(48);

/// The statuses a reminder is owed for.
const OPEN: [Status; 2] = [Status::NotStarted, Status::InProgress];

/// One open action an assignee may be owed a reminder of, with what its email names.
#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct Candidate {
    pub action_id: Id,
    pub user_id: Id,
    pub due_by: DateTimeWithTimeZone,
    pub created_at: DateTimeWithTimeZone,
    pub body: Option<String>,
    pub goal_title: Option<String>,
    pub coaching_session_id: Id,
    pub coach_id: Id,
    pub coachee_id: Id,
    pub organization_id: Id,
    /// The assignee's IANA timezone, as stored.
    pub timezone: String,
    pub working_hours_start: NaiveTime,
}

/// One reminder this caller won, to settle with [`lock`] and [`release`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim {
    pub action_id: Id,
    pub user_id: Id,
    /// The due date this caller claimed, to tell whether it moved before the write.
    pub sent_for_due: DateTimeWithTimeZone,
    pub claim_id: Id,
}

impl From<Model> for Claim {
    fn from(row: Model) -> Self {
        Self {
            action_id: row.action_id,
            user_id: row.user_id,
            sent_for_due: row.sent_for_due,
            claim_id: row.claim_id,
        }
    }
}

/// The open actions due in `(now, now + 48h]` and each assignee still in the action's
/// organization, nearest due first, at most `limit`, leaving out the pairs whose claim already
/// holds the action's current due date.
///
/// The window is coarse; whether a reminder is owed at `now` depends on the assignee's zone
/// and working hours, which the caller decides. Unassigned actions have no row.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_candidates(
    db: &impl ConnectionTrait,
    now: DateTimeWithTimeZone,
    limit: u64,
) -> Result<Vec<Candidate>, Error> {
    let already_claimed = Query::select()
        .expr(Expr::cust("1"))
        .from(Entity)
        .and_where(
            Expr::col((Entity, Column::ActionId))
                .equals((actions_users::Entity, actions_users::Column::ActionId)),
        )
        .and_where(
            Expr::col((Entity, Column::UserId))
                .equals((actions_users::Entity, actions_users::Column::UserId)),
        )
        .and_where(
            Expr::col((Entity, Column::SentForDue))
                .equals((actions::Entity, actions::Column::DueBy)),
        )
        .to_owned();

    Ok(actions_users::Entity::find()
        .select_only()
        .column_as(actions_users::Column::ActionId, "action_id")
        .column_as(actions_users::Column::UserId, "user_id")
        .column_as(actions::Column::DueBy, "due_by")
        .column_as(actions::Column::CreatedAt, "created_at")
        .column_as(actions::Column::Body, "body")
        .column_as(goals::Column::Title, "goal_title")
        .column_as(actions::Column::CoachingSessionId, "coaching_session_id")
        .column_as(coaching_relationships::Column::CoachId, "coach_id")
        .column_as(coaching_relationships::Column::CoacheeId, "coachee_id")
        .column_as(
            coaching_relationships::Column::OrganizationId,
            "organization_id",
        )
        .column_as(users::Column::Timezone, "timezone")
        .column_as(users::Column::WorkingHoursStart, "working_hours_start")
        .join(JoinType::InnerJoin, actions_users::Relation::Actions.def())
        .join(JoinType::InnerJoin, actions_users::Relation::Users.def())
        .join(
            JoinType::InnerJoin,
            actions::Relation::CoachingSessions.def(),
        )
        .join(
            JoinType::InnerJoin,
            coaching_sessions::Relation::CoachingRelationships.def(),
        )
        .join(JoinType::LeftJoin, actions::Relation::Goals.def())
        .filter(actions::Column::Status.is_in(OPEN))
        .filter(actions::Column::DueBy.gt(now))
        .filter(actions::Column::DueBy.lte(now + HORIZON))
        .filter(Expr::exists(already_claimed).not())
        .filter(is_member(
            Expr::col((actions_users::Entity, actions_users::Column::UserId)),
            Expr::col((
                coaching_relationships::Entity,
                coaching_relationships::Column::OrganizationId,
            )),
        ))
        .order_by_asc(actions::Column::DueBy)
        .limit(limit)
        .into_model::<Candidate>()
        .all(db)
        .await?)
}

/// Atomically claims the reminders of `(action_id, user_id, due_by)` and returns those this
/// caller won.
///
/// The upsert is the claim: the unique index arbitrates between replicas, and `RETURNING`
/// yields only the rows written. The `WHERE` on the `DO UPDATE` keeps it idempotent, since
/// rewriting a row that already holds the due date would return it as freshly claimed and
/// resend it. Storing the due date rather than a "sent at" is what re-arms a moved one.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// write fails.
pub async fn claim(
    db: &impl ConnectionTrait,
    due: impl IntoIterator<Item = (Id, Id, DateTimeWithTimeZone)>,
) -> Result<Vec<Claim>, Error> {
    let now: DateTimeWithTimeZone = Utc::now().into();
    let rows = due
        .into_iter()
        .map(|(action_id, user_id, due_by)| ActiveModel {
            id: Set(Id::new_v4()),
            action_id: Set(action_id),
            user_id: Set(user_id),
            sent_for_due: Set(due_by),
            claim_id: Set(Id::new_v4()),
            created_at: Set(now),
            updated_at: Set(now),
        });
    Ok(Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([Column::ActionId, Column::UserId])
                .update_columns([Column::SentForDue, Column::ClaimId, Column::UpdatedAt])
                .action_and_where(Expr::cust(
                    "action_due_reminders.sent_for_due <> excluded.sent_for_due",
                ))
                .to_owned(),
        )
        .exec_with_returning(db)
        .await?
        .into_iter()
        .map(Claim::from)
        .collect())
}

/// The claims of `claim_ids` still held, locked until the transaction ends so none can be
/// taken over before its reminder is written.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn lock(db: &impl ConnectionTrait, claim_ids: &[Id]) -> Result<Vec<Claim>, Error> {
    Ok(Entity::find()
        .filter(Column::ClaimId.is_in(claim_ids.iter().copied()))
        .lock_exclusive()
        .all(db)
        .await?
        .into_iter()
        .map(Claim::from)
        .collect())
}

/// Hands the claims of `claim_ids` back, so a later tick decides each afresh.
///
/// Scoped to the claim ids, so a slow failing write cannot delete a claim another replica
/// has since made.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// delete fails.
pub async fn release(db: &impl ConnectionTrait, claim_ids: &[Id]) -> Result<(), Error> {
    if claim_ids.is_empty() {
        return Ok(());
    }
    Entity::delete_many()
        .filter(Column::ClaimId.is_in(claim_ids.iter().copied()))
        .exec(db)
        .await?;
    Ok(())
}

/// Each of `action_ids` still open and assigned to `user_id`, with its due date, as `db`
/// reads them now.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_open_assigned(
    db: &impl ConnectionTrait,
    user_id: Id,
    action_ids: &[Id],
) -> Result<Vec<(Id, Option<DateTimeWithTimeZone>)>, Error> {
    Ok(actions::Entity::find()
        .select_only()
        .column(actions::Column::Id)
        .column(actions::Column::DueBy)
        .join(JoinType::InnerJoin, actions::Relation::ActionsUsers.def())
        .filter(actions_users::Column::UserId.eq(user_id))
        .filter(actions::Column::Id.is_in(action_ids.iter().copied()))
        .filter(actions::Column::Status.is_in(OPEN))
        .into_tuple()
        .all(db)
        .await?)
}
