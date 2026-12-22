use crate::controller::ApiResponse;
use crate::extractors::{
    coaching_session_access::{CoachingSessionAccess, CoachingSessionContextAccess},
    compare_api_version::CompareApiVersion,
};
use crate::{AppState, Error};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::meeting_recording as MeetingRecordingApi;
use log::*;
use serde::Deserialize;
use service::config::ApiVersion;
use utoipa::ToSchema;

#[derive(Debug, Deserialize, ToSchema)]
pub struct StartRecordingParams {
    /// The meeting to send the bot to. Must be an https link.
    pub meeting_url: String,
}

/// GET the current recording status and artifact URLs for a coaching session
#[utoipa::path(
    get,
    path = "/coaching_sessions/{coaching_session_id}/meeting_recording",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
    ),
    responses(
        (status = 200, description = "The session's latest recording, or null when it has none", body = Option<domain::meeting_recording::Model>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn read(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionAccess(session): CoachingSessionAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let coaching_session_id = session.id;
    debug!("GET meeting_recording for session {}", coaching_session_id);

    let recording = MeetingRecordingApi::find_latest_by_coaching_session(
        app_state.db_conn_ref(),
        coaching_session_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), recording)))
}

/// POST create a Recall.ai bot and start recording a coaching session
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/meeting_recording",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
    ),
    request_body = StartRecordingParams,
    responses(
        (status = 201, description = "Recording bot created and joined meeting"),
        (status = 401, description = "Unauthorized"),
        (status = 409, description = "An active recording already exists for this session (`details.reason` is `recording_already_active`), or the session's organization is archived (`error` is `organization_archived`, no `details`)"),
        (status = 422, description = "`error` is `validation_error`: `meeting_url` is not an https link, empty included; no bot is sent"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn create(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionContextAccess(session, relationship): CoachingSessionContextAccess,
    State(app_state): State<AppState>,
    Json(params): Json<StartRecordingParams>,
) -> Result<impl IntoResponse, Error> {
    let coaching_session_id = session.id;
    debug!("POST meeting_recording for session {}", coaching_session_id);

    let recording = MeetingRecordingApi::start(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        app_state.recording_bot_provider.clone(),
        coaching_session_id,
        &relationship,
        &params.meeting_url,
    )
    .await?;

    Ok(Json(ApiResponse::new(
        StatusCode::CREATED.into(),
        recording,
    )))
}

/// DELETE stop the active recording bot for a coaching session
#[utoipa::path(
    delete,
    path = "/coaching_sessions/{coaching_session_id}/meeting_recording",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
    ),
    responses(
        (status = 200, description = "Recording bot stopped, or the latest recording unchanged when it had already ended"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "No active recording found for this session"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn delete(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionAccess(session): CoachingSessionAccess,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let coaching_session_id = session.id;
    debug!(
        "DELETE meeting_recording for session {}",
        coaching_session_id
    );

    let recording = MeetingRecordingApi::stop(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        app_state.recording_bot_provider.as_deref(),
        coaching_session_id,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), recording)))
}

#[cfg(test)]
#[path = "meeting_recording_controller_sqlite_tests.rs"]
mod sqlite_tests;
