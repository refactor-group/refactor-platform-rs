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
pub(crate) mod validation;

use domain::Id;
use serde::{Deserialize, Deserializer};

use self::sort::SortOrder;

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
