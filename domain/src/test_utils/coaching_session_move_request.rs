//! Move request rows for tests that build one without a database.

use chrono::{NaiveDateTime, Utc};

use crate::coaching_session_move_requests::Model;
use crate::requests::Status;
use crate::{coaching_sessions, Id};

/// A pending request by `requester_id` to move `session` to `requested_start`, with no notes.
pub(crate) fn pending(
    session: &coaching_sessions::Model,
    requester_id: Id,
    requested_start: NaiveDateTime,
) -> Model {
    let now = Utc::now().fixed_offset();
    Model {
        id: Id::new_v4(),
        coaching_session_id: session.id,
        requester_id,
        requested_start,
        session_start_at_request: session.date,
        note: None,
        status: Status::Pending,
        answered_by_user_id: None,
        answered_at: None,
        answer_note: None,
        requester_seen_at: None,
        coach_notified_at: None,
        created_at: now,
        updated_at: now,
    }
}
