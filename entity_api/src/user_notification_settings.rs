//! Each user's notification choices. A user with no row has every setting at its default,
//! so reads never fail for a missing row and writes create it on first change.

use std::collections::HashMap;

use entity::user_notification_settings::{ActiveModel, Column, Entity};
use sea_orm::sea_query::{Expr, OnConflict, SimpleExpr};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, ExprTrait, ModelTrait,
    QueryFilter, QuerySelect, QueryTrait, Value,
};

use crate::error::Error;
use crate::Id;

pub use entity::user_notification_settings::Model;

/// The settings a caller asked to change; `None` leaves that setting as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub suggested_actions_email_enabled: Option<bool>,
    pub action_due_reminder_email_enabled: Option<bool>,
}

impl Changes {
    /// The columns this change writes, one per supplied setting.
    fn columns(&self) -> Vec<Column> {
        [
            self.suggested_actions_email_enabled
                .map(|_| Column::SuggestedActionsEmailEnabled),
            self.action_due_reminder_email_enabled
                .map(|_| Column::ActionDueReminderEmailEnabled),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// Whether `user` has turned `setting` off. A user with no row has it at its default
/// from `Model::defaults`.
pub(crate) fn turned_off(user: impl Into<SimpleExpr>, setting: Column) -> SimpleExpr {
    let stored = |enabled: bool| {
        Expr::exists(
            Entity::find()
                .select_only()
                .expr(Expr::cust("1"))
                .filter(Expr::col(Column::UserId.as_column_ref()).eq(user))
                .filter(setting.eq(enabled))
                .into_query(),
        )
    };
    if Model::defaults(Id::nil()).get(setting) == Value::from(true) {
        stored(false)
    } else {
        stored(true).not()
    }
}

/// The user's settings: the stored row, or the defaults when the user never chose.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_by_user_id(db: &impl ConnectionTrait, user_id: Id) -> Result<Model, Error> {
    Ok(Entity::find_by_id(user_id)
        .one(db)
        .await?
        .unwrap_or_else(|| Model::defaults(user_id)))
}

/// Settings for each of `user_ids` in one query, in the order given, with defaults for any
/// user who never chose.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// query fails.
pub async fn find_by_user_ids(
    db: &impl ConnectionTrait,
    user_ids: &[Id],
) -> Result<Vec<Model>, Error> {
    let stored: HashMap<Id, Model> = Entity::find()
        .filter(Column::UserId.is_in(user_ids.iter().copied()))
        .all(db)
        .await?
        .into_iter()
        .map(|row| (row.user_id, row))
        .collect();
    Ok(user_ids
        .iter()
        .map(|&user_id| {
            stored
                .get(&user_id)
                .cloned()
                .unwrap_or_else(|| Model::defaults(user_id))
        })
        .collect())
}

/// Writes the supplied settings in one statement and returns the user's full settings.
///
/// Creates the row on a user's first change, with every unsupplied setting at its default,
/// and otherwise updates only the supplied columns. With nothing supplied it writes nothing.
///
/// # Errors
///
/// Returns `EntityApiErrorKind::SystemError`, or `Transient` if a retry can succeed, when the
/// write fails, including a foreign-key violation for an unknown user.
pub async fn upsert(
    db: &impl ConnectionTrait,
    user_id: Id,
    changes: Changes,
) -> Result<Model, Error> {
    let columns = changes.columns();
    if columns.is_empty() {
        return find_by_user_id(db, user_id).await;
    }

    let defaults = Model::defaults(user_id);
    let row = ActiveModel {
        user_id: Set(user_id),
        suggested_actions_email_enabled: Set(changes
            .suggested_actions_email_enabled
            .unwrap_or(defaults.suggested_actions_email_enabled)),
        action_due_reminder_email_enabled: Set(changes
            .action_due_reminder_email_enabled
            .unwrap_or(defaults.action_due_reminder_email_enabled)),
        created_at: Set(defaults.created_at),
        updated_at: Set(defaults.updated_at),
    };

    Ok(Entity::insert(row)
        .on_conflict(
            OnConflict::column(Column::UserId)
                .update_columns(columns.into_iter().chain([Column::UpdatedAt]))
                .to_owned(),
        )
        .exec_with_returning(db)
        .await?)
}
