//! `SeaORM` Entity for the coaching_session_requests table.
//! One row per request for a new session in a relationship.

use std::fmt;

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::requests::{self, Request, Status};
use crate::{redacted, Id};

/// A session request that was pending when read.
pub type Pending = requests::Pending<Model>;

#[sea_orm::model]
#[derive(Clone, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize, ToSchema)]
#[schema(as = entity::coaching_session_requests::Model)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "coaching_session_requests"
)]
pub struct Model {
    #[serde(skip_deserializing)]
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Id,
    pub coaching_relationship_id: Id,
    /// Who asked for the session.
    pub requester_id: Id,
    /// The start asked for, naive UTC like a session's `date`.
    pub requested_start: DateTime,
    /// The length of the session asked for, in minutes, `1..=480` like a session's.
    pub duration_minutes: i16,
    /// What the requester wrote, at most 500 characters; null when none or blank.
    pub note: Option<String>,
    /// One of `pending`, waiting for the coach to answer; `accepted`, a session was scheduled
    /// at the requested start; `declined`, the coach turned it down; `withdrawn`, the requester
    /// took it back or replaced it with a newer request; or `lapsed`, the coach scheduled
    /// another time instead, or the relationship changed kind.
    pub status: Status,
    /// The session that settled the request: on `accepted`, the one at the requested start; on
    /// `lapsed`, the one the coach scheduled at another time. Null on every other status, and on
    /// an accepted or lapsed request whose session was later deleted.
    pub coaching_session_id: Option<Id>,
    #[serde(skip_serializing)]
    pub answered_by_user_id: Option<Id>,
    #[serde(skip_serializing)]
    pub answered_at: Option<DateTimeWithTimeZone>,
    /// What the coach wrote when declining, at most 500 characters; null when none or blank,
    /// and on every other status.
    pub answer_note: Option<String>,
    /// When the requester saw how their request ended, or when it lapsed if they are never told.
    #[serde(skip_serializing)]
    pub requester_seen_at: Option<DateTimeWithTimeZone>,
    #[serde(skip_deserializing)]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTimeWithTimeZone,
    #[serde(skip_serializing)]
    pub updated_at: DateTimeWithTimeZone,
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
        relation_enum = "Requester",
        from = "requester_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    pub requester: BelongsTo<super::users::Entity>,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "CoachingSessions",
        from = "coaching_session_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "SetNull"
    )]
    pub coaching_session: BelongsTo<Option<super::coaching_sessions::Entity>>,
}

/// Every column field of a request in declaration order, with both notes redacted.
macro_rules! debug_request_fields {
    ($builder:expr, $request:expr) => {
        $builder
            .field("id", &$request.id)
            .field(
                "coaching_relationship_id",
                &$request.coaching_relationship_id,
            )
            .field("requester_id", &$request.requester_id)
            .field("requested_start", &$request.requested_start)
            .field("duration_minutes", &$request.duration_minutes)
            .field("note", &redacted(&$request.note))
            .field("status", &$request.status)
            .field("coaching_session_id", &$request.coaching_session_id)
            .field("answered_by_user_id", &$request.answered_by_user_id)
            .field("answered_at", &$request.answered_at)
            .field("answer_note", &redacted(&$request.answer_note))
            .field("requester_seen_at", &$request.requester_seen_at)
            .field("created_at", &$request.created_at)
            .field("updated_at", &$request.updated_at)
    };
}

impl fmt::Debug for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_request_fields!(f.debug_struct("Model"), self).finish()
    }
}

impl fmt::Debug for ModelEx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_request_fields!(f.debug_struct("ModelEx"), self)
            .field("coaching_relationship", &self.coaching_relationship)
            .field("requester", &self.requester)
            .field("coaching_session", &self.coaching_session)
            .finish()
    }
}

impl Model {
    /// Whether the start this request asks for has passed by `now`, naive UTC like
    /// `requested_start`.
    pub fn requested_time_passed(&self, now: DateTime) -> bool {
        requests::time_passed(self.requested_start, now)
    }
}

impl ActiveModelBehavior for ActiveModel {}

impl Request for Model {
    fn id(&self) -> Id {
        self.id
    }

    fn requester_id(&self) -> Id {
        self.requester_id
    }

    fn status(&self) -> Status {
        self.status
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    fn request(note: Option<&str>, answer_note: Option<&str>) -> Model {
        let now = Utc::now();
        Model {
            id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            requester_id: Id::new_v4(),
            requested_start: now.naive_utc(),
            duration_minutes: 60,
            note: note.map(String::from),
            status: Status::Declined,
            coaching_session_id: None,
            answered_by_user_id: None,
            answered_at: None,
            answer_note: answer_note.map(String::from),
            requester_seen_at: None,
            created_at: now.into(),
            updated_at: now.into(),
        }
    }

    #[test]
    fn debug_redacts_both_notes() {
        let printed = format!(
            "{:?}",
            request(Some("asked privately"), Some("declined privately"))
        );

        assert!(!printed.contains("asked privately"), "{printed}");
        assert!(!printed.contains("declined privately"), "{printed}");
        assert!(printed.contains(r#"note: Some("[redacted]")"#), "{printed}");
        assert!(
            printed.contains(r#"answer_note: Some("[redacted]")"#),
            "{printed}"
        );
    }
}
