//! What a user's cancellation notices read shows, and who can mark a notice seen.
//!
//! Each test signs in as one kind of person, calls a route against a real database, and checks
//! that the right people get through and everyone else is refused with nothing changed.
//! Which notices a cancel writes and which the read selects is tested in `domain`'s
//! `coaching_session_cancellation_sqlite_tests.rs` and the session and series delete tests.
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::BTreeSet;

use axum::http::{Method, StatusCode};
use domain::test_utils::sqlite::fixture::{archive_organization, remove_roles, set_role};
use domain::test_utils::sqlite::read_back::only_relationship_cancellation;
use domain::test_utils::sqlite::{within_time_limit, Caller};
use domain::{users::Role, Id};
use sea_orm::prelude::DateTimeWithTimeZone;
use serde_json::Value;

use crate::test_utils::sqlite::{
    assert_signed_out_refused, cancelled_session, field_names, own_list_path, Reply, TestApp,
    NON_PARTICIPANTS,
};

/// `caller`'s cancellation notices read.
fn read_path(app: &TestApp, caller: Caller) -> String {
    own_list_path(app, caller, "coaching_session_cancellations")
}

/// The path that marks notice `id` seen.
fn seen_path(id: Id) -> String {
    format!("/coaching_session_cancellations/{id}/seen")
}

/// COACH cancels a content-free session of R1; the session and the notice left for COACHEE.
async fn coach_cancels(app: &mut TestApp) -> (Id, Id) {
    let session = cancelled_session(app).await;
    let notice = only_relationship_cancellation(app.db(), app.fixture.r1).await;
    (session, notice.id)
}

/// `caller` reads their notices with `query` appended to the path.
async fn read(app: &mut TestApp, caller: Caller, query: &str) -> Reply {
    let path = format!("{}{query}", read_path(app, caller));
    app.send(caller, Method::GET, &path, None).await
}

/// The ids of the notices `caller`'s read shows.
async fn shown_to(app: &mut TestApp, caller: Caller) -> BTreeSet<Id> {
    let reply = read(app, caller, "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.ids()
}

/// `caller` marks notice `id` seen.
async fn mark_seen(app: &mut TestApp, caller: Caller, id: Id) -> Reply {
    app.send(caller, Method::POST, &seen_path(id), None).await
}

/// When R1's notice was first marked seen, as stored.
async fn stored_seen_at(app: &TestApp) -> Option<DateTimeWithTimeZone> {
    only_relationship_cancellation(app.db(), app.fixture.r1)
        .await
        .seen_at
}

/// CXL-01: a cancel shows the other participant one notice with every field, and the
/// canceller none.
#[tokio::test]
async fn a_cancel_shows_the_other_participant_one_notice() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (session, notice) = coach_cancels(&mut app).await;

        let reply = read(&mut app, Caller::Coachee, "").await;

        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let [shown] = reply.body["data"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        else {
            panic!("one notice, got {}", reply.body);
        };
        assert_eq!(
            field_names(shown),
            BTreeSet::from([
                "id",
                "coaching_relationship_id",
                "organization_id",
                "cancelled_by_user_id",
                "reason",
                "coaching_session_id",
                "coaching_session_series_id",
                "session_start",
                "cancelled_at",
            ])
        );
        assert_eq!(shown["id"], notice.to_string());
        assert_eq!(
            shown["coaching_relationship_id"],
            app.fixture.r1.to_string()
        );
        assert_eq!(shown["organization_id"], app.fixture.o1.to_string());
        let coach = app.fixture.user(Caller::Coach);
        assert_eq!(shown["cancelled_by_user_id"], coach.to_string());
        assert_eq!(shown["reason"], "cancelled");
        assert_eq!(shown["coaching_session_id"], session.to_string());
        assert_eq!(shown["coaching_session_series_id"], Value::Null);
        assert_eq!(shown_to(&mut app, Caller::Coach).await, BTreeSet::new());
    })
    .await;
}

/// CXL-06: a user reads only their own list, narrowed by a well-formed `organization_id`.
#[tokio::test]
async fn each_user_reads_only_their_own_notices_narrowed_by_organization() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (_, notice) = coach_cancels(&mut app).await;
        let (o1, o2) = (app.fixture.o1, app.fixture.o2);

        let others = read_path(&app, Caller::Coachee);
        let reply = app.send(Caller::Coach, Method::GET, &others, None).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);

        for (organization, expected) in [(o1, BTreeSet::from([notice])), (o2, BTreeSet::new())] {
            let query = format!("?organization_id={organization}");
            let reply = read(&mut app, Caller::Coachee, &query).await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
            assert_eq!(reply.ids(), expected, "{organization}");
        }
        let reply = read(&mut app, Caller::Coachee, "?organization_id=nonsense").await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    })
    .await;
}

/// CXL-04: only the participant the notice is for marks it seen, once, and it leaves their
/// list.
#[tokio::test]
async fn only_the_other_participant_marks_a_notice_seen() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (_, notice) = coach_cancels(&mut app).await;

        for caller in [Caller::Coach, Caller::Removed]
            .into_iter()
            .chain(NON_PARTICIPANTS)
        {
            let reply = mark_seen(&mut app, caller, notice).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        }
        assert_eq!(stored_seen_at(&app).await, None);

        let reply = mark_seen(&mut app, Caller::Coachee, notice).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        let first = stored_seen_at(&app).await;
        assert!(first.is_some());

        let again = mark_seen(&mut app, Caller::Coachee, notice).await;
        assert_eq!(again.status, StatusCode::NO_CONTENT, "{}", again.body);
        assert_eq!(stored_seen_at(&app).await, first);
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, BTreeSet::new());
    })
    .await;
}

/// CXL-05
#[tokio::test]
async fn an_unknown_notice_is_not_found() {
    within_time_limit(async {
        let mut app = TestApp::new().await;

        let reply = mark_seen(&mut app, Caller::Coachee, Id::new_v4()).await;

        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    })
    .await;
}

/// CXL-14: while its reader is out of the organization a notice is hidden and seen is
/// refused; it is back when they return.
#[tokio::test]
async fn a_reader_out_of_the_organization_neither_sees_nor_marks_a_notice() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (_, notice) = coach_cancels(&mut app).await;
        let (coachee, o1) = (app.fixture.user(Caller::Coachee), app.fixture.o1);
        remove_roles(app.db(), coachee, o1).await;

        assert_eq!(shown_to(&mut app, Caller::Coachee).await, BTreeSet::new());
        let reply = mark_seen(&mut app, Caller::Coachee, notice).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert_eq!(stored_seen_at(&app).await, None);

        set_role(app.db(), coachee, Role::User, o1).await;
        assert_eq!(
            shown_to(&mut app, Caller::Coachee).await,
            BTreeSet::from([notice])
        );
    })
    .await;
}

/// CXL-10: an archived organization's notices are hidden and seen is refused; unarchiving
/// brings them back.
#[tokio::test]
async fn an_archived_organization_hides_its_notices_and_refuses_seen() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (_, notice) = coach_cancels(&mut app).await;
        let o1 = app.fixture.o1;
        archive_organization(app.db(), o1, app.fixture.user(Caller::Super)).await;

        assert_eq!(shown_to(&mut app, Caller::Coachee).await, BTreeSet::new());
        let reply = mark_seen(&mut app, Caller::Coachee, notice).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
        assert_eq!(reply.body["error"], "organization_archived");
        assert_eq!(stored_seen_at(&app).await, None);

        let path = format!("/organizations/{o1}/unarchive");
        let unarchived = app.send(Caller::Super, Method::POST, &path, None).await;
        assert_eq!(unarchived.status, StatusCode::OK, "{}", unarchived.body);
        assert_eq!(
            shown_to(&mut app, Caller::Coachee).await,
            BTreeSet::from([notice])
        );
    })
    .await;
}

/// CXL-12: signed out, every cancellation notice route is refused before it looks anything up.
#[tokio::test]
async fn signed_out_callers_cannot_reach_cancellation_notices() {
    within_time_limit(assert_signed_out_refused(|app| {
        vec![
            (Method::POST, seen_path(Id::new_v4())),
            (Method::GET, read_path(app, Caller::Coachee)),
        ]
    }))
    .await;
}
