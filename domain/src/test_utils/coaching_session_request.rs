//! Session request rows for tests that build one without a database.

use chrono::Utc;

use crate::coaching_session_requests::Model;
use crate::requests::Status;
use crate::test_utils::sqlite::a_month_ahead;
use crate::{coaching_relationships, Id};

/// `relationship`'s coachee's pending request for a session a month ahead, with no notes.
pub fn pending(relationship: &coaching_relationships::Model) -> Model {
    let now = Utc::now();
    Model {
        id: Id::new_v4(),
        coaching_relationship_id: relationship.id,
        requester_id: relationship.coachee_id,
        requested_start: a_month_ahead(),
        duration_minutes: 60,
        note: None,
        status: Status::Pending,
        coaching_session_id: None,
        answered_by_user_id: None,
        answered_at: None,
        answer_note: None,
        requester_seen_at: None,
        coach_notified_at: None,
        created_at: now.into(),
        updated_at: now.into(),
    }
}
