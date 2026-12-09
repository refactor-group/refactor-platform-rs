//! Who can read, create, change and delete actions.
//!
//! Each test signs in as one kind of person, calls one of this module's routes against a
//! real database, and checks that the right people get through and everyone else is refused
//! with nothing changed.
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::{Method, StatusCode};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use domain::status::Status;
use domain::test_utils::sqlite::read_back::{
    action_assignees, action_review_markers, action_state, session_content,
};
use domain::test_utils::sqlite::{within_time_limit, Caller};
use domain::Id;
use serde_json::{json, Value};

use crate::test_utils::sqlite::{
    assert_signed_out_refused, created_id, ids, TestApp, NON_PARTICIPANTS,
};

/// An action body in `session` with `assignee_ids`.
fn action(session: Id, assignee_ids: &[Id]) -> Value {
    json!({
        "coaching_session_id": session,
        "body": "Revised action kumquat",
        "status": "InProgress",
        "assignee_ids": assignee_ids,
    })
}

/// An action's body, status, assignees and review markers, for comparing before and after a
/// refusal.
async fn action_snapshot(
    app: &TestApp,
    action: Id,
) -> (
    Option<(Option<String>, Status)>,
    Option<BTreeSet<Id>>,
    BTreeMap<Id, String>,
) {
    (
        action_state(app.db(), action).await,
        action_assignees(app.db(), action).await,
        action_review_markers(app.db(), action).await,
    )
}

/// A timestamp field of a response, as an instant.
fn instant(value: &Value) -> DateTime<FixedOffset> {
    value
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .unwrap_or_else(|| panic!("expected an RFC 3339 timestamp, got {value}"))
}

/// The action as `caller` reads it.
async fn read_action(app: &mut TestApp, caller: Caller, action: Id) -> Value {
    let reply = app
        .send(caller, Method::GET, &format!("/actions/{action}"), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{caller:?} {}", reply.body);
    reply.body["data"].clone()
}

/// Marks `action` reviewed as `caller`, with `body` if given, and returns the reply's data.
async fn review(app: &mut TestApp, caller: Caller, action: Id, body: Option<Value>) -> Value {
    let reply = app
        .send(
            caller,
            Method::POST,
            &format!("/actions/{action}/review"),
            body,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{caller:?} {}", reply.body);
    reply.body["data"].clone()
}

/// Asserts a 409 naming REMOVED as an assignee no longer in O1.
fn assert_assignee_not_a_member(app: &TestApp, body: &Value) {
    let details = &body["details"];
    assert_eq!(details["reason"], "assignee_not_a_member", "{body}");
    assert_eq!(
        details["user_id"],
        json!(app.fixture.user(Caller::Removed)),
        "{body}"
    );
    assert_eq!(details["organization_id"], json!(app.fixture.o1), "{body}");
}

/// ACT-14
#[tokio::test]
async fn a_coach_lists_the_sessions_actions() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let fixture = &app.fixture;
        let path = format!("/actions?coaching_session_id={}", fixture.s1);
        let expected = ids([fixture.a1, fixture.a2, fixture.a3]);

        assert_eq!(
            app.expect(Caller::Coach, Method::GET, &path, None).await,
            (StatusCode::OK, expected)
        );
    })
    .await;
}

/// ACT-15
#[tokio::test]
async fn a_coachee_lists_every_action_of_the_session() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let fixture = &app.fixture;
        let path = format!("/actions?coaching_session_id={}", fixture.s1);
        let expected = ids([fixture.a1, fixture.a2, fixture.a3]);

        assert_eq!(
            app.expect(Caller::Coachee, Method::GET, &path, None).await,
            (StatusCode::OK, expected)
        );
    })
    .await;
}

/// ACT-16
#[tokio::test]
async fn non_participants_cannot_list_the_sessions_actions() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!("/actions?coaching_session_id={}", app.fixture.s1);

        for caller in NON_PARTICIPANTS {
            let (status, _) = app.expect(caller, Method::GET, &path, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?}");
        }
    })
    .await;
}

/// ACT-17
#[tokio::test]
async fn a_removed_coachee_cannot_list_their_sessions_actions() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!("/actions?coaching_session_id={}", app.fixture.s3);

        let (status, _) = app.expect(Caller::Removed, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    })
    .await;
}

/// ACT-27
#[tokio::test]
async fn participants_read_the_action() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let a1 = app.fixture.a1;
        let coach = app.fixture.user(Caller::Coach);

        for caller in [Caller::Coach, Caller::Coachee] {
            let reply = app
                .send(caller, Method::GET, &format!("/actions/{a1}"), None)
                .await;
            assert_eq!(
                (reply.status, reply.ids()),
                (StatusCode::OK, ids([a1])),
                "{caller:?}"
            );
            assert_eq!(
                reply.body["data"]["assignee_ids"],
                json!([coach]),
                "{caller:?}"
            );
        }
    })
    .await;
}

/// ACT-28
#[tokio::test]
async fn participants_create_an_action_assigned_to_the_coachee() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let s1 = app.fixture.s1;
        let coachee = app.fixture.user(Caller::Coachee);

        for caller in [Caller::Coach, Caller::Coachee] {
            let before = session_content(app.db(), s1).await;
            let reply = app
                .send(
                    caller,
                    Method::POST,
                    "/actions",
                    Some(action(s1, &[coachee])),
                )
                .await;

            assert_eq!(reply.status, StatusCode::OK, "{caller:?}");
            assert_eq!(reply.body["status_code"], 201, "{caller:?}");
            assert_eq!(
                reply.body["data"]["assignee_ids"],
                json!([coachee]),
                "{caller:?}"
            );
            let new_action = created_id(&reply);
            assert!(!before.contains(&new_action), "{caller:?}");
            assert!(
                session_content(app.db(), s1).await.contains(&new_action),
                "{caller:?}"
            );
            assert_eq!(
                action_assignees(app.db(), new_action).await,
                Some(BTreeSet::from([coachee])),
                "{caller:?}"
            );
        }
    })
    .await;
}

/// ACT-29
#[tokio::test]
async fn participants_update_the_action() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s1, a1) = (app.fixture.s1, app.fixture.a1);

        for (caller, text) in [(Caller::Coach, "By coach"), (Caller::Coachee, "By coachee")] {
            let body = json!({
                "coaching_session_id": s1,
                "body": text,
                "status": "InProgress",
            });
            assert_eq!(
                app.expect(caller, Method::PUT, &format!("/actions/{a1}"), Some(body))
                    .await,
                (StatusCode::OK, ids([a1])),
                "{caller:?}"
            );
            assert_eq!(
                action_state(app.db(), a1).await,
                Some((Some(text.to_string()), Status::InProgress)),
                "{caller:?}"
            );
        }
    })
    .await;
}

/// ACT-30
#[tokio::test]
async fn participants_update_the_action_status() {
    within_time_limit(async {
        for caller in [Caller::Coach, Caller::Coachee] {
            let mut app = TestApp::new().await;
            let a1 = app.fixture.a1;

            let reply = app
                .send(
                    caller,
                    Method::PUT,
                    &format!("/actions/{a1}/status?value=on_hold"),
                    None,
                )
                .await;
            assert_eq!(
                (reply.status, reply.ids()),
                (StatusCode::OK, ids([a1])),
                "{caller:?}"
            );
            assert_eq!(reply.body["data"]["status"], "OnHold", "{caller:?}");
            let status = action_state(app.db(), a1).await.map(|(_, status)| status);
            assert_eq!(status, Some(Status::OnHold), "{caller:?}");
        }
    })
    .await;
}

/// ACT-31
#[tokio::test]
async fn participants_delete_the_action() {
    within_time_limit(async {
        for caller in [Caller::Coach, Caller::Coachee] {
            let mut app = TestApp::new().await;
            let a1 = app.fixture.a1;

            let reply = app
                .send(caller, Method::DELETE, &format!("/actions/{a1}"), None)
                .await;

            assert_eq!(reply.status, StatusCode::OK, "{caller:?}");
            assert_eq!(reply.body["id"], json!(a1), "{caller:?}");
            assert_eq!(action_state(app.db(), a1).await, None, "{caller:?}");
        }
    })
    .await;
}

/// ACT-32
#[tokio::test]
async fn non_participants_cannot_read_the_action() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let a1 = app.fixture.a1;

        for caller in NON_PARTICIPANTS {
            let (status, _) = app
                .expect(caller, Method::GET, &format!("/actions/{a1}"), None)
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?}");
        }
        let (status, _) = app
            .expect(
                Caller::Coach,
                Method::GET,
                &format!("/actions/{}", Id::new_v4()),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unknown action");
    })
    .await;
}

/// ACT-33
#[tokio::test]
async fn non_participants_cannot_create_an_action_in_the_session() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let s1 = app.fixture.s1;
        let coachee = app.fixture.user(Caller::Coachee);
        let before = session_content(app.db(), s1).await;
        app.take_emailed().await;

        for caller in NON_PARTICIPANTS {
            let (status, _) = app
                .expect(
                    caller,
                    Method::POST,
                    "/actions",
                    Some(action(s1, &[coachee])),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?}");
            assert_eq!(session_content(app.db(), s1).await, before, "{caller:?}");
        }
        let (status, _) = app
            .expect(
                Caller::Coach,
                Method::POST,
                "/actions",
                Some(action(Id::new_v4(), &[coachee])),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unknown session");
        assert_eq!(app.take_emailed().await, Vec::<String>::new());
    })
    .await;
}

/// ACT-34
#[tokio::test]
async fn non_participants_cannot_change_the_action() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s1, a1) = (app.fixture.s1, app.fixture.a1);
        let coach = app.fixture.user(Caller::Coach);
        let before = action_snapshot(&app, a1).await;

        for caller in NON_PARTICIPANTS {
            for (method, path, body) in [
                (
                    Method::PUT,
                    format!("/actions/{a1}"),
                    Some(action(s1, &[coach])),
                ),
                (
                    Method::PUT,
                    format!("/actions/{a1}/status?value=completed"),
                    None,
                ),
                (Method::POST, format!("/actions/{a1}/review"), None),
                (Method::DELETE, format!("/actions/{a1}"), None),
            ] {
                let (status, _) = app.expect(caller, method.clone(), &path, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?} {method} {path}");
                assert_eq!(
                    action_snapshot(&app, a1).await,
                    before,
                    "{caller:?} {method} {path}"
                );
            }
        }
    })
    .await;
}

/// ACT-35
#[tokio::test]
async fn a_removed_coachee_cannot_reach_their_sessions_actions() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s3, a6) = (app.fixture.s3, app.fixture.a6);
        let removed = app.fixture.user(Caller::Removed);
        let before = action_snapshot(&app, a6).await;
        let content = session_content(app.db(), s3).await;
        let path = format!("/actions/{a6}");
        let review_path = format!("/actions/{a6}/review");

        for (method, path, body) in [
            (Method::GET, path.as_str(), None),
            (Method::PUT, path.as_str(), Some(action(s3, &[removed]))),
            (Method::POST, review_path.as_str(), None),
            (Method::DELETE, path.as_str(), None),
            (Method::POST, "/actions", Some(action(s3, &[removed]))),
        ] {
            let (status, _) = app
                .expect(Caller::Removed, method.clone(), path, body)
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }
        assert_eq!(action_snapshot(&app, a6).await, before);
        assert_eq!(session_content(app.db(), s3).await, content);
    })
    .await;
}

/// ACT-36
#[tokio::test]
async fn assignees_outside_the_relationship_are_refused() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s1, a3) = (app.fixture.s1, app.fixture.a3);
        let member = app.fixture.user(Caller::Member);
        let content = session_content(app.db(), s1).await;
        let a3_before = action_snapshot(&app, a3).await;
        app.take_emailed().await;

        let (status, _) = app
            .expect(
                Caller::Coach,
                Method::POST,
                "/actions",
                Some(action(s1, &[member])),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "POST");
        assert_eq!(session_content(app.db(), s1).await, content, "POST");

        let (status, _) = app
            .expect(
                Caller::Coach,
                Method::PUT,
                &format!("/actions/{a3}"),
                Some(action(s1, &[member])),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "PUT");
        assert_eq!(action_snapshot(&app, a3).await, a3_before, "PUT");
        assert_eq!(app.take_emailed().await, Vec::<String>::new());
    })
    .await;
}

/// ACT-36
#[tokio::test]
async fn an_assignee_outside_the_relationship_is_told_to_name_its_participants() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let s1 = app.fixture.s1;
        let member = app.fixture.user(Caller::Member);

        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                "/actions",
                Some(action(s1, &[member])),
            )
            .await;

        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            reply.body["message"],
            "assignee_ids must name participants in the action's relationship."
        );
    })
    .await;
}

/// ACT-37
#[tokio::test]
async fn assigning_a_coachee_who_left_is_refused() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let s3 = app.fixture.s3;
        let removed = app.fixture.user(Caller::Removed);
        let content = session_content(app.db(), s3).await;
        app.take_emailed().await;

        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                "/actions",
                Some(action(s3, &[removed])),
            )
            .await;

        assert_eq!(reply.status, StatusCode::CONFLICT);
        assert_assignee_not_a_member(&app, &reply.body);
        assert_eq!(session_content(app.db(), s3).await, content);
        assert_eq!(app.take_emailed().await, Vec::<String>::new());
    })
    .await;
}

/// ACT-38
#[tokio::test]
async fn a_coach_edits_an_action_still_assigned_to_a_coachee_who_left() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s3, a6) = (app.fixture.s3, app.fixture.a6);
        let removed = app.fixture.user(Caller::Removed);
        app.take_emailed().await;
        let body = json!({
            "coaching_session_id": s3,
            "body": "Edited kumquat",
            "status": "InProgress",
            "assignee_ids": [removed],
        });

        let reply = app
            .send(
                Caller::Coach,
                Method::PUT,
                &format!("/actions/{a6}"),
                Some(body),
            )
            .await;
        assert_eq!((reply.status, reply.ids()), (StatusCode::OK, ids([a6])));
        assert_eq!(reply.body["data"]["assignee_ids"], json!([removed]));
        assert_eq!(
            action_state(app.db(), a6).await,
            Some((Some("Edited kumquat".to_string()), Status::InProgress))
        );
        assert_eq!(
            action_assignees(app.db(), a6).await,
            Some(BTreeSet::from([removed]))
        );
        assert_eq!(app.take_emailed().await, Vec::<String>::new());
    })
    .await;
}

/// ACT-39
#[tokio::test]
async fn adding_a_coachee_who_left_as_an_assignee_is_refused() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s3, a7) = (app.fixture.s3, app.fixture.a7);
        let removed = app.fixture.user(Caller::Removed);
        let before = action_snapshot(&app, a7).await;
        app.take_emailed().await;

        let reply = app
            .send(
                Caller::Coach,
                Method::PUT,
                &format!("/actions/{a7}"),
                Some(action(s3, &[removed])),
            )
            .await;

        assert_eq!(reply.status, StatusCode::CONFLICT);
        assert_assignee_not_a_member(&app, &reply.body);
        assert_eq!(action_snapshot(&app, a7).await, before);
        assert_eq!(app.take_emailed().await, Vec::<String>::new());
    })
    .await;
}

/// ACT-40
#[tokio::test]
async fn a_goal_from_another_relationship_is_refused_like_an_unknown_one() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s1, g2) = (app.fixture.s1, app.fixture.g2);
        let content = session_content(app.db(), s1).await;

        let a1 = app.fixture.a1;
        let a1_before = action_snapshot(&app, a1).await;

        for (method, path) in [
            (Method::POST, "/actions".to_string()),
            (Method::PUT, format!("/actions/{a1}")),
        ] {
            let mut replies = Vec::new();
            for goal in [g2, Id::new_v4()] {
                let mut body = action(s1, &[]);
                body["goal_id"] = json!(goal);
                let reply = app
                    .send(Caller::Coach, method.clone(), &path, Some(body))
                    .await;
                assert_eq!(
                    session_content(app.db(), s1).await,
                    content,
                    "{method} {goal}"
                );
                replies.push((reply.status, reply.bytes));
            }
            assert_eq!(replies[0].0, StatusCode::UNPROCESSABLE_ENTITY, "{method}");
            assert_eq!(
                replies[0], replies[1],
                "{method}: another relationship's goal is refused like an unknown one"
            );
        }
        assert_eq!(action_snapshot(&app, a1).await, a1_before);
    })
    .await;
}

/// ACT-42
#[tokio::test]
async fn signed_out_callers_cannot_reach_actions() {
    within_time_limit(assert_signed_out_refused(|app| {
        let fixture = &app.fixture;
        let (o1, r1, s1, a1) = (fixture.o1, fixture.r1, fixture.s1, fixture.a1);
        let coachee = fixture.user(Caller::Coachee);
        vec![
            (Method::GET, format!("/actions?coaching_session_id={s1}")),
            (Method::POST, "/actions".to_string()),
            (Method::GET, format!("/actions/{a1}")),
            (Method::PUT, format!("/actions/{a1}")),
            (Method::PUT, format!("/actions/{a1}/status?value=completed")),
            (Method::POST, format!("/actions/{a1}/review")),
            (Method::DELETE, format!("/actions/{a1}")),
            (Method::GET, format!("/users/{coachee}/actions")),
            (
                Method::GET,
                format!("/organizations/{o1}/coaching_relationships/actions"),
            ),
            (
                Method::GET,
                format!("/organizations/{o1}/coaching_relationships/{r1}/actions"),
            ),
        ]
    }))
    .await;
}

/// ACT-52
#[tokio::test]
async fn participants_mark_an_action_reviewed_for_themselves_only() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let a1 = app.fixture.a1;
        let updated_at = instant(&read_action(&mut app, Caller::Coach, a1).await["updated_at"]);

        let first = review(&mut app, Caller::Coach, a1, None).await;
        assert_eq!(first["previous_last_reviewed_at"], Value::Null, "{first}");
        assert_eq!(instant(&first["last_reviewed_at"]), updated_at, "{first}");

        let again = review(&mut app, Caller::Coach, a1, None).await;
        assert_eq!(
            again["previous_last_reviewed_at"], first["last_reviewed_at"],
            "{again}"
        );

        let coach_view = read_action(&mut app, Caller::Coach, a1).await;
        assert_eq!(
            instant(&coach_view["viewer_last_reviewed_at"]),
            updated_at,
            "{coach_view}"
        );
        let coachee_view = read_action(&mut app, Caller::Coachee, a1).await;
        assert_eq!(
            coachee_view["viewer_last_reviewed_at"],
            Value::Null,
            "{coachee_view}"
        );

        let reviewed = review(&mut app, Caller::Coachee, a1, None).await;
        assert_eq!(
            instant(&reviewed["last_reviewed_at"]),
            updated_at,
            "{reviewed}"
        );
    })
    .await;
}

/// ACT-53
#[tokio::test]
async fn every_action_list_carries_the_callers_own_marker() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let fixture = &app.fixture;
        let (o1, r1, s1, a1, a2) = (fixture.o1, fixture.r1, fixture.s1, fixture.a1, fixture.a2);
        let coachee = fixture.user(Caller::Coachee);
        let coach_marker =
            review(&mut app, Caller::Coach, a1, None).await["last_reviewed_at"].clone();
        review(&mut app, Caller::Coachee, a2, None).await;

        for path in [
            format!("/actions?coaching_session_id={s1}"),
            format!("/users/{coachee}/actions"),
            format!("/organizations/{o1}/coaching_relationships/{r1}/actions"),
        ] {
            let reply = app.send(Caller::Coach, Method::GET, &path, None).await;
            assert_eq!(reply.status, StatusCode::OK, "{path} {}", reply.body);
            let markers = markers_by_id(&reply.body["data"]);
            assert_eq!(markers[&a1], coach_marker, "{path}");
            assert_eq!(markers[&a2], Value::Null, "{path}");
        }

        let path = format!("/organizations/{o1}/coaching_relationships/actions");
        let reply = app.send(Caller::Coach, Method::GET, &path, None).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let markers = markers_by_id(&reply.body["data"]["actions_by_relationship"][r1.to_string()]);
        assert_eq!(markers[&a1], coach_marker);
        assert_eq!(markers[&a2], Value::Null);
    })
    .await;
}

/// Each listed action's `viewer_last_reviewed_at`, by action id.
fn markers_by_id(actions: &Value) -> BTreeMap<Id, Value> {
    actions
        .as_array()
        .unwrap_or_else(|| panic!("expected a list of actions, got {actions}"))
        .iter()
        .map(|action| {
            let id = action["id"].as_str().and_then(|id| id.parse().ok());
            (
                id.unwrap_or_else(|| panic!("an action without an id: {action}")),
                action["viewer_last_reviewed_at"].clone(),
            )
        })
        .collect()
}

/// ACT-54
#[tokio::test]
async fn a_review_covers_only_the_version_the_reviewer_was_shown() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s1, a2) = (app.fixture.s1, app.fixture.a2);
        let coachee = app.fixture.user(Caller::Coachee);
        let shown = read_action(&mut app, Caller::Coach, a2).await["updated_at"].clone();

        let edit = app
            .send(
                Caller::Coachee,
                Method::PUT,
                &format!("/actions/{a2}"),
                Some(action(s1, &[coachee])),
            )
            .await;
        assert_eq!(edit.status, StatusCode::OK, "{}", edit.body);
        let current = edit.body["data"]["updated_at"].clone();
        assert!(instant(&current) > instant(&shown), "{shown} {current}");

        let stale = review(
            &mut app,
            Caller::Coach,
            a2,
            Some(json!({ "updated_at": shown })),
        )
        .await;
        assert_eq!(
            instant(&stale["last_reviewed_at"]),
            instant(&shown),
            "{stale}"
        );
        let coach_view = read_action(&mut app, Caller::Coach, a2).await;
        assert!(
            instant(&coach_view["viewer_last_reviewed_at"]) < instant(&coach_view["updated_at"]),
            "the edit the coach was not shown stays unreviewed: {coach_view}"
        );

        let to_millis = instant(&current).to_rfc3339_opts(SecondsFormat::Millis, true);
        let millis = review(
            &mut app,
            Caller::Coach,
            a2,
            Some(json!({ "updated_at": to_millis })),
        )
        .await;
        assert_eq!(
            instant(&millis["last_reviewed_at"]),
            instant(&current),
            "a version cut to milliseconds names the current one: {millis}"
        );

        let fresh = review(
            &mut app,
            Caller::Coach,
            a2,
            Some(json!({ "updated_at": current })),
        )
        .await;
        assert_eq!(
            instant(&fresh["last_reviewed_at"]),
            instant(&current),
            "{fresh}"
        );

        let older = review(
            &mut app,
            Caller::Coach,
            a2,
            Some(json!({ "updated_at": shown })),
        )
        .await;
        assert_eq!(
            instant(&older["last_reviewed_at"]),
            instant(&current),
            "a marker never moves back: {older}"
        );
    })
    .await;
}

/// ACT-55
#[tokio::test]
async fn a_writer_has_reviewed_their_own_change_and_the_other_participant_has_not() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let (s1, a2) = (app.fixture.s1, app.fixture.a2);
        let coachee = app.fixture.user(Caller::Coachee);
        review(&mut app, Caller::Coachee, a2, None).await;

        let edit = app
            .send(
                Caller::Coach,
                Method::PUT,
                &format!("/actions/{a2}"),
                Some(action(s1, &[coachee])),
            )
            .await;
        assert_eq!(edit.status, StatusCode::OK, "{}", edit.body);
        let edited = &edit.body["data"];
        assert_eq!(
            instant(&edited["viewer_last_reviewed_at"]),
            instant(&edited["updated_at"]),
            "{edited}"
        );

        let coachee_view = read_action(&mut app, Caller::Coachee, a2).await;
        assert!(
            instant(&coachee_view["viewer_last_reviewed_at"])
                < instant(&coachee_view["updated_at"]),
            "{coachee_view}"
        );

        let status = app
            .send(
                Caller::Coachee,
                Method::PUT,
                &format!("/actions/{a2}/status?value=completed"),
                None,
            )
            .await;
        assert_eq!(status.status, StatusCode::OK, "{}", status.body);
        let completed = &status.body["data"];
        assert_eq!(completed["assignee_ids"], json!([coachee]), "{completed}");
        assert_eq!(
            instant(&completed["viewer_last_reviewed_at"]),
            instant(&completed["updated_at"]),
            "{completed}"
        );
        assert!(
            instant(&completed["updated_at"]) > instant(&edited["updated_at"]),
            "{completed}"
        );

        let created = app
            .send(
                Caller::Coachee,
                Method::POST,
                "/actions",
                Some(action(s1, &[coachee])),
            )
            .await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.body);
        let created = &created.body["data"];
        assert_eq!(
            instant(&created["viewer_last_reviewed_at"]),
            instant(&created["updated_at"]),
            "{created}"
        );
    })
    .await;
}

/// ACT-56
#[tokio::test]
async fn a_malformed_review_body_is_refused_and_writes_nothing() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let a1 = app.fixture.a1;
        let updated_at = read_action(&mut app, Caller::Coach, a1).await["updated_at"].clone();
        let before = action_snapshot(&app, a1).await;

        for body in [
            json!({ "updated_at": "yesterday" }),
            json!({ "updated_at": updated_at, "status": "Completed" }),
            json!([]),
        ] {
            let reply = app
                .send(
                    Caller::Coach,
                    Method::POST,
                    &format!("/actions/{a1}/review"),
                    Some(body.clone()),
                )
                .await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        }
        assert_eq!(action_snapshot(&app, a1).await, before);
    })
    .await;
}
