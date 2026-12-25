pub(crate) mod action_access;
pub(crate) mod agreement_access;
pub(crate) mod authenticated_user;
pub(crate) mod coaching_relationship_access;
pub(crate) mod coaching_session_access;
pub(crate) mod coaching_session_cancellation_access;
pub(crate) mod coaching_session_goal_access;
pub(crate) mod coaching_session_image_access;
pub(crate) mod coaching_session_request_access;
pub(crate) mod coaching_session_series_access;
pub(crate) mod coaching_session_topic_access;
pub(crate) mod compare_api_version;
pub(crate) mod goal_access;
pub(crate) mod optional_json;
pub(crate) mod organization_admin_access;
pub(crate) mod organization_member_access;
pub(crate) mod organization_user_access;
pub(crate) mod search_access;
pub(crate) mod super_admin_access;
pub(crate) mod svix_signature;
pub(crate) mod transcript_suggestion_access;
pub(crate) mod user_actions_access;
pub(crate) mod user_busy_times_access;
pub(crate) mod user_self_access;

#[cfg(test)]
#[cfg(feature = "mock")]
pub(crate) mod relationship_access_test_support;

#[cfg(test)]
#[cfg(feature = "mock")]
mod session_renewal_tests;

use axum::{
    extract::{FromRequestParts, Path},
    http::{request::Parts, StatusCode},
    response::{IntoResponse, Response},
};
use domain::coaching_session::{Found, Gone};
use domain::error::Error as DomainError;
use domain::{coaching_relationships, users, Id};
use sea_orm::DatabaseConnection;
use std::collections::HashMap;

use crate::extractors::authenticated_user::AuthenticatedUser;
use crate::{AppState, Error};

type RejectionType = Rejection;

/// An extractor's refusal: most are a status with a plain-text reason, built from a
/// `(StatusCode, String)`; a cancelled session's 410 carries a JSON body instead.
pub struct Rejection(Box<Response>);

impl Rejection {
    pub(crate) fn status(&self) -> StatusCode {
        self.0.status()
    }
}

impl From<(StatusCode, String)> for Rejection {
    fn from(rejection: (StatusCode, String)) -> Self {
        Self(Box::new(rejection.into_response()))
    }
}

impl From<DomainError> for Rejection {
    fn from(err: DomainError) -> Self {
        Self(Box::new(Error::Domain(err).into_response()))
    }
}

/// Lets a handler that authorizes an id from its body answer a refusal with `?`.
impl From<Rejection> for Error {
    fn from(rejection: Rejection) -> Self {
        Error::Rejected(rejection)
    }
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl std::fmt::Debug for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Rejection").field(&self.status()).finish()
    }
}

/// Parses a UUID path segment, mapping a missing or malformed value to a 400.
/// Shared across extractors so `{topic_id}`/`{user_id}`/etc. parsing stays uniform.
pub(crate) fn parse_path_id(
    params: &HashMap<String, String>,
    key: &str,
) -> Result<Id, RejectionType> {
    params
        .get(key)
        .ok_or_else(|| (StatusCode::BAD_REQUEST, format!("Missing {key} in path")))?
        .parse::<Id>()
        .map_err(|_| (StatusCode::BAD_REQUEST, format!("Invalid {key}")).into())
}

/// Resolves the request's `Path` map then parses `key` as a UUID, mapping any
/// failure to a 400. `Path` reads from request extensions, so the state is unused.
pub(crate) async fn parse_path_id_from_parts(
    parts: &mut Parts,
    key: &str,
) -> Result<Id, RejectionType> {
    let Path(path_params) = Path::<HashMap<String, String>>::from_request_parts(parts, &())
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "Invalid path parameters".to_string(),
            )
        })?;
    parse_path_id(&path_params, key)
}

/// The uniform 404 rejection: an inaccessible resource looks identical to a missing one.
pub(crate) fn not_found() -> RejectionType {
    (StatusCode::NOT_FOUND, "NOT FOUND".to_string()).into()
}

/// The uniform 403 rejection.
pub(crate) fn forbidden() -> RejectionType {
    (StatusCode::FORBIDDEN, "FORBIDDEN".to_string()).into()
}

/// The live resource `found`, or for a cancelled one its 410 to a participant of
/// `relationship` still in its organization, and to anyone else the 403 a live one would give.
pub(crate) fn live_or_gone<Live, Cancelled: Gone>(
    found: Found<Live, Cancelled>,
    relationship: &coaching_relationships::Model,
    user: &users::Model,
) -> Result<Live, RejectionType> {
    match found {
        Found::Cancelled(_) if !relationship.is_participant_and_member(user) => Err(forbidden()),
        found => Ok(found.live()?),
    }
}

/// A failed lookup, answered with the status the app gives that error anywhere else.
pub(crate) fn lookup_rejection(err: DomainError) -> RejectionType {
    let status = Error::Domain(err).into_response().status();
    (
        status,
        status.canonical_reason().unwrap_or_default().to_uppercase(),
    )
        .into()
}

/// The authenticated caller and the row `find` loads for the `{id}` path segment; a failed
/// lookup is refused with the status that error gets anywhere else.
pub(crate) async fn caller_and_found<M, E: Into<DomainError>>(
    parts: &mut Parts,
    state: &AppState,
    find: impl AsyncFnOnce(&DatabaseConnection, Id) -> Result<M, E>,
) -> Result<(users::Model, M), RejectionType> {
    let AuthenticatedUser(user) = AuthenticatedUser::from_request_parts(parts, state).await?;
    let id = parse_path_id_from_parts(parts, "id").await?;
    let found = find(state.db_conn_ref(), id)
        .await
        .map_err(|e| lookup_rejection(e.into()))?;
    Ok((user, found))
}
