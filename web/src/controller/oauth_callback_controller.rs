//! Controller for OAuth authentication flows and connection management.
//!
//! Handles Google OAuth for Google Meet integration.
//!
//! Note: The authorize/callback endpoints don't use CompareApiVersion because they work via
//! browser redirects which cannot set custom headers.

use crate::{AppState, Error};

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect};

use domain::meeting_provider::Provider;
use domain::{oauth_connection, Id};
use serde::Deserialize;

use crate::error::WebErrorKind;

/// Query parameters for OAuth callback
#[derive(Debug, Deserialize)]
pub struct OAuthCallback {
    pub code: String,
    pub state: Option<String>,
}

/// GET /oauth/{provider}/callback
///
/// Handles the OAuth callback from a provider after user authorization.
/// Note: This endpoint doesn't require x-version header as it's called via the provider's redirect.
#[utoipa::path(
    get,
    path = "/oauth/{provider}/callback",
    params(
        ("provider" = Provider, Path, description = "OAuth provider (e.g. google)"),
        ("code" = String, Query, description = "Authorization code from Provider"),
        ("state" = Option<String>, Query, description = "CSRF state token"),
    ),
    responses(
        (status = 302, description = "Redirect to settings page on success"),
        (status = 400, description = "Invalid callback parameters"),
        (status = 500, description = "Token exchange failed"),
    )
)]
pub async fn callback(
    State(app_state): State<AppState>,
    Query(params): Query<OAuthCallback>,
    Path(provider): Path<Provider>,
) -> Result<impl IntoResponse, Error> {
    let state_token = params
        .state
        .as_deref()
        .ok_or(Error::Web(WebErrorKind::Input))?;

    let state_data = app_state
        .oauth_state_manager
        .validate(state_token)
        .ok_or(Error::Web(WebErrorKind::Input))?;

    let user_id: Id = state_data
        .metadata
        .get("user_id")
        .ok_or(Error::Web(WebErrorKind::Input))?
        .parse()
        .map_err(|_| Error::Web(WebErrorKind::Input))?;

    let redirect_url = oauth_connection::exchange_and_store_tokens(
        app_state.db_conn_ref(),
        &app_state.config,
        user_id,
        &params.code,
        provider,
    )
    .await?;

    Ok(Redirect::temporary(&redirect_url))
}
