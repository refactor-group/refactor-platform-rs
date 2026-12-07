//! Signed-in users read from sessions as production stores them, and open event streams
//! from the registry, through the real router.
//! `web/src/test_utils/README.md` describes the people and the database.

use std::collections::HashSet;

use axum::http::Method;
use domain::test_utils::sqlite::Caller;

use super::{count, signed_in_users, Counts};
use crate::test_utils::sqlite::TestApp;

/// The users signed in, read from the stored sessions the way the job reads them.
fn signed_in(app: &TestApp) -> HashSet<String> {
    let signed_in = signed_in_users(&app.session_blobs());
    assert_eq!(signed_in.undecodable, 0, "every stored session decodes");
    signed_in.users
}

/// Pins the `Record` and `axum-login` layouts of a real login: if either changes, the job
/// would silently count no one. The store's own encoding is copied, not pinned; see the
/// `active_users` module docs.
#[tokio::test]
async fn decodes_the_user_a_login_stores() {
    let mut app = TestApp::new().await;

    app.sign_in(Caller::Coach).await;

    assert_eq!(
        signed_in(&app),
        HashSet::from([app.fixture.user(Caller::Coach).to_string()])
    );
}

#[tokio::test]
async fn a_signed_out_user_is_not_signed_in() {
    let mut app = TestApp::new().await;
    app.sign_in(Caller::Coach).await;

    let reply = app
        .send(Caller::Coach, Method::DELETE, "/delete", None)
        .await;
    assert!(reply.status.is_success(), "signing out: {}", reply.status);

    assert!(signed_in(&app).is_empty());
}

#[tokio::test]
async fn closing_the_last_tab_ends_the_connection() {
    let mut app = TestApp::new().await;
    let coach = app.fixture.user(Caller::Coach).to_string();

    let first_tab = app.listen(Caller::Coach).await;
    let second_tab = app.listen(Caller::Coach).await;
    assert_eq!(app.sse().connection_count(), 2);
    assert_eq!(
        app.sse().connected_user_ids(),
        HashSet::from([coach.clone()])
    );

    drop(first_tab);
    assert_eq!(app.sse().connection_count(), 1);
    assert_eq!(app.sse().connected_user_ids(), HashSet::from([coach]));

    drop(second_tab);
    assert_eq!(app.sse().connection_count(), 0);
    assert!(app.sse().connected_user_ids().is_empty());
}

#[tokio::test]
async fn a_user_with_a_tab_open_is_active_and_one_without_is_inactive() {
    let mut app = TestApp::new().await;
    app.sign_in(Caller::Coachee).await;
    let _tab = app.listen(Caller::Coach).await;

    let counts = count(&signed_in(&app), &app.sse().connected_user_ids());

    assert_eq!(
        counts,
        Counts {
            active: 1,
            inactive: 1
        }
    );
}

#[tokio::test]
async fn a_session_that_cannot_be_read_is_counted_apart() {
    let mut app = TestApp::new().await;
    app.sign_in(Caller::Coach).await;
    let mut blobs = app.session_blobs();
    blobs.push(b"not a record".to_vec());

    let signed_in = signed_in_users(&blobs);

    assert_eq!(
        signed_in.users,
        HashSet::from([app.fixture.user(Caller::Coach).to_string()])
    );
    assert_eq!(signed_in.undecodable, 1);
}
