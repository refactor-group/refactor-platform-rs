use crate::controller::ApiResponse;
use crate::extractors::{compare_api_version::CompareApiVersion, user_self_access::UserSelfAccess};
use crate::params::user::OrganizationScope;
use crate::{AppState, Error};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::coaching_session_cancellation as CancellationApi;
use log::*;
use service::config::ApiVersion;

/// GET the cancellation notices a user should see
///
/// Unseen notices of sessions and series the other participant cancelled while the session
/// (for a series, its earliest removed session) was still ahead; one per cancel. A notice
/// drops off once its `session_start` passes, and notices in an archived organization are not
/// listed. Ordered by `cancelled_at`, then `id`. Without `organization_id`, organizations the
/// user has left are left out; a SuperAdmin sees notices in their own relationships in every
/// organization.
#[utoipa::path(
    get,
    path = "/users/{user_id}/coaching_session_cancellations",
    params(
        ApiVersion,
        ("user_id" = Uuid, Path, description = "The signed-in user's id"),
        OrganizationScope,
    ),
    responses(
        (status = 200, description = "The notices, by `cancelled_at` then `id`", body = [domain::coaching_session_cancellation::Cancellation]),
        (status = 400, description = "A malformed `user_id` or `organization_id`"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "`user_id` is not the signed-in user"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(("cookie_auth" = []))
)]
pub async fn index(
    UserSelfAccess(user): UserSelfAccess,
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
    Query(params): Query<OrganizationScope>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET cancellation notices for user {}", user.id);

    let cancellations = CancellationApi::find_shown_to_caller(
        app_state.db_conn_ref(),
        &user,
        params.organization_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), cancellations)))
}
