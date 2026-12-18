//! Which requests the activity layer notes, through the production route table.

use axum::http::{Method, StatusCode};
use domain::test_utils::sqlite::{within_time_limit, Caller};

use crate::test_utils::sqlite::TestApp;

/// The app with `caller` signed in and their login already taken from the recorder.
async fn signed_in(caller: Caller) -> TestApp {
    let mut app = TestApp::new().await;
    app.sign_in(caller).await;
    app.user_activity.take();
    app
}

#[tokio::test]
async fn a_signed_in_request_notes_that_user() {
    within_time_limit(async {
        let app = signed_in(Caller::Coach).await;
        let path = format!("/coaching_sessions/{}", app.fixture.s1);

        let reply = app
            .send_signed_in(Caller::Coach, Method::GET, &path, None)
            .await;

        assert_eq!(reply.status, StatusCode::OK);
        let noted = app.user_activity.take();
        assert_eq!(noted.len(), 1, "{noted:?}");
        assert_eq!(noted[0].user_id, app.fixture.user(Caller::Coach));
        assert_eq!(noted[0].logged_in_at, None);
    })
    .await
}

#[tokio::test]
async fn a_signed_out_request_notes_nothing() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let path = format!("/coaching_sessions/{}", app.fixture.s1);

        let reply = app.send_signed_out(Method::GET, &path).await;

        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert!(app.user_activity.take().is_empty());
    })
    .await
}

#[tokio::test]
async fn opening_the_event_stream_notes_nothing() {
    within_time_limit(async {
        let mut app = signed_in(Caller::Coach).await;

        let (status, _) = app.open(Caller::Coach, "/sse").await;

        assert_eq!(status, StatusCode::OK);
        assert!(app.user_activity.take().is_empty());
    })
    .await
}
