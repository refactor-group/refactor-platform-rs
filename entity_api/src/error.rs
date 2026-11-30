//! Error types for entity API
use std::error::Error as StdError;
use std::fmt;

use serde::{Serialize, Serializer};

use sea_orm::error::DbErr;
use sea_orm::SqlErr;

use entity::duration::OutOfRange;
use entity::working_hours::Invalid as InvalidWorkingHours;
use entity::Id;

/// Errors while executing operations related to entities.
/// The intent is to categorize errors into two major types:
///  * Errors related to data. Ex DbError::RecordNotFound
///  * Errors related to interactions with the database itself. Ex DbErr::Conn
#[derive(Debug, PartialEq)]
pub struct Error {
    // Underlying error emitted from seaORM internals
    pub source: Option<DbErr>,
    // Enum representing which category of error
    pub error_kind: EntityApiErrorKind,
}

#[derive(Debug, PartialEq, Serialize)]
pub enum EntityApiErrorKind {
    // Invalid search term
    InvalidQueryTerm,
    // Record not found
    RecordNotFound,
    // Record not updated
    RecordNotUpdated,
    // Record not authenticated
    RecordUnauthenticated,
    // The database could not be reached: no pooled connection, or the connection dropped.
    DatabaseUnavailable,
    // The database refused or failed a statement. Ex DbErr::Exec
    SystemError,
    // Validation error with descriptive message and optional structured details
    ValidationError {
        message: String,
        details: Option<serde_json::Value>,
    },
    // Attempt to link a goal in a completed status (Completed or WontDo) to a coaching session.
    CannotLinkCompletedGoal,
    // Attempt to link a goal that is already linked to the same coaching session.
    GoalAlreadyLinkedToSession,
    // Organization still has coaching relationships; cannot be deleted.
    OrganizationNotEmpty {
        coaching_relationship_count: u64,
        coaching_session_count: u64,
        member_count: u64,
    },
    // Organization name (or its derived slug) collides with an existing org.
    OrganizationNameTaken {
        name: String,
    },
    // Mutation attempted under an archived organization (write-freeze).
    OrganizationArchived,
    // Organization name failed value validation (empty/whitespace or over-length).
    OrganizationNameInvalid {
        message: String,
    },
    // Range-bounded entity construction failed (e.g. `Duration` outside
    // 1..=480). Maps to 422 in domain (distinct from `ValidationError`,
    // which is for 409 state conflicts like cap violations).
    OutOfRange(OutOfRange),
    // Working hours off the 30-minute step or out of order. Maps to 422 like `OutOfRange`.
    #[serde(serialize_with = "serialize_display")]
    WorkingHours(InvalidWorkingHours),
    // Reorder request whose id set is not a permutation of the session's current topics.
    TopicReorderMismatch,
    // User already holds a role in the target organization.
    UserAlreadyInOrganization {
        organization_id: Id,
    },
    // Removing this user would leave the organization with no admin.
    LastOrganizationAdmin {
        organization_id: Id,
    },
    // User belongs to more than one organization; global delete refused.
    UserBelongsToMultipleOrganizations {
        organization_count: u64,
    },
    // The pair already holds a relationship that refuses the one requested.
    PairAlreadyRelated {
        relationship_id: Id,
    },
    // A text field exceeded its maximum length. Maps to 422 in domain (a
    // value-validation failure, distinct from `ValidationError` → 409 state
    // conflicts). `max`/`actual` are character counts, matching the column bound.
    TitleTooLong {
        max: usize,
        actual: usize,
    },
    // Other errors
    Other(String),
}

impl From<OutOfRange> for Error {
    fn from(err: OutOfRange) -> Self {
        Error {
            source: None,
            error_kind: EntityApiErrorKind::OutOfRange(err),
        }
    }
}

/// Serializes a value through its `Display`, for payloads without a `Serialize` impl.
fn serialize_display<T: fmt::Display, S: Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

impl From<InvalidWorkingHours> for Error {
    fn from(err: InvalidWorkingHours) -> Self {
        Error {
            source: None,
            error_kind: EntityApiErrorKind::WorkingHours(err),
        }
    }
}

impl Error {
    /// Whether the database refused the statement for breaking a foreign key.
    pub fn is_foreign_key_violation(&self) -> bool {
        matches!(
            self.source.as_ref().and_then(DbErr::sql_err),
            Some(SqlErr::ForeignKeyConstraintViolation(_))
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}", self.error_kind)?;
        if let Some(ref src) = self.source {
            write!(f, ": {src}")?;
        }
        Ok(())
    }
}

impl StdError for Error {}

impl From<DbErr> for Error {
    fn from(err: DbErr) -> Self {
        match err {
            DbErr::RecordNotFound(_) => Error {
                source: Some(err),
                error_kind: EntityApiErrorKind::RecordNotFound,
            },
            DbErr::RecordNotUpdated => Error {
                source: Some(err),
                error_kind: EntityApiErrorKind::RecordNotUpdated,
            },
            DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => Error {
                source: Some(err),
                error_kind: EntityApiErrorKind::DatabaseUnavailable,
            },
            _ => Error {
                source: Some(err),
                error_kind: EntityApiErrorKind::SystemError,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnAcquireErr, RuntimeErr};

    use super::*;

    fn kind(err: DbErr) -> EntityApiErrorKind {
        Error::from(err).error_kind
    }

    fn runtime() -> RuntimeErr {
        RuntimeErr::Internal("failed".to_string())
    }

    #[test]
    fn a_connection_failure_is_unavailable() {
        assert_eq!(
            kind(DbErr::ConnectionAcquire(ConnAcquireErr::Timeout)),
            EntityApiErrorKind::DatabaseUnavailable
        );
        assert_eq!(
            kind(DbErr::Conn(runtime())),
            EntityApiErrorKind::DatabaseUnavailable
        );
    }

    #[test]
    fn a_statement_failure_is_a_system_error() {
        assert_eq!(
            kind(DbErr::Exec(runtime())),
            EntityApiErrorKind::SystemError
        );
        assert_eq!(
            kind(DbErr::Query(runtime())),
            EntityApiErrorKind::SystemError
        );
        assert_eq!(
            kind(DbErr::Custom("failed".to_string())),
            EntityApiErrorKind::SystemError
        );
    }
}
