use chrono::NaiveDateTime;
use serde::Deserialize;
use utoipa::ToSchema;

/// Request body for asking to move a coaching session.
/// The `coaching_session_id` comes from the URL path parameter.
#[derive(Debug, Deserialize, ToSchema)]
#[schema(as = params::coaching_session::move_request::AskParams)]
pub(crate) struct AskParams {
    /// The start asked for, naive UTC like the session's own `date`.
    pub(crate) requested_start: NaiveDateTime,
    /// A note to the coach, at most 500 characters.
    pub(crate) note: Option<String>,
}
