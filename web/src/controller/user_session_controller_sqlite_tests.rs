//! What a login notes in the activity recorder.

use domain::test_utils::sqlite::fixture::PASSWORD;
use domain::test_utils::sqlite::{within_time_limit, Caller};

use crate::test_utils::sqlite::TestApp;

#[tokio::test]
async fn a_successful_login_notes_the_login() {
    within_time_limit(async {
        let app = TestApp::new().await;

        let status = app.log_in(&Caller::Coach.email(), PASSWORD).await;

        assert_eq!(status, 200);
        let noted = app.user_activity.take();
        assert_eq!(noted.len(), 1, "{noted:?}");
        assert_eq!(noted[0].user_id, app.fixture.user(Caller::Coach));
        assert!(noted[0].logged_in_at.is_some(), "{noted:?}");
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
