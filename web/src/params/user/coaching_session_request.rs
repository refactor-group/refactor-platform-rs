use domain::Id;
use serde::Deserialize;
use utoipa::IntoParams;

/// Query parameters for GET `/users/{user_id}/coaching_session_requests`.
#[derive(Debug, Deserialize, IntoParams)]
pub(crate) struct IndexParams {
    /// Only requests in relationships of this organization. Omitted, every organization the
    /// user is still a member of.
    #[serde(default)]
    pub(crate) organization_id: Option<Id>,
}
