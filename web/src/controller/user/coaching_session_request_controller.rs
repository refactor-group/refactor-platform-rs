use crate::controller::ApiResponse;
use crate::extractors::{compare_api_version::CompareApiVersion, user_self_access::UserSelfAccess};
use crate::params::user::coaching_session_request::IndexParams;
use crate::{AppState, Error};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::coaching_session_request as SessionRequestApi;
use log::*;
use service::config::ApiVersion;

/// GET the session requests a user should see
///
/// Pending requests whose requested start is still ahead, in the user's relationships on
/// either side, plus the user's own requests that were accepted, declined or lapsed and not
/// yet marked seen; oldest first. Without `organization_id`, organizations the user has left
/// are left out; a SuperAdmin sees requests in their own relationships in every organization.
#[utoipa::path(
    get,
    path = "/users/{user_id}/coaching_session_requests",
    params(
        ApiVersion,
        ("user_id" = Uuid, Path, description = "The signed-in user's id"),
        IndexParams,
    ),
    responses(
        (status = 200, description = "The requests, oldest first", body = [domain::coaching_session_request::SessionRequest]),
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
    Query(params): Query<IndexParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET session requests for user {}", user.id);

    let requests = SessionRequestApi::find_shown_to_caller(
        app_state.db_conn_ref(),
        &user,
        params.organization_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), requests)))
}
