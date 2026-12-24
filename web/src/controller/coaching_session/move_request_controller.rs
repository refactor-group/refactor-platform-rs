use crate::controller::ApiResponse;
use crate::extractors::{
    authenticated_user::AuthenticatedUser,
    coaching_session_access::{
        CoachingSessionAccess, CoachingSessionMoveAccess, CoachingSessionSchedulingAccess,
    },
    compare_api_version::CompareApiVersion,
    optional_json::OptionalJson,
};
use crate::params::coaching_session::move_request::{AskParams, DeclineParams};
use crate::{AppState, Error};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::coaching_session_move_request as MoveRequestApi;
use domain::Id;
use log::*;
use service::config::ApiVersion;

/// POST ask to move a coaching session to a new start
///
/// A participant whose seat can't schedule the session, the coachee of a coaching
/// relationship, asks the coach to move it to `requested_start`, keeping its length. A pending
/// request of theirs on the session is replaced, becoming `withdrawn`. Both participants are
/// told through their event streams. The coach is emailed if the request is still pending
/// after a short wait.
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/move_requests",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
    ),
    request_body = AskParams,
    responses(
        (status = 201, description = "The request was made, `pending`; the transport status is 200 and the envelope's `status_code` 201", body = domain::coaching_session_move_requests::Model),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant still in the organization, or may schedule the session and so moves it directly"),
        (status = 404, description = "Coaching session not found"),
        (status = 409, description = "`details.reason` is `session_started` (the session has started), `participant_not_a_member` (the coach is no longer in the organization, with `details.user_id` and `details.organization_id`), `inside_notice_period` (the session starts sooner than the coach's notice allows, with `details.notice_hours`) or `coach_busy` (another session of the coach, in any of their organizations, overlaps the requested start for this session's length; no other details)"),
        (status = 422, description = "`error` is `validation_error`: `details.reason` is `requested_start_in_past` (the requested start has passed) or `requested_start_unchanged` (it is the session's own start); a `note` over 500 characters carries no `details`"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn create(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionMoveAccess(session, permit): CoachingSessionMoveAccess,
    State(app_state): State<AppState>,
    Json(params): Json<AskParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST move request for session {}", session.id);

    let request = MoveRequestApi::ask(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &permit,
        &session,
        params.requested_start,
        params.note,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::CREATED.into(), request)))
}

/// POST take back a pending move request
///
/// Only the participant who asked may withdraw it, even inside the coach's notice period.
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/withdraw",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
        ("move_request_id" = Uuid, Path, description = "Move request id"),
    ),
    responses(
        (status = 200, description = "The request, now `withdrawn`", body = domain::coaching_session_move_requests::Model),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant still in the organization, or did not make the request"),
        (status = 404, description = "Coaching session not found, or the request is not one of this session's"),
        (status = 409, description = "`details.reason` is `move_request_not_pending` (already answered, withdrawn or lapsed, with `details.status`) or `session_started` (the session has started)"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn withdraw(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionAccess(session): CoachingSessionAccess,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Path((_coaching_session_id, move_request_id)): Path<(Id, Id)>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST withdraw move request {move_request_id}");

    let request = MoveRequestApi::withdraw(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &user,
        &session,
        move_request_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), request)))
}

/// POST accept a move request, moving the session
///
/// The session moves to the requested start, keeping its length, as if the coach had moved it
/// themselves: the participants are emailed once the change settles.
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/accept",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
        ("move_request_id" = Uuid, Path, description = "Move request id"),
    ),
    responses(
        (status = 200, description = "The request, now `accepted`; the session starts at its `requested_start`", body = domain::coaching_session_move_requests::Model),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller may not schedule the session"),
        (status = 404, description = "Coaching session not found, or the request is not one of this session's"),
        (status = 409, description = "`details.reason` is `move_request_not_pending` (already answered, withdrawn or lapsed, with `details.status`), `session_started` (the session has started), `requested_time_passed` (the requested start has passed) or `participant_not_a_member` (a participant is no longer in the organization, with `details.user_id` and `details.organization_id`)"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn accept(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionSchedulingAccess(session, permit): CoachingSessionSchedulingAccess,
    State(app_state): State<AppState>,
    Path((_coaching_session_id, move_request_id)): Path<(Id, Id)>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST accept move request {move_request_id}");

    let request = MoveRequestApi::accept(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &permit,
        &session,
        move_request_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), request)))
}

/// POST decline a move request
///
/// The session stays where it is. The body is optional: a `note` tells the requester why, and
/// is returned as `answer_note`. The requester is emailed the decline, with any note, and sees
/// it on the session until they mark it seen.
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/decline",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
        ("move_request_id" = Uuid, Path, description = "Move request id"),
    ),
    request_body(content = Option<DeclineParams>, description = "Optional: a note to the requester"),
    responses(
        (status = 200, description = "The request, now `declined`, with the note as `answer_note`", body = domain::coaching_session_move_requests::Model),
        (status = 400, description = "A malformed body"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller may not schedule the session"),
        (status = 404, description = "Coaching session not found, or the request is not one of this session's"),
        (status = 409, description = "`details.reason` is `move_request_not_pending` (already answered, withdrawn or lapsed, with `details.status`) or `session_started` (the session has started)"),
        (status = 422, description = "`error` is `validation_error`: a `note` over 500 characters; it carries no `details`"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn decline(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionSchedulingAccess(session, permit): CoachingSessionSchedulingAccess,
    State(app_state): State<AppState>,
    Path((_coaching_session_id, move_request_id)): Path<(Id, Id)>,
    OptionalJson(params): OptionalJson<DeclineParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST decline move request {move_request_id}");

    let request = MoveRequestApi::decline(
        app_state.db_conn_ref(),
        &app_state.config,
        app_state.event_publisher.as_ref(),
        &permit,
        &session,
        move_request_id,
        params.and_then(|params| params.note),
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), request)))
}

/// POST mark how a move request ended as seen
///
/// The requester's own request that was accepted, declined, or lapsed because the session was
/// moved elsewhere stops showing on the session's reads. Only an accepted, declined or lapsed
/// request is marked; otherwise nothing changes. Idempotent: the first time seen is kept.
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/seen",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
        ("move_request_id" = Uuid, Path, description = "Move request id"),
    ),
    responses(
        (status = 204, description = "Marked seen, or nothing changed because the request is not accepted, declined or lapsed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant still in the organization, or did not make the request"),
        (status = 404, description = "Coaching session not found, or the request is not one of this session's"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn seen(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionAccess(session): CoachingSessionAccess,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Path((_coaching_session_id, move_request_id)): Path<(Id, Id)>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST mark move request {move_request_id} seen");

    MoveRequestApi::mark_seen(app_state.db_conn_ref(), &user, &session, move_request_id).await?;

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[path = "move_request_controller_sqlite_tests.rs"]
mod sqlite_tests;
