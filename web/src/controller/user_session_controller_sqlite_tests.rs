//! What a login notes in the activity recorder, and the session id it issues.

use domain::test_utils::sqlite::fixture::PASSWORD;
use domain::test_utils::sqlite::{within_time_limit, Caller};

use crate::test_utils::sqlite::TestApp;

#[tokio::test]
async fn a_successful_login_notes_the_login() {
    within_time_limit(async {
        let app = TestApp::new().await;

        let status = app.log_in(&Caller::Coach.email(), PASSWORD).await;

        assert_eq!(status, 200);
        let noted = app.only_noted();
        assert_eq!(noted.user_id, app.fixture.user(Caller::Coach));
        assert!(noted.logged_in_at.is_some(), "{noted:?}");
    })
    .await
}

#[tokio::test]
async fn a_failed_login_notes_nothing() {
    within_time_limit(async {
        let app = TestApp::new().await;

        let status = app.log_in(&Caller::Coach.email(), "wrong-password").await;

        assert_eq!(status, 401);
        assert!(app.user_activity.take().is_empty());
    })
    .await
}

/// The `id=...` pair of a `set-cookie` value.
fn session_id(cookie: &str) -> &str {
    cookie.split(';').next().unwrap_or_default()
}

/// A victim signing in on a cookie an attacker planted gets a new id; the planted one stays signed out.
#[tokio::test]
async fn signing_in_on_a_planted_session_issues_a_new_id() {
    within_time_limit(async {
        let app = TestApp::new().await;
        let planted = app.sign_in_carrying(None, Caller::Outsider).await;

        let issued = app.sign_in_carrying(Some(&planted), Caller::Coach).await;

        assert_ne!(session_id(&issued), session_id(&planted));
        let coach = format!("/users/{}", app.fixture.user(Caller::Coach));
        assert_eq!(app.status_carrying(&planted, &coach).await, 401);
        assert_eq!(app.status_carrying(&issued, &coach).await, 200);
    })
    .await
}
