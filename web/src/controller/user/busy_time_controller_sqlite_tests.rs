//! Who may read a person's busy times through the route, and the shape of what they get.
//!
//! Which sessions fill the blocks, and each access rule, are tested in `domain::busy_time`.
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::BTreeSet;

use axum::http::{Method, StatusCode};
use chrono::TimeDelta;
use domain::test_utils::sqlite::fixture::seed_session_starting_in;
use domain::test_utils::sqlite::{within_time_limit, Caller};
use domain::Id;

use crate::test_utils::sqlite::{assert_signed_out_refused, field_names, start_in, TestApp};

/// The busy times path for `user` over the next day.
fn next_day(user: Id) -> String {
    format!(
        "/users/{user}/busy_times?from={}&to={}",
        start_in(0),
        start_in(1)
    )
}

/// BUSY-01
#[tokio::test]
async fn a_coachee_reads_their_coachs_busy_times_as_start_and_end_only() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        seed_session_starting_in(app.db(), app.fixture.r1, TimeDelta::hours(2)).await;
        let path = next_day(app.fixture.user(Caller::Coach));

        let reply = app.send(Caller::Coachee, Method::GET, &path, None).await;

        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let report = &reply.body["data"];
        assert_eq!(field_names(report), BTreeSet::from(["from", "to", "busy"]));
        let blocks = report["busy"].as_array().expect("busy is a list");
        assert!(!blocks.is_empty(), "{report}");
        for block in blocks {
            assert_eq!(field_names(block), BTreeSet::from(["start", "end"]));
        }
    })
    .await;
}

/// BUSY-06
#[tokio::test]
async fn a_caller_sharing_no_relationship_is_forbidden() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = next_day(app.fixture.user(Caller::Coach));

        for caller in [Caller::Member, Caller::Super] {
            let reply = app.send(caller, Method::GET, &path, None).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        }
    })
    .await;
}

/// BUSY-15
#[tokio::test]
async fn a_bad_window_is_the_structured_400() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!(
            "/users/{}/busy_times?from={}",
            app.fixture.user(Caller::Coach),
            start_in(0)
        );

        let reply = app.send(Caller::Coachee, Method::GET, &path, None).await;

        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["error"], "invalid_busy_times_window");
        assert_eq!(reply.body["message"], "`to` is required.");
    })
    .await;
}

/// BUSY-09
#[tokio::test]
async fn a_signed_out_request_is_refused() {
    within_time_limit(assert_signed_out_refused(|app| {
        vec![(Method::GET, next_day(app.fixture.user(Caller::Coach)))]
    }))
    .await;
}
