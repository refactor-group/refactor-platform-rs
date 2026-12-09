//! `SeaORM` Entity for the action_reviews table.
//! Per-(user, action) marker of the action version the user last reviewed; at most one row
//! per pair.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::Id;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(schema_name = "refactor_platform", table_name = "action_reviews")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: Id,
    #[sea_orm(primary_key, auto_increment = false)]
    pub action_id: Id,
    /// The action's `updated_at` as of the version the user last reviewed.
    pub last_reviewed_at: DateTimeWithTimeZone,
    pub created_at: DateTimeWithTimeZone,
    pub updated_at: DateTimeWithTimeZone,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "Users",
        from = "user_id",
        to = "id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    pub user: BelongsTo<super::users::Entity>,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "Actions",
        from = "action_id",
        to = "id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    pub action: BelongsTo<super::actions::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
