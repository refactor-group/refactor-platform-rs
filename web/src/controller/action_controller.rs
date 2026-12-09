use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, FixedOffset};
use domain::action::{ActionWithAssignees, Edit};
use domain::{
    action as ActionApi, action_review as ActionReviewApi, actions::Model,
    coaching_relationship as CoachingRelationshipApi, coaching_relationships, Id,
};
use log::*;
use serde::Deserialize;
use serde_json::json;
use service::config::ApiVersion;
use utoipa::ToSchema;

use crate::controller::ApiResponse;
use crate::extractors::{
    action_access::ActionAccess,
    authenticated_user::AuthenticatedUser,
    coaching_session_access::{authorize_session, CoachingSessionQueryAccess},
    compare_api_version::CompareApiVersion,
    optional_json::OptionalJson,
};
use crate::params::action::{IndexParams, SortField};
use crate::params::status;
use crate::params::WithSortDefaults;
use crate::{AppState, Error};

/// Request body for creating or updating an action.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ActionRequest {
    #[serde(flatten)]
    pub action: Model,
    /// Optional list of user IDs to assign to this action.
    /// For updates, if provided, replaces all existing assignees.
    /// If omitted during update, assignees remain unchanged.
    pub assignee_ids: Option<Vec<Id>>,
}

/// Refuses, with a 422, assignees who are not the relationship's coach or coachee, before
/// anything is written.
fn validate_assignees(
    relationship: &coaching_relationships::Model,
    request: &ActionRequest,
) -> Result<(), Error> {
    let assignees_in_relationship = request
        .assignee_ids
        .iter()
        .flatten()
        .all(|id| relationship.includes_user(*id));
    match assignees_in_relationship {
        true => Ok(()),
        false => Err(Error::validation(
            "assignee_ids must name participants in the action's relationship.",
        )),
    }
}

/// POST create a new Action
#[utoipa::path(
    post,
    path = "/actions",
    params(ApiVersion),
    request_body = ActionRequest,
    responses(
        (status = 201, description = "Successfully Created a New Action", body = domain::action::ActionForViewer),
        (status = 409, description = "An assignee is no longer a member of the organization; `details.reason` is `assignee_not_a_member` (with `details.user_id` and `details.organization_id`)"),
        (status= 422, description = "An assignee outside the relationship, or a `goal_id` that doesn't exist or belongs to another relationship"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Coaching session not found"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn create(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Json(request): Json<ActionRequest>,
) -> Result<Response, Error> {
    debug!("POST Create a New Action from: {:?}", request.action);

    let relationship =
        match authorize_session(&app_state, &user, request.action.coaching_session_id).await {
            Ok((_, relationship)) => relationship,
            Err(rejection) => return Ok(rejection.into_response()),
        };
    validate_assignees(&relationship, &request)?;
    CoachingRelationshipApi::ensure_assignees_are_members(
        app_state.db_conn_ref(),
        &relationship,
        request.assignee_ids.as_deref().unwrap_or_default(),
    )
    .await?;

    let action = ActionApi::create_with_assignees(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &app_state.config,
        &relationship,
        request.action,
        &user,
        request.assignee_ids,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::CREATED.into(), action)).into_response())
}

/// GET a particular Action specified by its id.
#[utoipa::path(
    get,
    path = "/actions/{id}",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Action id to retrieve")
    ),
    responses(
        (status = 200, description = "Successfully retrieved a specific Action by its id", body = domain::action::ActionForViewer),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Action not found"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn read(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    ActionAccess { action, .. }: ActionAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET Action by id: {}", action.id);

    let db = app_state.db_conn_ref();
    let assignee_ids = ActionApi::find_assignee_ids(db, action.id).await?;
    let action = ActionWithAssignees {
        action,
        assignee_ids,
    };
    let action = ActionReviewApi::one_for_viewer(db, user.id, action).await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), action)))
}

#[utoipa::path(
    put,
    path = "/actions/{id}",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Id of action to update"),
    ),
    request_body = ActionRequest,
    responses(
        (status = 200, description = "Successfully Updated Action", body = domain::action::ActionForViewer),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Action not found"),
        (status = 409, description = "An added assignee is no longer a member of the organization; `details.reason` is `assignee_not_a_member` (with `details.user_id` and `details.organization_id`)"),
        (status = 422, description = "An assignee outside the relationship, or a `goal_id` that doesn't exist or belongs to another relationship"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn update(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    ActionAccess {
        action,
        relationship,
    }: ActionAccess,
    State(app_state): State<AppState>,
    Json(request): Json<ActionRequest>,
) -> Result<impl IntoResponse, Error> {
    let id = action.id;
    debug!("PUT Update Action with id: {id}");

    validate_assignees(&relationship, &request)?;

    let edit = Edit {
        relationship: &relationship,
        assignee_ids: request.assignee_ids,
    };
    let action = ActionApi::update_with_assignees(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &app_state.config,
        id,
        request.action,
        &user,
        edit,
    )
    .await?;

    debug!("Updated Action: {action:?}");

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), action)))
}

#[utoipa::path(
    put,
    path = "/actions/{id}/status",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Id of action to update"),
        ("value" = String, Query, description = "New status: not_started, in_progress, completed, on_hold or wont_do"),
    ),
    responses(
        (status = 200, description = "Successfully Updated Action", body = domain::action::ActionForViewer),
        (status = 400, description = "Missing value"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Action not found"),
        (status = 405, description = "Method not allowed"),
        (status = 422, description = "Unknown status value"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn update_status(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    ActionAccess { action, .. }: ActionAccess,
    Query(params): Query<status::UpdateParams>,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let id = action.id;
    debug!("PUT Update Action Status with id: {id}");

    let action = ActionApi::update_status(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        id,
        params.status()?,
        user.id,
    )
    .await?;

    debug!("Updated Action: {action:?}");

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), action)))
}

#[utoipa::path(
    get,
    path = "/actions",
    params(
        ApiVersion,
        ("coaching_session_id" = Option<Uuid>, Query, description = "Filter by coaching_session_id"),
        ("goal_id" = Option<Uuid>, Query, description = "Filter by goal_id"),
        ("sort_by" = Option<crate::params::action::SortField>, Query, description = "Sort by field. Valid values: 'due_by', 'created_at', 'updated_at'. Must be provided with sort_order.", example = "due_by"),
        ("sort_order" = Option<crate::params::sort::SortOrder>, Query, description = "Sort order. Valid values: 'asc' (ascending), 'desc' (descending). Must be provided with sort_by.", example = "desc")
    ),
    responses(
        (status = 200, description = "Successfully retrieved all Actions", body = [domain::action::ActionForViewer]),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn index(
    CoachingSessionQueryAccess(session, _relationship): CoachingSessionQueryAccess,
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Query(params): Query<IndexParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET all Actions");
    debug!("Filter Params: {params:?}");

    // Apply default sorting parameters
    let mut params = params;
    params.coaching_session_id = session.id;
    IndexParams::apply_sort_defaults(
        &mut params.sort_by,
        &mut params.sort_order,
        SortField::DueBy,
    );

    let db = app_state.db_conn_ref();
    let actions = ActionApi::find_by_with_assignees(db, params).await?;
    let actions = ActionReviewApi::for_viewer(db, user.id, actions).await?;

    debug!("Found Actions: {actions:?}");

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), actions)))
}

/// Request body for marking an action reviewed.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    /// The `updated_at` of the action version the caller was shown, echoed as the server sent
    /// it. A later version stays unreviewed. Values carry microseconds; one cut to milliseconds
    /// is taken as the version stored in that millisecond.
    pub updated_at: DateTime<FixedOffset>,
}

/// POST mark an Action reviewed by the caller
///
/// Moves the caller's marker (`viewer_last_reviewed_at` on action reads) up to the version they
/// were shown: the earlier of the body's `updated_at` and the action's current one. Without a
/// body, up to the current version. The marker never moves back, and calling again is harmless.
#[utoipa::path(
    post,
    path = "/actions/{id}/review",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Id of the action to mark reviewed"),
    ),
    request_body(content = Option<ReviewRequest>, description = "Optional: the version the caller was shown"),
    responses(
        (status = 200, description = "Marked reviewed; the caller's marker before and after", body = domain::action_review::MarkReviewed),
        (status = 400, description = "A malformed body, or an `updated_at` that is not an RFC 3339 date-time"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant in the action's relationship"),
        (status = 404, description = "Action not found"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn review(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    ActionAccess { action, .. }: ActionAccess,
    State(app_state): State<AppState>,
    OptionalJson(request): OptionalJson<ReviewRequest>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST review Action {} by user {}", action.id, user.id);

    let marked = ActionReviewApi::mark_reviewed(
        app_state.db_conn_ref(),
        action.id,
        user.id,
        request.map(|request| request.updated_at),
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), marked)))
}

/// DELETE an Action specified by its primary key.
#[utoipa::path(
    delete,
    path = "/actions/{id}",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Action id to delete")
    ),
    responses(
        (status = 200, description = "Successfully deleted a certain Action by its id", body = serde_json::Value),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Action not found"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn delete(
    CompareApiVersion(_v): CompareApiVersion,
    ActionAccess { action, .. }: ActionAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let id = action.id;
    debug!("DELETE Action by id: {id}");

    ActionApi::delete_by_id(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        id,
    )
    .await?;
    Ok(Json(json!({"id": id})))
}

#[cfg(test)]
#[path = "action_controller_sqlite_tests.rs"]
mod sqlite_tests;
