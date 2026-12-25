//! Who can ask to move a session, withdraw, answer and mark the answer seen, and what the
//! session reads show of a request.
//!
//! Each test signs in as one kind of person, calls one of this module's routes against a
//! real database, and checks that the right people get through and everyone else is refused
//! with nothing changed.
//! How the domain rules behave is tested in `domain/src/coaching_session_move_request_sqlite_tests.rs`.
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use domain::test_utils::sqlite::fixture::{
    make_colleagues, remove_roles, seed_session_starting_in, set_requested_start,
};
use domain::test_utils::sqlite::read_back::session_schedule;
use domain::test_utils::sqlite::{within_time_limit, Caller};
use domain::{coaching_session_move_requests, Id};
use serde_json::{json, Value};

use crate::test_utils::sqlite::{
    assert_signed_out_refused, cancelled_session, created_id, field_names, refusal, start_in,
    Reply, TestApp, DATE_RANGE, NON_PARTICIPANTS,
};

/// The path that asks to move `session`.
fn requests_path(session: Id) -> String {
    format!("/coaching_sessions/{session}/move_requests")
}

/// The path that applies `action` to `request` under `session`.
fn request_path(session: Id, request: Id, action: &str) -> String {
    format!("/coaching_sessions/{session}/move_requests/{request}/{action}")
}

/// An ask body for a start `days` from now.
fn ask_body(days: i64) -> Value {
    json!({ "requested_start": start_in(days), "note": "Can we do Friday?" })
}

/// The coachee asks to move S1 with `body`.
async fn ask(app: &mut TestApp, body: Value) -> Reply {
    let path = requests_path(app.fixture.s1);
    app.send(Caller::Coachee, Method::POST, &path, Some(body))
        .await
}

/// The coachee asks to move S1 five days out; returns the new request's id.
async fn coachee_asks(app: &mut TestApp) -> Id {
    let reply = ask(app, ask_body(5)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    created_id(&reply)
}

/// `caller` applies `action` to `request` on S1.
async fn act(app: &mut TestApp, caller: Caller, request: Id, action: &str) -> (StatusCode, Value) {
    act_with(app, caller, request, action, None).await
}

/// `caller` applies `action` to `request` on S1, sending `body`.
async fn act_with(
    app: &mut TestApp,
    caller: Caller,
    request: Id,
    action: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let path = request_path(app.fixture.s1, request, action);
    let reply = app.send(caller, Method::POST, &path, body).await;
    (reply.status, reply.body)
}

/// The `move_request` that `caller`'s read of S1 carries.
async fn read_move_request(app: &mut TestApp, caller: Caller) -> Value {
    let path = format!("/coaching_sessions/{}", app.fixture.s1);
    let reply = app.send(caller, Method::GET, &path, None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.body["data"]
        .get("move_request")
        .cloned()
        .unwrap_or_else(|| panic!("`move_request` is always present: {}", reply.body))
}

/// The `move_request` that S1 carries in the session list `caller` reads at `path`.
async fn listed_move_request(app: &mut TestApp, caller: Caller, path: &str) -> Value {
    let s1 = app.fixture.s1.to_string();
    let reply = app.send(caller, Method::GET, path, None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let listed = reply.body["data"]
        .as_array()
        .and_then(|sessions| sessions.iter().find(|session| session["id"] == s1.as_str()))
        .unwrap_or_else(|| panic!("S1 is listed at {path}: {}", reply.body));
    listed
        .get("move_request")
        .cloned()
        .unwrap_or_else(|| panic!("`move_request` is always present at {path}: {listed}"))
}

/// The id of the request each read of S1 shows `caller`, or `None` when all show null.
async fn shown_to(app: &mut TestApp, caller: Caller) -> Option<Id> {
    let read = read_move_request(app, caller).await;
    let lists = [
        format!("/users/{}/coaching_sessions", app.fixture.user(caller)),
        format!(
            "/coaching_sessions?coaching_relationship_id={}&{DATE_RANGE}",
            app.fixture.r1
        ),
    ];
    for path in lists {
        let listed = listed_move_request(app, caller, &path).await;
        assert_eq!(read, listed, "{caller:?}: {path} agrees with the read");
    }
    (!read.is_null()).then(|| {
        read["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .expect("a request id")
    })
}

/// S1's stored start, as the wire writes it.
async fn s1_start(app: &TestApp) -> String {
    let (date, _) = session_schedule(app.db(), app.fixture.s1)
        .await
        .expect("S1 is seeded");
    date.format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// MOVE-01
#[tokio::test]
async fn the_coachee_asks_to_move_a_session() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s1, coachee) = (app.fixture.s1, app.fixture.user(Caller::Coachee));
        let body = ask_body(5);

        let reply = app
            .send(
                Caller::Coachee,
                Method::POST,
                &requests_path(s1),
                Some(body.clone()),
            )
            .await;

        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.body["status_code"], 201);
        let request = &reply.body["data"];
        assert_eq!(
            field_names(request),
            BTreeSet::from([
                "id",
                "coaching_session_id",
                "requester_id",
                "requested_start",
                "note",
                "status",
                "answer_note",
                "created_at",
            ])
        );
        assert_eq!(request["coaching_session_id"], s1.to_string());
        assert_eq!(request["requester_id"], coachee.to_string());
        assert_eq!(request["requested_start"], body["requested_start"]);
        assert_eq!(request["note"], body["note"]);
        assert_eq!(request["status"], "pending");
        assert_eq!(request["answer_note"], Value::Null);
    })
    .await;
}

/// MOVE-02: whoever may schedule moves the session directly, and nobody outside the
/// relationship may ask.
#[tokio::test]
async fn only_a_participant_who_cannot_schedule_may_ask() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = requests_path(app.fixture.s1);

        for caller in [Caller::Coach].into_iter().chain(NON_PARTICIPANTS) {
            let reply = app
                .send(caller, Method::POST, &path, Some(ask_body(5)))
                .await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        }
        assert_eq!(shown_to(&mut app, Caller::Coach).await, None);
    })
    .await;
}

/// MOVE-03
#[tokio::test]
async fn neither_colleague_may_ask_since_both_may_schedule() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        make_colleagues(app.db(), app.fixture.r1).await;
        let path = requests_path(app.fixture.s1);

        for caller in [Caller::Coach, Caller::Coachee] {
            let reply = app
                .send(caller, Method::POST, &path, Some(ask_body(5)))
                .await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        }
        assert_eq!(shown_to(&mut app, Caller::Coach).await, None);
    })
    .await;
}

/// MOVE-13
#[tokio::test]
async fn asking_to_move_a_cancelled_session_is_gone() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let cancelled = cancelled_session(&mut app).await;

        let reply = app
            .send(
                Caller::Coachee,
                Method::POST,
                &requests_path(cancelled),
                Some(ask_body(5)),
            )
            .await;

        assert_eq!(reply.status, StatusCode::GONE, "{}", reply.body);
        assert_eq!(reply.body["error"], "coaching_session_cancelled");
    })
    .await;
}

/// MOVE-07
#[tokio::test]
async fn only_the_requester_withdraws() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        let (refused, _) = act(&mut app, Caller::Coach, request, "withdraw").await;
        assert_eq!(refused, StatusCode::FORBIDDEN);
        assert_eq!(shown_to(&mut app, Caller::Coach).await, Some(request));

        let (status, body) = act(&mut app, Caller::Coachee, request, "withdraw").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["status"], "withdrawn");
        assert_eq!(shown_to(&mut app, Caller::Coach).await, None);
    })
    .await;
}

/// MOVE-10
#[tokio::test]
async fn only_the_requester_marks_an_answer_seen() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;
        let (declined, body) = act(&mut app, Caller::Coach, request, "decline").await;
        assert_eq!(declined, StatusCode::OK, "{body}");

        let (refused, _) = act(&mut app, Caller::Coach, request, "seen").await;
        assert_eq!(refused, StatusCode::FORBIDDEN);
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, Some(request));

        let (status, body) = act(&mut app, Caller::Coachee, request, "seen").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    })
    .await;
}

/// MOVE-08: accepting moves the session to the requested start.
#[tokio::test]
async fn the_coach_accepts_and_the_coachee_cannot() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;
        let before = s1_start(&app).await;

        let (refused, _) = act(&mut app, Caller::Coachee, request, "accept").await;
        assert_eq!(refused, StatusCode::FORBIDDEN);
        assert_eq!(s1_start(&app).await, before);

        let (status, body) = act(&mut app, Caller::Coach, request, "accept").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["status"], "accepted");
        let path = format!("/coaching_sessions/{}", app.fixture.s1);
        let read = app.send(Caller::Coach, Method::GET, &path, None).await;
        assert_eq!(read.body["data"]["date"], body["data"]["requested_start"]);
    })
    .await;
}

/// MOVE-09: declining leaves the session where it was.
#[tokio::test]
async fn the_coach_declines_and_the_coachee_cannot() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;
        let before = s1_start(&app).await;

        let (refused, _) = act(&mut app, Caller::Coachee, request, "decline").await;
        assert_eq!(refused, StatusCode::FORBIDDEN);
        assert_eq!(shown_to(&mut app, Caller::Coach).await, Some(request));

        let (status, body) = act(&mut app, Caller::Coach, request, "decline").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["status"], "declined");
        assert_eq!(s1_start(&app).await, before);
    })
    .await;
}

/// MOVE-12: a request is reached only through its own session.
#[tokio::test]
async fn a_request_named_under_another_session_is_not_found() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;
        let other = app.fixture.sr1_sessions[0];

        for (caller, action) in [
            (Caller::Coachee, "withdraw"),
            (Caller::Coach, "accept"),
            (Caller::Coach, "decline"),
            (Caller::Coachee, "seen"),
        ] {
            let path = request_path(other, request, action);
            let reply = app.send(caller, Method::POST, &path, None).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{action}");
        }
        assert_eq!(shown_to(&mut app, Caller::Coach).await, Some(request));
    })
    .await;
}

/// MOVE-11: both participants see a pending request on the session read, their own list and
/// the relationship's list;
/// a decline shows only to the requester, until they mark it seen.
#[tokio::test]
async fn the_reads_show_each_participant_the_request_they_should_see() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        for caller in [Caller::Coach, Caller::Coachee] {
            assert_eq!(shown_to(&mut app, caller).await, None, "{caller:?}");
        }

        let request = coachee_asks(&mut app).await;
        for caller in [Caller::Coach, Caller::Coachee] {
            assert_eq!(
                shown_to(&mut app, caller).await,
                Some(request),
                "{caller:?}"
            );
        }
        let shown = read_move_request(&mut app, Caller::Coach).await;
        assert_eq!(shown["status"], "pending");

        act(&mut app, Caller::Coach, request, "decline").await;
        assert_eq!(shown_to(&mut app, Caller::Coach).await, None);
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, Some(request));
        let shown = read_move_request(&mut app, Caller::Coachee).await;
        assert_eq!(shown["status"], "declined");

        act(&mut app, Caller::Coachee, request, "seen").await;
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, None);
    })
    .await;
}

/// MOVE-18: a decline note reaches the response and the requester's reads.
#[tokio::test]
async fn the_coach_declines_with_a_note_the_coachee_reads() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        let note = json!({ "note": "Can't that week" });
        let (status, body) =
            act_with(&mut app, Caller::Coach, request, "decline", Some(note)).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["answer_note"], "Can't that week");
        let shown = read_move_request(&mut app, Caller::Coachee).await;
        assert_eq!(shown["answer_note"], "Can't that week");
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, Some(request));
        assert_eq!(shown_to(&mut app, Caller::Coach).await, None);
    })
    .await;
}

/// MOVE-19: no body, an empty JSON body and `{}` each decline with no note.
#[tokio::test]
async fn a_decline_needs_no_body() {
    within_time_limit(async {
        let mut app = TestApp::new().await;

        let json: &[(&str, &str)] = &[("content-type", "application/json")];
        for (send, headers, body) in [
            ("no body", &[][..], ""),
            ("empty body", json, ""),
            ("{}", json, "{}"),
        ] {
            let request = coachee_asks(&mut app).await;
            let path = request_path(app.fixture.s1, request, "decline");
            let reply = app
                .send_with(
                    Caller::Coach,
                    Method::POST,
                    &path,
                    headers,
                    Body::from(body),
                )
                .await;
            assert_eq!(reply.status, StatusCode::OK, "{send}: {}", reply.body);
            assert_eq!(reply.body["data"]["status"], "declined", "{send}");
            assert_eq!(reply.body["data"]["answer_note"], Value::Null, "{send}");
        }
    })
    .await;
}

/// MOVE-20: a decline note over 500 characters is refused and the request stays pending.
#[tokio::test]
async fn a_decline_note_over_500_characters_is_refused() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        let note = json!({ "note": "k".repeat(501) });
        let (status, body) =
            act_with(&mut app, Caller::Coach, request, "decline", Some(note)).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "validation_error");
        assert_eq!(shown_to(&mut app, Caller::Coach).await, Some(request));
        let shown = read_move_request(&mut app, Caller::Coach).await;
        assert_eq!(shown["status"], "pending");
    })
    .await;
}

/// MOVE-21: an accept shows only to the requester, until they mark it seen.
#[tokio::test]
async fn the_requester_sees_an_accept_until_they_mark_it_seen() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        let (status, body) = act(&mut app, Caller::Coach, request, "accept").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        assert_eq!(shown_to(&mut app, Caller::Coachee).await, Some(request));
        let shown = read_move_request(&mut app, Caller::Coachee).await;
        assert_eq!(shown["status"], "accepted");
        assert_eq!(shown["answer_note"], Value::Null);
        assert_eq!(shown_to(&mut app, Caller::Coach).await, None);

        for _ in 0..2 {
            let (status, body) = act(&mut app, Caller::Coachee, request, "seen").await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, None);
    })
    .await;
}

/// MOVE-22: a request the coach's direct move lapsed shows only to the requester, until they
/// mark it seen.
#[tokio::test]
async fn the_requester_sees_a_request_a_move_lapsed_until_they_mark_it_seen() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let request = coachee_asks(&mut app).await;

        let s1 = app.fixture.s1;
        let reply = app
            .send(
                Caller::Coach,
                Method::PUT,
                &format!("/coaching_sessions/{s1}"),
                Some(json!({ "date": start_in(4) })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

        assert_eq!(shown_to(&mut app, Caller::Coachee).await, Some(request));
        let shown = read_move_request(&mut app, Caller::Coachee).await;
        assert_eq!(shown["status"], "lapsed");
        assert_eq!(shown_to(&mut app, Caller::Coach).await, None);

        let (status, body) = act(&mut app, Caller::Coachee, request, "seen").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        assert_eq!(shown_to(&mut app, Caller::Coachee).await, None);
    })
    .await;
}

/// MOVE-05, MOVE-06, MOVE-17: each refusal reaches the wire with its reason.
#[tokio::test]
async fn each_refusal_reaches_the_wire_with_its_reason() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let r1 = app.fixture.r1;
        let reply = ask(&mut app, json!({ "requested_start": start_in(-1) })).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "requested_start_in_past".into()
            )
        );
        assert_eq!(reply.body["error"], "validation_error");

        let unchanged = json!({ "requested_start": s1_start(&app).await });
        let reply = ask(&mut app, unchanged).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "requested_start_unchanged".into()
            )
        );

        let reply = ask(
            &mut app,
            json!({ "requested_start": start_in(5), "note": "k".repeat(501) }),
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        assert_eq!(reply.body["error"], "validation_error");

        let started = seed_session_starting_in(app.db(), r1, -TimeDelta::minutes(5)).await;
        let reply = app
            .send(
                Caller::Coachee,
                Method::POST,
                &requests_path(started),
                Some(ask_body(5)),
            )
            .await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (StatusCode::CONFLICT, "session_started".into())
        );

        let request = coachee_asks(&mut app).await;
        let replaced = ask(&mut app, ask_body(6)).await;
        assert_eq!(replaced.status, StatusCode::OK, "{}", replaced.body);
        let (status, body) = act(&mut app, Caller::Coachee, request, "withdraw").await;
        assert_eq!(
            refusal(status, &body),
            (StatusCode::CONFLICT, "move_request_not_pending".into())
        );

        let pending = created_id(&replaced);
        let passed = (Utc::now() - TimeDelta::hours(1)).naive_utc();
        set_requested_start::<coaching_session_move_requests::Entity>(app.db(), pending, passed)
            .await;
        let (status, body) = act(&mut app, Caller::Coach, pending, "accept").await;
        assert_eq!(
            refusal(status, &body),
            (StatusCode::CONFLICT, "requested_time_passed".into())
        );

        seed_session_starting_in(app.db(), r1, TimeDelta::days(8)).await;
        let reply = ask(&mut app, ask_body(8)).await;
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
        let reply = ask(&mut app, ask_body(5)).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (StatusCode::CONFLICT, "inside_notice_period".into())
        );
        assert_eq!(reply.body["details"]["notice_hours"], 720);

        remove_roles(app.db(), coach, app.fixture.o1).await;
        let reply = ask(&mut app, ask_body(5)).await;
        assert_eq!(
            refusal(reply.status, &reply.body),
            (StatusCode::CONFLICT, "participant_not_a_member".into())
        );
    })
    .await;
}

/// Signed out, every move request route is refused before it looks up the request.
#[tokio::test]
async fn signed_out_callers_cannot_reach_move_requests() {
    within_time_limit(assert_signed_out_refused(|app| {
        let (s1, request) = (app.fixture.s1, Id::new_v4());
        vec![
            (Method::POST, requests_path(s1)),
            (Method::POST, request_path(s1, request, "withdraw")),
            (Method::POST, request_path(s1, request, "accept")),
            (Method::POST, request_path(s1, request, "decline")),
            (Method::POST, request_path(s1, request, "seen")),
        ]
    }))
    .await;
}
