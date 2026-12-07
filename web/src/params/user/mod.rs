pub(crate) mod action;
pub(crate) mod coaching_relationship;
pub(crate) mod coaching_session;
pub(crate) mod goal;
pub(crate) mod notification_settings;

use domain::error::Error;
use domain::user::{self as UserApi, WorkingHoursPatch};
use domain::{users, users::Role, IntoUpdateMap, UpdateMap};
use sea_orm::Value;
use serde::de::{Error as _, IgnoredAny};
use serde::{Deserialize, Deserializer};
use utoipa::{IntoParams, ToSchema};

use super::coaching_relationship::InviteeRelationshipParams;
use super::deserialize_clearable;

/// Query parameters for an exact-match user lookup by email.
#[derive(Debug, Deserialize, IntoParams, ToSchema)]
pub struct LookupParams {
    pub email: String,
}

/// Body for granting a user a role within an organization.
///
/// Unknown fields are rejected so a misspelled key fails loudly rather than
/// silently granting the wrong role.
#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachRoleParams {
    /// The organization role granted; `relationship.role` is the role in the relationship.
    pub role: Role,
    /// Relationship to create in the same transaction as the membership.
    pub relationship: Option<InviteeRelationshipParams>,
}

/// Body for changing the role a user holds within an organization.
///
/// Unknown fields are rejected so a client sending `relationship` is refused rather
/// than led to believe a relationship was created; this endpoint changes a role only.
#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRoleParams {
    pub role: Role,
}

/// Body for creating a new member of an organization.
///
/// The user fields are flattened so a client that sends only them still
/// deserializes. serde rejects `deny_unknown_fields` alongside `flatten`, so other
/// unknown keys are ignored, but the replaced `coach_id` is refused as an unknown field,
/// so a stale client is not led to believe a coach was assigned.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateMemberParams {
    #[serde(flatten)]
    pub user: users::Model,
    /// Relationship to create in the same transaction as the new account.
    pub relationship: Option<InviteeRelationshipParams>,
    /// Never accepted: replaced by `relationship`.
    #[serde(default, rename = "coach_id", deserialize_with = "refuse_coach_id")]
    #[schema(ignore)]
    _coach_id: Option<IgnoredAny>,
}

/// Refuses a `coach_id` key as the unknown field it now is.
fn refuse_coach_id<'de, D: Deserializer<'de>>(_: D) -> Result<Option<IgnoredAny>, D::Error> {
    Err(D::Error::custom(
        "unknown field `coach_id`, replaced by `relationship`",
    ))
}

#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[schema(as = params::user::UpdateParams)]
pub struct UpdateParams {
    pub email: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub display_name: Option<String>,
    pub github_profile_url: Option<String>,
    pub timezone: Option<String>,
    /// Per-coach default coaching-session duration in minutes (1..=480).
    /// Validated in entity_api via the `Duration` newtype. `i16` matches
    /// both the storage type and the newtype's inner representation.
    pub default_coaching_session_duration_minutes: Option<i16>,
    /// Start of the working day, local `"HH:MM"` on a 30-minute step; null is refused.
    #[serde(default, deserialize_with = "deserialize_clearable")]
    #[schema(value_type = Option<String>, example = "08:00")]
    pub working_hours_start: Option<Option<String>>,
    /// End of the working day, local `"HH:MM"` on a 30-minute step; null is refused.
    #[serde(default, deserialize_with = "deserialize_clearable")]
    #[schema(value_type = Option<String>, example = "17:30")]
    pub working_hours_end: Option<Option<String>>,
}

impl UpdateParams {
    /// The profile fields; working hours are written only through [`UpdateUser`].
    fn profile_update_map(self) -> UpdateMap {
        let mut update_map = UpdateMap::new();
        if let Some(email) = self.email {
            update_map.insert("email".to_string(), Some(Value::String(Some(email))));
        }
        if let Some(first_name) = self.first_name {
            update_map.insert(
                "first_name".to_string(),
                Some(Value::String(Some(first_name))),
            );
        }
        if let Some(last_name) = self.last_name {
            update_map.insert(
                "last_name".to_string(),
                Some(Value::String(Some(last_name))),
            );
        }
        if let Some(display_name) = self.display_name {
            update_map.insert(
                "display_name".to_string(),
                Some(Value::String(Some(display_name))),
            );
        }
        if let Some(github_profile_url) = self.github_profile_url {
            update_map.insert(
                "github_profile_url".to_string(),
                Some(Value::String(Some(github_profile_url))),
            );
        }
        if let Some(timezone) = self.timezone {
            update_map.insert("timezone".to_string(), Some(Value::String(Some(timezone))));
        }
        if let Some(default_duration) = self.default_coaching_session_duration_minutes {
            update_map.insert(
                "default_coaching_session_duration_minutes".to_string(),
                Some(Value::SmallInt(Some(default_duration))),
            );
        }
        update_map
    }
}

/// A user update with its working hours already parsed into times.
#[derive(Debug)]
pub struct UpdateUser {
    params: UpdateParams,
    working_hours: WorkingHoursPatch,
}

/// A sent working-hours value; an explicit null is not `"HH:MM"`, so it is refused like one.
fn sent(value: &Option<Option<String>>) -> Option<&str> {
    value
        .as_ref()
        .map(|time| time.as_deref().unwrap_or_default())
}

impl TryFrom<UpdateParams> for UpdateUser {
    type Error = Error;

    fn try_from(params: UpdateParams) -> Result<Self, Self::Error> {
        let working_hours = UserApi::parse_working_hours(
            sent(&params.working_hours_start),
            sent(&params.working_hours_end),
        )?;
        Ok(Self {
            params,
            working_hours,
        })
    }
}

impl IntoUpdateMap for UpdateUser {
    fn into_update_map(self) -> UpdateMap {
        let mut update_map = self.params.profile_update_map();
        [
            ("working_hours_start", self.working_hours.start),
            ("working_hours_end", self.working_hours.end),
        ]
        .into_iter()
        .filter_map(|(key, time)| time.map(|time| (key, time)))
        .for_each(|(key, time)| {
            update_map.insert(key.to_string(), Some(Value::ChronoTime(Some(time))));
        });
        update_map
    }
}

#[derive(Debug, Deserialize, IntoParams, ToSchema)]
pub struct UpdatePasswordParams {
    pub new_password: String,
    pub confirm_password: String,
    pub current_password: String,
}

impl IntoUpdateMap for UpdatePasswordParams {
    fn into_update_map(self) -> UpdateMap {
        let mut update_map = UpdateMap::new();
        update_map.insert(
            "password".to_string(),
            Some(Value::String(Some(self.new_password))),
        );
        update_map.insert(
            "confirm_password".to_string(),
            Some(Value::String(Some(self.confirm_password))),
        );
        update_map.insert(
            "current_password".to_string(),
            Some(Value::String(Some(self.current_password))),
        );
        update_map
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct CompleteSetupParams {
    pub token: String,
    pub password: String,
    pub confirm_password: String,
}

impl IntoUpdateMap for CompleteSetupParams {
    fn into_update_map(self) -> UpdateMap {
        let mut update_map = UpdateMap::new();
        update_map.insert("token".to_string(), Some(Value::String(Some(self.token))));
        update_map.insert(
            "password".to_string(),
            Some(Value::String(Some(self.password))),
        );
        update_map.insert(
            "confirm_password".to_string(),
            Some(Value::String(Some(self.confirm_password))),
        );
        update_map
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct PasswordResetRequestParams {
    pub email: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct PasswordResetCompleteParams {
    pub token: String,
    pub password: String,
    pub confirm_password: String,
}

impl IntoUpdateMap for PasswordResetCompleteParams {
    fn into_update_map(self) -> UpdateMap {
        let mut update_map = UpdateMap::new();
        update_map.insert("token".to_string(), Some(Value::String(Some(self.token))));
        update_map.insert(
            "password".to_string(),
            Some(Value::String(Some(self.password))),
        );
        update_map.insert(
            "confirm_password".to_string(),
            Some(Value::String(Some(self.confirm_password))),
        );
        update_map
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
