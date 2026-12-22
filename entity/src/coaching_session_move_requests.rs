//! `SeaORM` Entity for the coaching_session_move_requests table.
//! One row per request to move a session to a new start time.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::Id;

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
    /// The request no longer applies, so nobody answered it. Its requester sees it once when the
    /// session moved elsewhere.
    #[sea_orm(string_value = "lapsed")]
    Lapsed,
}

impl Status {
    /// The endings a requester may be told of until they mark them seen; see
    /// [`Model::tells_requester`].
    pub const TOLD_TO_REQUESTER: [Self; 3] = [Self::Accepted, Self::Declined, Self::Lapsed];
}

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize, ToSchema)]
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
    /// When the requester saw how their request ended.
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

impl Model {
    /// Whether the requester should still be told how this request on `session` ended: it was
    /// answered, or it lapsed and `session` no longer starts when they asked, and they have not
    /// marked it seen.
    pub fn tells_requester(&self, session: &super::coaching_sessions::Model) -> bool {
        let lapsed_but_unmoved =
            self.status == Status::Lapsed && session.date == self.session_start_at_request;
        Status::TOLD_TO_REQUESTER.contains(&self.status)
            && !lapsed_but_unmoved
            && self.requester_seen_at.is_none()
    }
}

impl ActiveModelBehavior for ActiveModel {}
