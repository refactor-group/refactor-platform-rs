//! `SeaORM` Entity for the coaching_session_cancellations table.
//! One row per cancel of an upcoming session or series: a notice for the other participant,
//! shown until they mark it seen. Not the tombstone behind a deleted session's 410, which is
//! [`super::cancelled_coaching_sessions`]: one per session id, kept, and seen by nobody.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{coaching_relationships, Id};

/// What a notice says was cancelled. Not stored: [`Model::reason`] derives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = domain::coaching_session_cancellations::Reason)]
pub enum Reason {
    /// One session, which may belong to a series.
    Cancelled,
    /// The whole series.
    SeriesCancelled,
}

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "coaching_session_cancellations"
)]
pub struct Model {
    #[serde(skip_deserializing)]
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Id,
    pub coaching_relationship_id: Id,
    pub cancelled_by_user_id: Id,
    /// The cancelled session; null for a series cancel.
    pub coaching_session_id: Option<Id>,
    /// The session's series, or the cancelled series; null for a one-off.
    pub coaching_session_series_id: Option<Id>,
    /// Naive UTC, on the minute: the session's start, or for a series the earliest session the
    /// cancel removed.
    pub session_start: DateTime,
    pub cancelled_at: DateTimeWithTimeZone,
    /// When the other participant marked it seen.
    #[serde(skip_serializing)]
    pub seen_at: Option<DateTimeWithTimeZone>,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "CoachingRelationships",
        from = "coaching_relationship_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    pub coaching_relationship: BelongsTo<super::coaching_relationships::Entity>,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "CancelledBy",
        from = "cancelled_by_user_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    pub cancelled_by: BelongsTo<super::users::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}

impl Model {
    /// A series cancel when the notice names no session, otherwise a one-session cancel.
    pub fn reason(&self) -> Reason {
        self.coaching_session_id
            .map_or(Reason::SeriesCancelled, |_| Reason::Cancelled)
    }

    /// Whether this notice is addressed to `user_id` in `relationship`, as [`addressee`]
    /// decides. Membership is the caller's check.
    pub fn is_for(&self, user_id: Id, relationship: &coaching_relationships::Model) -> bool {
        addressee(
            relationship,
            self.coaching_relationship_id,
            self.cancelled_by_user_id,
        ) == Some(user_id)
    }
}

/// Who a cancel by `cancelled_by` in relationship `coaching_relationship_id` is for: the
/// participant of `relationship` who did not cancel. `None` when `relationship` is another, or
/// nobody but the canceller is in it.
pub fn addressee(
    relationship: &coaching_relationships::Model,
    coaching_relationship_id: Id,
    cancelled_by: Id,
) -> Option<Id> {
    (relationship.id == coaching_relationship_id)
        .then(|| relationship.other_participant(cancelled_by))
        .flatten()
        .filter(|&id| id != cancelled_by)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::coaching_relationship_kind::Kind;

    fn relationship(coach_id: Id, coachee_id: Id) -> coaching_relationships::Model {
        coaching_relationships::relationship_of(Kind::Coaching, coach_id, coachee_id)
    }

    fn notice(
        relationship: &coaching_relationships::Model,
        cancelled_by_user_id: Id,
        coaching_session_id: Option<Id>,
        coaching_session_series_id: Option<Id>,
    ) -> Model {
        let now = Utc::now();
        Model {
            id: Id::new_v4(),
            coaching_relationship_id: relationship.id,
            cancelled_by_user_id,
            coaching_session_id,
            coaching_session_series_id,
            session_start: now.naive_utc(),
            cancelled_at: now.into(),
            seen_at: None,
        }
    }

    #[test]
    fn a_notice_naming_no_session_is_a_series_cancel() {
        let r = relationship(Id::new_v4(), Id::new_v4());

        let series = notice(&r, r.coach_id, None, Some(Id::new_v4()));

        assert_eq!(series.reason(), Reason::SeriesCancelled);
    }

    #[test]
    fn a_notice_naming_a_session_is_a_cancel_even_in_a_series() {
        let r = relationship(Id::new_v4(), Id::new_v4());

        let one_off = notice(&r, r.coach_id, Some(Id::new_v4()), None);
        let in_series = notice(&r, r.coach_id, Some(Id::new_v4()), Some(Id::new_v4()));

        assert_eq!(one_off.reason(), Reason::Cancelled);
        assert_eq!(in_series.reason(), Reason::Cancelled);
    }

    #[test]
    fn a_notice_is_for_the_other_participant_only() {
        let r = relationship(Id::new_v4(), Id::new_v4());
        let cancelled_by_coach = notice(&r, r.coach_id, Some(Id::new_v4()), None);

        assert!(cancelled_by_coach.is_for(r.coachee_id, &r));
        assert!(!cancelled_by_coach.is_for(r.coach_id, &r));
        assert!(!cancelled_by_coach.is_for(Id::new_v4(), &r));
    }

    #[test]
    fn a_cancel_in_a_self_pair_is_for_nobody() {
        let user = Id::new_v4();
        let r = relationship(user, user);

        assert_eq!(addressee(&r, r.id, user), None);
    }

    #[test]
    fn a_notice_is_for_nobody_in_another_relationship() {
        let r = relationship(Id::new_v4(), Id::new_v4());
        let other = relationship(r.coach_id, r.coachee_id);
        let cancelled_by_coach = notice(&r, r.coach_id, Some(Id::new_v4()), None);

        assert!(!cancelled_by_coach.is_for(r.coachee_id, &other));
    }
}
