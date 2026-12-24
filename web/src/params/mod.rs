//! This module holds typed parameters for various endpoint inputs.
//!
//! The purpose of this module is to define and manage the parameters that are used as inputs
//! for different endpoints in the web application. By using typed parameters, we can ensure
//! that the inputs are validated (by type) and correctly formatted before they are processed by the
//! application logic.
//!
//! Each parameter type is represented by a struct or enum, which can be serialized and
//! deserialized as needed. This approach helps to maintain a clear and consistent structure
//! for endpoint inputs, making the codebase easier to understand and maintain.
//
//! ```

pub(crate) mod action;
pub(crate) mod agreement;
pub(crate) mod coaching_relationship;
pub(crate) mod coaching_session;
pub(crate) mod coaching_session_request;
pub(crate) mod coaching_session_series;
pub(crate) mod goal;
pub(crate) mod search;
pub(crate) mod sort;
pub(crate) mod status;
pub(crate) mod timezone;
pub(crate) mod transcript_suggestion;
pub(crate) mod user;
pub(crate) mod utc_instant;
pub(crate) mod validation;

use chrono::NaiveDateTime;
use domain::Id;
use serde::{Deserialize, Deserializer};

use self::sort::SortOrder;
use self::utc_instant::UtcInstant;
use crate::error::WebErrorKind;
use crate::Error;

/// Distinguish an omitted field (`None`) from an explicit JSON null (`Some(None)`).
pub(crate) fn deserialize_clearable<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

/// Parses a comma-separated list of UUIDs, the form list query params take (`?ids=a,b`).
/// Blank entries are skipped; `None` when any entry is not a UUID.
pub(crate) fn split_ids(raw: &str) -> Option<Vec<Id>> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| Id::parse_str(entry).ok())
        .collect()
}

/// The structured 400 named `error`, saying `message`.
pub(crate) fn invalid_param(error: &'static str, message: impl Into<String>) -> Error {
    Error::Web(WebErrorKind::InvalidParam {
        error,
        message: message.into(),
    })
}

/// The structured 400s of one query, all named `error`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Refusal(pub(crate) &'static str);

impl Refusal {
    /// This query's 400, saying `message`.
    pub(crate) fn invalid(self, message: impl Into<String>) -> Error {
        invalid_param(self.0, message)
    }

    /// The query param `name`, or the 400 saying it is required.
    pub(crate) fn required<'a>(
        self,
        name: &str,
        value: &'a Option<String>,
    ) -> Result<&'a str, Error> {
        value
            .as_deref()
            .ok_or_else(|| self.invalid(format!("`{name}` is required.")))
    }

    /// `raw` as the UUID the param `name` must be, or the 400 saying so.
    pub(crate) fn uuid(self, name: &str, raw: &str) -> Result<Id, Error> {
        raw.parse()
            .map_err(|_| self.invalid(format!("`{name}` must be a UUID.")))
    }

    /// The query param `name` as naive UTC, or the 400 saying it is missing or malformed.
    pub(crate) fn instant(
        self,
        name: &str,
        value: &Option<String>,
    ) -> Result<NaiveDateTime, Error> {
        self.required(name, value)?
            .parse::<UtcInstant>()
            .map(NaiveDateTime::from)
            .map_err(|invalid| self.invalid(format!("`{name}` {invalid}.")))
    }
}

/// A trait for applying default sorting parameters when at least one sort parameter is provided.
///
/// This trait helps eliminate duplication in controllers by providing a standard way to apply
/// default values when either `sort_by` or `sort_order` is specified but not both.
pub(crate) trait WithSortDefaults {
    type SortField;

    /// Applies default sorting parameters when at least one sort parameter is provided.
    ///
    /// If either `sort_by` or `sort_order` is `Some`, this method ensures both have values:
    /// - `sort_by` defaults to the provided `default_field`
    /// - `sort_order` defaults to `SortOrder::Asc`
    fn apply_sort_defaults(
        sort_by: &mut Option<Self::SortField>,
        sort_order: &mut Option<SortOrder>,
        default_field: Self::SortField,
    ) {
        if sort_by.is_some() || sort_order.is_some() {
            sort_by.get_or_insert(default_field);
            sort_order.get_or_insert(SortOrder::Asc);
        }
    }
}
