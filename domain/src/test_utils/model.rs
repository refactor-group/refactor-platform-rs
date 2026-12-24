//! Models built in memory, with no database, for tests of pure functions and mock tests.

use chrono::Weekday;

use crate::coaching_session::{Frequency, Recurrence};
use crate::Id;

/// A scheduled session `id` of relationship `relationship_id`, starting now.
pub(crate) fn session_in(id: Id, relationship_id: Id) -> crate::coaching_sessions::Model {
    let now = chrono::Utc::now();
    crate::coaching_sessions::Model {
        id,
        coaching_relationship_id: relationship_id,
        coaching_session_series_id: None,
        ical_sequence: 0,
        ical_recurrence_id: None,
        collab_document_name: None,
        date: now.naive_utc(),
        duration_minutes: crate::duration::Duration::default_minutes(),
        title: None,
        meeting_url: None,
        provider: None,
        created_at: now.into(),
        updated_at: now.into(),
        hydrated_at: Some(now.into()),
        scheduled_by_user_id: Id::nil(),
        meeting_url_created_by_user_id: None,
    }
}

/// A rule of `count` sessions at every `frequency`, with no weekdays.
pub(crate) fn counted(frequency: Frequency, count: u32) -> Recurrence {
    Recurrence {
        frequency,
        interval: 1,
        by_weekdays: None,
        count: Some(count),
        until: None,
    }
}

/// A weekly rule of `count` sessions.
pub(crate) fn weekly(count: u32) -> Recurrence {
    counted(Frequency::Weekly, count)
}

/// A rule of `count` sessions at every `frequency`, on each of `weekdays`.
pub(crate) fn on(weekdays: &[Weekday], frequency: Frequency, count: u32) -> Recurrence {
    Recurrence {
        by_weekdays: Some(weekdays.to_vec()),
        ..counted(frequency, count)
    }
}
