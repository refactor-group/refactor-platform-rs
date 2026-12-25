pub(crate) mod action;
pub(crate) mod busy_time;
pub(crate) mod coaching_relationship;
pub(crate) mod coaching_session;
pub(crate) mod goal;
pub(crate) mod notification_settings;

use domain::user::{self as UserApi, WorkingHoursPatch};
use domain::{users, users::Role, Id, IntoUpdateMap, UpdateMap};
use sea_orm::Value;
use serde::de::{Error as _, IgnoredAny};
use serde::{Deserialize, Deserializer};
use utoipa::{IntoParams, ToSchema};

use super::coaching_relationship::InviteeRelationshipParams;
use super::deserialize_clearable;
use super::timezone::Timezone;
use crate::Error;

/// Query parameters narrowing a user's own list to one organization.
#[derive(Debug, Deserialize, IntoParams)]
pub(crate) struct OrganizationScope {
    /// Only rows in relationships of this organization. Omitted, every organization the user
    /// is still a member of.
    #[serde(default)]
    pub(crate) organization_id: Option<Id>,
}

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

impl CreateMemberParams {
    /// The member to create, refused when their time zone names none, and the relationship
    /// to create with them.
    pub(crate) fn into_parts(
        self,
    ) -> Result<(users::Model, Option<InviteeRelationshipParams>), Error> {
        let timezone = self.user.timezone.parse::<Timezone>()?.to_string();
        Ok((
            users::Model {
                timezone,
                ..self.user
            },
            self.relationship,
        ))
    }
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
    /// A new address needs `current_password`.
    pub email: Option<String>,
    /// The caller's current password; required only when `email` changes.
    pub current_password: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub display_name: Option<String>,
    pub github_profile_url: Option<String>,
    /// An IANA zone name such as `Europe/London`; any other string is the `invalid_timezone`
    /// 400.
    pub timezone: Option<String>,
    /// Per-coach default coaching-session duration in minutes (1..=480).
    /// Validated in entity_api via the `Duration` newtype. `i16` matches
    /// both the storage type and the newtype's inner representation.
    pub default_coaching_session_duration_minutes: Option<i16>,
    /// Hours before a session that a coachee may still ask to move it, and before the requested
    /// start that they may still ask for a new session, 0 to 720; default 24. Applies to
    /// relationships the caller coaches.
    pub reschedule_notice_hours: Option<i16>,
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
    /// These params without a `timezone` equal to `stored`: resending the stored zone is no
    /// change, so an unparseable zone already stored cannot block other edits.
    pub(crate) fn without_stored_timezone(self, stored: &str) -> Self {
        Self {
            timezone: self.timezone.filter(|zone| zone != stored),
            ..self
        }
    }

    /// The profile fields sent, by column; time zone and working hours go only through
    /// [`UpdateUser`], parsed.
    fn profile_fields(self) -> impl Iterator<Item = (&'static str, Value)> {
        [
            ("email", self.email),
            ("current_password", self.current_password),
            ("first_name", self.first_name),
            ("last_name", self.last_name),
            ("display_name", self.display_name),
            ("github_profile_url", self.github_profile_url),
        ]
        .into_iter()
        .filter_map(|(key, text)| text.map(|text| (key, Value::String(Some(text)))))
        .chain(
            [
                (
                    "default_coaching_session_duration_minutes",
                    self.default_coaching_session_duration_minutes,
                ),
                ("reschedule_notice_hours", self.reschedule_notice_hours),
            ]
            .into_iter()
            .filter_map(|(key, n)| n.map(|n| (key, Value::SmallInt(Some(n))))),
        )
    }
}

/// A user update with its time zone and working hours already parsed.
#[derive(Debug)]
pub struct UpdateUser {
    params: UpdateParams,
    timezone: Option<Timezone>,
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
        let timezone = params
            .timezone
            .as_deref()
            .map(str::parse::<Timezone>)
            .transpose()?;
        let working_hours = UserApi::parse_working_hours(
            sent(&params.working_hours_start),
            sent(&params.working_hours_end),
        )?;
        Ok(Self {
            params,
            timezone,
            working_hours,
        })
    }
}

impl IntoUpdateMap for UpdateUser {
    fn into_update_map(self) -> UpdateMap {
        let timezone = self
            .timezone
            .map(|zone| ("timezone", Value::String(Some(zone.to_string()))));
        let working_hours = [
            ("working_hours_start", self.working_hours.start),
            ("working_hours_end", self.working_hours.end),
        ]
        .into_iter()
        .filter_map(|(key, time)| time.map(|time| (key, Value::ChronoTime(Some(time)))));

        self.params
            .profile_fields()
            .chain(timezone)
            .chain(working_hours)
            .map(|(key, value)| (key.to_string(), Some(value)))
            .collect()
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
