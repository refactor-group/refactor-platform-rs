use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Every column holding a copy of a session's start that is compared to `coaching_sessions.date`.
const SESSION_STARTS: [(&str, &str); 3] = [
    ("coaching_sessions", "date"),
    ("coaching_session_reminders", "sent_for_start"),
    ("coaching_session_pending_reschedules", "announced_date"),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        // Session starts are stored on the minute, and so is every copy compared to one.
        for (table, column) in SESSION_STARTS {
            db.execute_unprepared(&format!(
                "UPDATE refactor_platform.{table}
                 SET {column} = date_trunc('minute', {column})
                 WHERE {column} <> date_trunc('minute', {column})"
            ))
            .await?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // The seconds `up` dropped are gone for good, and nothing reads them.
        Ok(())
    }
}
