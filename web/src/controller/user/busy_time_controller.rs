use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use chrono::Utc;
use domain::busy_time as BusyTimeApi;
use service::config::ApiVersion;

use crate::controller::ApiResponse;
use crate::extractors::{
    compare_api_version::CompareApiVersion, user_busy_times_access::UserBusyTimesAccess,
};
use crate::params::user::busy_time::IndexParams;
use crate::{AppState, Error};

/// GET when another user is busy within a window.
///
/// Callable by someone who shares a coaching or colleague relationship with `user_id` while
/// both are still members of its organization; never by the user themselves, and a super
/// admin gets no exception. Only the start and end of each of the user's sessions leave:
/// no title, relationship or other party. `from` is clamped up to now and `to` down to 90
/// days from now; the clamped window may span at most 42 days. Each session is trimmed to
/// the window, then overlapping or touching ones are merged, earliest first.
/// `except_session_id` is left out only when it is a session of a relationship the caller
/// and the user share; any other id is ignored.
#[utoipa::path(
    get,
    path = "/users/{user_id}/busy_times",
    params(
        ApiVersion,
        ("user_id" = Uuid, Path, description = "The user whose busy times to return"),
        ("from" = String, Query, description = "Start of the window: UTC with no offset (e.g. '2026-12-30T15:00:00') or RFC 3339 with one. Clamped up to now."),
        ("to" = String, Query, description = "End of the window, in the same forms as `from`. Clamped down to 90 days from now."),
        ("except_session_id" = Option<Uuid>, Query, description = "A session to leave out, such as the one being moved. Ignored unless it is a session the caller and the user share.")
    ),
    responses(
        (status = 200, description = "The clamped window and the user's merged busy blocks within it, earliest first", body = domain::busy_time::Report),
        (status = 400, description = "Bad Request (`invalid_busy_times_window`): `from` or `to` missing or not a datetime; nothing left of the window after clamping; a clamped window longer than 42 days; or an `except_session_id` that is not a UUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden: the caller is the user, or shares no relationship with them in which both are members"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn index(
    CompareApiVersion(_v): CompareApiVersion,
    UserBusyTimesAccess(viewer): UserBusyTimesAccess,
    State(app_state): State<AppState>,
    Query(params): Query<IndexParams>,
) -> Result<impl IntoResponse, Error> {
    let (window, except_session_id) = params.compile(Utc::now().naive_utc())?;
    let report =
        BusyTimeApi::find(app_state.db_conn_ref(), &viewer, window, except_session_id).await?;

    Ok(Json(ApiResponse::new(StatusCode::OK.into(), report)))
}

#[cfg(test)]
#[path = "busy_time_controller_sqlite_tests.rs"]
mod sqlite_tests;
