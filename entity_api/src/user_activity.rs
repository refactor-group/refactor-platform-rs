//! When each user was last seen and last logged in, written in batches and read per organization.

use std::collections::{HashMap, HashSet};

use entity::user_activity::{ActiveModel, Column, Entity};
use futures::{StreamExt, TryStreamExt};
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::sea_query::{Alias, Expr, Func, OnConflict};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, JoinType,
    QueryFilter, QueryOrder, QuerySelect,
};
use serde::Serialize;
use utoipa::ToSchema;

use crate::error::Error;
use crate::user_role;
use crate::{user_roles, users, Id};

/// Most rows one upsert writes, keeping each statement well under the bind-parameter limit.
const CHUNK_SIZE: usize = 500;

/// One user's activity since the last write: when they were last seen, and when they last
/// logged in if they did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    pub user_id: Id,
    pub active_at: DateTimeWithTimeZone,
    pub logged_in_at: Option<DateTimeWithTimeZone>,
}

impl Activity {
    /// The user made a request at `at`.
    pub fn seen(user_id: Id, at: DateTimeWithTimeZone) -> Activity {
        Activity {
            user_id,
            active_at: at,
            logged_in_at: None,
        }
    }

    /// The user logged in at `at`, which also counts as activity.
    pub fn logged_in(user_id: Id, at: DateTimeWithTimeZone) -> Activity {
        Activity {
            logged_in_at: Some(at),
            ..Activity::seen(user_id, at)
        }
    }

    /// Combines two activities of one user: the later activity and the later login, keeping
    /// a login either one carries.
    pub fn merge(self, other: Activity) -> Activity {
        Activity {
            user_id: self.user_id,
            active_at: Ord::max(self.active_at, other.active_at),
            logged_in_at: Ord::max(self.logged_in_at, other.logged_in_at),
        }
    }
}

/// Adds `activity` to its user's entry, merging with what is already there.
pub fn merge_into(pending: &mut HashMap<Id, Activity>, activity: Activity) {
    pending
        .entry(activity.user_id)
        .and_modify(|kept| *kept = kept.merge(activity))
        .or_insert(activity);
}

impl From<&Activity> for ActiveModel {
    fn from(activity: &Activity) -> Self {
        Self {
            user_id: Set(activity.user_id),
            last_login_at: Set(activity.logged_in_at),
            last_active_at: Set(activity.active_at),
            created_at: Set(activity.active_at),
            updated_at: Set(activity.active_at),
        }
    }
}

/// One organization member's recorded activity; both `None` when none was ever recorded.
#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult, Serialize, ToSchema)]
#[schema(as = domain::user_activity::MemberActivity)]
pub struct MemberActivity {
    /// The member.
    pub user_id: Id,
    /// Their last password login; null when they have not logged in since recording began.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_login_at: Option<DateTimeWithTimeZone>,
    /// Their last signed-in request; null when they have never been seen.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_active_at: Option<DateTimeWithTimeZone>,
}

/// One participant's last activity, as the other participant of a relationship sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::user_activity::ParticipantActivity)]
pub struct ParticipantActivity {
    /// The other participant, or the caller themself in a self-coaching relationship.
    pub user_id: Id,
    /// Their last signed-in request anywhere on the platform; null when they have never been
    /// seen or are no longer a member of the relationship's organization.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_active_at: Option<DateTimeWithTimeZone>,
}

/// Writes each activity to its user's row and returns how many rows were written.
///
/// Creates the row on a user's first activity. On an existing row, `last_active_at` and
/// `last_login_at` each keep the later of the stored and incoming time, so activities may
/// arrive in any order; an incoming activity with no login leaves the stored login as is.
/// Activities of users that no longer exist are dropped and not counted; every other one is
/// written. Several activities of one user are merged into one first, and count once.
/// An empty batch sends no statement.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when a
/// query fails.
pub async fn record(db: &impl ConnectionTrait, activities: &[Activity]) -> Result<u64, Error> {
    // One upsert cannot touch a row twice, so each user appears once.
    let merged = merge_by_user(activities);
    // Chunks commit apart: each upsert is idempotent and never moves a time back.
    futures::stream::iter(merged.chunks(CHUNK_SIZE))
        .then(|chunk| record_chunk(db, chunk))
        .try_fold(0, |kept, written| async move { Ok(kept + written) })
        .await
}

/// One activity per user, each the merge of all of that user's activities.
fn merge_by_user(activities: &[Activity]) -> Vec<Activity> {
    activities
        .iter()
        .fold(HashMap::<Id, Activity>::new(), |mut by_user, &activity| {
            merge_into(&mut by_user, activity);
            by_user
        })
        .into_values()
        .collect()
}

/// Upserts the chunk's activities whose user exists and returns how many that was.
async fn record_chunk(db: &impl ConnectionTrait, chunk: &[Activity]) -> Result<u64, Error> {
    let known: HashSet<Id> = users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(users::Column::Id.is_in(chunk.iter().map(|activity| activity.user_id)))
        .into_tuple::<Id>()
        .all(db)
        .await?
        .into_iter()
        .collect();
    let rows: Vec<ActiveModel> = chunk
        .iter()
        .filter(|activity| known.contains(&activity.user_id))
        .map(ActiveModel::from)
        .collect();
    let kept = rows.len() as u64;

    Entity::insert_many(rows)
        .on_conflict(later_times_win())
        .exec_without_returning(db)
        .await?;
    Ok(kept)
}

/// On an existing row, keeps the later of the stored and incoming value of each time.
/// A missing login is ignored, so a login is never replaced by none.
fn later_times_win() -> OnConflict {
    let excluded = |column: Column| Expr::col((Alias::new("excluded"), column));
    let stored = |column: Column| Expr::col((Entity, column));
    // GREATEST on Postgres, MAX on SQLite.
    let later = |a: Expr, b: Expr| Func::greatest([a, b]);
    let later_of = |column: Column| later(excluded(column), stored(column));
    let login = Column::LastLoginAt;
    OnConflict::column(Column::UserId)
        .value(Column::LastActiveAt, later_of(Column::LastActiveAt))
        .value(Column::UpdatedAt, later_of(Column::UpdatedAt))
        // SQLite's MAX is NULL when either side is, so a missing login takes the other's.
        .value(
            login,
            later(
                Func::coalesce([excluded(login), stored(login)]).into(),
                Func::coalesce([stored(login), excluded(login)]).into(),
            ),
        )
        .to_owned()
}

/// Every member of the organization once, by user id, with their recorded activity.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_by_organization(
    db: &impl ConnectionTrait,
    organization_id: Id,
) -> Result<Vec<MemberActivity>, Error> {
    Ok(user_roles::Entity::find()
        .select_only()
        .distinct()
        .column(user_roles::Column::UserId)
        .column(Column::LastLoginAt)
        .column(Column::LastActiveAt)
        .join(
            JoinType::LeftJoin,
            user_roles::Entity::belongs_to(Entity)
                .from(user_roles::Column::UserId)
                .to(Column::UserId)
                .into(),
        )
        .filter(user_roles::Column::OrganizationId.eq(organization_id))
        .order_by_asc(user_roles::Column::UserId)
        .into_model::<MemberActivity>()
        .all(db)
        .await?)
}

/// `user_id`'s last activity; `None` for `last_active_at` when they were never seen or are
/// not a member of `organization_id`.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_by_member(
    db: &impl ConnectionTrait,
    user_id: Id,
    organization_id: Id,
) -> Result<ParticipantActivity, Error> {
    let last_active_at = Entity::find_by_id(user_id)
        .select_only()
        .column(Column::LastActiveAt)
        .filter(user_role::is_member(
            Expr::col(Column::UserId.as_column_ref()),
            Expr::val(organization_id),
        ))
        .into_tuple::<DateTimeWithTimeZone>()
        .one(db)
        .await?;
    Ok(ParticipantActivity {
        user_id,
        last_active_at,
    })
}
