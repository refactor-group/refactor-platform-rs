pub(crate) mod goal;
pub(crate) mod move_request;

use chrono::{NaiveDate, NaiveDateTime};
use domain::meeting_provider::Provider;
use sea_orm::{ActiveEnum, Order, Value};
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};

use super::deserialize_clearable;
use super::sort::SortOrder;
use super::WithSortDefaults;
use domain::{
    coaching_sessions, Id, IntoQueryFilterMap, IntoUpdateMap, QueryFilterMap, QuerySort, UpdateMap,
};

/// Sortable fields for coaching sessions
#[derive(Debug, Deserialize, ToSchema)]
#[schema(example = "date")]
#[schema(as = params::coaching_session::SortField)]
pub(crate) enum SortField {
    #[serde(rename = "date")]
    Date,
    #[serde(rename = "created_at")]
    CreatedAt,
    #[serde(rename = "updated_at")]
    UpdatedAt,
}

#[derive(Debug, Deserialize, IntoParams)]
pub(crate) struct IndexParams {
    pub(crate) coaching_relationship_id: Id,
    pub(crate) from_date: NaiveDate,
    pub(crate) to_date: NaiveDate,
    pub(crate) sort_by: Option<SortField>,
    pub(crate) sort_order: Option<SortOrder>,
}

impl IntoQueryFilterMap for IndexParams {
    fn into_query_filter_map(self) -> QueryFilterMap {
        let mut query_filter_map = QueryFilterMap::new();
        query_filter_map.insert(
            "coaching_relationship_id".to_string(),
            Some(Value::Uuid(Some(self.coaching_relationship_id))),
        );
        query_filter_map.insert(
            "from_date".to_string(),
            Some(Value::ChronoDate(Some(self.from_date))),
        );
        query_filter_map.insert(
            "to_date".to_string(),
            Some(Value::ChronoDate(Some(self.to_date))),
        );
        query_filter_map
    }
}

#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[schema(as = params::coaching_session::UpdateParams)]
pub(crate) struct UpdateParams {
    pub(crate) date: NaiveDateTime,
    /// Session duration in minutes (1..=480). Validated in entity_api via
    /// the `Duration` newtype. `i16` matches both the storage type
    /// (PG `SMALLINT` ↔ sqlx-postgres `i16`) and the newtype's inner
    /// representation, so no conversion is needed at any layer.
    pub(crate) duration_minutes: Option<i16>,
    /// Must be an https link with no spaces or control characters; anything else, empty
    /// included, is a 422.
    pub(crate) meeting_url: Option<String>,
    pub(crate) provider: Option<Provider>,
    /// Absent -> leave unchanged. Explicit null -> clear. Value -> set.
    #[serde(default, deserialize_with = "deserialize_clearable")]
    #[schema(value_type = Option<String>)]
    pub(crate) title: Option<Option<String>>,
}

/// Insert the clearable `title` entry when present: a value sets it, an explicit
/// null clears it to NULL, an absent field leaves the column untouched.
fn insert_title_update(update_map: &mut UpdateMap, title: Option<Option<String>>) {
    if let Some(title) = title {
        update_map.insert("title".to_string(), Some(Value::String(title)));
    }
}

impl IntoUpdateMap for UpdateParams {
    fn into_update_map(self) -> UpdateMap {
        let mut update_map = UpdateMap::new();
        update_map.insert(
            "date".to_string(),
            Some(Value::ChronoDateTime(Some(self.date))),
        );
        if let Some(duration_minutes) = self.duration_minutes {
            update_map.insert(
                "duration_minutes".to_string(),
                Some(Value::SmallInt(Some(duration_minutes))),
            );
        }
        if let Some(meeting_url) = self.meeting_url {
            update_map.insert(
                "meeting_url".to_string(),
                Some(Value::String(Some(meeting_url))),
            );
        }
        if let Some(provider) = self.provider {
            update_map.insert(
                "provider".to_string(),
                Some(Value::String(Some(provider.to_value()))),
            );
        }
        insert_title_update(&mut update_map, self.title);
        update_map
    }
}

/// Body for `PATCH /coaching_sessions/{id}/title`. Title-only so either participant can edit it,
/// while scheduling fields (date, duration, meeting_url, provider) stay on the scheduling PUT.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct TitleUpdateParams {
    /// Absent -> leave unchanged. Explicit null -> clear. Value -> set.
    #[serde(default, deserialize_with = "deserialize_clearable")]
    #[schema(value_type = Option<String>)]
    pub(crate) title: Option<Option<String>>,
}

impl IntoUpdateMap for TitleUpdateParams {
    fn into_update_map(self) -> UpdateMap {
        let mut update_map = UpdateMap::new();
        insert_title_update(&mut update_map, self.title);
        update_map
    }
}

/// Request body for `POST /coaching_sessions`. Decoupled from the entity
/// `Model` so `duration_minutes` can be optional on the wire (omission
/// triggers the BE defaulting cascade — see
/// `entity_api::coaching_session::resolve_duration`).
#[derive(Debug, Deserialize, ToSchema)]
#[schema(as = params::coaching_session::CreateParams)]
pub(crate) struct CreateParams {
    pub(crate) coaching_relationship_id: Id,
    pub(crate) date: NaiveDateTime,
    /// Session duration in minutes (1..=480). Omit to use the stored
    /// `default_coaching_session_duration_minutes` of the coach, or of the caller in a
    /// colleague relationship.
    pub(crate) duration_minutes: Option<i16>,
    /// Must be an https link with no spaces or control characters; anything else, empty
    /// included, is a 422.
    pub(crate) meeting_url: Option<String>,
    /// The provider to make a meeting link with. Omitted with no `meeting_url` in a colleague
    /// session whose scheduler has no meeting connection, it is filled from the other
    /// colleague's connection.
    pub(crate) provider: Option<Provider>,
    /// Optional human-authored title. Omit or null to leave unset.
    pub(crate) title: Option<String>,
}

impl CreateParams {
    /// Build the entity `Model` that the domain layer expects. The
    /// `duration_minutes` placeholder here is irrelevant — the value is
    /// resolved (and overridden) inside `entity_api::coaching_session::create`
    /// via the defaulting cascade. Other field defaults are also overwritten
    /// by the domain layer (id on insert, hydrated_at via the hydration
    /// machinery, timestamps on save).
    pub(crate) fn into_model(self) -> coaching_sessions::Model {
        let now = chrono::Utc::now();
        coaching_sessions::Model {
            id: Id::nil(),
            coaching_relationship_id: self.coaching_relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            collab_document_name: None,
            date: self.date,
            duration_minutes: domain::duration::Duration::default_minutes(),
            title: self.title,
            meeting_url: self.meeting_url,
            provider: self.provider,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: None,
            // Domain create records the acting user as scheduler.
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        }
    }
}

impl QuerySort<coaching_sessions::Column> for IndexParams {
    fn get_sort_column(&self) -> Option<coaching_sessions::Column> {
        self.sort_by.as_ref().map(|field| match field {
            SortField::Date => coaching_sessions::Column::Date,
            SortField::CreatedAt => coaching_sessions::Column::CreatedAt,
            SortField::UpdatedAt => coaching_sessions::Column::UpdatedAt,
        })
    }

    fn get_sort_order(&self) -> Option<Order> {
        self.sort_order.as_ref().map(|order| match order {
            SortOrder::Asc => Order::Asc,
            SortOrder::Desc => Order::Desc,
        })
    }
}

impl WithSortDefaults for IndexParams {
    type SortField = SortField;
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
