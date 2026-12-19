//! The record of which due day each assignee's open action was last reminded for, one row
//! per (action, assignee). See `domain::jobs::action_due_reminder` for when one is owed.

use chrono::{Duration, NaiveDate, NaiveTime, Utc};
use entity::action_due_reminders::{ActiveModel, Column, Entity};
use entity::coaching_relationship_kind::Kind;
use entity::{
    actions, actions_users, coaching_relationships, coaching_sessions, goals, status::Status,
    user_notification_settings, users, Id,
};
use sea_orm::{
    entity::prelude::*,
    sea_query::{Alias, Expr, OnConflict, Order, Query, SelectStatement, WindowStatement},
    ActiveValue::Set,
    Condition, ConnectionTrait, ExprTrait, FromQueryResult, JoinType, QueryOrder, QuerySelect,
    QueryTrait,
};

use crate::error::Error;
use crate::user_role::is_member;

/// How far past `now` a due date can be and still be owed a reminder now; the caller filters
/// precisely. A reminder is owed from the working start (00:00 at the earliest) of the day
/// before the due day, and the due date falls before the due day ends, so it is less than two
/// local days ahead: 48 hours, 49 when a fall-back lengthens one of them, plus an hour's margin.
const HORIZON: Duration = Duration::hours(50);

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
    pub kind: Kind,
    pub organization_id: Id,
    /// The assignee's IANA timezone, as stored.
    pub timezone: String,
    pub working_hours_start: NaiveTime,
    /// The due day this pair was last reminded for, if ever.
    pub sent_for_day: Option<NaiveDate>,
}

/// Where a page of candidates ends, as its last row's `(due_by, action_id, user_id)`: the
/// next page starts after it.
pub type Cursor = (DateTimeWithTimeZone, Id, Id);

/// One page of the open actions due in `(now, now + HORIZON]`, each beside an assignee still
/// in the action's organization who has not turned the email off and has not been reminded at
/// the action's current due date, ordered by due date, action and assignee, starting after
/// `after`, at most `page_size`.
///
/// The window is coarse; whether a reminder is owed at `now` depends on the assignee's zone,
/// working hours and the day last reminded, which the caller decides. A pair reminded once
/// returns again only after its due date moves. Unassigned actions have no row.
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
        .column_as(coaching_relationships::Column::Kind, "kind")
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
        .filter(actions::Column::Status.is_in(Status::ACTIVE))
        .filter(actions::Column::DueBy.gt(now))
        .filter(actions::Column::DueBy.lte(now + HORIZON))
        .filter(reachable())
        .filter(Expr::exists(reminded_at_current_due_date()).not())
        .apply_if(after, |select, after| select.filter(past(after)))
        .order_by_asc(actions::Column::DueBy)
        .order_by_asc(actions_users::Column::ActionId)
        .order_by_asc(actions_users::Column::UserId)
        .limit(page_size)
        .into_model::<Candidate>()
        .all(db)
        .await?)
}

/// Whether the assignee (`actions_users.user_id`) is still in the action's organization
/// (`coaching_relationships.organization_id`) and has not turned the email off.
fn reachable() -> Condition {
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
    Condition::all()
        .add(Expr::exists(opted_out).not())
        .add(is_member(
            Expr::col((actions_users::Entity, actions_users::Column::UserId)),
            Expr::col((
                coaching_relationships::Entity,
                coaching_relationships::Column::OrganizationId,
            )),
        ))
}

/// The day the candidate row's pair was last reminded for.
fn sent_for_day() -> SelectStatement {
    Query::select()
        .column((Entity, Column::SentForDay))
        .from(Entity)
        .cond_where(this_pair())
        .to_owned()
}

/// The candidate row's pair's record, when it holds the action's current due date.
fn reminded_at_current_due_date() -> SelectStatement {
    Query::select()
        .expr(Expr::cust("1"))
        .from(Entity)
        .cond_where(this_pair())
        .and_where(
            Expr::col((Entity, Column::DueBy)).equals((actions::Entity, actions::Column::DueBy)),
        )
        .to_owned()
}

/// The record row of the candidate row's (action, assignee).
fn this_pair() -> Condition {
    Condition::all()
        .add(
            Expr::col((Entity, Column::ActionId))
                .equals((actions_users::Entity, actions_users::Column::ActionId)),
        )
        .add(
            Expr::col((Entity, Column::UserId))
                .equals((actions_users::Entity, actions_users::Column::UserId)),
        )
}

/// Rows ordered after `after` by due date, then action, then assignee.
fn past((due_by, action_id, user_id): Cursor) -> Expr {
    Expr::tuple([
        Expr::col((actions::Entity, actions::Column::DueBy)),
        Expr::col((actions_users::Entity, actions_users::Column::ActionId)),
        Expr::col((actions_users::Entity, actions_users::Column::UserId)),
    ])
    .gt(Expr::tuple([
        due_by.into(),
        action_id.into(),
        user_id.into(),
    ]))
}

/// Records each `(action_id, user_id, day, due_by)` as reminded for `day` at due date
/// `due_by` and returns the actions this call recorded.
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
    reminded: impl IntoIterator<Item = (Id, Id, NaiveDate, DateTimeWithTimeZone)>,
) -> Result<Vec<Id>, Error> {
    let now: DateTimeWithTimeZone = Utc::now().into();
    let rows = reminded
        .into_iter()
        .map(|(action_id, user_id, day, due_by)| ActiveModel {
            id: Set(Id::new_v4()),
            action_id: Set(action_id),
            user_id: Set(user_id),
            sent_for_day: Set(day),
            due_by: Set(due_by),
            created_at: Set(now),
            updated_at: Set(now),
        });
    Ok(Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([Column::ActionId, Column::UserId])
                .update_columns([Column::SentForDay, Column::DueBy, Column::UpdatedAt])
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

/// Stores each `(action_id, user_id, day, due_by)`'s `due_by` as the due date the pair was
/// reminded at, when its record still holds `day`: a move within the reminded day owes
/// nothing, and the pair is then not read again until its due date moves once more. One
/// statement for all of them.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// write fails.
pub async fn restamp(
    db: &impl ConnectionTrait,
    moved: impl IntoIterator<Item = (Id, Id, NaiveDate, DateTimeWithTimeZone)>,
) -> Result<(), Error> {
    let now: DateTimeWithTimeZone = Utc::now().into();
    let rows: Vec<ActiveModel> = moved
        .into_iter()
        .map(|(action_id, user_id, day, due_by)| ActiveModel {
            id: Set(Id::new_v4()),
            action_id: Set(action_id),
            user_id: Set(user_id),
            sent_for_day: Set(day),
            due_by: Set(due_by),
            created_at: Set(now),
            updated_at: Set(now),
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    // Each pair has its record, so this only updates; the guard skips a day that changed.
    Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([Column::ActionId, Column::UserId])
                .update_columns([Column::DueBy, Column::UpdatedAt])
                .action_and_where(Expr::cust(
                    "action_due_reminders.sent_for_day = excluded.sent_for_day",
                ))
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

/// Each of `action_ids` still open and assigned to `user_id`, who is still in its
/// organization with the email on, with its due date, as `db` reads them now.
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
        .join(
            JoinType::InnerJoin,
            actions::Relation::CoachingSessions.def(),
        )
        .join(
            JoinType::InnerJoin,
            coaching_sessions::Relation::CoachingRelationships.def(),
        )
        .filter(actions_users::Column::UserId.eq(user_id))
        .filter(actions::Column::Id.is_in(action_ids.iter().copied()))
        .filter(actions::Column::Status.is_in(Status::ACTIVE))
        .filter(reachable())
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
    pub coaching_relationship_id: Id,
    /// How many of these actions share its status, listed or not.
    pub status_total: i64,
}

/// `user_id`'s actions that are not started, in progress or on hold and were due before
/// their relationship's date in `before`, given as (relationship, date): for each status the
/// `per_status` due first, oldest due first, each beside its status's total.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_earlier_open(
    db: &impl ConnectionTrait,
    user_id: Id,
    before: &[(Id, DateTimeWithTimeZone)],
    per_status: u64,
) -> Result<Vec<Earlier>, Error> {
    let due_before = before
        .iter()
        .fold(Condition::any(), |any, &(relationship_id, date)| {
            any.add(
                Condition::all()
                    .add(coaching_sessions::Column::CoachingRelationshipId.eq(relationship_id))
                    .add(actions::Column::DueBy.lt(date)),
            )
        });
    let by_status = || WindowStatement::partition_by((actions::Entity, actions::Column::Status));
    let ranked = actions::Entity::find()
        .select_only()
        .column_as(actions::Column::Id, "action_id")
        .column(actions::Column::Body)
        .column_as(actions::Column::Status, "status")
        .column(actions::Column::DueBy)
        .column(actions::Column::CoachingSessionId)
        .column(coaching_sessions::Column::CoachingRelationshipId)
        .join(JoinType::InnerJoin, actions::Relation::ActionsUsers.def())
        .join(
            JoinType::InnerJoin,
            actions::Relation::CoachingSessions.def(),
        )
        .filter(actions_users::Column::UserId.eq(user_id))
        .filter(actions::Column::Status.is_not_in(Status::COMPLETED))
        .filter(due_before)
        .into_query()
        .expr_window_as(
            Expr::cust("ROW_NUMBER()"),
            by_status()
                .order_by((actions::Entity, actions::Column::DueBy), Order::Asc)
                .order_by((actions::Entity, actions::Column::Id), Order::Asc)
                .to_owned(),
            "status_rank",
        )
        .expr_window_as(Expr::cust("COUNT(*)"), by_status(), "status_total")
        .to_owned();
    let listed = Query::select()
        .columns(
            [
                "action_id",
                "body",
                "status",
                "due_by",
                "coaching_session_id",
                "coaching_relationship_id",
                "status_total",
            ]
            .map(Alias::new),
        )
        .from_subquery(ranked, "ranked")
        .and_where(Expr::col("status_rank").lte(per_status))
        .order_by("due_by", Order::Asc)
        .order_by("action_id", Order::Asc)
        .to_owned();
    Ok(
        Earlier::find_by_statement(db.get_database_backend().build(&listed))
            .all(db)
            .await?,
    )
}
