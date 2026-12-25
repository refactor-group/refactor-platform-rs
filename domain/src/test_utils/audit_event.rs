//! An audit recorder for tests that keeps events in memory, and stored events for mocks.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::DatabaseTransaction;

use crate::audit_event::{NewEvent, Recorder};
use crate::audit_events;
use crate::error::Error;
use crate::Id;

/// Keeps every recorded event in memory, in order, and never touches the database.
#[derive(Debug, Clone, Default)]
pub struct MemoryRecorder {
    events: Arc<Mutex<Vec<NewEvent>>>,
}

impl MemoryRecorder {
    /// The events recorded so far, oldest first.
    pub fn events(&self) -> Vec<NewEvent> {
        self.events
            .lock()
            .expect("the recorder's lock is not poisoned")
            .clone()
    }
}

#[async_trait]
impl Recorder for MemoryRecorder {
    async fn record(&self, _txn: &DatabaseTransaction, event: NewEvent) -> Result<(), Error> {
        self.events
            .lock()
            .expect("the recorder's lock is not poisoned")
            .push(event);
        Ok(())
    }
}

/// A stored `action` event on `subject_type` `subject_id` by `actor_id`, the first in
/// `organization_id`'s chain, as the audit append's insert returns it.
pub fn stored_event(
    organization_id: Id,
    actor_id: Id,
    action: &str,
    subject_type: &str,
    subject_id: Id,
) -> audit_events::Model {
    audit_events::Model {
        id: Id::new_v4(),
        organization_id,
        actor_user_id: Some(actor_id),
        action: action.to_owned(),
        subject_type: subject_type.to_owned(),
        subject_id,
        details: serde_json::json!({}),
        occurred_at: Utc::now().into(),
        prev_hash: None,
        hash: String::new(),
    }
}
