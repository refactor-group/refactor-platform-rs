use crate::extractors::{
    authenticated_user::AuthenticatedUser,
    coaching_session_cancellation_access::CoachingSessionCancellationAccess,
    compare_api_version::CompareApiVersion,
};
use crate::{AppState, Error};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use domain::coaching_session_cancellation as CancellationApi;
use log::*;
use service::config::ApiVersion;

/// POST mark a cancellation notice seen
///
/// Stops the notice showing on the user's list. Idempotent; the first time seen is kept.
/// Publishes no event.
#[utoipa::path(
    post,
    path = "/coaching_session_cancellations/{id}/seen",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Cancellation notice id"),
    ),
    responses(
        (status = 204, description = "Marked seen, or already seen, or its session has passed; nothing else changes"),
        (status = 400, description = "A malformed `id`"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant still in the organization, or is the participant who cancelled"),
        (status = 404, description = "Cancellation notice not found"),
        (status = 409, description = "The organization is archived (`error` is `organization_archived`, no `details`)"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn seen(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionCancellationAccess(cancellation, relationship): CoachingSessionCancellationAccess,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST mark cancellation notice {} seen", cancellation.id);

    CancellationApi::mark_seen(app_state.db_conn_ref(), &user, &cancellation, &relationship)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[path = "coaching_session_cancellation_controller_sqlite_tests.rs"]
mod sqlite_tests;
