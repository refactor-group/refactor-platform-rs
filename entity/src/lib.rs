use uuid::Uuid;

pub mod prelude;

// Core entities
pub mod action_due_reminders;
pub mod action_reviews;
pub mod actions;
pub mod actions_users;
pub mod agreements;
pub mod audit_events;
pub mod cancelled_coaching_session_series;
pub mod cancelled_coaching_sessions;
pub mod coachees;
pub mod coaches;
pub mod coaching_relationship_kind;
pub mod coaching_relationships;
pub mod coaching_session_cancellations;
pub mod coaching_session_images;
pub mod coaching_session_move_requests;
pub mod coaching_session_notices;
pub mod coaching_session_pending_invites;
pub mod coaching_session_pending_reschedules;
pub mod coaching_session_reminders;
pub mod coaching_session_requests;
pub mod coaching_session_series;
pub mod coaching_session_suggested_actions_emails;
pub mod coaching_session_topics;
pub mod coaching_session_views;
pub mod coaching_sessions;
pub mod coaching_sessions_goals;
pub mod cost_metric;
pub mod cost_pricing_config;
pub mod cost_unit;
pub mod duration;
pub mod email_outbox;
pub mod goals;
pub mod jwts;
pub mod links;
pub mod magic_link_tokens;
pub mod meeting_provider;
pub mod meeting_recording;
pub mod oauth_connections;
pub mod organizations;
pub mod password_reset_attempts;
pub mod pipeline_provider;
pub mod platform_cost_metrics;
pub mod requests;
pub mod roles;
pub mod status;
pub mod token_purpose;
pub mod topic_status;
pub mod transcript_analysis;
pub mod transcript_analysis_effects;
pub mod transcript_participant;
pub mod transcript_segment;
pub mod transcript_suggestion;
pub mod transcript_suggestion_target;
pub mod transcription;
pub mod user_activity;
pub mod user_invite_status;
pub mod user_lookup_attempts;
pub mod user_notification_settings;
pub mod user_role_changes;
pub mod user_roles;
pub mod users;
pub mod working_hours;

/// A type alias that represents any Entity's internal id field data type.
/// Aliased so that it's easy to change the underlying type if necessary.
pub type Id = Uuid;

/// A secret as Debug shows it: whether one is set, never its value.
pub(crate) fn redacted(secret: &Option<String>) -> Option<&'static str> {
    secret.as_ref().map(|_| "[redacted]")
}
