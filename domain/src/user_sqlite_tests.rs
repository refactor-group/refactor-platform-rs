//! Checks what a working-hours update leaves in the `users` row, and which welcome emails and
//! setup links creating a member and resending their invite leave behind.

use chrono::NaiveTime;
use entity::email_outbox::State;
use sea_orm::{DatabaseConnection, EntityTrait, Value};
use service::config::Config;

use super::{
    create_in_organization, parse_working_hours, resend_invite, update, update_password,
    verify_password,
};
use crate::coaching_relationship::InviteeRelationship;
use crate::coaching_relationship_kind::Kind;
use crate::email_outbox::OutgoingEmail;
use crate::error::{DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::magic_link_token::{complete_setup, validate_setup_token, validate_token, Token};
use crate::test_utils::audit_event::MemoryRecorder;
use crate::test_utils::config::{composing, composing_with};
use crate::test_utils::email_outbox::{emails, rows};
use crate::test_utils::sqlite::fixture::{password_hash, PASSWORD};
use crate::test_utils::sqlite::{
    self, mirror_migration_defaults, seed_membership, seed_organization, seed_user, seed_user_as,
    within_time_limit,
};
use crate::token_purpose::TokenPurpose;
use crate::{magic_link_tokens, organizations, users, Id, IntoUpdateMap, UpdateMap};

fn time(hour: u32, minute: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(hour, minute, 0).expect("valid test time")
}

/// A user update built from raw working-hours strings, as a request sends them.
struct Changes {
    first_name: Option<&'static str>,
    working_hours_start: Option<&'static str>,
    working_hours_end: Option<&'static str>,
}

impl IntoUpdateMap for Changes {
    fn into_update_map(self) -> UpdateMap {
        let mut map = UpdateMap::new();
        let patch = parse_working_hours(self.working_hours_start, self.working_hours_end)
            .expect("test values are on the step");
        if let Some(first_name) = self.first_name {
            map.insert(
                "first_name".to_string(),
                Some(Value::String(Some(first_name.to_string()))),
            );
        }
        if let Some(start) = patch.start {
            map.insert(
                "working_hours_start".to_string(),
                Some(Value::ChronoTime(Some(start))),
            );
        }
        if let Some(end) = patch.end {
            map.insert(
                "working_hours_end".to_string(),
                Some(Value::ChronoTime(Some(end))),
            );
        }
        map
    }
}

#[tokio::test]
async fn updating_only_the_end_keeps_the_stored_start() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let user_id = seed_user(&db).await;

        let changes = Changes {
            first_name: None,
            working_hours_start: None,
            working_hours_end: Some("18:00"),
        };
        update(&db, user_id, changes).await?;

        let row = users::Entity::find_by_id(user_id)
            .one(&db)
            .await
            .expect("the user is read")
            .expect("the user exists");
        assert_eq!(row.working_hours_start, time(8, 0));
        assert_eq!(row.working_hours_end, time(18, 0));
        Ok::<(), Error>(())
    })
    .await
    .expect("the update succeeds");
}

#[tokio::test]
async fn a_start_after_the_stored_end_writes_nothing() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let user_id = seed_user(&db).await;

        let changes = Changes {
            first_name: Some("Changed"),
            working_hours_start: Some("18:00"),
            working_hours_end: None,
        };
        let err = update(&db, user_id, changes)
            .await
            .expect_err("18:00 is after the stored 17:30 end");
        assert_eq!(
            err.error_kind,
            DomainErrorKind::Validation(
                "working_hours_start must be before working_hours_end".to_string()
            )
        );

        let row = users::Entity::find_by_id(user_id)
            .one(&db)
            .await
            .expect("the user is read")
            .expect("the user exists");
        assert_eq!(row.first_name, "Test");
        assert_eq!(row.working_hours_start, time(8, 0));
        assert_eq!(row.working_hours_end, time(17, 30));
    })
    .await;
}

/// An update setting only `reschedule_notice_hours`.
struct NoticeHours(i16);

impl IntoUpdateMap for NoticeHours {
    fn into_update_map(self) -> UpdateMap {
        [(
            "reschedule_notice_hours".to_string(),
            Some(Value::SmallInt(Some(self.0))),
        )]
        .into_iter()
        .collect()
    }
}

#[tokio::test]
async fn reschedule_notice_stays_within_0_and_720_hours() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let user_id = seed_user(&db).await;
        let stored = || async {
            users::Entity::find_by_id(user_id)
                .one(&db)
                .await
                .expect("the user is read")
                .expect("the user exists")
                .reschedule_notice_hours
        };
        let before = stored().await;

        for hours in [-1, 721] {
            let err = update(&db, user_id, NoticeHours(hours))
                .await
                .expect_err("an out-of-range notice is refused");
            assert_eq!(
                err.error_kind,
                DomainErrorKind::Validation(format!(
                    "value must be between 0 and 720 (got {hours})"
                ))
            );
            assert_eq!(stored().await, before);
        }

        for hours in [0, 720] {
            let updated = update(&db, user_id, NoticeHours(hours)).await?;
            assert_eq!(updated.reschedule_notice_hours, hours);
            assert_eq!(stored().await, hours);
        }
        Ok::<(), Error>(())
    })
    .await
    .expect("the in-range notices are set");
}

/// Enough to compose an email, and a provider to send it.
fn sending() -> Config {
    composing_with(&["--resend-api-key=test-key"])
}

/// A provider, and a setup link lifetime no timestamp holds.
fn overlong_links() -> Config {
    composing_with(&[
        "--resend-api-key=test-key",
        "--magic-link-expiry-seconds=18446744073709551615",
    ])
}

/// An organization and a member of it who invites others.
struct Inviting {
    db: DatabaseConnection,
    organization: organizations::Model,
    inviter: users::Model,
}

async fn inviting() -> Inviting {
    let db = sqlite::database().await;
    mirror_migration_defaults(&db).await;
    let organization_id = seed_organization(&db).await;
    let inviter_id = seed_user(&db).await;
    seed_membership(&db, inviter_id, organization_id).await;
    Inviting {
        organization: entity_api::organization::find_by_id(&db, organization_id)
            .await
            .expect("the organization reads"),
        inviter: entity_api::user::find_by_id(&db, inviter_id)
            .await
            .expect("the inviter reads"),
        db,
    }
}

/// A new account to invite, not yet stored.
fn invitee() -> users::Model {
    let id = Id::new_v4();
    let now = chrono::Utc::now();
    users::Model {
        id,
        email: format!("{id}@example.com"),
        first_name: "New".to_string(),
        last_name: "Member".to_string(),
        display_name: None,
        password: None,
        github_username: None,
        github_profile_url: None,
        timezone: "UTC".to_string(),
        default_coaching_session_duration_minutes: crate::duration::Duration::default_minutes(),
        reschedule_notice_hours: crate::users::DEFAULT_RESCHEDULE_NOTICE_HOURS,
        working_hours_start: crate::working_hours::default_start(),
        working_hours_end: crate::working_hours::default_end(),
        created_at: now.into(),
        updated_at: now.into(),
        roles: vec![],
        invite_status: None,
    }
}

impl Inviting {
    /// Creates `invitee` under `config`, with `relationship` if any.
    async fn create(
        &self,
        config: &Config,
        invitee: users::Model,
        relationship: Option<InviteeRelationship>,
    ) -> Result<users::Model, Error> {
        create_in_organization(
            &self.db,
            config,
            &MemoryRecorder::default(),
            &self.inviter,
            &self.organization,
            invitee,
            relationship,
        )
        .await
    }

    /// Resends `user`'s invite under `config`.
    async fn resend(&self, config: &Config, user: &users::Model) -> Result<(), Error> {
        resend_invite(&self.db, config, user, &self.inviter, &self.organization).await
    }
}

/// Every stored magic link token.
async fn tokens(db: &DatabaseConnection) -> Vec<magic_link_tokens::Model> {
    magic_link_tokens::Entity::find()
        .all(db)
        .await
        .expect("the tokens read")
}

/// The raw token in the setup link of the newest email, which must still be pending.
async fn newest_link_token(db: &DatabaseConnection) -> String {
    let newest = rows(db).await.pop().expect("an email is written");
    let email: OutgoingEmail =
        serde_json::from_value(newest.request.expect("the newest email is pending"))
            .expect("the stored email reads");
    link_token(&email.text)
}

/// The raw token in a welcome email's setup link.
fn link_token(text: &str) -> String {
    text.split_once("https://app.example.com/setup/")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .expect("the email carries a setup link")
        .to_string()
}

#[tokio::test]
async fn creating_a_member_writes_their_welcome_email_with_a_link_that_signs_them_in() {
    within_time_limit(async {
        let inviting = inviting().await;

        let created = inviting
            .create(&composing(), invitee(), None)
            .await
            .expect("the create succeeds");

        let written = emails(&inviting.db).await;
        let [(row, email)] = written.as_slice() else {
            panic!("one email: {written:?}");
        };
        let stored = tokens(&inviting.db).await;
        let [token] = stored.as_slice() else {
            panic!("one token: {stored:?}");
        };
        assert_eq!(row.kind, "welcome");
        assert_eq!(row.subject_key, format!("user/{}/setup", created.id));
        assert_eq!(row.recipient_user_id, created.id);
        assert_eq!(row.deadline, Some(token.expires_at.naive_utc()));
        assert_eq!(email.to[0].email, created.email);
        let signed_in = validate_token(&inviting.db, &link_token(&email.text), TokenPurpose::Setup)
            .await
            .expect("the link's token validates");
        assert_eq!(signed_in.id, created.id);
    })
    .await;
}

#[tokio::test]
async fn creating_a_member_with_a_password_stores_its_hash() {
    within_time_limit(async {
        let inviting = inviting().await;
        let with_password = users::Model {
            password: Some("a long password".to_string()),
            ..invitee()
        };

        let created = inviting
            .create(&composing(), with_password, None)
            .await
            .expect("the create succeeds");

        assert!(stored_password_is(&inviting.db, created.id, "a long password").await);
    })
    .await;
}

#[tokio::test]
async fn a_member_created_with_a_password_is_welcomed_to_sign_in_with_no_setup_link() {
    within_time_limit(async {
        let inviting = inviting().await;
        let with_password = users::Model {
            password: Some("a long password".to_string()),
            ..invitee()
        };

        let created = inviting
            .create(&composing(), with_password, None)
            .await
            .expect("the create succeeds");

        let written = emails(&inviting.db).await;
        let [(row, email)] = written.as_slice() else {
            panic!("one email: {written:?}");
        };
        assert_eq!(row.kind, "welcome");
        assert_eq!(row.subject_key, format!("user/{}", created.id));
        assert_eq!(row.deadline, None);
        assert!(email.text.contains("https://app.example.com/dashboard"));
        assert!(!email.text.contains("/setup/"));
        assert!(tokens(&inviting.db).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_setup_link_cannot_replace_a_password_already_set() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;
        let raw = live_link(&db, user_id, TokenPurpose::Setup).await;

        assert!(validate_setup_token(&db, &raw)
            .await
            .expect_err("the link is refused")
            .is_not_found());
        complete_setup(&db, setup(raw, "another long password"))
            .await
            .expect_err("the link cannot set a second password");

        assert!(stored_password_is(&db, user_id, PASSWORD).await);
    })
    .await;
}

#[tokio::test]
async fn a_refused_create_writes_no_email_and_no_link() {
    within_time_limit(async {
        let inviting = inviting().await;
        let outsider = seed_user(&inviting.db).await;

        inviting
            .create(
                &composing(),
                invitee(),
                Some(InviteeRelationship {
                    with_user_id: outsider,
                    kind: Kind::Coaching,
                    role: None,
                }),
            )
            .await
            .expect_err("a relationship with a non-member is refused");

        assert!(rows(&inviting.db).await.is_empty());
        assert!(tokens(&inviting.db).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn creating_a_member_on_a_stack_that_cannot_compose_their_welcome_writes_no_email_and_no_link(
) {
    within_time_limit(async {
        let inviting = inviting().await;

        for config in [Config::from_args(["test"]), overlong_links()] {
            let created = inviting
                .create(&config, invitee(), None)
                .await
                .expect("the create succeeds");

            entity_api::user::find_by_id(&inviting.db, created.id)
                .await
                .expect("the member is stored");
            assert!(rows(&inviting.db).await.is_empty());
            assert!(tokens(&inviting.db).await.is_empty());
        }
    })
    .await;
}

#[tokio::test]
async fn resending_an_invite_fails_the_unsent_older_emails_and_ends_their_links() {
    within_time_limit(async {
        let inviting = inviting().await;
        let created = inviting
            .create(&composing(), invitee(), None)
            .await
            .expect("the create succeeds");
        let first = newest_link_token(&inviting.db).await;
        inviting
            .resend(&sending(), &created)
            .await
            .expect("the first resend");
        let second = newest_link_token(&inviting.db).await;
        inviting
            .resend(&sending(), &created)
            .await
            .expect("the second resend");
        let third = newest_link_token(&inviting.db).await;

        let written = rows(&inviting.db).await;
        let [older @ .., newest] = written.as_slice() else {
            panic!("no rows");
        };
        assert_eq!(older.len(), 2, "{written:?}");
        for row in older {
            assert_eq!(row.state, State::Failed, "{row:?}");
            assert_eq!(
                row.last_error.as_deref(),
                Some("superseded by a newer email")
            );
            assert_eq!(row.request, None);
        }
        assert_eq!(newest.state, State::Pending);
        for ended in [first, second] {
            validate_token(&inviting.db, &ended, TokenPurpose::Setup)
                .await
                .expect_err("an older link no longer validates");
        }
        validate_token(&inviting.db, &third, TokenPurpose::Setup)
            .await
            .expect("the newest link validates");
    })
    .await;
}

#[tokio::test]
async fn resending_an_invite_on_a_stack_that_cannot_send_it_fails_and_writes_nothing() {
    within_time_limit(async {
        let inviting = inviting().await;
        let created = inviting
            .create(&composing(), invitee(), None)
            .await
            .expect("the create succeeds");
        let before = (rows(&inviting.db).await, tokens(&inviting.db).await);

        for config in [composing(), overlong_links()] {
            let err = inviting
                .resend(&config, &created)
                .await
                .expect_err("the resend fails");

            assert_eq!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Config)
            );
            assert_eq!(
                (rows(&inviting.db).await, tokens(&inviting.db).await),
                before
            );
        }
    })
    .await;
}

/// An update setting each key to its string.
struct Strings(Vec<(&'static str, String)>);

impl IntoUpdateMap for Strings {
    fn into_update_map(self) -> UpdateMap {
        self.0
            .into_iter()
            .map(|(key, value)| (key.to_string(), Some(Value::String(Some(value)))))
            .collect()
    }
}

/// A confirmed change from the fixture's [`PASSWORD`] to `password`.
fn password_change(password: &str) -> Strings {
    Strings(vec![
        ("current_password", PASSWORD.to_string()),
        ("password", password.to_string()),
        ("confirm_password", password.to_string()),
    ])
}

/// A setup choosing `password` through the link carrying `token`.
fn setup(token: String, password: &str) -> Strings {
    Strings(vec![
        ("token", token),
        ("password", password.to_string()),
        ("confirm_password", password.to_string()),
    ])
}

/// A profile update to `email`, confirmed by `current_password` when given.
fn email_change(email: impl Into<String>, current_password: Option<&str>) -> Strings {
    Strings(
        [("email", Some(email.into()))]
            .into_iter()
            .chain([("current_password", current_password.map(str::to_string))])
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect(),
    )
}

/// A user whose password is the fixture's [`PASSWORD`], and their id.
async fn with_current_password() -> (DatabaseConnection, Id) {
    let db = sqlite::database().await;
    mirror_migration_defaults(&db).await;
    let hash = password_hash().await;
    let id = Id::new_v4();
    seed_user_as(
        &db,
        id,
        format!("{id}@example.com"),
        ("Test", "User"),
        Some(hash),
    )
    .await;
    (db, id)
}

/// Whether `password` is the one stored for `user_id`.
async fn stored_password_is(db: &DatabaseConnection, user_id: Id, password: &str) -> bool {
    let stored = entity_api::user::find_by_id(db, user_id)
        .await
        .expect("the user reads")
        .password;
    verify_password(password, stored.as_deref()).await.is_ok()
}

#[tokio::test]
async fn changing_to_a_password_below_the_policy_is_refused_and_keeps_the_old_one() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;

        let refused = update_password(&db, user_id, password_change("short"))
            .await
            .expect_err("a 5-character password is below the policy");

        assert!(
            matches!(refused.error_kind, DomainErrorKind::Validation(_)),
            "{refused:?}"
        );
        assert!(stored_password_is(&db, user_id, PASSWORD).await);
    })
    .await;
}

#[tokio::test]
async fn changing_to_a_password_within_the_policy_stores_its_hash() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;

        update_password(&db, user_id, password_change("a new long password"))
            .await
            .expect("the change succeeds");

        assert!(stored_password_is(&db, user_id, "a new long password").await);
        assert!(!stored_password_is(&db, user_id, PASSWORD).await);
    })
    .await;
}

/// A live `purpose` link for `user_id`, by its raw token.
async fn live_link(db: &DatabaseConnection, user_id: Id, purpose: TokenPurpose) -> String {
    let token = Token::generate(3600).expect("an hour is in range");
    token
        .store(db, user_id, purpose)
        .await
        .expect("the link is stored");
    token.raw
}

/// A live setup link and a live reset link for `user_id`.
async fn live_links(db: &DatabaseConnection, user_id: Id) -> [(TokenPurpose, String); 2] {
    [
        (
            TokenPurpose::Setup,
            live_link(db, user_id, TokenPurpose::Setup).await,
        ),
        (
            TokenPurpose::PasswordReset,
            live_link(db, user_id, TokenPurpose::PasswordReset).await,
        ),
    ]
}

/// Asserts that none of `links` works any more.
async fn assert_ended(db: &DatabaseConnection, links: [(TokenPurpose, String); 2]) {
    for (purpose, raw) in links {
        assert!(
            validate_token(db, &raw, purpose).await.is_err(),
            "a {purpose:?} link still works"
        );
    }
}

#[tokio::test]
async fn changing_a_password_ends_its_setup_and_reset_links() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;
        let links = live_links(&db, user_id).await;

        update_password(&db, user_id, password_change("a new long password"))
            .await
            .expect("the change succeeds");

        assert_ended(&db, links).await;
    })
    .await;
}

#[tokio::test]
async fn changing_an_email_ends_its_setup_and_reset_links() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;
        let links = live_links(&db, user_id).await;

        update(
            &db,
            user_id,
            email_change("new-address@example.com", Some(PASSWORD)),
        )
        .await
        .expect("the change succeeds");

        assert_ended(&db, links).await;
    })
    .await;
}

#[tokio::test]
async fn an_update_that_keeps_the_email_keeps_its_links() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;
        let raw = live_link(&db, user_id, TokenPurpose::PasswordReset).await;

        update(
            &db,
            user_id,
            email_change(format!("{user_id}@example.com"), None),
        )
        .await
        .expect("the update succeeds");

        validate_token(&db, &raw, TokenPurpose::PasswordReset)
            .await
            .expect("the link still works");
    })
    .await;
}

#[tokio::test]
async fn changing_an_email_without_the_current_password_is_refused_and_writes_nothing() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;
        let raw = live_link(&db, user_id, TokenPurpose::PasswordReset).await;

        for (current_password, expected) in [
            (None, "current_password_required"),
            (Some("not the password"), "current_password_incorrect"),
        ] {
            let refused = update(
                &db,
                user_id,
                email_change("new-address@example.com", current_password),
            )
            .await
            .expect_err("the change is refused");
            assert_eq!(reason_of(&refused), Some(expected), "{refused:?}");
        }

        let stored = entity_api::user::find_by_id(&db, user_id)
            .await
            .expect("the user reads");
        assert_eq!(stored.email, format!("{user_id}@example.com"));
        validate_token(&db, &raw, TokenPurpose::PasswordReset)
            .await
            .expect("the link still works");
    })
    .await;
}

/// The `details.reason` of a 422 `error`, if it has one.
fn reason_of(error: &Error) -> Option<&str> {
    match &error.error_kind {
        DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Unprocessable {
            details,
            ..
        })) => details["reason"].as_str(),
        _ => None,
    }
}

#[tokio::test]
async fn a_wrong_current_password_is_refused_with_its_reason_and_keeps_the_password() {
    within_time_limit(async {
        let (db, user_id) = with_current_password().await;
        let wrong = Strings(vec![
            ("current_password", "not the password".to_string()),
            ("password", "a new long password".to_string()),
            ("confirm_password", "a new long password".to_string()),
        ]);

        let refused = update_password(&db, user_id, wrong)
            .await
            .expect_err("the change is refused");

        assert_eq!(reason_of(&refused), Some("current_password_incorrect"));
        assert!(stored_password_is(&db, user_id, PASSWORD).await);
    })
    .await;
}
