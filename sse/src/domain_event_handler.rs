use crate::message::{Event as SseEvent, EventType, Message as SseMessage, MessageScope};
use crate::Manager;
use async_trait::async_trait;
use events::{DomainEvent, EventHandler, Id};
use log::*;
use std::sync::Arc;

/// Handles domain events by converting them to SSE messages and broadcasting to affected users.
///
/// This handler is responsible for:
/// 1. Converting domain events into SSE events
/// 2. Sending SSE messages to the user IDs specified in the event
///
/// The domain layer determines which users should be notified and includes
/// their IDs in the event. This handler simply routes the SSE messages.
pub struct SseDomainEventHandler {
    sse_manager: Arc<Manager>,
}

impl SseDomainEventHandler {
    pub fn new(sse_manager: Arc<Manager>) -> Self {
        Self { sse_manager }
    }

    /// Send an SSE message to all specified users.
    fn send_to_users(&self, sse_event: &SseEvent, user_ids: &[events::Id]) {
        let event_type = sse_event.event_type();

        for user_id in user_ids {
            self.sse_manager.send_message(SseMessage {
                event: sse_event.clone(),
                scope: MessageScope::User {
                    user_id: user_id.to_string(),
                },
            });
        }

        info!("Sent {} event to {} user(s)", event_type, user_ids.len());
    }
}

#[async_trait]
impl EventHandler for SseDomainEventHandler {
    async fn handle(&self, event: &DomainEvent) {
        match event {
            DomainEvent::GoalCreated {
                coaching_relationship_id,
                goal,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::GoalCreated {
                    coaching_relationship_id: coaching_relationship_id.to_string(),
                    goal: goal.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::GoalUpdated {
                coaching_relationship_id,
                goal,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::GoalUpdated {
                    coaching_relationship_id: coaching_relationship_id.to_string(),
                    goal: goal.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::GoalDeleted {
                coaching_relationship_id,
                goal_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::GoalDeleted {
                    coaching_relationship_id: coaching_relationship_id.to_string(),
                    goal_id: goal_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::CoachingSessionGoalCreated {
                coaching_relationship_id,
                coaching_session_id,
                goal_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::CoachingSessionGoalCreated {
                    coaching_relationship_id: coaching_relationship_id.to_string(),
                    coaching_session_id: coaching_session_id.to_string(),
                    goal_id: goal_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::CoachingSessionGoalDeleted {
                coaching_relationship_id,
                coaching_session_id,
                goal_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::CoachingSessionGoalDeleted {
                    coaching_relationship_id: coaching_relationship_id.to_string(),
                    coaching_session_id: coaching_session_id.to_string(),
                    goal_id: goal_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::AgreementCreated {
                coaching_session_id,
                agreement,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::AgreementCreated {
                    coaching_session_id: coaching_session_id.to_string(),
                    agreement: agreement.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::ActionCreated {
                coaching_session_id,
                action,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::ActionCreated {
                    coaching_session_id: coaching_session_id.to_string(),
                    action: action.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::AgreementUpdated {
                coaching_session_id,
                agreement,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::AgreementUpdated {
                    coaching_session_id: coaching_session_id.to_string(),
                    agreement: agreement.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::ActionUpdated {
                coaching_session_id,
                action,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::ActionUpdated {
                    coaching_session_id: coaching_session_id.to_string(),
                    action: action.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::AgreementDeleted {
                coaching_session_id,
                agreement_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::AgreementDeleted {
                    coaching_session_id: coaching_session_id.to_string(),
                    agreement_id: agreement_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::ActionDeleted {
                coaching_session_id,
                action_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::ActionDeleted {
                    coaching_session_id: coaching_session_id.to_string(),
                    action_id: action_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::MeetingRecordingUpdated {
                coaching_session_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::MeetingRecordingUpdated {
                    coaching_session_id: coaching_session_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::TopicsChanged {
                coaching_session_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::TopicsChanged {
                    coaching_session_id: coaching_session_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::CoachingSessionTitleUpdated {
                coaching_session_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::CoachingSessionTitleUpdated {
                    coaching_session_id: coaching_session_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::TranscriptionUpdated {
                coaching_session_id,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::TranscriptionUpdated {
                    coaching_session_id: coaching_session_id.to_string(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::TranscriptSuggestionsChanged {
                coaching_session_id,
                target,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::TranscriptSuggestionsChanged {
                    coaching_session_id: coaching_session_id.to_string(),
                    target: target.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::CoachingRelationshipKindChanged {
                coaching_relationship_id,
                organization_id,
                from,
                to,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::CoachingRelationshipKindChanged {
                    coaching_relationship_id: coaching_relationship_id.to_string(),
                    organization_id: organization_id.to_string(),
                    from: from.clone(),
                    to: to.clone(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }

            DomainEvent::CoachingSessionsChanged {
                coaching_relationship_id,
                coaching_session_ids,
                coaching_session_series_ids,
                notify_user_ids,
            } => {
                let sse_event = SseEvent::CoachingSessionsChanged {
                    coaching_relationship_id: coaching_relationship_id.to_string(),
                    coaching_session_ids: coaching_session_ids.iter().map(Id::to_string).collect(),
                    coaching_session_series_ids: coaching_session_series_ids
                        .iter()
                        .map(Id::to_string)
                        .collect(),
                };

                self.send_to_users(&sse_event, notify_user_ids);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    use super::*;

    type Received = UnboundedReceiver<Result<axum::response::sse::Event, std::convert::Infallible>>;

    /// Drives a future that never actually suspends, so no runtime is needed.
    fn run_ready(future: impl Future<Output = ()>) {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(future.as_mut().poll(&mut cx), Poll::Ready(())),
            "the handler completes without suspending"
        );
    }

    fn connect(manager: &Manager, user_id: events::Id) -> Received {
        let (sender, receiver) = unbounded_channel();
        manager.register_connection(user_id.to_string(), sender);
        receiver
    }

    fn count(receiver: &mut Received) -> usize {
        std::iter::from_fn(|| receiver.try_recv().ok()).count()
    }

    #[test]
    fn transcript_suggestions_changed_reaches_only_the_notified_users() {
        let manager = Arc::new(Manager::new());
        let (coach, coachee, outsider) = (
            events::Id::new_v4(),
            events::Id::new_v4(),
            events::Id::new_v4(),
        );
        let mut coach_rx = connect(&manager, coach);
        let mut coachee_rx = connect(&manager, coachee);
        let mut outsider_rx = connect(&manager, outsider);

        let handler = SseDomainEventHandler::new(manager);
        run_ready(handler.handle(&DomainEvent::TranscriptSuggestionsChanged {
            coaching_session_id: events::Id::new_v4(),
            target: "action".to_string(),
            notify_user_ids: vec![coach, coachee],
        }));

        assert_eq!(count(&mut coach_rx), 1);
        assert_eq!(count(&mut coachee_rx), 1);
        assert_eq!(count(&mut outsider_rx), 0);
    }
}
