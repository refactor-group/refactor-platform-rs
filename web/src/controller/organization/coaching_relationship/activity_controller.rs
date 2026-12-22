//! When the other participant in a coaching relationship was last active.

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use domain::user_activity as UserActivityApi;
use service::config::ApiVersion;

use crate::extractors::coaching_relationship_access::CoachingRelationshipAccess;
use crate::extractors::{
    authenticated_user::AuthenticatedUser, compare_api_version::CompareApiVersion,
};
use crate::{controller::ApiResponse, AppState, Error};

/// GET the last activity of the caller's other participant in a coaching relationship.
///
/// `user_id` is the other participant, or the caller themself in a self-coaching
/// relationship. `last_active_at` is their last signed-in request anywhere on the platform,
/// not only in this organization, accurate to about a minute, and `null` when they were
/// never seen or are no longer a member of the relationship's organization. No login time
/// is returned. Reading it does not count as the caller's activity.
#[utoipa::path(
    get,
    path = "/organizations/{organization_id}/coaching_relationships/{relationship_id}/activity",
    params(
        ApiVersion,
        ("organization_id" = Uuid, Path, description = "Organization id"),
        ("relationship_id" = Uuid, Path, description = "Coaching relationship id"),
    ),
    responses(
        (status = 200, description = "The other participant's id and last activity", body = domain::user_activity::ParticipantActivity),
        (status = 400, description = "`relationship_id` is not a UUID, or `x-version` is missing or not a valid API version"),
        (status = 401, description = "Not signed in"),
        (status = 403, description = "Caller is not a participant in the relationship, or is no longer a member of its organization"),
        (status = 404, description = "No such relationship, it is not in this organization, or `organization_id` is not a UUID"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub(crate) async fn read(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    CoachingRelationshipAccess(relationship): CoachingRelationshipAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let activity =
        UserActivityApi::of_other_participant(app_state.db_conn_ref(), &relationship, user.id)
            .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), activity)))
}

#[cfg(test)]
#[path = "activity_controller_sqlite_tests.rs"]
pub(crate) mod sqlite_tests;
