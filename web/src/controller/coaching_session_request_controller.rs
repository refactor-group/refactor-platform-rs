use crate::controller::ApiResponse;
use crate::extractors::{
    authenticated_user::AuthenticatedUser,
    coaching_relationship_access::authorize_permit,
    coaching_session_request_access::{
        CoachingSessionRequestAccess, CoachingSessionRequestSchedulingAccess,
    },
    compare_api_version::CompareApiVersion,
    optional_json::OptionalJson,
};
use crate::params::coaching_session_request::{AskParams, DeclineParams};
use crate::{AppState, Error};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::coaching_relationships::AskPermit;
use domain::coaching_session_request as SessionRequestApi;
use log::*;
use service::config::ApiVersion;

/// POST ask a coach for a new coaching session
///
/// The coachee of a coaching relationship asks their coach for a session at `requested_start`,
/// as long as the coach's default session length. The relationship's pending request, if any,
/// is replaced, becoming `withdrawn`. Both participants are told through their event streams.
#[utoipa::path(
    post,
    path = "/coaching_session_requests",
    params(ApiVersion),
    request_body = AskParams,
    responses(
        (status = 201, description = "The request was made, `pending`; the transport status is 200 and the envelope's `status_code` 201", body = domain::coaching_session_request::View),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant still in the organization, or may schedule the relationship's sessions (a coach or a colleague) and so schedules directly"),
        (status = 404, description = "Coaching relationship not found"),
        (status = 409, description = "The organization is archived (`error` is `organization_archived`, no `details`), or `details.reason` is `participant_not_a_member` (the coach is no longer in the organization, with `details.user_id` and `details.organization_id`), `inside_notice_period` (the requested start is sooner than the coach's notice allows, with `details.notice_hours`), `coach_busy` (a session of the coach, in any of their organizations, overlaps the requested start for the coach's default session length; no other details) or `session_request_not_pending` (`replaces_request_id` names one of the relationship's requests that already ended, with `details.status`)"),
        (status = 422, description = "`error` is `validation_error`: `details.reason` is `requested_start_in_past` (the requested start has passed) or `invalid_session_request` (`replaces_request_id` names no request of this relationship); a `note` over 500 characters carries no `details`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn create(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Json(params): Json<AskParams>,
) -> Result<impl IntoResponse, Error> {
    debug!(
        "POST session request in relationship {}",
        params.coaching_relationship_id
    );

    let permit: AskPermit =
        authorize_permit(&app_state, &user, params.coaching_relationship_id).await?;

    let request = SessionRequestApi::ask(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &permit,
        params.requested_start,
        params.note,
        params.replaces_request_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::CREATED.into(), request)))
}

/// POST take back a pending session request
///
/// Only the participant who asked may withdraw it, even inside the coach's notice period.
#[utoipa::path(
    post,
    path = "/coaching_session_requests/{id}/withdraw",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Session request id"),
    ),
    responses(
        (status = 200, description = "The request, now `withdrawn`", body = domain::coaching_session_request::View),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant still in the organization, or did not make the request"),
        (status = 404, description = "Session request not found"),
        (status = 409, description = "`details.reason` is `session_request_not_pending` (already answered, withdrawn or lapsed, with `details.status`)"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn withdraw(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionRequestAccess(request, relationship): CoachingSessionRequestAccess,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST withdraw session request {}", request.id);

    let request = SessionRequestApi::withdraw(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &user,
        &relationship,
        request.id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), request)))
}

/// POST accept a session request, scheduling the session
///
/// Creates the session the request asks for, at its requested start and length, as if the
/// caller had scheduled it themselves: the same meeting link, invite and event.
#[utoipa::path(
    post,
    path = "/coaching_session_requests/{id}/accept",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Session request id"),
    ),
    responses(
        (status = 200, description = "The request, now `accepted`, with the new session as `coaching_session_id`", body = domain::coaching_session_request::View),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller may not schedule the relationship's sessions"),
        (status = 404, description = "Session request not found"),
        (status = 409, description = "The organization is archived (`error` is `organization_archived`, no `details`), or `details.reason` is `session_request_not_pending` (already answered, withdrawn or lapsed, with `details.status`), `requested_time_passed` (the requested start has passed) or `participant_not_a_member` (a participant is no longer in the organization, with `details.user_id` and `details.organization_id`)"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn accept(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionRequestSchedulingAccess(request, permit): CoachingSessionRequestSchedulingAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST accept session request {}", request.id);

    let request = SessionRequestApi::accept(
        app_state.db_conn_ref(),
        &app_state.config,
        app_state.event_publisher.as_ref(),
        &permit,
        request,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), request)))
}

/// POST decline a session request
///
/// No session is scheduled. The body is optional: a `note` tells the requester why, and is
/// returned as `answer_note`. The requester is emailed the decline, with any note, and sees it
/// until they mark it seen.
#[utoipa::path(
    post,
    path = "/coaching_session_requests/{id}/decline",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Session request id"),
    ),
    request_body(content = Option<DeclineParams>, description = "Optional: a note to the requester"),
    responses(
        (status = 200, description = "The request, now `declined`, with the note as `answer_note`", body = domain::coaching_session_request::View),
        (status = 400, description = "A malformed body"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller may not schedule the relationship's sessions"),
        (status = 404, description = "Session request not found"),
        (status = 409, description = "`details.reason` is `session_request_not_pending` (already answered, withdrawn or lapsed, with `details.status`)"),
        (status = 422, description = "`error` is `validation_error`: a `note` over 500 characters; it carries no `details`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn decline(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionRequestSchedulingAccess(request, permit): CoachingSessionRequestSchedulingAccess,
    State(app_state): State<AppState>,
    OptionalJson(params): OptionalJson<DeclineParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST decline session request {}", request.id);

    let request = SessionRequestApi::decline(
        app_state.db_conn_ref(),
        &app_state.config,
        app_state.event_publisher.as_ref(),
        &permit,
        request.id,
        params.and_then(|params| params.note),
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), request)))
}

/// POST mark how a session request ended as seen
///
/// The requester's own request that was accepted, declined, or lapsed because the coach
/// scheduled another time stops showing on their requests read. Only an accepted, declined or
/// lapsed request is marked; otherwise nothing changes. Idempotent: the first time seen is kept.
#[utoipa::path(
    post,
    path = "/coaching_session_requests/{id}/seen",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Session request id"),
    ),
    responses(
        (status = 204, description = "Marked seen, or nothing changed because the request is not accepted, declined or lapsed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "The caller is not a participant still in the organization, or did not make the request"),
        (status = 404, description = "Session request not found"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn seen(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionRequestAccess(request, relationship): CoachingSessionRequestAccess,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST mark session request {} seen", request.id);

    SessionRequestApi::mark_seen(app_state.db_conn_ref(), &user, &relationship, request.id).await?;

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[path = "coaching_session_request_controller_sqlite_tests.rs"]
mod sqlite_tests;
