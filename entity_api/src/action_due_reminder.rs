//! The record of which due day each assignee's open action was last reminded for, one row
//! per (action, assignee). See `domain::jobs::action_due_reminder` for when one is owed.

use chrono::{Duration, NaiveDate, NaiveTime, Utc};
use entity::action_due_reminders::{ActiveModel, Column, Entity};
use entity::{
    actions, actions_users, coaching_relationships, coaching_sessions, goals, status::Status,
    user_notification_settings, users, Id,
};
use sea_orm::{
    entity::prelude::*,
    sea_query::{Expr, OnConflict, Query, SelectStatement},
    ActiveValue::Set,
    Condition, ConnectionTrait, ExprTrait, FromQueryResult, JoinType, PaginatorTrait, QueryOrder,
    QuerySelect, QueryTrait,
};

use crate::error::Error;
use crate::user_role::is_member;

/// How far past `now` a due date can be and still be owed a reminder now: the reminder goes
/// out the day before, so nothing due more than two days out can be due yet.
const HORIZON: Duration = Duration::hours(48);

/// The statuses a reminder is owed for.
const OPEN: [Status; 2] = [Status::NotStarted, Status::InProgress];

/// The statuses an earlier action is still listed in.
const STILL_OPEN: [Status; 3] = [Status::NotStarted, Status::InProgress, Status::OnHold];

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
    pub coaching_relationship_id: Id,
    pub coach_id: Id,
    pub coachee_id: Id,
    pub organization_id: Id,
    /// The assignee's IANA timezone, as stored.
    pub timezone: String,
    pub working_hours_start: NaiveTime,
    /// The due day this pair was last reminded for, if ever.
    pub sent_for_day: Option<NaiveDate>,
}

/// Where a page of candidates ends: the next page starts after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub due_by: DateTimeWithTimeZone,
    pub action_id: Id,
    pub user_id: Id,
}

impl From<&Candidate> for Cursor {
    fn from(candidate: &Candidate) -> Self {
        Self {
            due_by: candidate.due_by,
            action_id: candidate.action_id,
            user_id: candidate.user_id,
        }
    }
}

/// One page of the open actions due in `(now, now + 48h]`, each beside an assignee still in
/// the action's organization who has not turned the email off, ordered by due date, action
/// and assignee, starting after `after`, at most `page_size`.
///
/// The window is coarse; whether a reminder is owed at `now` depends on the assignee's zone,
/// working hours and the day last reminded, which the caller decides. Unassigned actions have
/// no row.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_candidates(
    db: &impl ConnectionTrait,
    now: DateTimeWithTimeZone,
    after: Option<Cursor>,
    page_size: u64,
) -> Result<Vec<Candidate>, Error> {
    // A user with no settings row has the email on, so only an explicit `false` excludes.
    let opted_out = Query::select()
        .expr(Expr::cust("1"))
        .from(user_notification_settings::Entity)
        .and_where(
            Expr::col((
                user_notification_settings::Entity,
                user_notification_settings::Column::UserId,
            ))
            .equals((actions_users::Entity, actions_users::Column::UserId)),
        )
        .and_where(
            Expr::col((
                user_notification_settings::Entity,
                user_notification_settings::Column::ActionDueReminderEmailEnabled,
            ))
            .eq(false),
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
        .column_as(
            coaching_sessions::Column::CoachingRelationshipId,
            "coaching_relationship_id",
        )
        .column_as(coaching_relationships::Column::CoachId, "coach_id")
        .column_as(coaching_relationships::Column::CoacheeId, "coachee_id")
        .column_as(
            coaching_relationships::Column::OrganizationId,
            "organization_id",
        )
        .column_as(users::Column::Timezone, "timezone")
        .column_as(users::Column::WorkingHoursStart, "working_hours_start")
        .expr_as(
            Expr::SubQuery(None, Box::new(sent_for_day().into())),
            "sent_for_day",
        )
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
        .filter(Expr::exists(opted_out).not())
        .filter(is_member(
            Expr::col((actions_users::Entity, actions_users::Column::UserId)),
            Expr::col((
                coaching_relationships::Entity,
                coaching_relationships::Column::OrganizationId,
            )),
        ))
        .apply_if(after, |select, after| select.filter(past(after)))
        .order_by_asc(actions::Column::DueBy)
        .order_by_asc(actions_users::Column::ActionId)
        .order_by_asc(actions_users::Column::UserId)
        .limit(page_size)
        .into_model::<Candidate>()
        .all(db)
        .await?)
}

/// The day the candidate row's pair was last reminded for.
fn sent_for_day() -> SelectStatement {
    Query::select()
        .column((Entity, Column::SentForDay))
        .from(Entity)
        .and_where(
            Expr::col((Entity, Column::ActionId))
                .equals((actions_users::Entity, actions_users::Column::ActionId)),
        )
        .and_where(
            Expr::col((Entity, Column::UserId))
                .equals((actions_users::Entity, actions_users::Column::UserId)),
        )
        .to_owned()
}

/// Rows ordered after `after` by due date, then action, then assignee.
fn past(after: Cursor) -> Condition {
    let action = actions_users::Column::ActionId;
    let user = actions_users::Column::UserId;
    Condition::any()
        .add(actions::Column::DueBy.gt(after.due_by))
        .add(
            Condition::all()
                .add(actions::Column::DueBy.eq(after.due_by))
                .add(
                    Condition::any().add(action.gt(after.action_id)).add(
                        Condition::all()
                            .add(action.eq(after.action_id))
                            .add(user.gt(after.user_id)),
                    ),
                ),
        )
}

/// Records each `(action_id, user_id, day)` as reminded for `day` and returns the actions
/// this call recorded.
///
/// Run in the transaction that writes the email, so the record and the email commit or roll
/// back together. The unique index makes a concurrent writer of the same pair wait for this
/// one, and the `WHERE` on the `DO UPDATE` then leaves out a pair already recorded for its
/// day, so only one of them returns it and writes its email.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// write fails.
pub async fn record(
    db: &impl ConnectionTrait,
    reminded: impl IntoIterator<Item = (Id, Id, NaiveDate)>,
) -> Result<Vec<Id>, Error> {
    let now: DateTimeWithTimeZone = Utc::now().into();
    let rows = reminded
        .into_iter()
        .map(|(action_id, user_id, day)| ActiveModel {
            id: Set(Id::new_v4()),
            action_id: Set(action_id),
            user_id: Set(user_id),
            sent_for_day: Set(day),
            created_at: Set(now),
            updated_at: Set(now),
        });
    Ok(Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([Column::ActionId, Column::UserId])
                .update_columns([Column::SentForDay, Column::UpdatedAt])
                .action_and_where(Expr::cust(
                    "action_due_reminders.sent_for_day <> excluded.sent_for_day",
                ))
                .to_owned(),
        )
        .exec_with_returning(db)
        .await?
        .into_iter()
        .map(|row| row.action_id)
        .collect())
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

/// One of an assignee's actions still open from before their relationship's last session.
#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct Earlier {
    pub action_id: Id,
    pub body: Option<String>,
    pub status: Status,
    pub due_by: DateTimeWithTimeZone,
    pub coaching_session_id: Id,
}

/// `user_id`'s actions in relationship `coaching_relationship_id` that are not started, in
/// progress or on hold and were due before `before`, oldest due first, at most `limit`, beside
/// how many there are in all.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when a
/// query fails.
pub async fn find_earlier_open(
    db: &impl ConnectionTrait,
    user_id: Id,
    coaching_relationship_id: Id,
    before: DateTimeWithTimeZone,
    limit: u64,
) -> Result<(Vec<Earlier>, u64), Error> {
    let earlier = actions::Entity::find()
        .join(JoinType::InnerJoin, actions::Relation::ActionsUsers.def())
        .join(
            JoinType::InnerJoin,
            actions::Relation::CoachingSessions.def(),
        )
        .filter(actions_users::Column::UserId.eq(user_id))
        .filter(coaching_sessions::Column::CoachingRelationshipId.eq(coaching_relationship_id))
        .filter(actions::Column::Status.is_in(STILL_OPEN))
        .filter(actions::Column::DueBy.lt(before));
    let total = earlier.clone().count(db).await?;
    let listed = earlier
        .select_only()
        .column_as(actions::Column::Id, "action_id")
        .column(actions::Column::Body)
        .column(actions::Column::Status)
        .column(actions::Column::DueBy)
        .column(actions::Column::CoachingSessionId)
        .order_by_asc(actions::Column::DueBy)
        .limit(limit)
        .into_model::<Earlier>()
        .all(db)
        .await?;
    Ok((listed, total))
}
