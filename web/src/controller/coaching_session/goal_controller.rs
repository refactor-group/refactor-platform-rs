use std::collections::HashMap;

use crate::controller::ApiResponse;
use crate::error::WebErrorKind;
use crate::extractors::{
    authenticated_user::AuthenticatedUser,
    coaching_session_access::{CoachingSessionAccess, CoachingSessionContextAccess},
    coaching_session_goal_access::CoachingSessionGoalBatchAccess,
    compare_api_version::CompareApiVersion,
};
use crate::params::coaching_session::goal::{BatchIndexParams, LinkParams};
use crate::{AppState, Error};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::goal as GoalApi;
use domain::goals;
use domain::Id;
use service::config::ApiVersion;

use log::*;

/// POST link a goal to a coaching session
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/goals",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
    ),
    request_body = LinkParams,
    responses(
        (status = 201, description = "Successfully linked goal to session", body = domain::coaching_sessions_goals::Model),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Coaching session not found, or the goal doesn't exist or belongs to another relationship"),
        (status = 409, description = "Goal already linked to session"),
        (status = 422, description = "Unprocessable Entity"),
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
    CoachingSessionContextAccess(session, relationship): CoachingSessionContextAccess,
    State(app_state): State<AppState>,
    Json(params): Json<LinkParams>,
) -> Result<impl IntoResponse, Error> {
    let coaching_session_id = session.id;
    debug!(
        "POST Link goal {} to session {}",
        params.goal_id, coaching_session_id
    );

    let goal = GoalApi::find_by_id(app_state.db_conn_ref(), params.goal_id).await?;
    // A goal of another relationship is answered as one that doesn't exist.
    if goal.coaching_relationship_id != relationship.id {
        return Err(Error::Web(WebErrorKind::NotFound));
    }

    let link = GoalApi::link_to_coaching_session(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        coaching_session_id,
        params.goal_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::CREATED.into(), link)))
}

/// DELETE unlink a goal from a coaching session
#[utoipa::path(
    delete,
    path = "/coaching_sessions/{coaching_session_id}/goals/{goal_id}",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
        ("goal_id" = Uuid, Path, description = "Goal id to unlink from this session"),
    ),
    responses(
        (status = 200, description = "Successfully unlinked goal from session"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Link not found"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn delete(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionAccess(_session): CoachingSessionAccess,
    State(app_state): State<AppState>,
    Path((coaching_session_id, goal_id)): Path<(Id, Id)>,
) -> Result<impl IntoResponse, Error> {
    debug!("DELETE unlink goal {goal_id} from session {coaching_session_id}");

    GoalApi::unlink_goal_from_coaching_session(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        coaching_session_id,
        goal_id,
    )
    .await?;

    Ok(Json(serde_json::json!({"goal_id": goal_id})))
}

/// GET goals linked to a specific coaching session (eager-loaded)
#[utoipa::path(
    get,
    path = "/coaching_sessions/{coaching_session_id}/goals",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved goals linked to session", body = [domain::goals::Model]),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn index(
    CoachingSessionAccess(_session): CoachingSessionAccess,
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(_user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Path(coaching_session_id): Path<Id>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET goals linked to session {coaching_session_id}");

    let goals =
        GoalApi::find_goals_by_coaching_session_id(app_state.db_conn_ref(), coaching_session_id)
            .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), goals)))
}

/// GET goals for multiple coaching sessions at once, grouped by session ID.
///
/// Exactly one filter is required:
/// - `coaching_relationship_id`: goals for all sessions in the relationship
/// - `coaching_session_ids`: goals for specific sessions (comma-separated)
#[utoipa::path(
    get,
    path = "/coaching_sessions/goals",
    params(
        ApiVersion,
        ("coaching_relationship_id" = Option<Uuid>, Query, description = "Coaching relationship ID — fetch goals for all sessions in this relationship"),
        ("coaching_session_ids" = Option<String>, Query, description = "Comma-separated coaching session UUIDs"),
    ),
    responses(
        (status = 200, description = "Successfully retrieved goals grouped by session"),
        (status = 400, description = "Bad Request — exactly one filter required"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn batch_index(
    _access: CoachingSessionGoalBatchAccess,
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(_user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Query(params): Query<BatchIndexParams>,
) -> Result<impl IntoResponse, Error> {
    if !params.is_valid() {
        return Err(Error::Web(WebErrorKind::Input));
    }

    let session_ids = if let Some(relationship_id) = params.coaching_relationship_id {
        debug!("GET batch session goals for relationship {relationship_id}");
        GoalApi::find_session_ids_by_coaching_relationship_id(
            app_state.db_conn_ref(),
            relationship_id,
        )
        .await?
    } else {
        debug!(
            "GET batch session goals for {} specific sessions",
            params.coaching_session_ids.len()
        );
        params.coaching_session_ids
    };

    let mut session_goals: HashMap<Id, Vec<goals::Model>> =
        GoalApi::find_goals_grouped_by_session_ids(app_state.db_conn_ref(), &session_ids).await?;

    // Ensure every requested session ID has an entry so the frontend can
    // distinguish "no goals" (empty vec) from "data not loaded yet" (missing key).
    for id in &session_ids {
        session_goals.entry(*id).or_default();
    }

    Ok(Json(ApiResponse::new(
        StatusCode::OK.into(),
        serde_json::json!({ "session_goals": session_goals }),
    )))
}

#[cfg(test)]
#[path = "goal_controller_sqlite_tests.rs"]
mod sqlite_tests;
