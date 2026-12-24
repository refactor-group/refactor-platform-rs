use chrono::NaiveDateTime;
use domain::Id;
use serde::Deserialize;
use utoipa::ToSchema;

/// Request body for asking a coach for a new coaching session.
#[derive(Deserialize, ToSchema)]
#[schema(as = params::coaching_session_request::AskParams)]
pub(crate) struct AskParams {
    /// The coaching relationship to ask in; the caller must be its coachee.
    pub(crate) coaching_relationship_id: Id,
    /// The start asked for, naive UTC like a session's `date`; seconds are dropped.
    pub(crate) requested_start: NaiveDateTime,
    /// A note to the coach, at most 500 characters; a blank note is stored as null.
    pub(crate) note: Option<String>,
    /// The relationship's pending request this one replaces, as the caller last saw it.
    /// Omit to replace whatever request is pending.
    pub(crate) replaces_request_id: Option<Id>,
}

/// Request body for declining a session request; the whole body is optional.
#[derive(Deserialize, ToSchema)]
#[schema(as = params::coaching_session_request::DeclineParams)]
pub(crate) struct DeclineParams {
    /// A note to the requester, at most 500 characters; a blank note is stored as null.
    pub(crate) note: Option<String>,
}
