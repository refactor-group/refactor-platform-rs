//! Checks which reset emails and links a password reset request's background work leaves behind.

use std::sync::Arc;

use entity::email_outbox::State;
use sea_orm::{DatabaseConnection, EntityTrait};
use service::config::Config;

use super::process_reset_in_background;
use crate::email_outbox::OutgoingEmail;
use crate::magic_link_token::validate_token;
use crate::magic_link_tokens;
use crate::test_utils::email_outbox::{emails, rows};
use crate::test_utils::sqlite::{self, mirror_migration_defaults, seed_user, within_time_limit};
use crate::token_purpose::TokenPurpose;

/// Enough to compose the reset email and send it.
fn composing() -> Config {
    Config::from_args([
        "test",
        "--frontend-base-url=https://app.example.com",
        "--resend-api-key=test_key",
    ])
}

/// Enough to compose the reset email, with no provider to send it.
fn no_provider() -> Config {
    Config::from_args(["test", "--frontend-base-url=https://app.example.com"])
}

/// A reset link lifetime no timestamp holds.
fn overlong_links() -> Config {
    Config::from_args([
        "test",
        "--frontend-base-url=https://app.example.com",
        "--resend-api-key=test_key",
        "--password-reset-token-expiry-seconds=18446744073709551615",
    ])
}

/// A database with one user; returns it and their email address.
async fn with_user() -> (Arc<DatabaseConnection>, crate::Id, String) {
    let db = sqlite::database().await;
    mirror_migration_defaults(&db).await;
    let id = seed_user(&db).await;
    (Arc::new(db), id, format!("{id}@example.com"))
}

/// Runs the background work for a reset of `email` under `config`.
async fn request(db: &Arc<DatabaseConnection>, config: &Config, email: &str) {
    process_reset_in_background(
        Arc::clone(db),
        email.to_string(),
        config.clone(),
        None,
        None,
    )
    .await;
}

/// Every stored magic link token.
async fn tokens(db: &DatabaseConnection) -> Vec<magic_link_tokens::Model> {
    magic_link_tokens::Entity::find()
        .all(db)
        .await
        .expect("the tokens read")
}

/// The raw token in a reset email's link.
fn link_token(email: &OutgoingEmail) -> String {
    email
        .text
        .split_once("https://app.example.com/reset-password/")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .expect("the email carries a reset link")
        .to_string()
}

/// The raw token in the reset link of the newest email, which must still be pending.
async fn newest_link_token(db: &DatabaseConnection) -> String {
    let newest = rows(db).await.pop().expect("an email is written");
    let email: OutgoingEmail =
        serde_json::from_value(newest.request.expect("the newest email is pending"))
            .expect("the stored email reads");
    link_token(&email)
}

#[tokio::test]
async fn a_reset_writes_one_email_whose_link_resets_only_that_users_password() {
    within_time_limit(async {
        let (db, user_id, email) = with_user().await;

        request(&db, &composing(), &email).await;

        let written = emails(&*db).await;
        let [(row, sent)] = written.as_slice() else {
            panic!("one email: {written:?}");
        };
        let stored = tokens(&db).await;
        let [token] = stored.as_slice() else {
            panic!("one token: {stored:?}");
        };
        assert_eq!(row.kind, "password_reset");
        assert_eq!(row.subject_key, format!("user/{user_id}/password_reset"));
        assert_eq!(row.recipient_user_id, user_id);
        assert_eq!(row.deadline, Some(token.expires_at.naive_utc()));
        assert_eq!(sent.to[0].email, email);
        let raw = link_token(sent);
        let reset = validate_token(&*db, &raw, TokenPurpose::PasswordReset)
            .await
            .expect("the link's token validates for a reset");
        assert_eq!(reset.id, user_id);
        validate_token(&*db, &raw, TokenPurpose::Setup)
            .await
            .expect_err("the link's token does not set up an account");
    })
    .await;
}

#[tokio::test]
async fn a_reset_for_an_unknown_email_writes_no_email_and_no_link() {
    within_time_limit(async {
        let (db, _, _) = with_user().await;

        request(&db, &composing(), "nobody@example.com").await;

        assert!(rows(&*db).await.is_empty());
        assert!(tokens(&db).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_second_reset_fails_the_unsent_older_email_and_ends_its_link() {
    within_time_limit(async {
        let (db, _, email) = with_user().await;
        request(&db, &composing(), &email).await;
        let first = newest_link_token(&db).await;

        request(&db, &composing(), &email).await;
        let second = newest_link_token(&db).await;

        let written = rows(&*db).await;
        let [older, newest] = written.as_slice() else {
            panic!("two rows: {written:?}");
        };
        assert_eq!(older.state, State::Failed, "{older:?}");
        assert_eq!(
            older.last_error.as_deref(),
            Some("superseded by a newer email")
        );
        assert_eq!(newest.state, State::Pending);
        validate_token(&*db, &first, TokenPurpose::PasswordReset)
            .await
            .expect_err("the older link no longer validates");
        validate_token(&*db, &second, TokenPurpose::PasswordReset)
            .await
            .expect("the newest link validates");
    })
    .await;
}

#[tokio::test]
async fn a_reset_on_a_stack_that_cannot_compose_its_email_writes_no_email_and_no_link() {
    within_time_limit(async {
        let (db, _, email) = with_user().await;

        for config in [
            Config::from_args(["test", "--resend-api-key=test_key"]),
            overlong_links(),
        ] {
            request(&db, &config, &email).await;

            assert!(rows(&*db).await.is_empty());
            assert!(tokens(&db).await.is_empty());
        }
    })
    .await;
}

#[tokio::test]
async fn a_reset_on_a_stack_with_no_email_provider_writes_no_email_and_no_link() {
    within_time_limit(async {
        let (db, _, email) = with_user().await;

        request(&db, &no_provider(), &email).await;

        assert!(rows(&*db).await.is_empty());
        assert!(tokens(&db).await.is_empty());
    })
    .await;
}
