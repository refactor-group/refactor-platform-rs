use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, TimeDelta, Utc};
use entity_api::mutate;
use log::*;
use rand::RngCore;
use sea_orm::{ConnectionTrait, DatabaseConnection, IntoActiveModel, TransactionTrait, Value};
use sha2::{Digest, Sha256};

use crate::error::{DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::token_purpose::TokenPurpose;
use crate::{magic_link_tokens, users, Id};
use entity_api::user::generate_hash;
use entity_api::user_invite_status::InviteStatus;

/// A new magic link token: the raw value its link carries, and when it expires.
///
/// Generated apart from its storage, so an email can be composed around the link before
/// anything is written. Only the SHA-256 hash of `raw` is ever stored.
pub(crate) struct Token {
    pub(crate) raw: String,
    pub(crate) expires_at: DateTime<Utc>,
}

impl Token {
    /// A random URL-safe token expiring `expiry_seconds` from now, or a config error when that
    /// is too far off for a timestamp to hold.
    pub(crate) fn generate(expiry_seconds: u64) -> Result<Self, Error> {
        let expires_at = i64::try_from(expiry_seconds)
            .ok()
            .and_then(TimeDelta::try_seconds)
            .and_then(|lifetime| Utc::now().checked_add_signed(lifetime))
            .ok_or_else(|| {
                error!("A magic link expiring in {expiry_seconds} seconds is out of range");
                Error {
                    source: None,
                    error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
                }
            })?;
        let mut raw_bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw_bytes);
        Ok(Self {
            raw: URL_SAFE_NO_PAD.encode(raw_bytes),
            expires_at,
        })
    }

    /// Stores this as `user_id`'s only live token for `purpose`, on `db`, deleting any older
    /// one. Tokens of other purposes are not affected.
    pub(crate) async fn store(
        &self,
        db: &impl ConnectionTrait,
        user_id: Id,
        purpose: TokenPurpose,
    ) -> Result<(), Error> {
        entity_api::magic_link_token::delete_all_for_user(db, user_id, purpose).await?;
        entity_api::magic_link_token::create(
            db,
            user_id,
            hash_token(&self.raw),
            self.expires_at.into(),
            purpose,
        )
        .await?;
        info!("Magic link token created for user {user_id} (purpose={purpose})");
        Ok(())
    }
}

/// Generate a magic link token for a user, scoped to the given purpose, in its own
/// transaction.
///
/// Returns the raw token string (URL-safe base64) which should be included
/// in the email URL. Only the SHA-256 hash is stored in the database.
///
/// Issues a single live token per (user, purpose) by deleting any prior
/// tokens of the same purpose for the user before inserting the new one.
/// Tokens of other purposes for the same user are not affected.
pub async fn create_magic_link(
    db: &DatabaseConnection,
    user_id: Id,
    expiry_seconds: u64,
    purpose: TokenPurpose,
) -> Result<String, Error> {
    let token = Token::generate(expiry_seconds)?;

    let txn = db.begin().await.map_err(|e| Error {
        source: Some(Box::new(e)),
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
            EntityErrorKind::DbTransaction,
        )),
    })?;

    token.store(&txn, user_id, purpose).await?;

    txn.commit().await.map_err(|e| Error {
        source: Some(Box::new(e)),
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
            EntityErrorKind::DbTransaction,
        )),
    })?;

    Ok(token.raw)
}

/// Validate a raw magic link token, scoped to the given purpose.
///
/// Hashes the token, looks it up in the database (filtered by purpose),
/// checks expiry, and returns the associated user if valid.
///
/// Purpose scoping ensures a Setup token cannot satisfy a PasswordReset
/// validation and vice versa.
pub async fn validate_token(
    db: &impl ConnectionTrait,
    raw_token: &str,
    purpose: TokenPurpose,
) -> Result<users::Model, Error> {
    let token_hash = hash_token(raw_token);

    let token_record = entity_api::magic_link_token::find_by_token_hash(db, &token_hash, purpose)
        .await?
        .ok_or_else(|| {
            warn!("Magic link token not found (purpose={purpose})");
            Error {
                source: None,
                error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::NotFound,
                )),
            }
        })?;

    if Utc::now() > token_record.expires_at {
        warn!(
            "Magic link token expired for user {} (purpose={purpose})",
            token_record.user_id
        );
        return Err(Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::Unauthenticated,
            )),
        });
    }

    let user = entity_api::user::find_by_id(db, token_record.user_id).await?;
    Ok(user)
}

/// Consume a magic link token, set the user's password, and optionally update profile fields.
///
pub async fn complete_setup(
    db: &DatabaseConnection,
    params: impl mutate::IntoUpdateMap,
) -> Result<users::Model, Error> {
    let mut params = params.into_update_map();

    let password = params.remove("password")?;

    let confirm_password = params.remove("confirm_password")?;

    let raw_token = params.remove("token")?;

    if password != confirm_password {
        warn!("Password confirmation does not match during magic link setup");
        return Err(Error {
            source: None,
            error_kind: DomainErrorKind::Validation(
                "Password confirmation does not match".to_string(),
            ),
        });
    }

    // Server-side policy enforcement — independent of any FE validation.
    // Same policy as `password_reset::complete_password_reset` so setup
    // and reset flows can't diverge on what's an acceptable password.
    crate::password_policy::validate_password(&password)?;

    params.insert(
        "password".to_string(),
        Some(Value::String(Some(generate_hash(password)))),
    );

    let txn = db.begin().await.map_err(|e| Error {
        source: Some(Box::new(e)),
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
            EntityErrorKind::DbTransaction,
        )),
    })?;

    let user = validate_token(&txn, &raw_token, TokenPurpose::Setup).await?;
    entity_api::magic_link_token::delete_all_for_user(&txn, user.id, TokenPurpose::Setup).await?;

    let active_model = user.into_active_model();
    let updated_user =
        mutate::update::<users::ActiveModel, users::Column>(&txn, active_model, params).await?;

    txn.commit().await.map_err(|e| Error {
        source: Some(Box::new(e)),
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
            EntityErrorKind::DbTransaction,
        )),
    })?;

    info!("User {} completed magic link setup", updated_user.id);
    Ok(updated_user)
}

/// Derive a user's invite status from their password and token state.
pub fn compute_invite_status(
    password: &Option<String>,
    token: Option<&magic_link_tokens::Model>,
) -> InviteStatus {
    match (password, token) {
        (Some(_), _) => InviteStatus::Active,
        (None, Some(t)) if t.expires_at > Utc::now() => InviteStatus::Pending,
        _ => InviteStatus::Expired,
    }
}

/// Compute the SHA-256 hex digest of a raw token string.
fn hash_token(raw_token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_token.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_token_is_deterministic() {
        let hash1 = hash_token("test_token");
        let hash2 = hash_token("test_token");
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn hash_token_produces_64_char_hex() {
        let hash = hash_token("any_input");
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn hash_token_differs_for_different_inputs() {
        assert_ne!(hash_token("token_a"), hash_token("token_b"));
    }

    #[test]
    fn generate_expires_the_token_its_lifetime_from_now() {
        let before = Utc::now();
        let token = Token::generate(60).expect("a minute is in range");
        assert!(token.expires_at >= before + TimeDelta::seconds(60));
        assert!(token.expires_at <= Utc::now() + TimeDelta::seconds(60));
    }

    #[test]
    fn generate_refuses_a_lifetime_no_timestamp_holds() {
        for expiry_seconds in [u64::MAX, i64::MAX as u64, i64::MAX as u64 / 1_000] {
            let err = Token::generate(expiry_seconds)
                .err()
                .unwrap_or_else(|| panic!("{expiry_seconds} seconds is refused"));
            assert_eq!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Config)
            );
        }
    }

    #[cfg(feature = "mock")]
    mod mock_tests {
        use super::*;
        use crate::error::{DomainErrorKind, EntityErrorKind, InternalErrorKind};
        use chrono::{Duration, Utc};
        use entity_api::mutate::{IntoUpdateMap, UpdateMap};
        use entity_api::{magic_link_tokens, user_roles};
        use sea_orm::prelude::DateTimeWithTimeZone;
        use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
        use uuid::Uuid;

        /// Test-only wrapper allowing us to pass an `UpdateMap` directly to
        /// `complete_setup` (which takes `impl IntoUpdateMap`). In production,
        /// the web layer's `CompleteSetupParams` struct implements this trait.
        struct TestParams(UpdateMap);

        impl IntoUpdateMap for TestParams {
            fn into_update_map(self) -> UpdateMap {
                self.0
            }
        }

        fn setup_params(password: &str, confirm: &str, token: &str) -> TestParams {
            let mut map = UpdateMap::new();
            map.insert(
                "password".into(),
                Some(Value::String(Some(password.into()))),
            );
            map.insert(
                "confirm_password".into(),
                Some(Value::String(Some(confirm.into()))),
            );
            map.insert("token".into(), Some(Value::String(Some(token.into()))));
            TestParams(map)
        }

        fn test_token_model(expires_at: DateTimeWithTimeZone) -> magic_link_tokens::Model {
            magic_link_tokens::Model {
                id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                token_hash: hash_token("raw_token"),
                expires_at,
                created_at: Utc::now().into(),
                purpose: TokenPurpose::Setup,
            }
        }

        fn test_user_model(id: Uuid) -> users::Model {
            users::Model {
                id,
                email: "test@example.com".into(),
                first_name: "Test".into(),
                last_name: "User".into(),
                display_name: None,
                password: None,
                github_username: None,
                github_profile_url: None,
                timezone: "UTC".into(),
                default_coaching_session_duration_minutes:
                    crate::duration::Duration::default_minutes(),
                working_hours_start: crate::working_hours::default_start(),
                working_hours_end: crate::working_hours::default_end(),
                roles: vec![],
                invite_status: None,
                created_at: Utc::now().into(),
                updated_at: Utc::now().into(),
            }
        }

        #[tokio::test]
        async fn validate_token_rejects_expired_token() {
            let expired_at = (Utc::now() - Duration::hours(1)).into();
            let token_model = test_token_model(expired_at);

            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![token_model]])
                .into_connection();

            let result = validate_token(&db, "raw_token", TokenPurpose::Setup).await;

            let err = result.unwrap_err();
            assert_eq!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::Unauthenticated
                ))
            );
        }

        #[tokio::test]
        async fn validate_token_rejects_unknown_token() {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<magic_link_tokens::Model>::new()])
                .into_connection();

            let result = validate_token(&db, "nonexistent_token", TokenPurpose::Setup).await;

            let err = result.unwrap_err();
            assert_eq!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::NotFound))
            );
        }

        /// Helper to build a MockDatabase with the full query sequence needed
        /// for one successful `complete_setup` call.
        fn mock_db_for_successful_setup(
            token_model: &magic_link_tokens::Model,
            user: &users::Model,
            updated_user: &users::Model,
        ) -> MockDatabase {
            MockDatabase::new(DatabaseBackend::Postgres)
                // validate_token → find_by_token_hash
                .append_query_results(vec![vec![token_model.clone()]])
                // validate_token → find_by_id (uses find_with_related)
                .append_query_results::<(users::Model, Option<user_roles::Model>), _, _>(vec![
                    vec![(user.clone(), None)],
                ])
                // delete_all_for_user
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                // mutate::update → returns updated user
                .append_query_results(vec![vec![updated_user.clone()]])
        }

        #[tokio::test]
        async fn complete_setup_succeeds_with_matching_passwords() {
            let expires_at: DateTimeWithTimeZone = (Utc::now() + Duration::hours(1)).into();
            let token_model = test_token_model(expires_at);
            let user = test_user_model(token_model.user_id);
            let updated_user = users::Model {
                password: Some("hashed_password".into()),
                ..user.clone()
            };

            let db =
                mock_db_for_successful_setup(&token_model, &user, &updated_user).into_connection();

            let params = setup_params(
                "my_secure_password_2024",
                "my_secure_password_2024",
                "raw_token",
            );
            let result = complete_setup(&db, params).await;

            let returned_user = result.unwrap();
            assert_eq!(returned_user.id, updated_user.id);
            assert!(returned_user.password.is_some());
        }

        #[tokio::test]
        async fn complete_setup_rejects_mismatched_passwords() {
            let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
            let params = setup_params("password123", "different456", "dummy_token");

            let result = complete_setup(&db, params).await;

            let err = result.unwrap_err();
            match err.error_kind {
                DomainErrorKind::Validation(msg) => {
                    assert_eq!(msg, "Password confirmation does not match");
                }
                other => panic!("Expected DomainErrorKind::Validation, got {other:?}"),
            }
        }

        /// A magic link token is single-use: the first `complete_setup` call
        /// succeeds and consumes the token; a second call with the same raw
        /// token fails because `validate_token` can no longer find it.
        #[tokio::test]
        async fn complete_setup_token_is_single_use() {
            let expires_at: DateTimeWithTimeZone = (Utc::now() + Duration::hours(1)).into();
            let token_model = test_token_model(expires_at);
            let user = test_user_model(token_model.user_id);
            let updated_user = users::Model {
                password: Some("hashed_password".into()),
                ..user.clone()
            };

            let db = mock_db_for_successful_setup(&token_model, &user, &updated_user)
                // --- second call: token has been deleted ---
                // find_by_token_hash returns None
                .append_query_results(vec![Vec::<magic_link_tokens::Model>::new()])
                .into_connection();

            // First call succeeds
            let params = setup_params(
                "my_secure_password_2024",
                "my_secure_password_2024",
                "raw_token",
            );
            let result = complete_setup(&db, params).await;
            assert!(result.is_ok());

            // Second call with the same token fails
            let params = setup_params(
                "my_secure_password_2024",
                "my_secure_password_2024",
                "raw_token",
            );
            let result = complete_setup(&db, params).await;

            let err = result.unwrap_err();
            assert_eq!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::NotFound))
            );
        }
    }
}
