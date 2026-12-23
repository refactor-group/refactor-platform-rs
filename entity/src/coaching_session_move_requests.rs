//! `SeaORM` Entity for the coaching_session_move_requests table.
//! One row per request to move a session to a new start time.

use std::fmt;
use std::ops::Deref;

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{redacted, Id};

/// Where a move request stands: `pending`, waiting for the coach to answer; `accepted`, the
/// session was moved to the requested start; `declined`, the coach kept the session where it
/// was; `withdrawn`, the requester took it back or replaced it with a newer request; `lapsed`,
/// it no longer applies because the session was moved elsewhere or its relationship changed
/// kind, so nobody answered it.
#[derive(
    Debug, Clone, Copy, Eq, PartialEq, EnumIter, Deserialize, Serialize, DeriveActiveEnum, ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[sea_orm(rs_type = "String", db_type = "Text")]
#[schema(as = entity::coaching_session_move_requests::Status)]
pub enum Status {
    /// Waiting for an answer.
    #[sea_orm(string_value = "pending")]
    Pending,
    /// The session was moved to the requested start.
    #[sea_orm(string_value = "accepted")]
    Accepted,
    /// The session stays where it was.
    #[sea_orm(string_value = "declined")]
    Declined,
    /// The requester took the request back.
    #[sea_orm(string_value = "withdrawn")]
    Withdrawn,
    /// The request no longer applies, so nobody answered it. Its requester is told only when the
    /// coach moved a session that hadn't started; see [`Model::tells_requester`].
    #[sea_orm(string_value = "lapsed")]
    Lapsed,
}

impl Status {
    /// The endings a requester may be told of until they mark them seen; see
    /// [`Model::tells_requester`].
    pub const TOLD_TO_REQUESTER: [Self; 3] = [Self::Accepted, Self::Declined, Self::Lapsed];
}

/// A request that was pending when read. Only [`Pending::verify`] makes one; the writes that
/// end a request take one by value, so each check ends at most one request.
#[derive(Debug)]
pub struct Pending(Model);

impl Pending {
    /// `request` as pending, or the status it ended with.
    pub fn verify(request: Model) -> Result<Self, Status> {
        match request.status {
            Status::Pending => Ok(Self(request)),
            ended => Err(ended),
        }
    }
}

impl Deref for Pending {
    type Target = Model;

    fn deref(&self) -> &Model {
        &self.0
    }
}

#[sea_orm::model]
#[derive(Clone, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize, ToSchema)]
#[schema(as = entity::coaching_session_move_requests::Model)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "coaching_session_move_requests"
)]
pub struct Model {
    #[serde(skip_deserializing)]
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Id,
    pub coaching_session_id: Id,
    /// Who asked for the move.
    pub requester_id: Id,
    /// The start asked for, naive UTC like the session's own `date`.
    pub requested_start: DateTime,
    /// The session's start when the request was made, naive UTC.
    #[serde(skip_serializing)]
    pub session_start_at_request: DateTime,
    /// What the requester wrote, at most 500 characters; null when none or blank.
    pub note: Option<String>,
    /// One of `pending`, `accepted`, `declined`, `withdrawn` or `lapsed`.
    pub status: Status,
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
    /// When the coach was emailed about the request, when the column's migration found the
    /// request already existing, or when its email could never be built. Null while the coach
    /// is owed the email, and when it is no longer owed for another reason (the session
    /// started, the requested start passed, a participant left), so a returning participant is
    /// still emailed.
    #[serde(skip)]
    pub coach_notified_at: Option<DateTimeWithTimeZone>,
    #[serde(skip_deserializing)]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTimeWithTimeZone,
    #[serde(skip_serializing)]
    pub updated_at: DateTimeWithTimeZone,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "CoachingSessions",
        from = "coaching_session_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    pub coaching_session: BelongsTo<super::coaching_sessions::Entity>,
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
}

/// Every column field of a request in declaration order, with both notes redacted.
macro_rules! debug_request_fields {
    ($builder:expr, $request:expr) => {
        $builder
            .field("id", &$request.id)
            .field("coaching_session_id", &$request.coaching_session_id)
            .field("requester_id", &$request.requester_id)
            .field("requested_start", &$request.requested_start)
            .field(
                "session_start_at_request",
                &$request.session_start_at_request,
            )
            .field("note", &redacted(&$request.note))
            .field("status", &$request.status)
            .field("answered_by_user_id", &$request.answered_by_user_id)
            .field("answered_at", &$request.answered_at)
            .field("answer_note", &redacted(&$request.answer_note))
            .field("requester_seen_at", &$request.requester_seen_at)
            .field("coach_notified_at", &$request.coach_notified_at)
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
            .field("coaching_session", &self.coaching_session)
            .field("requester", &self.requester)
            .finish()
    }
}

impl Model {
    /// Whether the start this request asks for has passed by `now`, naive UTC like
    /// `requested_start`.
    pub fn requested_time_passed(&self, now: DateTime) -> bool {
        self.requested_start <= now
    }

    /// Whether the requester should still be told how this request on `session` ended, until
    /// they mark it seen: always when it was answered; when it lapsed, only because the coach
    /// moved a session that hadn't started, and not once the move is undone. A kind switch's
    /// lapse is never told.
    pub fn tells_requester(&self, session: &super::coaching_sessions::Model) -> bool {
        let lapsed_but_unmoved =
            self.status == Status::Lapsed && session.date == self.session_start_at_request;
        Status::TOLD_TO_REQUESTER.contains(&self.status)
            && !lapsed_but_unmoved
            && self.requester_seen_at.is_none()
    }
}

impl ActiveModelBehavior for ActiveModel {}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use sea_orm::Iterable;

    use super::*;

    fn request(note: Option<&str>, answer_note: Option<&str>) -> Model {
        let now = Utc::now();
        Model {
            id: Id::new_v4(),
            coaching_session_id: Id::new_v4(),
            requester_id: Id::new_v4(),
            requested_start: now.naive_utc(),
            session_start_at_request: now.naive_utc(),
            note: note.map(String::from),
            status: Status::Declined,
            answered_by_user_id: None,
            answered_at: None,
            answer_note: answer_note.map(String::from),
            requester_seen_at: None,
            coach_notified_at: None,
            created_at: now.into(),
            updated_at: now.into(),
        }
    }

    #[test]
    fn only_a_pending_request_verifies_as_pending() {
        for status in Status::iter() {
            let request = Model {
                status,
                ..request(None, None)
            };
            let verified = Pending::verify(request).map(|request| request.status);
            let expected = match status {
                Status::Pending => Ok(Status::Pending),
                ended => Err(ended),
            };
            assert_eq!(verified, expected, "{status:?}");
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

    #[test]
    fn debug_prints_absent_notes_as_none() {
        let printed = format!("{:?}", request(None, None));

        assert!(printed.contains(" note: None"), "{printed}");
        assert!(printed.contains(" answer_note: None"), "{printed}");
    }
}
