//! Notes each signed-in request as activity, in memory only.

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use axum_login::AuthSession;
use chrono::Utc;

use crate::AppState;

/// Notes the signed-in user's request in the activity recorder, then runs the request.
///
/// Never touches the database; the `user-activity` job writes what was noted.
pub async fn record_activity(
    State(app_state): State<AppState>,
    auth_session: AuthSession<domain::user::Backend>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(user) = auth_session.user().await {
        app_state.user_activity.saw(user.id, Utc::now().into());
    }
    next.run(request).await
}

#[cfg(test)]
#[path = "user_activity_sqlite_tests.rs"]
mod sqlite_tests;
