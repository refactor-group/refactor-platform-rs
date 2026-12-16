use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // Why the call ended; text so a new reason needs no enum change. Null when unknown.
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.meeting_recordings
             ADD COLUMN IF NOT EXISTS end_reason TEXT",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.meeting_recordings
             ADD CONSTRAINT meeting_recordings_end_reason
                 CHECK (end_reason IN ('everyone_left', 'host_ended', 'removed_by_host',
                     'no_one_joined', 'inactivity', 'time_limit', 'stopped', 'other'))",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.meeting_recordings
             DROP COLUMN IF EXISTS end_reason",
        )
        .await?;
        Ok(())
    }
}
