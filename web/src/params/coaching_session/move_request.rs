use chrono::NaiveDateTime;
use serde::Deserialize;
use utoipa::ToSchema;

/// Request body for asking to move a coaching session.
/// The `coaching_session_id` comes from the URL path parameter.
#[derive(Debug, Deserialize, ToSchema)]
#[schema(as = params::coaching_session::move_request::AskParams)]
pub(crate) struct AskParams {
    /// The start asked for, naive UTC like the session's own `date`; seconds are dropped.
    pub(crate) requested_start: NaiveDateTime,
    /// A note to the coach, at most 500 characters; a blank note is stored as null.
    pub(crate) note: Option<String>,
}

/// Request body for declining a move request; the whole body is optional.
#[derive(Deserialize, ToSchema)]
#[schema(as = params::coaching_session::move_request::DeclineParams)]
pub(crate) struct DeclineParams {
    /// A note to the requester, at most 500 characters; a blank note is stored as null.
    pub(crate) note: Option<String>,
}
