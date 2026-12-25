use serde::Serialize;
use serde_json::Value;

/// Trait for getting the SSE event type name
pub trait EventType {
    fn event_type(&self) -> &'static str;
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    // Actions (session-scoped)
    #[serde(rename = "action_created")]
    ActionCreated {
        coaching_session_id: String,
        action: Value,
    },
    #[serde(rename = "action_updated")]
    ActionUpdated {
        coaching_session_id: String,
        action: Value,
    },
    #[serde(rename = "action_deleted")]
    ActionDeleted {
        coaching_session_id: String,
        action_id: String,
    },

    // Agreements (session-scoped)
    #[serde(rename = "agreement_created")]
    AgreementCreated {
        coaching_session_id: String,
        agreement: Value,
    },
    #[serde(rename = "agreement_updated")]
    AgreementUpdated {
        coaching_session_id: String,
        agreement: Value,
    },
    #[serde(rename = "agreement_deleted")]
    AgreementDeleted {
        coaching_session_id: String,
        agreement_id: String,
    },

    // Goals (relationship-scoped)
    #[serde(rename = "goal_created")]
    GoalCreated {
        coaching_relationship_id: String,
        goal: Value,
    },
    #[serde(rename = "goal_updated")]
    GoalUpdated {
        coaching_relationship_id: String,
        goal: Value,
    },
    #[serde(rename = "goal_deleted")]
    GoalDeleted {
        coaching_relationship_id: String,
        goal_id: String,
    },

    // Coaching Session Goals (join table, relationship-scoped)
    #[serde(rename = "coaching_session_goal_created")]
    CoachingSessionGoalCreated {
        coaching_relationship_id: String,
        coaching_session_id: String,
        goal_id: String,
    },
    #[serde(rename = "coaching_session_goal_deleted")]
    CoachingSessionGoalDeleted {
        coaching_relationship_id: String,
        coaching_session_id: String,
        goal_id: String,
    },

    // System events
    #[serde(rename = "force_logout")]
    ForceLogout { reason: String },

    // Meeting recording events (session-scoped)
    #[serde(rename = "meeting_recording_updated")]
    MeetingRecordingUpdated { coaching_session_id: String },

    // Topic events (session-scoped, coarse: refetch on receipt)
    #[serde(rename = "topics_changed")]
    TopicsChanged { coaching_session_id: String },

    // Coaching session entity events (session-scoped, coarse: refetch on receipt)
    #[serde(rename = "coaching_session_title_updated")]
    CoachingSessionTitleUpdated { coaching_session_id: String },

    // Transcription events (session-scoped)
    #[serde(rename = "transcription_updated")]
    TranscriptionUpdated { coaching_session_id: String },

    // Transcript suggestion events (session-scoped, coarse: refetch on receipt)
    #[serde(rename = "transcript_suggestions_changed")]
    TranscriptSuggestionsChanged {
        coaching_session_id: String,
        target: String,
    },

    // Coaching relationship events (relationship-scoped, coarse: refetch on receipt)
    #[serde(rename = "coaching_relationship_kind_changed")]
    CoachingRelationshipKindChanged {
        coaching_relationship_id: String,
        organization_id: String,
        from: String,
        to: String,
    },

    // Session schedule events (relationship-scoped, coarse: refetch on receipt; a cancel may
    // also add a notice at /users/{user_id}/coaching_session_cancellations)
    #[serde(rename = "coaching_sessions_changed")]
    CoachingSessionsChanged {
        coaching_relationship_id: String,
        coaching_session_ids: Vec<String>,
        coaching_session_series_ids: Vec<String>,
    },
}

impl EventType for Event {
    fn event_type(&self) -> &'static str {
        match self {
            Event::ActionCreated { .. } => "action_created",
            Event::ActionUpdated { .. } => "action_updated",
            Event::ActionDeleted { .. } => "action_deleted",
            Event::AgreementCreated { .. } => "agreement_created",
            Event::AgreementUpdated { .. } => "agreement_updated",
            Event::AgreementDeleted { .. } => "agreement_deleted",
            Event::GoalCreated { .. } => "goal_created",
            Event::GoalUpdated { .. } => "goal_updated",
            Event::GoalDeleted { .. } => "goal_deleted",
            Event::CoachingSessionGoalCreated { .. } => "coaching_session_goal_created",
            Event::CoachingSessionGoalDeleted { .. } => "coaching_session_goal_deleted",
            Event::ForceLogout { .. } => "force_logout",
            Event::MeetingRecordingUpdated { .. } => "meeting_recording_updated",
            Event::TopicsChanged { .. } => "topics_changed",
            Event::CoachingSessionTitleUpdated { .. } => "coaching_session_title_updated",
            Event::TranscriptionUpdated { .. } => "transcription_updated",
            Event::TranscriptSuggestionsChanged { .. } => "transcript_suggestions_changed",
            Event::CoachingRelationshipKindChanged { .. } => "coaching_relationship_kind_changed",
            Event::CoachingSessionsChanged { .. } => "coaching_sessions_changed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Message {
    pub event: Event,
    pub scope: MessageScope,
}

#[derive(Debug, Clone)]
pub enum MessageScope {
    /// Send to all connections for a specific user
    User { user_id: String },
    /// Send to all connected users
    Broadcast,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pins the agreement event wire shapes (entity-in-payload, session-scoped).
    #[test]
    fn agreement_events_serialize_to_expected_wire_shape() {
        let created = Event::AgreementCreated {
            coaching_session_id: "sess-1".to_string(),
            agreement: serde_json::json!({ "id": "agr-1", "body": "x" }),
        };
        assert_eq!(
            serde_json::to_value(&created).unwrap(),
            serde_json::json!({
                "type": "agreement_created",
                "data": { "coaching_session_id": "sess-1", "agreement": { "id": "agr-1", "body": "x" } }
            })
        );

        let deleted = Event::AgreementDeleted {
            coaching_session_id: "sess-1".to_string(),
            agreement_id: "agr-1".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&deleted).unwrap(),
            serde_json::json!({
                "type": "agreement_deleted",
                "data": { "coaching_session_id": "sess-1", "agreement_id": "agr-1" }
            })
        );
        assert_eq!(created.event_type(), "agreement_created");
        assert_eq!(deleted.event_type(), "agreement_deleted");
    }

    // Pins the action event wire shapes consumers depend on (entity-in-payload).
    #[test]
    fn action_events_serialize_to_expected_wire_shape() {
        let created = Event::ActionCreated {
            coaching_session_id: "sess-1".to_string(),
            action: serde_json::json!({ "id": "act-1", "body": "x" }),
        };
        assert_eq!(
            serde_json::to_value(&created).unwrap(),
            serde_json::json!({
                "type": "action_created",
                "data": { "coaching_session_id": "sess-1", "action": { "id": "act-1", "body": "x" } }
            })
        );

        let deleted = Event::ActionDeleted {
            coaching_session_id: "sess-1".to_string(),
            action_id: "act-1".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&deleted).unwrap(),
            serde_json::json!({
                "type": "action_deleted",
                "data": { "coaching_session_id": "sess-1", "action_id": "act-1" }
            })
        );
        assert_eq!(created.event_type(), "action_created");
        assert_eq!(deleted.event_type(), "action_deleted");
    }

    // Pins the coarse session-title event wire shape consumers depend on.
    #[test]
    fn coaching_session_title_updated_serializes_to_expected_wire_shape() {
        let event = Event::CoachingSessionTitleUpdated {
            coaching_session_id: "abc-123".to_string(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "coaching_session_title_updated",
                "data": { "coaching_session_id": "abc-123" }
            })
        );
        assert_eq!(event.event_type(), "coaching_session_title_updated");
    }

    // Pins the coarse transcript-suggestions event wire shape.
    #[test]
    fn transcript_suggestions_changed_serializes_to_expected_wire_shape() {
        let event = Event::TranscriptSuggestionsChanged {
            coaching_session_id: "abc-123".to_string(),
            target: "action".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "type": "transcript_suggestions_changed",
                "data": { "coaching_session_id": "abc-123", "target": "action" }
            })
        );
        assert_eq!(event.event_type(), "transcript_suggestions_changed");
    }

    // Pins the coarse relationship kind-change event wire shape.
    #[test]
    fn coaching_relationship_kind_changed_serializes_to_expected_wire_shape() {
        let event = Event::CoachingRelationshipKindChanged {
            coaching_relationship_id: "rel-1".to_string(),
            organization_id: "org-1".to_string(),
            from: "coaching".to_string(),
            to: "colleague".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "type": "coaching_relationship_kind_changed",
                "data": {
                    "coaching_relationship_id": "rel-1",
                    "organization_id": "org-1",
                    "from": "coaching",
                    "to": "colleague"
                }
            })
        );
        assert_eq!(event.event_type(), "coaching_relationship_kind_changed");
    }

    // Pins the coarse sessions-changed wire shape: both lists are always arrays, even empty.
    #[test]
    fn coaching_sessions_changed_serializes_to_expected_wire_shape() {
        let event = Event::CoachingSessionsChanged {
            coaching_relationship_id: "rel-1".to_string(),
            coaching_session_ids: vec!["sess-1".to_string()],
            coaching_session_series_ids: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "type": "coaching_sessions_changed",
                "data": {
                    "coaching_relationship_id": "rel-1",
                    "coaching_session_ids": ["sess-1"],
                    "coaching_session_series_ids": []
                }
            })
        );
        assert_eq!(event.event_type(), "coaching_sessions_changed");
    }
}
