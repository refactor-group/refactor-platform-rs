use axum::{
    async_trait,
    extract::{FromRef, FromRequestParts, Query},
    http::request::Parts,
};
use domain::coaching_session::{self as CoachingSessionApi, Found};
use domain::{users, Id};

use crate::{
    extractors::{
        authenticated_user::AuthenticatedUser,
        coaching_relationship_access::authorize_relationship, forbidden, lookup_rejection,
        not_found, RejectionType,
    },
    params::coaching_session::goal::BatchIndexParams,
    AppState,
};

/// Authorizes the batch session-goals read.
///
/// With `coaching_relationship_id`, the caller must be in that relationship. Otherwise every
/// id in `coaching_session_ids` must be a session of theirs; the first refusal wins. An empty
/// filter passes here so the handler answers it with a 400. Yields nothing.
pub(crate) struct CoachingSessionGoalBatchAccess;

#[async_trait]
impl<S> FromRequestParts<S> for CoachingSessionGoalBatchAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = RejectionType;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        let AuthenticatedUser(user) = AuthenticatedUser::from_request_parts(parts, &state).await?;

        let Query(params) = Query::<BatchIndexParams>::from_request_parts(parts, &state)
            .await
            .map_err(|rejection| (rejection.status(), rejection.body_text()))?;

        match params.coaching_relationship_id {
            Some(relationship_id) => {
                authorize_relationship(&state, &user, relationship_id).await?;
            }
            None => authorize_sessions(&state, &user, &params.coaching_session_ids).await?,
        }

        Ok(CoachingSessionGoalBatchAccess)
    }
}

/// Admits `user` only if they are a participant still in the organization of every session's
/// relationship, and every session is still scheduled. Loads the sessions, live or deleted,
/// then walks the ids in request order: the first unknown id is a 404, the first session of
/// someone else's relationship a 403, and the first deleted one of the caller's own a 410.
async fn authorize_sessions(
    state: &AppState,
    user: &users::Model,
    coaching_session_ids: &[Id],
) -> Result<(), RejectionType> {
    let sessions =
        CoachingSessionApi::find_many_live_or_cancelled(state.db_conn_ref(), coaching_session_ids)
            .await
            .map_err(lookup_rejection)?;

    coaching_session_ids.iter().try_for_each(|id| {
        let (found, relationship) = sessions.get(id).ok_or_else(not_found)?;
        if !relationship.is_participant_and_member(user) {
            return Err(forbidden());
        }
        match found {
            Found::Live(_) => Ok(()),
            Found::Cancelled(record) => Err(CoachingSessionApi::cancelled(record).into()),
        }
    })
}

#[cfg(test)]
#[path = "coaching_session_goal_access_sqlite_tests.rs"]
mod sqlite_tests;
