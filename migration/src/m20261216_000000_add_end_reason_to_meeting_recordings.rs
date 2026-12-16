use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // Why the call ended, null when unknown: text with a CHECK rather than a PG enum.
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.meeting_recordings
             ADD COLUMN IF NOT EXISTS end_reason TEXT",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.meeting_recordings
             DROP CONSTRAINT IF EXISTS meeting_recordings_end_reason,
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
