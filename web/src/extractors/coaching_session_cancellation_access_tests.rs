//! The cancellation notice access check through the router and sign-in, against a mock
//! database: an unknown or unreadable notice is refused, and so is a caller the notice's
//! relationship doesn't admit or the canceller, with nothing written.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::{response::Response, routing::post, Router};
use domain::test_utils::coaching_session_cancellation::coach_cancelled;
use domain::{coaching_session_cancellations, Id};
use sea_orm::{DatabaseConnection, DbErr, MockDatabase};

use crate::controller::coaching_session_cancellation_controller::seen;
use crate::extractors::relationship_access_test_support::{
    self as support, assert_refusal, Caller, Fixture,
};
use crate::AppState;

fn routes() -> Router<AppState> {
    Router::new().route("/coaching_session_cancellations/{id}/seen", post(seen))
}

/// `caller`, signed in over `db`, marks notice `id` seen.
async fn mark_seen(
    db: MockDatabase,
    w: &Fixture,
    caller: Caller,
    id: Id,
) -> (Arc<DatabaseConnection>, Response) {
    let db = Arc::new(db.into_connection());
    let uri = format!("/coaching_session_cancellations/{id}/seen");
    let email = &w.caller(caller).email;
    let response = support::send(routes(), &db, email, "POST", &uri, None).await;
    (db, response)
}

/// CXL-05
#[tokio::test]
async fn an_unknown_notice_is_not_found() {
    let w = support::fixture();
    let db = w
        .signed_in(Caller::Coachee)
        .append_query_results([Vec::<coaching_session_cancellations::Model>::new()]);

    let (db, response) = mark_seen(db, &w, Caller::Coachee, Id::new_v4()).await;

    assert_refusal("unknown", &db, &response, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_failed_notice_lookup_is_a_server_error() {
    let w = support::fixture();
    let db = w
        .signed_in(Caller::Coachee)
        .append_query_errors([DbErr::Custom("statement failed".to_string())]);

    let (db, response) = mark_seen(db, &w, Caller::Coachee, Id::new_v4()).await;

    assert_refusal(
        "unreadable",
        &db,
        &response,
        StatusCode::INTERNAL_SERVER_ERROR,
    );
}

/// CXL-04: a caller outside the relationship, and the canceller inside it, are refused.
#[tokio::test]
async fn only_the_other_participant_gets_through() {
    let w = support::fixture();
    let notice = coach_cancelled(&w.relationship);
    for caller in [Caller::SuperAdmin, Caller::Coach] {
        let db = w
            .signed_in(caller)
            .append_query_results([vec![notice.clone()]])
            .append_query_results([vec![w.relationship.clone()]]);

        let (db, response) = mark_seen(db, &w, caller, notice.id).await;

        assert_refusal(
            &format!("{caller:?}"),
            &db,
            &response,
            StatusCode::FORBIDDEN,
        );
    }
}
