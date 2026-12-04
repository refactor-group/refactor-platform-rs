use domain::user_notification_settings::Changes;
use serde::Deserialize;
use utoipa::ToSchema;

/// Body for changing a user's notification settings.
///
/// Every field is optional: an omitted field, or one sent as `null`, keeps its current value.
/// Unknown fields are rejected so a misspelled setting fails loudly rather than appearing to
/// save.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = params::user::notification_settings::UpdateParams)]
pub struct UpdateParams {
    /// Whether the user receives the email summarizing a session's suggested actions.
    /// Omitted or `null` keeps the current value.
    pub suggested_actions_email_enabled: Option<bool>,
}

impl From<UpdateParams> for Changes {
    fn from(params: UpdateParams) -> Self {
        Self {
            suggested_actions_email_enabled: params.suggested_actions_email_enabled,
        }
    }
}
