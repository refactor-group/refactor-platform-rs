use axum::{
    extract::{FromRef, FromRequestParts},
    http::request::Parts,
};
use domain::{
    coaching_relationships::{self, SchedulingPermit},
    coaching_session_request as SessionRequestApi, coaching_session_requests, users,
};

use crate::{
    extractors::{
        authenticated_user::AuthenticatedUser,
        coaching_relationship_access::{authorize_permit, authorize_relationship},
        lookup_rejection, parse_path_id_from_parts, RejectionType,
    },
    AppState,
};

/// For routes the requester acts on (withdraw, mark seen): loads the `{id}` session request
/// and admits the caller only if they are a participant of its relationship still in its
/// organization. 404 when the request doesn't exist, 403 otherwise refused. Yields the request
/// and its relationship.
pub(crate) struct CoachingSessionRequestAccess(
    pub coaching_session_requests::Model,
    pub coaching_relationships::Model,
);

/// For routes that answer a session request (accept, decline): loads the `{id}` request and
/// issues the caller a scheduling permit for its relationship. 404 when the request doesn't
/// exist, 403 when the caller may not schedule there.
pub(crate) struct CoachingSessionRequestSchedulingAccess(
    pub coaching_session_requests::Model,
    pub SchedulingPermit,
);

impl<S> FromRequestParts<S> for CoachingSessionRequestAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = RejectionType;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        let (user, request) = caller_and_request(parts, &state).await?;
        let relationship =
            authorize_relationship(&state, &user, request.coaching_relationship_id).await?;
        Ok(CoachingSessionRequestAccess(request, relationship))
    }
}

impl<S> FromRequestParts<S> for CoachingSessionRequestSchedulingAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = RejectionType;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        let (user, request) = caller_and_request(parts, &state).await?;
        let permit = authorize_permit(&state, &user, request.coaching_relationship_id).await?;
        Ok(CoachingSessionRequestSchedulingAccess(request, permit))
    }
}

/// The authenticated caller and the session request named by `{id}` in the path; a failed
/// lookup is refused with the status that error gets anywhere else.
async fn caller_and_request(
    parts: &mut Parts,
    state: &AppState,
) -> Result<(users::Model, coaching_session_requests::Model), RejectionType> {
    let AuthenticatedUser(user) = AuthenticatedUser::from_request_parts(parts, state).await?;
    let request_id = parse_path_id_from_parts(parts, "id").await?;
    let request = SessionRequestApi::find_by_id(state.db_conn_ref(), request_id)
        .await
        .map_err(|e| lookup_rejection(e.into()))?;
    Ok((user, request))
}

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "coaching_session_request_access_tests.rs"]
mod tests;
