//! Notices of cancelled upcoming sessions and series, one per cancel, shown to the other
//! participant until they mark it seen. Written by the session and series deletes in their
//! transaction. Not the tombstone behind a deleted session's 410, which is
//! [`crate::cancelled_coaching_session`].

use chrono::{NaiveDateTime, Utc};
use sea_orm::{
    entity::prelude::*, sea_query::Expr, ActiveValue::Set, Condition, ConnectionTrait, ExprTrait,
    Order, QueryOrder,
};
use serde::Serialize;
use utoipa::ToSchema;

use crate::coaching_relationship::{
    accessible_to_within, organization_archived, with_relationship,
};
use crate::coaching_relationships::{self, Visibility};
use crate::coaching_session_cancellations::{addressee, ActiveModel, Column, Entity};
use crate::coaching_sessions::{self, still_ahead};
use crate::error::Error;
use crate::Id;

pub use crate::coaching_session_cancellations::{Model, Reason};

/// A cancellation notice as its reader sees it, with its relationship's organization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::coaching_session_cancellation::Cancellation)]
pub struct Cancellation {
    pub id: Id,
    pub coaching_relationship_id: Id,
    /// The relationship's organization.
    pub organization_id: Id,
    /// The participant who cancelled; never the reader.
    pub cancelled_by_user_id: Id,
    /// `cancelled`, one session (it may belong to a series); `series_cancelled`, the whole
    /// series. Never any other value.
    pub reason: Reason,
    /// The cancelled session, which now answers 410; null on `series_cancelled`.
    pub coaching_session_id: Option<Id>,
    /// The session's series, or the cancelled series; null for a one-off.
    pub coaching_session_series_id: Option<Id>,
    /// Naive UTC on the minute, like a session's `date`; on `series_cancelled`, the earliest
    /// session the cancel removed.
    pub session_start: NaiveDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub cancelled_at: DateTimeWithTimeZone,
}

impl Cancellation {
    /// `cancellation` as its reader sees it, in a relationship of `organization_id`.
    pub fn new(cancellation: &Model, organization_id: Id) -> Self {
        Self {
            id: cancellation.id,
            coaching_relationship_id: cancellation.coaching_relationship_id,
            organization_id,
            cancelled_by_user_id: cancellation.cancelled_by_user_id,
            reason: cancellation.reason(),
            coaching_session_id: cancellation.coaching_session_id,
            coaching_session_series_id: cancellation.coaching_session_series_id,
            session_start: cancellation.session_start,
            cancelled_at: cancellation.cancelled_at,
        }
    }
}

/// A cancellation not yet recorded. Built only by [`Draft::session`] or [`Draft::series`], so
/// it always names a session or a series.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    coaching_relationship_id: Id,
    cancelled_by_user_id: Id,
    coaching_session_id: Option<Id>,
    coaching_session_series_id: Option<Id>,
    session_start: NaiveDateTime,
}

impl Draft {
    /// `cancelled_by`'s cancel of `removed`, one session, with its series if it has one.
    pub fn session(removed: &coaching_sessions::Model, cancelled_by: Id) -> Self {
        Self {
            coaching_relationship_id: removed.coaching_relationship_id,
            cancelled_by_user_id: cancelled_by,
            coaching_session_id: Some(removed.id),
            coaching_session_series_id: removed.coaching_session_series_id,
            session_start: removed.date,
        }
    }

    /// `cancelled_by`'s cancel of series `series_id`, starting at `earliest`, the earliest
    /// session it removed.
    pub fn series(series_id: Id, earliest: &coaching_sessions::Model, cancelled_by: Id) -> Self {
        Self {
            coaching_session_id: None,
            coaching_session_series_id: Some(series_id),
            ..Self::session(earliest, cancelled_by)
        }
    }

    /// Who this cancellation is for in `relationship`, as [`addressee`] decides.
    pub fn addressee(&self, relationship: &coaching_relationships::Model) -> Option<Id> {
        addressee(
            relationship,
            self.coaching_relationship_id,
            self.cancelled_by_user_id,
        )
    }
}

impl From<Draft> for ActiveModel {
    fn from(draft: Draft) -> Self {
        Self {
            id: Set(Id::new_v4()),
            coaching_relationship_id: Set(draft.coaching_relationship_id),
            cancelled_by_user_id: Set(draft.cancelled_by_user_id),
            coaching_session_id: Set(draft.coaching_session_id),
            coaching_session_series_id: Set(draft.coaching_session_series_id),
            session_start: Set(draft.session_start),
            cancelled_at: Set(Utc::now().into()),
            seen_at: Set(None),
        }
    }
}

/// Records `draft`, cancelled now and unseen.
pub async fn record(db: &impl ConnectionTrait, draft: Draft) -> Result<(), Error> {
    Entity::insert(ActiveModel::from(draft))
        .exec_without_returning(db)
        .await?;
    Ok(())
}

/// The cancellation `id`.
///
/// # Errors
///
/// `RecordNotFound` when there is none.
pub async fn find_by_id(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    crate::query::find_by_id::<Entity>(db, id).await
}

/// The cancellations `viewer` is shown at `now`, oldest first, in one query: those addressed
/// to them whose session is still ahead, in relationships they may read whose organization is
/// not archived. `organization_id` narrows to one organization.
pub async fn find_shown_to(
    db: &impl ConnectionTrait,
    viewer: &Visibility,
    organization_id: Option<Id>,
    now: NaiveDateTime,
) -> Result<Vec<Cancellation>, Error> {
    Ok(with_relationship::<Entity>()
        .filter(accessible_to_within(viewer, organization_id))
        .filter(organization_archived().not())
        .filter(addressed_to(viewer.user_id))
        .filter(still_ahead(Column::SessionStart, now))
        .order_by(Column::CancelledAt, Order::Asc)
        .order_by(Column::Id, Order::Asc)
        .all(db)
        .await?
        .into_iter()
        .filter_map(view)
        .collect())
}

/// A cancellation read with its relationship, as its reader sees it.
fn view(
    (cancellation, relationship): (Model, Option<coaching_relationships::Model>),
) -> Option<Cancellation> {
    relationship.map(|r| Cancellation::new(&cancellation, r.organization_id))
}

/// Records that `user_id` saw cancellation `id`. Keeps the first time seen; changes nothing
/// when `user_id` is the canceller.
pub async fn mark_seen(db: &impl ConnectionTrait, id: Id, user_id: Id) -> Result<(), Error> {
    Entity::update_many()
        .col_expr(Column::SeenAt, Expr::value(Utc::now().fixed_offset()))
        .filter(Column::Id.eq(id))
        .filter(addressed_to(user_id))
        .exec(db)
        .await?;
    Ok(())
}

/// Cancellations still owed to `user_id`: not yet marked seen, and cancelled by someone else.
/// The query form of [`Model::is_for`]'s "not the canceller", plus unseen.
fn addressed_to(user_id: Id) -> Condition {
    Condition::all()
        .add(Column::SeenAt.is_null())
        .add(Column::CancelledByUserId.ne(user_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(series_id: Option<Id>) -> coaching_sessions::Model {
        coaching_sessions::Model {
            id: Id::new_v4(),
            coaching_session_series_id: series_id,
            ..coaching_sessions::Model::draft(Id::new_v4(), Utc::now().naive_utc(), 60)
        }
    }

    #[test]
    fn a_session_draft_names_the_session_and_its_series_at_its_start() {
        let series_id = Id::new_v4();
        let removed = session(Some(series_id));
        let by = Id::new_v4();

        assert_eq!(
            Draft::session(&removed, by),
            Draft {
                coaching_relationship_id: removed.coaching_relationship_id,
                cancelled_by_user_id: by,
                coaching_session_id: Some(removed.id),
                coaching_session_series_id: Some(series_id),
                session_start: removed.date,
            }
        );
    }

    #[test]
    fn a_series_draft_names_the_series_and_no_session_at_the_earliest_start() {
        let series_id = Id::new_v4();
        let earliest = session(Some(series_id));
        let by = Id::new_v4();

        assert_eq!(
            Draft::series(series_id, &earliest, by),
            Draft {
                coaching_relationship_id: earliest.coaching_relationship_id,
                cancelled_by_user_id: by,
                coaching_session_id: None,
                coaching_session_series_id: Some(series_id),
                session_start: earliest.date,
            }
        );
    }
}
