use crate::controller::ApiResponse;
use crate::extractors::{
    authenticated_user::AuthenticatedUser, compare_api_version::CompareApiVersion,
    user_actions_access::UserActionsAccess,
};
use crate::params::user::action::{AssigneeFilter, IndexParams, Scope};
use crate::{AppState, Error};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::search::visibility_for;
use domain::{action as ActionApi, action_review as ActionReviewApi, QuerySort};
use service::config::ApiVersion;

use log::*;

/// GET actions for a user with flexible filtering
///
/// This unified endpoint supports two query scopes:
/// - `scope=sessions` (default): All actions from sessions where the user is a participant
/// - `scope=assigned`: Actions where the user is an assignee
#[utoipa::path(
    get,
    path = "/users/{user_id}/actions",
    params(
        ApiVersion,
        ("user_id" = Uuid, Path, description = "User ID to retrieve actions for"),
        ("scope" = Option<String>, Query, description = "Scope: 'sessions' (default) or 'assigned'"),
        ("coaching_session_id" = Option<Uuid>, Query, description = "Filter by coaching session"),
        ("coaching_relationship_id" = Option<Uuid>, Query, description = "Filter by coaching relationship"),
        ("goal_id" = Option<Uuid>, Query, description = "Filter by goal"),
        ("assignee_filter" = Option<String>, Query, description = "Filter: 'all' (default), 'assigned', or 'unassigned'"),
        ("status" = Option<String>, Query, description = "Filter by action status"),
        ("sort_by" = Option<String>, Query, description = "Sort by: 'due_by', 'created_at', 'updated_at'"),
        ("sort_order" = Option<String>, Query, description = "Sort order: 'asc' or 'desc'")
    ),
    responses(
        (status = 200, description = "Successfully retrieved actions for user", body = [domain::action::ActionForViewer]),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "User not found"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn index(
    UserActionsAccess(user_id): UserActionsAccess,
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Query(params): Query<IndexParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET Actions for User: {user_id}");
    debug!("Params: {params:?}");

    // Set user_id from path and apply defaults
    let params = params.with_user_id(user_id).apply_defaults();

    // Extract sort options before partial moves
    let sort_column = params.get_sort_column();
    let sort_order = params.get_sort_order();

    // Map web layer types to domain layer types
    let query_params = ActionApi::FindByUserParams {
        scope: match params.scope {
            Scope::Assigned => ActionApi::Scope::Assigned,
            Scope::Sessions => ActionApi::Scope::Sessions,
        },
        coaching_session_id: params.coaching_session_id,
        coaching_relationship_id: params.coaching_relationship_id,
        goal_id: params.goal_id,
        status: params.status,
        assignee_filter: match params.assignee_filter {
            AssigneeFilter::All => ActionApi::AssigneeFilter::All,
            AssigneeFilter::Assigned => ActionApi::AssigneeFilter::Assigned,
            AssigneeFilter::Unassigned => ActionApi::AssigneeFilter::Unassigned,
        },
        sort_column,
        sort_order,
    };

    let db = app_state.db_conn_ref();
    let actions =
        ActionApi::find_by_user(db, &visibility_for(&user), user_id, query_params).await?;
    // The caller's markers, even when they read another user's actions.
    let actions = ActionReviewApi::for_viewer(db, user.id, actions).await?;

    debug!("Found {} actions for user {user_id}", actions.len());

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), actions)))
}

#[cfg(test)]
#[path = "action_controller_sqlite_tests.rs"]
mod sqlite_tests;
