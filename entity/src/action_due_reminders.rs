//! `SeaORM` Entity for the action_due_reminders table.
//! Per-(action, assignee) record of the due day last reminded; at most one row per pair.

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
    /// The day, in the assignee's zone, the reminder was sent for. The sweep reminds pairs
    /// whose action now falls due on another day, so moving the date re-arms the reminder
    /// and moving only the time does not.
    pub sent_for_day: Date,
    /// The action's due date when this row was last written. The sweep reads a pair again
    /// only once the action's due date differs from it.
    pub due_by: DateTimeWithTimeZone,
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
