use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use domain::action::{ActionWithAssignees, Reassignment};
use domain::{
    action as ActionApi, actions::Model, coaching_relationship as CoachingRelationshipApi,
    coaching_relationships, goal as GoalApi, Id,
};
use log::*;
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use serde_json::json;
use service::config::ApiVersion;
use utoipa::ToSchema;

use crate::controller::ApiResponse;
use crate::error::WebErrorKind;
use crate::extractors::{
    action_access::ActionAccess,
    authenticated_user::AuthenticatedUser,
    coaching_session_access::{authorize_session, CoachingSessionQueryAccess},
    compare_api_version::CompareApiVersion,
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

/// Refuses assignees who are not the relationship's coach or coachee (422), and a goal from
/// another relationship as one that doesn't exist (404), before anything is written.
async fn validate_links(
    db: &DatabaseConnection,
    relationship: &coaching_relationships::Model,
    request: &ActionRequest,
) -> Result<(), Error> {
    let assignees_in_relationship = request
        .assignee_ids
        .iter()
        .flatten()
        .all(|id| relationship.includes_user(*id));
    if !assignees_in_relationship {
        return Err(Error::validation(
            "assignee_ids must name participants in the action's relationship.",
        ));
    }

    let Some(goal_id) = request.action.goal_id else {
        return Ok(());
    };
    let goal = GoalApi::find_by_id(db, goal_id).await?;
    if goal.coaching_relationship_id != relationship.id {
        return Err(Error::Web(WebErrorKind::NotFound));
    }
    Ok(())
}

/// POST create a new Action
#[utoipa::path(
    post,
    path = "/actions",
    params(ApiVersion),
    request_body = ActionRequest,
    responses(
        (status = 201, description = "Successfully Created a New Action", body = domain::action::ActionWithAssignees),
        (status = 409, description = "An assignee is no longer a member of the organization; `details.reason` is `assignee_not_a_member` (with `details.user_id` and `details.organization_id`)"),
        (status= 422, description = "Unprocessable Entity"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Coaching session not found, or `goal_id` names a goal that doesn't exist or belongs to another relationship"),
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
    validate_links(app_state.db_conn_ref(), &relationship, &request).await?;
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
        (status = 200, description = "Successfully retrieved a specific Action by its id", body = domain::action::ActionWithAssignees),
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
    ActionAccess { action, .. }: ActionAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET Action by id: {}", action.id);

    let assignee_ids = ActionApi::find_assignee_ids(app_state.db_conn_ref(), action.id).await?;
    let action = ActionWithAssignees {
        action,
        assignee_ids,
    };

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
        (status = 200, description = "Successfully Updated Action", body = domain::action::ActionWithAssignees),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Action not found, or `goal_id` names a goal that doesn't exist or belongs to another relationship"),
        (status = 409, description = "An added assignee is no longer a member of the organization; `details.reason` is `assignee_not_a_member` (with `details.user_id` and `details.organization_id`)"),
        (status = 422, description = "Unprocessable Entity"),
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

    validate_links(app_state.db_conn_ref(), &relationship, &request).await?;

    let reassignment = request.assignee_ids.map(|assignee_ids| Reassignment {
        relationship: &relationship,
        assignee_ids,
    });
    let action = ActionApi::update_with_assignees(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &app_state.config,
        id,
        request.action,
        &user,
        reassignment,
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
        (status = 200, description = "Successfully Updated Action", body = domain::actions::Model),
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
    AuthenticatedUser(_user): AuthenticatedUser,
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
        (status = 200, description = "Successfully retrieved all Actions", body = [domain::action::ActionWithAssignees]),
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
    AuthenticatedUser(_user): AuthenticatedUser,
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

    let actions = ActionApi::find_by_with_assignees(app_state.db_conn_ref(), params).await?;

    debug!("Found Actions: {actions:?}");

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), actions)))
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
