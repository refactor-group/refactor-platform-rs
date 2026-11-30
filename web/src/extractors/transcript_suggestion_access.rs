use axum::{
    async_trait,
    extract::{FromRef, FromRequestParts},
    http::{request::Parts, StatusCode},
};
use domain::transcript_suggestion;

use crate::{
    extractors::{
        coaching_session_access::CoachingSessionAccess, lookup_rejection, not_found,
        parse_path_id_from_parts, RejectionType,
    },
    AppState,
};

/// Verifies the authenticated user is a participant of the path session AND that the
/// `:suggestion_id` suggestion belongs to that session.
///
/// Composes `CoachingSessionAccess`, then loads the suggestion and confirms it belongs to the
/// path session. A refusal or missing record is 404 so a suggestion in an inaccessible session
/// is never revealed; a participant asking under a cancelled session gets its 410. On success,
/// yields the suggestion.
pub(crate) struct TranscriptSuggestionAccess {
    pub suggestion: transcript_suggestion::Model,
}

#[async_trait]
impl<S> FromRequestParts<S> for TranscriptSuggestionAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = RejectionType;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);

        let CoachingSessionAccess(session) =
            CoachingSessionAccess::from_request_parts(parts, state)
                .await
                .map_err(|rejection| {
                    // A refusal hides the session. A server error passes through, and so does a
                    // cancelled session's 410, which only its participants are given.
                    match rejection.status() {
                        status if status.is_server_error() || status == StatusCode::GONE => {
                            rejection
                        }
                        _ => not_found(),
                    }
                })?;

        let suggestion_id = parse_path_id_from_parts(parts, "suggestion_id")
            .await
            .map_err(|_| not_found())?;

        let suggestion = transcript_suggestion::find_by_id(app_state.db_conn_ref(), suggestion_id)
            .await
            .map_err(|e| lookup_rejection(e.into()))?;

        if suggestion.coaching_session_id != session.id {
            return Err(not_found());
        }

        Ok(TranscriptSuggestionAccess { suggestion })
    }
}

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use std::sync::Arc;

    use axum::{response::Response, routing::get, Router};
    use sea_orm::{DbErr, MockDatabase};

    use super::*;
    use crate::extractors::relationship_access_test_support::{self as support, Caller};

    async fn protected_route(_access: TranscriptSuggestionAccess) -> &'static str {
        "extracted_success"
    }

    /// Signs the coach in over `db`, then reads a suggestion in the fixture session.
    async fn coach_reads_a_suggestion(db: MockDatabase, w: &support::Fixture) -> Response {
        let db = Arc::new(db.into_connection());
        let routes = Router::new().route(
            "/coaching_sessions/:coaching_session_id/transcript_suggestions/:suggestion_id",
            get(protected_route),
        );
        support::send(
            routes,
            &db,
            &w.coach.email,
            "GET",
            &format!(
                "/coaching_sessions/{}/transcript_suggestions/{}",
                w.session.id,
                domain::Id::new_v4()
            ),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn a_failed_session_lookup_is_a_server_error() {
        let w = support::fixture();
        let db = w
            .signed_in(Caller::Coach)
            .append_query_errors([DbErr::Custom("statement failed".to_string())]);

        let response = coach_reads_a_suggestion(db, &w).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn a_failed_suggestion_lookup_is_a_server_error() {
        let w = support::fixture();
        let db = w
            .signed_in(Caller::Coach)
            .append_query_results([vec![(w.session.clone(), w.relationship.clone())]])
            .append_query_errors([DbErr::Custom("statement failed".to_string())]);

        let response = coach_reads_a_suggestion(db, &w).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
