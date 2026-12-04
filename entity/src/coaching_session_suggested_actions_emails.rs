//! `SeaORM` Entity for the coaching_session_suggested_actions_emails table.
//! One row per session ever sent the suggested actions email; inserting it is the claim.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::Id;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "coaching_session_suggested_actions_emails"
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub coaching_session_id: Id,
    pub created_at: DateTimeWithTimeZone,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "CoachingSessions",
        from = "coaching_session_id",
        to = "id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    pub coaching_session: BelongsTo<super::coaching_sessions::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
