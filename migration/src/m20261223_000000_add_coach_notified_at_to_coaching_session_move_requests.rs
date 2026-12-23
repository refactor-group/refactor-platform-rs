use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // When the coach was emailed, when this migration found the request already existing, or
        // when its email could never be built; null while owed and when no longer owed for
        // another reason, so a returning participant is still emailed.
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.coaching_session_move_requests
             ADD COLUMN IF NOT EXISTS coach_notified_at TIMESTAMPTZ",
        )
        .await?;
        // Requests made before this email existed are never emailed.
        db.execute_unprepared(
            "UPDATE refactor_platform.coaching_session_move_requests
             SET coach_notified_at = now()
             WHERE coach_notified_at IS NULL",
        )
        .await?;
        // Serves the sweep's scan for requests whose coach is owed an email.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_move_requests_coach_unnotified_idx
                ON refactor_platform.coaching_session_move_requests (created_at)
                WHERE status = 'pending' AND coach_notified_at IS NULL",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "DROP INDEX IF EXISTS refactor_platform.coaching_session_move_requests_coach_unnotified_idx",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.coaching_session_move_requests
             DROP COLUMN IF EXISTS coach_notified_at",
        )
        .await?;
        Ok(())
    }
}
