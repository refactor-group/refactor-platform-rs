//! Who may read and change a user's notification settings, and what each call returns.
//!
//! Each test signs in as one kind of person and calls the routes against a real database.
//! `web/src/test_utils/README.md` describes the people and the database.

use axum::http::{Method, StatusCode};
use domain::test_utils::sqlite::{within_time_limit, Caller};
use serde_json::json;

use crate::test_utils::sqlite::{assert_signed_out_refused, TestApp};

/// Both settings, as the routes return them.
fn settings(suggested_actions: bool, action_due_reminder: bool) -> serde_json::Value {
    json!({
        "suggested_actions_email_enabled": suggested_actions,
        "action_due_reminder_email_enabled": action_due_reminder,
    })
}

/// The user reads their defaults, keeps them with an empty change, then turns each email off
/// in turn, leaving the other as it was.
#[tokio::test]
async fn the_user_reads_and_changes_their_own_settings() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let coachee = app.fixture.user(Caller::Coachee);
        let path = format!("/users/{coachee}/notification_settings");

        let reply = app.send(Caller::Coachee, Method::GET, &path, None).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body["data"], settings(true, true));

        let reply = app
            .send(Caller::Coachee, Method::PUT, &path, Some(json!({})))
            .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body["data"], settings(true, true));

        let off = json!({ "action_due_reminder_email_enabled": false });
        let reply = app
            .send(Caller::Coachee, Method::PUT, &path, Some(off))
            .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body["data"], settings(true, false));

        let off = json!({ "suggested_actions_email_enabled": false });
        let reply = app
            .send(Caller::Coachee, Method::PUT, &path, Some(off))
            .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body["data"], settings(false, false));

        let reply = app.send(Caller::Coachee, Method::GET, &path, None).await;
        assert_eq!(reply.body["data"], settings(false, false));
    })
    .await;
}

/// A misspelled setting is refused rather than appearing to save.
#[tokio::test]
async fn an_unknown_setting_is_refused() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let coachee = app.fixture.user(Caller::Coachee);
        let path = format!("/users/{coachee}/notification_settings");

        let reply = app
            .send(
                Caller::Coachee,
                Method::PUT,
                &path,
                Some(json!({ "suggested_action_email_enabled": false })),
            )
            .await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);

        let reply = app.send(Caller::Coachee, Method::GET, &path, None).await;
        assert_eq!(reply.body["data"], settings(true, true));
    })
    .await;
}

/// Nobody else reads or changes a user's settings.
#[tokio::test]
async fn only_the_user_reads_or_changes_their_settings() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let coachee = app.fixture.user(Caller::Coachee);
        let path = format!("/users/{coachee}/notification_settings");
        let off = json!({ "suggested_actions_email_enabled": false });

        for caller in [Caller::Coach, Caller::Member, Caller::Admin, Caller::Super] {
            let reply = app.send(caller, Method::GET, &path, None).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "GET {caller:?}");

            let reply = app
                .send(caller, Method::PUT, &path, Some(off.clone()))
                .await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "PUT {caller:?}");
        }

        let reply = app.send(Caller::Coachee, Method::GET, &path, None).await;
        assert_eq!(reply.body["data"], settings(true, true));
    })
    .await;
}

/// Neither route answers a request with no session.
#[tokio::test]
async fn signed_out_requests_are_refused() {
    within_time_limit(assert_signed_out_refused(|app| {
        let path = format!(
            "/users/{}/notification_settings",
            app.fixture.user(Caller::Coachee)
        );
        vec![(Method::GET, path.clone()), (Method::PUT, path)]
    }))
    .await;
}
