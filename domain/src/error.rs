//! Error types for the `domain` layer.
use std::error::Error as StdError;
use std::fmt;

use entity_api::error::{EntityApiErrorKind, Error as EntityApiError};
use entity_api::Id;
use meeting_auth::error::{
    Error as MeetingAuthError, ErrorKind as MeetingAuthErrorKind, OAuthErrorKind,
};

use crate::coaching_relationship_kind;

/// Top-level domain error type.
/// Errors in the Domain layer are modeled as a tree structure
/// with `domain::error::Error` as the root type holding a tree of `error_kind`
/// enums that represent the kinds of errors that can occur in the domain layer or
/// in lower layers. The `source` field is used to hold the original error that caused
/// the domain error. The intent is to translate errors between layers while maintaining
/// layer boundaries. Ex. `domain` is dependent on `entity_api`, and `web` is dependent on `domain`.
/// but `web` should not be dependent, directly, on `entity_api`. Each layer is free to define its own
/// error kinds to whatever richeness needed at that layer. Ultimately the various `error_kind`s are used
/// by `web` to return appropriate HTTP status codes and messages to the client.
#[derive(Debug)]
pub struct Error {
    pub source: Option<Box<dyn StdError + Send + Sync>>,
    pub error_kind: DomainErrorKind,
}

/// Enum representing the major categories of errors that can occur in the `domain` layer.
#[derive(Debug, PartialEq)]
pub enum DomainErrorKind {
    Internal(InternalErrorKind),
    External(ExternalErrorKind),
    Validation(String),
}
/// Enum representing the various kinds of internal errors that can occur in the `domain` layer.
#[derive(Debug, PartialEq)]
pub enum InternalErrorKind {
    Entity(EntityErrorKind),
    Config,
    /// The request could not be made at all, which says nothing about the request.
    Other(String),
}

/// Enum representing the various kinds of entity errors that can bubble up from the "Entity" layer (`entity_api` and `entity`).
/// These errors are translated from the `entity_api` layer to the `domain` layer and reduced to a subset of error kinds
/// that are relevant to the `domain` layer.
#[derive(Debug, PartialEq)]
pub enum EntityErrorKind {
    NotFound,
    Invalid,
    Unauthenticated,
    Forbidden,
    Conflict {
        message: String,
        details: Option<serde_json::Value>,
    },
    /// A request refused as invalid, answered with a 422 whose `details` say why.
    Unprocessable {
        message: String,
        details: serde_json::Value,
    },
    /// The resource asked for was cancelled: a 410 whose `error` names what was asked for
    /// and whose `details` say why it is gone.
    Gone {
        error: &'static str,
        message: String,
        details: serde_json::Value,
    },
    CannotLinkCompletedGoal,
    GoalAlreadyLinkedToSession,
    OrganizationNotEmpty {
        coaching_relationship_count: u64,
        coaching_session_count: u64,
        member_count: u64,
    },
    OrganizationNameTaken {
        name: String,
    },
    OrganizationArchived,
    /// User already holds a role in the target organization.
    UserAlreadyInOrganization {
        organization_id: Id,
    },
    /// Removing this user would leave the organization with no admin.
    LastOrganizationAdmin {
        organization_id: Id,
    },
    /// User belongs to more than one organization; global delete refused.
    UserBelongsToMultipleOrganizations {
        organization_count: u64,
    },
    /// Token missing, expired, or has wrong purpose. Collapsed deliberately
    /// for password-reset endpoints so attackers can't distinguish these
    /// three cases via the response.
    InvalidOrExpiredToken,
    /// A magic link token that exists but has passed its expiry.
    TokenExpired,
    /// User has exceeded the per-email password-reset request rate limit.
    PasswordResetRateLimited,
    /// Requester has exceeded the per-user cap on user-lookup requests.
    UserLookupRateLimited,
    /// Transcription id is not under the requested coaching session.
    TranscriptionNotFound,
    /// Plain-text export requested before the transcription reached `completed`.
    TranscriptionNotCompleted,
    /// A requested speaker role's participant matched none of the transcript's labels.
    SpeakerNotIdentified {
        role: coaching_relationship_kind::Role,
        labels: Vec<String>,
    },
    ServiceUnavailable,
    Other(String),
}

/// Enum representing the various kinds of external errors that can occur in the `domain`` layer.
#[derive(Debug, PartialEq)]
pub enum ExternalErrorKind {
    Network,
    OauthTokenRevoked(String), // provider permanently revoked the refresh token
    Other(String),
}

impl DomainErrorKind {
    /// The kind's variant path with no payload, such as `internal/entity/not_found`.
    ///
    /// Safe to store and log: a payload may quote what was being read or written.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Validation(_) => "validation",
            Self::External(ExternalErrorKind::Network) => "external/network",
            Self::External(ExternalErrorKind::OauthTokenRevoked(_)) => {
                "external/oauth_token_revoked"
            }
            Self::External(ExternalErrorKind::Other(_)) => "external/other",
            Self::Internal(InternalErrorKind::Config) => "internal/config",
            Self::Internal(InternalErrorKind::Other(_)) => "internal/other",
            Self::Internal(InternalErrorKind::Entity(kind)) => match kind {
                EntityErrorKind::NotFound => "internal/entity/not_found",
                EntityErrorKind::Invalid => "internal/entity/invalid",
                EntityErrorKind::Unauthenticated => "internal/entity/unauthenticated",
                EntityErrorKind::Forbidden => "internal/entity/forbidden",
                EntityErrorKind::Conflict { .. } => "internal/entity/conflict",
                EntityErrorKind::Unprocessable { .. } => "internal/entity/unprocessable",
                EntityErrorKind::Gone { .. } => "internal/entity/gone",
                EntityErrorKind::CannotLinkCompletedGoal => {
                    "internal/entity/cannot_link_completed_goal"
                }
                EntityErrorKind::GoalAlreadyLinkedToSession => {
                    "internal/entity/goal_already_linked_to_session"
                }
                EntityErrorKind::OrganizationNotEmpty { .. } => {
                    "internal/entity/organization_not_empty"
                }
                EntityErrorKind::OrganizationNameTaken { .. } => {
                    "internal/entity/organization_name_taken"
                }
                EntityErrorKind::OrganizationArchived => "internal/entity/organization_archived",
                EntityErrorKind::UserAlreadyInOrganization { .. } => {
                    "internal/entity/user_already_in_organization"
                }
                EntityErrorKind::LastOrganizationAdmin { .. } => {
                    "internal/entity/last_organization_admin"
                }
                EntityErrorKind::UserBelongsToMultipleOrganizations { .. } => {
                    "internal/entity/user_belongs_to_multiple_organizations"
                }
                EntityErrorKind::InvalidOrExpiredToken => {
                    "internal/entity/invalid_or_expired_token"
                }
                EntityErrorKind::TokenExpired => "internal/entity/token_expired",
                EntityErrorKind::PasswordResetRateLimited => {
                    "internal/entity/password_reset_rate_limited"
                }
                EntityErrorKind::UserLookupRateLimited => {
                    "internal/entity/user_lookup_rate_limited"
                }
                EntityErrorKind::TranscriptionNotFound => "internal/entity/transcription_not_found",
                EntityErrorKind::TranscriptionNotCompleted => {
                    "internal/entity/transcription_not_completed"
                }
                EntityErrorKind::SpeakerNotIdentified { .. } => {
                    "internal/entity/speaker_not_identified"
                }
                EntityErrorKind::ServiceUnavailable => "internal/entity/service_unavailable",
                EntityErrorKind::Other(_) => "internal/entity/other",
            },
        }
    }
}

impl Error {
    /// A request refused as invalid, answered with a 422 carrying `message`.
    pub(crate) fn validation(message: impl Into<String>) -> Self {
        Self {
            source: None,
            error_kind: DomainErrorKind::Validation(message.into()),
        }
    }

    /// A failure that is the platform's, not the caller's, answered with a 500.
    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(message.into())),
        }
    }

    /// Nothing when `allowed`, otherwise [`Self::forbidden`].
    pub(crate) fn forbidden_unless(allowed: bool) -> Result<(), Self> {
        allowed.then_some(()).ok_or_else(Self::forbidden)
    }

    /// A request the caller may not make, answered with a 403.
    pub(crate) fn forbidden() -> Self {
        Self {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::Forbidden,
            )),
        }
    }

    /// A request for a record that does not exist, or not where the caller looked, answered
    /// with a 404.
    pub(crate) fn not_found() -> Self {
        Self {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::NotFound,
            )),
        }
    }

    /// Whether this is the 404 for a record that does not exist.
    pub(crate) fn is_not_found(&self) -> bool {
        matches!(
            self.error_kind,
            DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::NotFound))
        )
    }

    /// Whether the database itself failed: unreachable, or refusing or failing a statement,
    /// as opposed to a missing row or a failure of the caller's own work.
    pub(crate) fn is_database_failure(&self) -> bool {
        self.source
            .as_deref()
            .and_then(|source| source.downcast_ref::<EntityApiError>())
            .is_some_and(|source| {
                matches!(
                    source.error_kind,
                    EntityApiErrorKind::Transient | EntityApiErrorKind::SystemError
                )
            })
    }

    /// A request that cannot apply as things stand, answered with a 409 carrying
    /// machine-readable `details`.
    pub(crate) fn conflict(message: impl Into<String>, details: serde_json::Value) -> Self {
        Self {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::Conflict {
                    message: message.into(),
                    details: Some(details),
                },
            )),
        }
    }

    /// A 410 for a cancelled resource: `error` names what was asked for, `details` why it is
    /// gone.
    pub(crate) fn gone(
        error: &'static str,
        message: impl Into<String>,
        details: serde_json::Value,
    ) -> Self {
        Self {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::Gone {
                    error,
                    message: message.into(),
                    details,
                },
            )),
        }
    }

    /// A 409 whose `details` carry a machine-readable `reason` (one of [`reason`]) beside
    /// the other keys of `details`, which must be an object.
    pub(crate) fn conflict_because(
        reason: &str,
        message: impl Into<String>,
        details: serde_json::Value,
    ) -> Self {
        debug_assert!(details.is_object(), "409 details must be an object");
        let mut details = match details {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        details.insert("reason".to_string(), reason.into());
        Self::conflict(message, details.into())
    }

    /// A 422 whose `details` carry a machine-readable `reason` (one of [`reason`]).
    pub(crate) fn invalid_because(reason: &str, message: impl Into<String>) -> Self {
        Self {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::Unprocessable {
                    message: message.into(),
                    details: serde_json::json!({ "reason": reason }),
                },
            )),
        }
    }
}

/// The `details.reason` values a 409 or 422 can carry.
pub(crate) mod reason {
    pub(crate) const PARTICIPANT_NOT_A_MEMBER: &str = "participant_not_a_member";
    pub(crate) const ASSIGNEE_NOT_A_MEMBER: &str = "assignee_not_a_member";
    pub(crate) const USER_HAS_COACHING_HISTORY: &str = "user_has_coaching_history";
    pub(crate) const SESSIONS_HAVE_CONTENT: &str = "sessions_have_content";
    pub(crate) const NO_UPCOMING_SESSIONS: &str = "no_upcoming_sessions";
    pub(crate) const SERIES_MEMBER: &str = "series_member";
    pub(crate) const LEGACY_SERIES: &str = "legacy_series";
    pub(crate) const PAIR_ALREADY_RELATED: &str = "pair_already_related";
    pub(crate) const ASSIGNEE_SCOPE_NOT_APPLICABLE: &str = "assignee_scope_not_applicable";
    pub(crate) const ROLE_NOT_IN_KIND: &str = "role_not_in_kind";
    pub(crate) const KIND_SWITCH_NEEDS_CONFIRMATION: &str = "kind_switch_needs_confirmation";
    pub(crate) const COACH_REQUIRED: &str = "coach_required";
    pub(crate) const COACH_NOT_APPLICABLE: &str = "coach_not_applicable";
    pub(crate) const COACH_NOT_A_PARTICIPANT: &str = "coach_not_a_participant";
    pub(crate) const COACH_BUSY: &str = "coach_busy";
    pub(crate) const RECORDING_ALREADY_ACTIVE: &str = "recording_already_active";
    pub(crate) const NO_MEETING_LINK: &str = "no_meeting_link";
    pub(crate) const SERIES_CHANGED: &str = "series_changed";
    pub(crate) const CURRENT_PASSWORD_REQUIRED: &str = "current_password_required";
    pub(crate) const CURRENT_PASSWORD_INCORRECT: &str = "current_password_incorrect";
    pub(crate) const SESSION_STARTED: &str = "session_started";
    pub(crate) const INSIDE_NOTICE_PERIOD: &str = "inside_notice_period";
    pub(crate) const MOVE_REQUEST_NOT_PENDING: &str = "move_request_not_pending";
    pub(crate) const REQUESTED_TIME_PASSED: &str = "requested_time_passed";
    pub(crate) const REQUESTED_START_IN_PAST: &str = "requested_start_in_past";
    pub(crate) const REQUESTED_START_UNCHANGED: &str = "requested_start_unchanged";
    pub(crate) const SESSION_REQUEST_NOT_PENDING: &str = "session_request_not_pending";
    pub(crate) const INVALID_SESSION_REQUEST: &str = "invalid_session_request";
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

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_ref()
            .map(|e| e.as_ref() as &(dyn StdError + 'static))
    }
}

/// The 422 `validation_error` message for an entity_api failure that is a bad value, as
/// opposed to `ValidationError`, which is a 409 state conflict such as a goal-limit cap.
fn validation_message(kind: &EntityApiErrorKind) -> Option<String> {
    match kind {
        EntityApiErrorKind::OutOfRange(out) => Some(out.to_string()),
        EntityApiErrorKind::WorkingHours(invalid) => Some(invalid.to_string()),
        EntityApiErrorKind::TopicReorderMismatch => {
            Some("Reorder id set does not match the coaching session's current topics.".to_string())
        }
        EntityApiErrorKind::TextTooLong { field, max, actual } => Some(format!(
            "{field} must be at most {max} characters (got {actual})"
        )),
        EntityApiErrorKind::MeetingUrlNotHttps => Some(
            "meeting_url must be an https link with no spaces or control characters".to_string(),
        ),
        EntityApiErrorKind::OrganizationNameInvalid { message } => Some(message.clone()),
        _ => None,
    }
}

// This is where we translate errors from the `entity_api`` layer to the `domain`` layer.
impl From<EntityApiError> for Error {
    fn from(err: EntityApiError) -> Self {
        if let Some(message) = validation_message(&err.error_kind) {
            return Error {
                source: Some(Box::new(err)),
                error_kind: DomainErrorKind::Validation(message),
            };
        }
        let entity_error_kind = match &err.error_kind {
            EntityApiErrorKind::PairAlreadyRelated { relationship_id } => {
                let refusal = Error::conflict_because(
                    reason::PAIR_ALREADY_RELATED,
                    "These two people already have a relationship of another kind in this organization.",
                    serde_json::json!({ "relationship_id": relationship_id }),
                );
                return Error {
                    source: Some(Box::new(err)),
                    ..refusal
                };
            }
            EntityApiErrorKind::RecordNotFound => EntityErrorKind::NotFound,
            EntityApiErrorKind::InvalidQueryTerm => EntityErrorKind::Invalid,
            EntityApiErrorKind::RecordUnauthenticated => EntityErrorKind::Unauthenticated,
            EntityApiErrorKind::ValidationError { message, details } => EntityErrorKind::Conflict {
                message: message.clone(),
                details: details.clone(),
            },
            EntityApiErrorKind::CannotLinkCompletedGoal => EntityErrorKind::CannotLinkCompletedGoal,
            EntityApiErrorKind::GoalAlreadyLinkedToSession => {
                EntityErrorKind::GoalAlreadyLinkedToSession
            }
            EntityApiErrorKind::OrganizationNotEmpty {
                coaching_relationship_count,
                coaching_session_count,
                member_count,
            } => EntityErrorKind::OrganizationNotEmpty {
                coaching_relationship_count: *coaching_relationship_count,
                coaching_session_count: *coaching_session_count,
                member_count: *member_count,
            },
            EntityApiErrorKind::OrganizationNameTaken { name } => {
                EntityErrorKind::OrganizationNameTaken { name: name.clone() }
            }
            EntityApiErrorKind::OrganizationArchived => EntityErrorKind::OrganizationArchived,
            EntityApiErrorKind::UserAlreadyInOrganization { organization_id } => {
                EntityErrorKind::UserAlreadyInOrganization {
                    organization_id: *organization_id,
                }
            }
            EntityApiErrorKind::LastOrganizationAdmin { organization_id } => {
                EntityErrorKind::LastOrganizationAdmin {
                    organization_id: *organization_id,
                }
            }
            EntityApiErrorKind::UserBelongsToMultipleOrganizations { organization_count } => {
                EntityErrorKind::UserBelongsToMultipleOrganizations {
                    organization_count: *organization_count,
                }
            }
            EntityApiErrorKind::Transient => EntityErrorKind::ServiceUnavailable,
            EntityApiErrorKind::SystemError => EntityErrorKind::Other("database error".to_string()),
            _ => EntityErrorKind::Other("EntityErrorKind".to_string()),
        };

        Error {
            source: Some(Box::new(err)),
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(entity_error_kind)),
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Error {
            source: Some(Box::new(err)),
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "JSON serialization error".to_string(),
            )),
        }
    }
}

impl From<askama::Error> for Error {
    fn from(err: askama::Error) -> Self {
        Error {
            source: Some(Box::new(err)),
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "Email template rendering error".to_string(),
            )),
        }
    }
}

impl From<css_inline::InlineError> for Error {
    fn from(err: css_inline::InlineError) -> Self {
        Error {
            source: Some(Box::new(err)),
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "Email stylesheet inlining error".to_string(),
            )),
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        // Errors that result from issues building the reqwest::Client instance. This
        // type of error will occur prior to any network calls being made.
        if err.is_builder() {
            Error {
                source: Some(Box::new(err)),
                error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                    "Failed to build reqwest client".to_string(),
                )),
            }
        // Errors that result from issues with the network call itself.
        } else {
            Error {
                source: Some(Box::new(err)),
                error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
            }
        }
    }
}

impl From<jsonwebtoken::errors::Error> for Error {
    fn from(err: jsonwebtoken::errors::Error) -> Self {
        Error {
            source: Some(Box::new(err)),
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "JWT encoding related error".to_string(),
            )),
        }
    }
}

impl From<meeting_ai::Error> for Error {
    fn from(err: meeting_ai::Error) -> Self {
        let error_kind = match &err {
            meeting_ai::Error::Network(_) | meeting_ai::Error::Timeout(_) => {
                DomainErrorKind::External(ExternalErrorKind::Network)
            }
            meeting_ai::Error::Configuration(_) => {
                DomainErrorKind::Internal(InternalErrorKind::Config)
            }
            meeting_ai::Error::NotFound(_) => {
                DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::NotFound))
            }
            other => DomainErrorKind::External(ExternalErrorKind::Other(other.to_string())),
        };
        Error {
            source: Some(Box::new(err)),
            error_kind,
        }
    }
}

impl From<MeetingAuthError> for Error {
    fn from(err: MeetingAuthError) -> Self {
        let error_kind = match &err.error_kind {
            MeetingAuthErrorKind::Http(_) => DomainErrorKind::External(ExternalErrorKind::Network),
            MeetingAuthErrorKind::OAuth(OAuthErrorKind::TokenRevoked) => DomainErrorKind::External(
                ExternalErrorKind::Other("oauth_token_revoked".to_string()),
            ),
            MeetingAuthErrorKind::OAuth(_) => {
                DomainErrorKind::External(ExternalErrorKind::Other("OAuth error".to_string()))
            }
            MeetingAuthErrorKind::Storage(_) | MeetingAuthErrorKind::Token(_) => {
                DomainErrorKind::Internal(InternalErrorKind::Other(err.to_string()))
            }
            MeetingAuthErrorKind::ApiKey(_)
            | MeetingAuthErrorKind::Credential(_)
            | MeetingAuthErrorKind::Webhook(_) => {
                DomainErrorKind::Internal(InternalErrorKind::Other(err.to_string()))
            }
        };
        Error {
            source: Some(Box::new(err)),
            error_kind,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A label names the kind and never quotes the payload.
    #[test]
    fn a_label_names_the_kind_without_its_payload() {
        let secret = || "secret text".to_string();
        let labeled = [
            (DomainErrorKind::Validation(secret()), "validation"),
            (
                DomainErrorKind::Internal(InternalErrorKind::Other(secret())),
                "internal/other",
            ),
            (
                DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Conflict {
                    message: secret(),
                    details: Some(serde_json::json!({ "quote": secret() })),
                })),
                "internal/entity/conflict",
            ),
            (
                DomainErrorKind::External(ExternalErrorKind::Other(secret())),
                "external/other",
            ),
        ];
        for (kind, expected) in labeled {
            assert_eq!(kind.label(), expected);
            assert!(!kind.label().contains("secret"), "{}", kind.label());
        }
    }

    /// M8-01: the reason joins the details and every other key stays.
    #[test]
    fn m8_01_conflict_because_adds_the_reason_to_the_details() {
        let error = Error::conflict_because(
            reason::PARTICIPANT_NOT_A_MEMBER,
            "refused",
            serde_json::json!({ "user_id": "u", "organization_id": "o" }),
        );
        let DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Conflict {
            message,
            details,
        })) = error.error_kind
        else {
            panic!("expected a conflict, got {:?}", error.error_kind);
        };
        assert_eq!(message, "refused");
        assert_eq!(
            details,
            Some(serde_json::json!({
                "reason": "participant_not_a_member",
                "user_id": "u",
                "organization_id": "o",
            }))
        );
    }
}
