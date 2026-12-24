use axum::{
    extract::{FromRef, FromRequestParts},
    http::request::Parts,
};
use domain::busy_time::{self, Viewer};
use log::*;

use crate::{
    extractors::{
        authenticated_user::AuthenticatedUser, forbidden, lookup_rejection,
        parse_path_id_from_parts, RejectionType,
    },
    AppState,
};

/// Admits a caller who shares a relationship of either kind with the `{user_id}` user while
/// both are still members of its organization; never the user themselves, and no super admin
/// by role alone. On success, yields the proof that lets the caller read their busy times.
pub(crate) struct UserBusyTimesAccess(pub Viewer);

impl<S> FromRequestParts<S> for UserBusyTimesAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = RejectionType;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        let AuthenticatedUser(user) = AuthenticatedUser::from_request_parts(parts, &state).await?;
        let user_id = parse_path_id_from_parts(parts, "user_id").await?;

        busy_time::may_view(state.db_conn_ref(), user.id, user_id)
            .await
            .map_err(lookup_rejection)?
            .map(UserBusyTimesAccess)
            .ok_or_else(|| {
                error!(
                    "Forbidden: user {} cannot see busy times of user {user_id}",
                    user.id
                );
                forbidden()
            })
    }
}

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use axum::response::Response;
    use axum::{routing::get, Router};
    use domain::coaching_relationships;
    use sea_orm::{DatabaseConnection, DbErr, MockDatabase};

    use super::*;
    use crate::extractors::relationship_access_test_support::{
        self as support, assert_refusal, Caller, Fixture,
    };

    async fn protected_route(_access: UserBusyTimesAccess) -> &'static str {
        "extracted_success"
    }

    /// The coachee asks for the coach's busy times on `db`.
    async fn coachee_asks(w: &Fixture, db: &Arc<DatabaseConnection>) -> Response {
        let routes = Router::new().route("/users/{user_id}/busy_times", get(protected_route));
        support::send(
            routes,
            db,
            &w.coachee.email,
            "GET",
            &format!("/users/{}/busy_times", w.coach.id),
            None,
        )
        .await
    }

    fn sharing(w: &Fixture, relationships: Vec<coaching_relationships::Model>) -> MockDatabase {
        w.signed_in(Caller::Coachee)
            .append_query_results([relationships])
    }

    /// BUSY-01
    #[tokio::test]
    async fn a_caller_sharing_a_relationship_is_admitted() {
        let w = support::fixture();
        let db = Arc::new(sharing(&w, vec![w.relationship.clone()]).into_connection());

        let response = coachee_asks(&w, &db).await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    /// BUSY-06
    #[tokio::test]
    async fn a_caller_sharing_no_relationship_is_forbidden() {
        let w = support::fixture();
        let db = Arc::new(sharing(&w, vec![]).into_connection());

        let response = coachee_asks(&w, &db).await;

        assert_refusal("busy times", &db, &response, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_failed_lookup_is_a_server_error() {
        let w = support::fixture();
        let db = Arc::new(
            w.signed_in(Caller::Coachee)
                .append_query_errors([DbErr::Custom("statement failed".to_string())])
                .into_connection(),
        );

        let response = coachee_asks(&w, &db).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
