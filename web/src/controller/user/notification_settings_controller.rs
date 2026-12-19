use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use domain::user_notification_settings as NotificationSettingsApi;
use serde::Serialize;
use service::config::ApiVersion;
use utoipa::ToSchema;

use crate::extractors::{compare_api_version::CompareApiVersion, user_self_access::UserSelfAccess};
use crate::params::user::notification_settings::UpdateParams;
use crate::{controller::ApiResponse, AppState, Error};

/// A user's notification settings, returned under `ApiResponse::data`.
///
/// Every setting is always present: a user who never chose has each at its default.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct SettingsResponse {
    /// Whether the user receives the email summarizing a session's suggested actions.
    /// `true` when the user never chose.
    pub suggested_actions_email_enabled: bool,
    /// Whether the user receives the email, at the start of their working hours the day
    /// before, listing their open actions due the next day. `true` when the user never chose.
    pub action_due_reminder_email_enabled: bool,
}

impl From<NotificationSettingsApi::Model> for SettingsResponse {
    fn from(settings: NotificationSettingsApi::Model) -> Self {
        Self {
            suggested_actions_email_enabled: settings.suggested_actions_email_enabled,
            action_due_reminder_email_enabled: settings.action_due_reminder_email_enabled,
        }
    }
}

/// GET a user's notification settings.
///
/// Only the user themselves may read them. A user who never chose gets every setting at
/// its default.
#[utoipa::path(
    get,
    path = "/users/{user_id}/notification_settings",
    params(
        ApiVersion,
        ("user_id" = Uuid, Path, description = "User ID"),
    ),
    responses(
        (status = 200, description = "The user's notification settings", body = SettingsResponse),
        (status = 400, description = "Invalid user_id"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden (another user's settings)"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn read(
    UserSelfAccess(user): UserSelfAccess,
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let settings =
        NotificationSettingsApi::find_by_user_id(app_state.db_conn_ref(), user.id).await?;
    Ok(Json(ApiResponse::new(
        StatusCode::OK.into(),
        SettingsResponse::from(settings),
    )))
}

/// UPDATE a user's notification settings.
///
/// Only the user themselves may change them. Omitted fields keep their current value, and
/// the reply carries every setting after the change.
#[utoipa::path(
    put,
    path = "/users/{user_id}/notification_settings",
    params(
        ApiVersion,
        ("user_id" = Uuid, Path, description = "User ID"),
    ),
    request_body = UpdateParams,
    responses(
        (status = 200, description = "The user's notification settings after the change", body = SettingsResponse),
        (status = 400, description = "Invalid user_id"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden (another user's settings)"),
        (status = 422, description = "Malformed body, including an unknown field"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn update(
    UserSelfAccess(user): UserSelfAccess,
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
    Json(params): Json<UpdateParams>,
) -> Result<impl IntoResponse, Error> {
    let settings =
        NotificationSettingsApi::upsert(app_state.db_conn_ref(), user.id, params.into()).await?;
    Ok(Json(ApiResponse::new(
        StatusCode::OK.into(),
        SettingsResponse::from(settings),
    )))
}

#[cfg(test)]
#[path = "notification_settings_controller_sqlite_tests.rs"]
mod sqlite_tests;
