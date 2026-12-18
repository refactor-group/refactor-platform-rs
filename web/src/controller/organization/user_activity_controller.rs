//! When each member of an organization last logged in and was last active.

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use domain::user_activity as UserActivityApi;
use service::config::ApiVersion;

use crate::extractors::compare_api_version::CompareApiVersion;
use crate::extractors::organization_admin_access::OrganizationAdminAccess;
use crate::{controller::ApiResponse, AppState, Error};

/// INDEX the last login and last activity of every member of an organization.
///
/// Returns one entry per member of the organization, ordered by `user_id`. The values are
/// platform-wide: activity in any organization counts. `last_active_at` is the member's last
/// signed-in request other than the event stream, accurate to about a minute; an open page
/// that re-reads data after a live update also counts. `last_login_at` is their last password
/// login, and a member who stays signed in can go days without one. Both are `null` until
/// anything is recorded for the member, and `last_login_at` alone is `null` for a member seen
/// but not logged in since recording began.
#[utoipa::path(
    get,
    path = "/organizations/{organization_id}/user_activity",
    params(
        ApiVersion,
        ("organization_id" = Uuid, Path, description = "The ID of the organization"),
    ),
    responses(
        (status = 200, description = "One entry per member of the organization, ordered by `user_id`. Values are platform-wide: activity in any organization counts. `last_active_at` is the last signed-in request other than the event stream, to within about a minute (an open page that re-reads data after a live update also counts). `last_login_at` is the last password login; a member who stays signed in can go days without one. Both are `null` until anything is recorded; `last_login_at` alone is `null` for a member seen but not logged in since recording began", body = [domain::user_activity::MemberActivity]),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "Caller does not administer the organization"),
        (status = 404, description = "No such organization; only a super admin gets this, anyone else gets 403 first"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub(crate) async fn index(
    CompareApiVersion(_v): CompareApiVersion,
    OrganizationAdminAccess { organization, .. }: OrganizationAdminAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let activity =
        UserActivityApi::find_by_organization(app_state.db_conn_ref(), organization.id).await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), activity)))
}

#[cfg(test)]
#[path = "user_activity_controller_sqlite_tests.rs"]
mod sqlite_tests;
