use axum::{
    extract::{FromRef, FromRequestParts},
    http::request::Parts,
};
use domain::coaching_relationships;
use domain::coaching_session_cancellation::{self as CancellationApi, Model};

use crate::{
    extractors::{
        caller_and_found, coaching_relationship_access::authorize_relationship, RejectionType,
    },
    AppState,
};

/// For marking a cancellation notice seen: loads the `{id}` notice and admits the caller only
/// if they are a participant of its relationship still in its organization. 404 when the
/// notice doesn't exist, 403 otherwise refused. Yields the notice and its relationship.
pub(crate) struct CoachingSessionCancellationAccess(pub Model, pub coaching_relationships::Model);

impl<S> FromRequestParts<S> for CoachingSessionCancellationAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = RejectionType;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        let (user, cancellation) = caller_and_found(parts, &state, async |db, id| {
            CancellationApi::find_by_id(db, id).await
        })
        .await?;
        let relationship =
            authorize_relationship(&state, &user, cancellation.coaching_relationship_id).await?;
        Ok(CoachingSessionCancellationAccess(
            cancellation,
            relationship,
        ))
    }
}

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "coaching_session_cancellation_access_tests.rs"]
mod tests;
