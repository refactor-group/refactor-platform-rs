//! This module re-exports various items from the `entity_api` crate.
//!
//! The purpose of this re-export is to ensure that consumers of the `domain` crate do not need to
//! directly depend on the `entity_api` crate. By re-exporting these items, we provide a clear and
//! consistent interface for working with query filters within the domain layer, while encapsulating
//! the underlying implementation details remain in the `entity_api` crate.
pub use entity_api::{
    actor::Actor,
    mutate::{IntoUpdateMap, UpdateMap},
    query::{FilterOnly, IntoQueryFilterMap, QueryFilterMap},
};

// Re-exports from `entity` crate via `entity_api`
pub use entity_api::{
    action_due_reminders, actions, agreements, audit_events, cancelled_coaching_sessions, coachees,
    coaches, coaching_relationship_kind, coaching_relationships, coaching_session_cancellations,
    coaching_session_images, coaching_session_move_requests, coaching_session_notices,
    coaching_session_pending_reschedules, coaching_session_requests,
    coaching_session_suggested_actions_emails, coaching_session_topics, coaching_session_views,
    coaching_sessions, coaching_sessions_goals, cost_metric, cost_unit, duration, goals, jwts,
    magic_link_tokens, meeting_provider, oauth_connections, organizations, password_reset_attempts,
    pipeline_provider, query::QuerySort, requests, status, token_purpose, topic_status,
    transcript_analysis_effects, transcript_suggestion_target, user_lookup_attempts,
    user_role_changes, user_roles, users, working_hours, Id,
};

pub mod action;
pub mod action_review;
pub mod agreement;
pub mod audit_event;
pub mod authorized_session;
pub mod busy_time;
pub mod coaching_relationship;
pub mod coaching_session;
pub mod coaching_session_cancellation;
pub(crate) mod coaching_session_goal;
mod coaching_session_hydration;
pub mod coaching_session_image;
pub mod coaching_session_move_request;
pub mod coaching_session_request;
pub mod coaching_session_series;
pub mod coaching_session_topic;
pub mod coaching_session_view;
pub mod collab_import;
pub mod cost;
pub mod email_composition;
pub mod email_outbox;
pub mod emails;
pub mod error;
pub mod goal;
pub mod goal_progress;
pub mod jobs;
pub mod jwt;
pub mod magic_link_token;
pub mod meeting_recording;

pub mod oauth_connection;
pub mod oauth_token_storage;
pub mod organization;
pub mod password_policy;
pub mod password_reset;
pub(crate) mod request;
pub(crate) mod requested_time;
pub mod search;
pub(crate) mod text;
pub mod tiptap_metrics;
pub mod transcript_analysis;
pub(crate) mod transcript_attribution;
pub mod transcript_export;
pub mod transcript_participant;
pub mod transcript_segment;
pub mod transcript_suggestion;
pub mod transcription;
pub mod user;
pub mod user_activity;
pub mod user_lookup;
pub mod user_notification_settings;
pub mod user_role;

pub mod gateway;
pub mod webhook;

#[cfg(any(test, feature = "test-sqlite"))]
pub mod test_utils;

// Re-export events crate as the events module to maintain existing API
pub use events;
