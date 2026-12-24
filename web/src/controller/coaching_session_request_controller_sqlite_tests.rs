//! Who can ask for a new session, withdraw, answer and mark the answer seen, what the user's
//! requests read shows, and how a session or series create settles a request it names.
//!
//! Each test signs in as one kind of person, calls a route against a real database, and checks
//! that the right people get through and everyone else is refused with nothing changed.
//! How the domain rules behave is tested in `domain/src/coaching_session_request_sqlite_tests.rs`.
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use chrono::TimeDelta;
use domain::requests::Status;
use domain::test_utils::sqlite::fixture::seed_session_starting_in;
use domain::test_utils::sqlite::read_back::{
    relationship_series, relationship_sessions, session_request,
};
use domain::test_utils::sqlite::{within_time_limit, Caller};
use domain::Id;
use serde_json::{json, Value};

use crate::test_utils::sqlite::{
    assert_signed_out_refused, created_id, field_names, refusal, start_in, Reply, TestApp,
    NON_PARTICIPANTS,
};

const REQUESTS: &str = "/coaching_session_requests";

/// The path that applies `action` to `request`.
fn request_path(request: Id, action: &str) -> String {
    format!("{REQUESTS}/{request}/{action}")
}

/// `caller`'s requests read.
fn read_path(app: &TestApp, caller: Caller) -> String {
    format!(
        "/users/{}/coaching_session_requests",
        app.fixture.user(caller)
    )
}

/// An ask body in R1 for a start `days` from now.
fn ask_body(app: &TestApp, days: i64) -> Value {
    json!({
        "coaching_relationship_id": app.fixture.r1,
        "requested_start": start_in(days),
        "note": "Could we meet Friday?",
    })
}

/// `caller` asks in R1 with `body`.
async fn ask(app: &mut TestApp, caller: Caller, body: Value) -> Reply {
    app.send(caller, Method::POST, REQUESTS, Some(body)).await
}

/// The coachee asks in R1 five days out; returns the new request's id.
async fn coachee_asks(app: &mut TestApp) -> Id {
    let body = ask_body(app, 5);
    let reply = ask(app, Caller::Coachee, body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    created_id(&reply)
}

/// `caller` applies `action` to `request`, sending `body`.
async fn act(
    app: &mut TestApp,
    caller: Caller,
    request: Id,
    action: &str,
    body: Option<Value>,
) -> Reply {
    let path = request_path(request, action);
    app.send(caller, Method::POST, &path, body).await
}

/// The ids of the requests `caller`'s read shows.
async fn shown_to(app: &mut TestApp, caller: Caller) -> BTreeSet<Id> {
    let path = read_path(app, caller);
    let reply = app.send(caller, Method::GET, &path, None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.ids()
}

/// REQ-01: the coachee's ask is answered with every field of the request.
#[tokio::test]
async fn the_coachee_asks_for_a_session() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let body = ask_body(&app, 5);

        let reply = ask(&mut app, Caller::Coachee, body.clone()).await;

        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.body["status_code"], 201);
        let request = &reply.body["data"];
        assert_eq!(
            field_names(request),
            BTreeSet::from([
                "id",
                "coaching_relationship_id",
                "organization_id",
                "requester_id",
                "requested_start",
                "duration_minutes",
                "note",
                "answer_note",
                "status",
                "coaching_session_id",
                "created_at",
            ])
        );
        assert_eq!(
            request["coaching_relationship_id"],
            app.fixture.r1.to_string()
        );
        assert_eq!(request["organization_id"], app.fixture.o1.to_string());
        let coachee = app.fixture.user(Caller::Coachee);
        assert_eq!(request["requester_id"], coachee.to_string());
        assert_eq!(request["requested_start"], body["requested_start"]);
        assert_eq!(request["note"], body["note"]);
        assert_eq!(request["status"], "pending");
        assert_eq!(request["answer_note"], Value::Null);
        assert_eq!(request["coaching_session_id"], Value::Null);
    })
    .await;
}

/// REQ-02: whoever may schedule schedules directly, and nobody outside R1 may ask.
#[tokio::test]
async fn only_a_participant_who_cannot_schedule_may_ask() {
    within_time_limit(async {
        let mut app = TestApp::new().await;

        for caller in [Caller::Coach].into_iter().chain(NON_PARTICIPANTS) {
            let body = ask_body(&app, 5);
            let reply = ask(&mut app, caller, body).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        }
        assert_eq!(shown_to(&mut app, Caller::Coach).await, BTreeSet::new());
    })
    .await;
}

/// REQ-13: accepting schedules the session at the requested start.
#[tokio::test]
async fn the_coach_accepts_and_the_session_is_scheduled() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;
        let before = relationship_sessions(app.db(), app.fixture.r1).await;

        let refused = act(&mut app, Caller::Coachee, request, "accept", None).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(
            relationship_sessions(app.db(), app.fixture.r1).await,
            before
        );

        let reply = act(&mut app, Caller::Coach, request, "accept", None).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let accepted = &reply.body["data"];
        assert_eq!(accepted["status"], "accepted");
        let session: Id = accepted["coaching_session_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .expect("the new session's id");
        let path = format!("/coaching_sessions/{session}");
        let read = app.send(Caller::Coach, Method::GET, &path, None).await;
        assert_eq!(read.status, StatusCode::OK, "{}", read.body);
        assert_eq!(read.body["data"]["date"], accepted["requested_start"]);
    })
    .await;
}

/// REQ-16: a decline needs no body, and a note reaches the reply.
#[tokio::test]
async fn the_coach_declines_with_or_without_a_note() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        let refused = act(&mut app, Caller::Coachee, request, "decline", None).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(
            session_request(app.db(), request).await.status,
            Status::Pending
        );

        let path = request_path(request, "decline");
        let reply = app
            .send_with(Caller::Coach, Method::POST, &path, &[], Body::empty())
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.body["data"]["status"], "declined");
        assert_eq!(reply.body["data"]["answer_note"], Value::Null);

        let request = coachee_asks(&mut app).await;
        let note = json!({ "note": "Not that week" });
        let reply = act(&mut app, Caller::Coach, request, "decline", Some(note)).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.body["data"]["status"], "declined");
        assert_eq!(reply.body["data"]["answer_note"], "Not that week");
    })
    .await;
}

/// REQ-11: only the requester takes their request back.
#[tokio::test]
async fn only_the_requester_withdraws() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        let refused = act(&mut app, Caller::Coach, request, "withdraw", None).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(
            shown_to(&mut app, Caller::Coach).await,
            BTreeSet::from([request])
        );

        let reply = act(&mut app, Caller::Coachee, request, "withdraw", None).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.body["data"]["status"], "withdrawn");
        assert_eq!(shown_to(&mut app, Caller::Coach).await, BTreeSet::new());
    })
    .await;
}

/// REQ-17, REQ-21: a decline shows only to the requester, until they mark it seen.
#[tokio::test]
async fn only_the_requester_marks_an_answer_seen() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;
        let declined = act(&mut app, Caller::Coach, request, "decline", None).await;
        assert_eq!(declined.status, StatusCode::OK, "{}", declined.body);
        assert_eq!(shown_to(&mut app, Caller::Coach).await, BTreeSet::new());

        let refused = act(&mut app, Caller::Coach, request, "seen", None).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(
            shown_to(&mut app, Caller::Coachee).await,
            BTreeSet::from([request])
        );

        let reply = act(&mut app, Caller::Coachee, request, "seen", None).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, BTreeSet::new());
    })
    .await;
}

/// REQ-20, REQ-22: both participants read a pending request, and nobody reads another user's.
#[tokio::test]
async fn each_participant_reads_the_pending_request_and_no_one_elses_list() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        for caller in [Caller::Coach, Caller::Coachee] {
            assert_eq!(
                shown_to(&mut app, caller).await,
                BTreeSet::from([request]),
                "{caller:?}"
            );
        }
        let organization = app.fixture.o1;
        let path = format!(
            "{}?organization_id={organization}",
            read_path(&app, Caller::Coach)
        );
        let reply = app.send(Caller::Coach, Method::GET, &path, None).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.ids(), BTreeSet::from([request]));

        let others = read_path(&app, Caller::Coachee);
        let reply = app.send(Caller::Coach, Method::GET, &others, None).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
    })
    .await;
}

/// REQ-25, REQ-26: a session created naming the request at the requested start accepts it;
/// an unknown request id creates nothing.
#[tokio::test]
async fn a_session_create_settles_the_request_it_names() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let r1 = app.fixture.r1;
        let before = relationship_sessions(app.db(), r1).await;
        let documents = app.expect_tiptap("POST", 0).await;

        let unknown = json!({
            "coaching_relationship_id": r1,
            "date": start_in(5),
            "coaching_session_request_id": Id::new_v4(),
        });
        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                "/coaching_sessions",
                Some(unknown),
            )
            .await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_session_request".into()
            )
        );
        assert_eq!(relationship_sessions(app.db(), r1).await, before);
        documents.assert_async().await;

        let request = coachee_asks(&mut app).await;
        let requested_start = session_request(app.db(), request).await.requested_start;
        let body = json!({
            "coaching_relationship_id": r1,
            "date": requested_start,
            "coaching_session_request_id": request,
        });
        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                "/coaching_sessions",
                Some(body),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let settled = session_request(app.db(), request).await;
        assert_eq!(settled.status, Status::Accepted);
        assert_eq!(settled.coaching_session_id, Some(created_id(&reply)));
    })
    .await;
}

/// REQ-27, REQ-28: a series created naming the request at another start lapses it with its
/// first session; an unknown request id creates nothing.
#[tokio::test]
async fn a_series_create_settles_the_request_it_names() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let r1 = app.fixture.r1;
        let sessions = relationship_sessions(app.db(), r1).await;
        let series = relationship_series(app.db(), r1).await;
        let body = |request: Id| {
            json!({
                "coaching_relationship_id": r1,
                "start_at": start_in(10),
                "recurrence": { "frequency": "weekly", "interval": 1, "count": 2 },
                "duration_minutes": 60,
                "coaching_session_request_id": request,
            })
        };

        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                "/coaching_session_series",
                Some(body(Id::new_v4())),
            )
            .await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_session_request".into()
            )
        );
        assert_eq!(relationship_sessions(app.db(), r1).await, sessions);
        assert_eq!(relationship_series(app.db(), r1).await, series);

        let request = coachee_asks(&mut app).await;
        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                "/coaching_session_series",
                Some(body(request)),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let first = reply.body["data"]["sessions"][0]["id"]
            .as_str()
            .and_then(|id| id.parse().ok());
        let settled = session_request(app.db(), request).await;
        assert_eq!(settled.status, Status::Lapsed);
        assert_eq!(settled.coaching_session_id, first);
    })
    .await;
}

/// REQ-06, REQ-07, REQ-10, REQ-14: each refusal reaches the wire with its reason, and nothing
/// changes.
#[tokio::test]
async fn each_refusal_reaches_the_wire_with_its_reason() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let past = ask_body(&app, -1);
        let reply = ask(&mut app, Caller::Coachee, past).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "requested_start_in_past".into()
            )
        );

        let request = coachee_asks(&mut app).await;
        let foreign = json!({
            "coaching_relationship_id": app.fixture.r1,
            "requested_start": start_in(6),
            "replaces_request_id": Id::new_v4(),
        });
        let reply = ask(&mut app, Caller::Coachee, foreign).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_session_request".into()
            )
        );

        let withdrawn = act(&mut app, Caller::Coachee, request, "withdraw", None).await;
        assert_eq!(withdrawn.status, StatusCode::OK, "{}", withdrawn.body);
        let reply = act(&mut app, Caller::Coach, request, "accept", None).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (StatusCode::CONFLICT, "session_request_not_pending".into())
        );
        assert_eq!(reply.body["details"]["status"], "withdrawn");

        seed_session_starting_in(app.db(), app.fixture.r1, TimeDelta::days(8)).await;
        let busy = ask_body(&app, 8);
        let reply = ask(&mut app, Caller::Coachee, busy).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (StatusCode::CONFLICT, "coach_busy".into())
        );

        let coach = app.fixture.user(Caller::Coach);
        let notice = json!({ "reschedule_notice_hours": 720 });
        let reply = app
            .send(
                Caller::Coach,
                Method::PUT,
                &format!("/users/{coach}"),
                Some(notice),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let soon = ask_body(&app, 5);
        let reply = ask(&mut app, Caller::Coachee, soon).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (StatusCode::CONFLICT, "inside_notice_period".into())
        );
        assert_eq!(reply.body["details"]["notice_hours"], 720);
        assert_eq!(shown_to(&mut app, Caller::Coach).await, BTreeSet::new());
    })
    .await;
}

/// REQ-19: signed out, every session request route is refused before it looks anything up.
#[tokio::test]
async fn signed_out_callers_cannot_reach_session_requests() {
    within_time_limit(assert_signed_out_refused(|app| {
        let request = Id::new_v4();
        vec![
            (Method::POST, REQUESTS.to_string()),
            (Method::POST, request_path(request, "withdraw")),
            (Method::POST, request_path(request, "accept")),
            (Method::POST, request_path(request, "decline")),
            (Method::POST, request_path(request, "seen")),
            (Method::GET, read_path(app, Caller::Coachee)),
        ]
    }))
    .await;
}
