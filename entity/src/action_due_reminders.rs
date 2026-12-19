//! `SeaORM` Entity for the action_due_reminders table.
//! Per-(action, assignee) due reminder claim; at most one row per pair.

use crate::Id;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(schema_name = "refactor_platform", table_name = "action_due_reminders")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Id,
    pub action_id: Id,
    pub user_id: Id,
    /// The `due_by` this reminder was sent for. The sweep claims pairs whose stored value
    /// differs from the action's current `due_by`, so moving the date re-arms the reminder.
    pub sent_for_due: DateTimeWithTimeZone,
    /// Regenerated on every claim, so a delivery that outlasts a reclaim cannot confirm or
    /// release the newer one.
    pub claim_id: Id,
    pub created_at: DateTimeWithTimeZone,
    pub updated_at: DateTimeWithTimeZone,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "Actions",
        from = "action_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    pub action: BelongsTo<super::actions::Entity>,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "Users",
        from = "user_id",
        to = "id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    pub user: BelongsTo<super::users::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
