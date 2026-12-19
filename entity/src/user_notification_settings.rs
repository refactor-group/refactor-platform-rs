//! `SeaORM` Entity for the user_notification_settings table.
//! One user's notification choices; a user with no row has every setting at its default.

use chrono::Utc;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::Id;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "user_notification_settings"
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: Id,
    pub suggested_actions_email_enabled: bool,
    pub action_due_reminder_email_enabled: bool,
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
}

impl Model {
    /// The settings of a user who never chose any, as the migration's column defaults give them.
    ///
    /// Not stored: the timestamps are the time of the call. These are the defaults every read
    /// and write uses; changing one also needs a migration changing its column default.
    pub fn defaults(user_id: Id) -> Self {
        let now: DateTimeWithTimeZone = Utc::now().into();
        Self {
            user_id,
            suggested_actions_email_enabled: true,
            action_due_reminder_email_enabled: true,
            created_at: now,
            updated_at: now,
        }
    }
}

impl ActiveModelBehavior for ActiveModel {}
