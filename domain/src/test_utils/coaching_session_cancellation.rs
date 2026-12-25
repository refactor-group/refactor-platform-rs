//! Cancellation notice rows for tests that build one without a database.

use chrono::Utc;

use crate::coaching_session_cancellations::Model;
use crate::test_utils::sqlite::a_month_ahead;
use crate::{coaching_relationships, Id};

/// The unseen notice of `relationship`'s coach cancelling a one-off session a month ahead.
pub fn coach_cancelled(relationship: &coaching_relationships::Model) -> Model {
    Model {
        id: Id::new_v4(),
        coaching_relationship_id: relationship.id,
        cancelled_by_user_id: relationship.coach_id,
        coaching_session_id: Some(Id::new_v4()),
        coaching_session_series_id: None,
        session_start: a_month_ahead(),
        cancelled_at: Utc::now().into(),
        seen_at: None,
    }
}
