//! `SeaORM` Entity for the cancelled_coaching_session_series table.
//! One row per cancelled series, so its id answers "cancelled" rather than "not found".

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::Id;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "cancelled_coaching_session_series"
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub coaching_session_series_id: Id,
    pub coaching_relationship_id: Id,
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
