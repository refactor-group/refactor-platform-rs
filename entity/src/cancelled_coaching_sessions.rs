//! `SeaORM` Entity for the cancelled_coaching_sessions table.
//! One row per deleted coaching session, so its id answers "cancelled" rather than "not found".

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::Id;

/// Why the session is gone.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[sea_orm(rs_type = "String", db_type = "Text")]
pub enum Reason {
    /// The session itself was cancelled.
    #[sea_orm(string_value = "cancelled")]
    Cancelled,
    /// Its series was cancelled.
    #[sea_orm(string_value = "series_cancelled")]
    SeriesCancelled,
    /// A reschedule of its series left it no slot; the series carries on.
    #[sea_orm(string_value = "rescheduled_away")]
    RescheduledAway,
}

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "cancelled_coaching_sessions"
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub coaching_session_id: Id,
    pub coaching_relationship_id: Id,
    pub coaching_session_series_id: Option<Id>,
    pub reason: Reason,
    pub cancelled_at: DateTimeWithTimeZone,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "CoachingRelationships",
        from = "coaching_relationship_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    pub coaching_relationship: BelongsTo<super::coaching_relationships::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
