//! An event publisher that keeps what it is handed, for tests of code that publishes.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use events::EventHandler;

use crate::events::{DomainEvent, EventPublisher};
use crate::Id;

/// Captures every published event, in order, for assertion.
struct RecordingHandler {
    events: Arc<Mutex<Vec<DomainEvent>>>,
}

#[async_trait]
impl EventHandler for RecordingHandler {
    async fn handle(&self, event: &DomainEvent) {
        self.events.lock().unwrap().push(event.clone());
    }
}

/// Builds an `EventPublisher` wired to a recording handler, returning the
/// publisher plus a shared handle to the events it captures.
pub(crate) fn recording_publisher() -> (EventPublisher, Arc<Mutex<Vec<DomainEvent>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(RecordingHandler {
        events: events.clone(),
    });
    (EventPublisher::new().with_handler(handler), events)
}

/// Each `CoachingSessionsChanged` among `events`: its relationship, whom it tells, and whether
/// it names no session or series.
pub(crate) fn sessions_changed(events: &Mutex<Vec<DomainEvent>>) -> Vec<(Id, Vec<Id>, bool)> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            DomainEvent::CoachingSessionsChanged {
                coaching_relationship_id,
                coaching_session_ids,
                coaching_session_series_ids,
                notify_user_ids,
            } => Some((
                *coaching_relationship_id,
                notify_user_ids.clone(),
                coaching_session_ids.is_empty() && coaching_session_series_ids.is_empty(),
            )),
            _ => None,
        })
        .collect()
}
