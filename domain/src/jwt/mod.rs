//! This module provides functionality for handling JSON Web Tokens (JWTs) within the domain layer.
//! It includes the definition of claims used in JWTs, as well as functions for generating and validating tokens.
//!
//! The primary use case for this module is to generate collaboration tokens for coaching sessions,
//! which are used to authorize access to collaborative documents. The tokens include claims that specify
//! the allowed document names and other relevant information.
//!
//! The module also re-exports the `Jwt` struct from the `entity` module for convenience.
//!
//! # Example
//!
//! ```rust,no_run
//! use domain::coaching_sessions;
//! use domain::events::EventPublisher;
//! use domain::jwt::generate_collab_token;
//! use sea_orm::DatabaseConnection;
//! use service::config::Config;
//!
//! async fn example(
//!     db: &DatabaseConnection,
//!     config: &Config,
//!     publisher: &EventPublisher,
//!     session: coaching_sessions::Model,
//! ) {
//!     match generate_collab_token(db, config, publisher, session).await {
//!         Ok(jwt) => println!("Generated JWT: {:?}", jwt),
//!         Err(e) => eprintln!("Error generating JWT: {:?}", e),
//!     }
//! }
//! ```

use crate::error::{DomainErrorKind, Error, InternalErrorKind};
use crate::events::EventPublisher;
use crate::{coaching_session, coaching_sessions, jwts::Jwt};
use claims::TiptapCollabClaims;
use jsonwebtoken::{encode, EncodingKey, Header};
use log::*;
use sea_orm::DatabaseConnection;
use service::config::Config;

pub(crate) mod claims;

/// Generates a collaboration token for `session`'s shared document.
///
/// The token authorizes access to the documents of the session's relationship. A session nobody
/// has opened yet, as a series creates or reschedules it, has no document; it is opened first,
/// which creates one.
pub async fn generate_collab_token(
    db: &DatabaseConnection,
    config: &Config,
    event_publisher: &EventPublisher,
    session: coaching_sessions::Model,
) -> Result<Jwt, Error> {
    let session = coaching_session::ensure_hydrated(db, config, event_publisher, session).await?;
    let session_id = session.id;

    let collab_document_name = session.collab_document_name.ok_or_else(|| {
        warn!("Failed to get collab document name from coaching session with ID: {session_id}");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "Failed to get collab document name from coaching session".to_string(),
            )),
        }
    })?;

    let allowed_document_name_str = allowed_documents_scope(&collab_document_name)?;
    let tiptap_jwt_signing_key = config.tiptap_jwt_signing_key().ok_or_else(|| {
        warn!("Failed to get a useable Tiptap JWT signing key from config");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
        }
    })?;

    let tiptap_app_id = config.tiptap_app_id().ok_or_else(|| {
        warn!("Failed to get a useable Tiptap app ID from config");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
        }
    })?;

    let claims = TiptapCollabClaims {
        exp: (chrono::Utc::now() + chrono::Duration::hours(24)).timestamp() as usize,
        // Issued at
        iat: chrono::Utc::now().timestamp() as usize,
        // Not Valid before
        ndf: chrono::Utc::now().timestamp() as usize,
        iss: "https://refactorcoach.com".to_string(),
        sub: collab_document_name.clone(),
        allowed_document_names: vec![allowed_document_name_str],
        // Audience
        aud: tiptap_app_id,
    };

    // Encode the claims into a JWT
    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(tiptap_jwt_signing_key.as_bytes()),
    )?;

    Ok(Jwt {
        token,
        sub: collab_document_name,
    })
}

/// Derives the collab-token document scope from a doc name by replacing its
/// unique suffix with a wildcard: `{org}.{rel}.{suffix}-v0` becomes
/// `{org}.{rel}.*`, authorizing every document in the relationship. Splits on
/// the last '.'. A name with no '.' (corrupt or manually-edited row) has no
/// derivable relationship scope, so this fails closed rather than minting a
/// token for an underivable scope.
fn allowed_documents_scope(collab_document_name: &str) -> Result<String, Error> {
    let (prefix, _suffix) = collab_document_name.rsplit_once('.').ok_or_else(|| {
        warn!("Collab document name '{collab_document_name}' has no '.' separator; cannot derive token scope");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "Malformed collab document name: missing '.' separator".to_string(),
            )),
        }
    })?;
    Ok(format!("{prefix}.*"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Id;

    /// The collab-token scope strips the unique doc suffix and authorizes the
    /// whole relationship via `{org}.{rel}.*`. Pins the parse against doc-name
    /// shape changes (the deferred path derives the suffix from session id).
    #[test]
    fn allowed_documents_scope_wildcards_the_suffix() {
        let id = Id::new_v4();
        assert_eq!(
            allowed_documents_scope(&format!("test-org.test-slug.{id}-v0"))
                .expect("a well-formed name yields a scope"),
            "test-org.test-slug.*"
        );
    }

    /// A name with no '.' has no derivable relationship scope: fail closed
    /// instead of panicking on a corrupt or manually-edited row.
    #[test]
    fn allowed_documents_scope_errors_on_name_without_separator() {
        assert!(allowed_documents_scope("no-dots-here").is_err());
    }

    /// A session nobody has opened has no document yet. The token request opens it, under the
    /// session's lock, and then names the document opening it settled on.
    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn a_token_for_an_unopened_session_opens_it_first() {
        let id = Id::new_v4();
        let now = chrono::Utc::now();
        let unopened = coaching_sessions::Model {
            id,
            coaching_relationship_id: Id::new_v4(),
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            collab_document_name: None,
            date: now.naive_utc(),
            duration_minutes: 60,
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: None,
            scheduled_by_user_id: Id::new_v4(),
            meeting_url_created_by_user_id: None,
        };
        // Another request opened it first, so the refetch under the lock finds it opened.
        let opened = coaching_sessions::Model {
            collab_document_name: Some(format!("org.rel.{id}-v0")),
            hydrated_at: Some(now.into()),
            ..unopened.clone()
        };
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_exec_results([sea_orm::MockExecResult::default()])
            .append_query_results([[opened]])
            .into_connection();
        let config = Config::from_args([
            "test",
            "--tiptap-jwt-signing-key=signing-key",
            "--tiptap-app-id=app",
        ]);

        let jwt = generate_collab_token(&db, &config, &EventPublisher::new(), unopened)
            .await
            .expect("a token");

        assert_eq!(jwt.sub, format!("org.rel.{id}-v0"));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("pg_advisory_xact_lock"), "{log}");
    }
}
