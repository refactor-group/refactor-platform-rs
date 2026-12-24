//! The session request access checks through the router and sign-in, against a mock
//! database: an unknown or unreadable request is refused, and so is a caller the request's
//! relationship doesn't admit, with nothing written.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::{response::Response, routing::post, Router};
use domain::test_utils::coaching_session_request::pending;
use domain::{coaching_session_requests, Id};
use sea_orm::{DatabaseConnection, DbErr, MockDatabase};

use crate::controller::coaching_session_request_controller::{accept, decline, seen, withdraw};
use crate::extractors::relationship_access_test_support::{
    self as support, assert_refusal, Caller, Fixture,
};
use crate::AppState;

fn routes() -> Router<AppState> {
    Router::new()
        .route("/coaching_session_requests/{id}/withdraw", post(withdraw))
        .route("/coaching_session_requests/{id}/seen", post(seen))
        .route("/coaching_session_requests/{id}/accept", post(accept))
        .route("/coaching_session_requests/{id}/decline", post(decline))
}

/// `caller` signed in, with `request` and its relationship queued for the access check.
fn reaching(
    w: &Fixture,
    caller: Caller,
    request: &coaching_session_requests::Model,
) -> MockDatabase {
    w.signed_in(caller)
        .append_query_results([vec![request.clone()]])
        .append_query_results([vec![w.relationship.clone()]])
}

/// `caller`, signed in over `db`, posts `action` on request `id`.
async fn post_action(
    db: MockDatabase,
    w: &Fixture,
    caller: Caller,
    id: Id,
    action: &str,
) -> (Arc<DatabaseConnection>, Response) {
    let db = Arc::new(db.into_connection());
    let uri = format!("/coaching_session_requests/{id}/{action}");
    let email = &w.caller(caller).email;
    let response = support::send(routes(), &db, email, "POST", &uri, None).await;
    (db, response)
}

/// REQ-18
#[tokio::test]
async fn an_unknown_request_is_not_found() {
    let w = support::fixture();
    for (caller, action) in [(Caller::Coachee, "withdraw"), (Caller::Coach, "accept")] {
        let db = w
            .signed_in(caller)
            .append_query_results([Vec::<coaching_session_requests::Model>::new()]);

        let (db, response) = post_action(db, &w, caller, Id::new_v4(), action).await;

        assert_refusal(action, &db, &response, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn a_failed_request_lookup_is_a_server_error() {
    let w = support::fixture();
    for (caller, action) in [(Caller::Coachee, "seen"), (Caller::Coach, "decline")] {
        let db = w
            .signed_in(caller)
            .append_query_errors([DbErr::Custom("statement failed".to_string())]);

        let (db, response) = post_action(db, &w, caller, Id::new_v4(), action).await;

        assert_refusal(action, &db, &response, StatusCode::INTERNAL_SERVER_ERROR);
    }
}

/// REQ-18
#[tokio::test]
async fn a_caller_outside_the_relationship_is_forbidden() {
    let w = support::fixture();
    let request = pending(&w.relationship);
    for action in ["withdraw", "seen", "accept", "decline"] {
        let db = reaching(&w, Caller::SuperAdmin, &request);

        let (db, response) = post_action(db, &w, Caller::SuperAdmin, request.id, action).await;

        assert_refusal(action, &db, &response, StatusCode::FORBIDDEN);
    }
}

/// REQ-18
#[tokio::test]
async fn the_coachee_may_not_answer_a_request() {
    let w = support::fixture();
    let request = pending(&w.relationship);
    for action in ["accept", "decline"] {
        let db = reaching(&w, Caller::Coachee, &request);

        let (db, response) = post_action(db, &w, Caller::Coachee, request.id, action).await;

        assert_refusal(action, &db, &response, StatusCode::FORBIDDEN);
    }
}
