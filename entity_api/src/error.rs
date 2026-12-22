//! Error types for entity API
use std::error::Error as StdError;
use std::fmt;

use serde::{Serialize, Serializer};

use sea_orm::error::DbErr;
use sea_orm::{sqlx, RuntimeErr, SqlErr};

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
    // The database failed in a way a retry can clear: unreachable, restarting, overloaded,
    // or a lost lock race.
    Transient,
    // The database refused or failed a statement, and a retry will fail the same way.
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
    TextTooLong {
        field: &'static str,
        max: usize,
        actual: usize,
    },
    // A meeting link that is not an https URL. Maps to 422 in domain.
    MeetingUrlNotHttps,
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

/// The error for a row that is not there.
pub(crate) fn not_found() -> Error {
    Error {
        source: None,
        error_kind: EntityApiErrorKind::RecordNotFound,
    }
}

/// The one row an update returned, or `RecordNotFound` when it matched none.
pub(crate) fn only_updated<T>(rows: Vec<T>) -> Result<T, Error> {
    rows.into_iter().next().ok_or_else(not_found)
}

/// Refuses `text` longer than `max` characters as `TextTooLong` on `field`. Counts characters,
/// not bytes, as a `VARCHAR(n)` bound does.
pub fn check_text_length(field: &'static str, text: &str, max: usize) -> Result<(), Error> {
    let actual = text.chars().count();
    if actual > max {
        Err(Error {
            source: None,
            error_kind: EntityApiErrorKind::TextTooLong { field, max, actual },
        })
    } else {
        Ok(())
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
        let error_kind = match &err {
            DbErr::RecordNotFound(_) => EntityApiErrorKind::RecordNotFound,
            DbErr::RecordNotUpdated => EntityApiErrorKind::RecordNotUpdated,
            err if is_transient(err) => EntityApiErrorKind::Transient,
            _ => EntityApiErrorKind::SystemError,
        };
        Error {
            source: Some(err),
            error_kind,
        }
    }
}

/// Whether a retry can succeed. SeaORM files errors by the step that failed, not the cause,
/// so a connection lost mid-query arrives as `Query`; the cause is read from sqlx instead.
fn is_transient(err: &DbErr) -> bool {
    match err {
        DbErr::ConnectionAcquire(_) => true,
        DbErr::Conn(RuntimeErr::SqlxError(err))
        | DbErr::Exec(RuntimeErr::SqlxError(err))
        | DbErr::Query(RuntimeErr::SqlxError(err)) => match err.as_ref() {
            sqlx::Error::Io(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
            | sqlx::Error::WorkerCrashed => true,
            sqlx::Error::Database(err) => err.code().is_some_and(|code| is_transient_state(&code)),
            _ => false,
        },
        _ => false,
    }
}

/// Postgres SQLSTATEs a retry can clear: a lost connection (class 08), a server shutting down
/// or starting (57P01 to 57P03), too many connections (53300), a serialization failure or
/// deadlock (40001, 40P01), a lock not available (55P03), or a statement timeout (57014).
fn is_transient_state(code: &str) -> bool {
    code.starts_with("08")
        || matches!(
            code,
            "57P01" | "57P02" | "57P03" | "53300" | "40001" | "40P01" | "55P03" | "57014"
        )
}

/// A Postgres error carrying `code` and, when it broke one, the constraint's name.
#[cfg(test)]
pub(crate) fn postgres_error(code: &'static str, constraint: Option<&'static str>) -> sqlx::Error {
    sqlx::Error::Database(Box::new(FakePostgresError { code, constraint }))
}

#[cfg(test)]
#[derive(Debug)]
struct FakePostgresError {
    code: &'static str,
    constraint: Option<&'static str>,
}

#[cfg(test)]
impl fmt::Display for FakePostgresError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "postgres error {}", self.code)
    }
}

#[cfg(test)]
impl StdError for FakePostgresError {}

#[cfg(test)]
impl sqlx::error::DatabaseError for FakePostgresError {
    fn message(&self) -> &str {
        "postgres error"
    }

    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.code.into())
    }

    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn StdError + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn StdError + Send + Sync + 'static> {
        self
    }

    fn constraint(&self) -> Option<&str> {
        self.constraint
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;

    use sea_orm::ConnAcquireErr;

    use super::*;

    fn kind(err: DbErr) -> EntityApiErrorKind {
        Error::from(err).error_kind
    }

    fn sqlx_err(err: sqlx::Error) -> RuntimeErr {
        RuntimeErr::SqlxError(Arc::new(err))
    }

    fn postgres(code: &'static str) -> RuntimeErr {
        sqlx_err(postgres_error(code, None))
    }

    #[test]
    fn an_unreachable_database_is_transient() {
        let reset = || sqlx_err(sqlx::Error::Io(io::ErrorKind::ConnectionReset.into()));
        assert_eq!(
            kind(DbErr::ConnectionAcquire(ConnAcquireErr::Timeout)),
            EntityApiErrorKind::Transient
        );
        assert_eq!(kind(DbErr::Conn(reset())), EntityApiErrorKind::Transient);
        assert_eq!(kind(DbErr::Query(reset())), EntityApiErrorKind::Transient);
        assert_eq!(
            kind(DbErr::Query(postgres("08P01"))),
            EntityApiErrorKind::Transient
        );
        assert_eq!(
            kind(DbErr::Exec(postgres("57P01"))),
            EntityApiErrorKind::Transient
        );
    }

    #[test]
    fn a_lost_lock_race_is_transient() {
        assert_eq!(
            kind(DbErr::Exec(postgres("40P01"))),
            EntityApiErrorKind::Transient
        );
        assert_eq!(
            kind(DbErr::Exec(postgres("40001"))),
            EntityApiErrorKind::Transient
        );
    }

    #[test]
    fn a_failure_a_retry_repeats_is_a_system_error() {
        assert_eq!(
            kind(DbErr::Exec(postgres("23505"))),
            EntityApiErrorKind::SystemError
        );
        assert_eq!(
            kind(DbErr::Query(postgres("42P01"))),
            EntityApiErrorKind::SystemError
        );
        assert_eq!(
            kind(DbErr::Conn(postgres("28P01"))),
            EntityApiErrorKind::SystemError
        );
        assert_eq!(
            kind(DbErr::Custom("failed".to_string())),
            EntityApiErrorKind::SystemError
        );
    }
}
