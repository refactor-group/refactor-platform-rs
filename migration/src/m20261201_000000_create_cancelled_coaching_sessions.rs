use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // One row per deleted session, so a participant asking for it is told it was cancelled
        // rather than that it never existed. Ids, reason and time only; it goes with its
        // relationship. The series id has no foreign key: the series may be gone too.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.cancelled_coaching_sessions (
                coaching_session_id UUID PRIMARY KEY,
                coaching_relationship_id UUID NOT NULL REFERENCES refactor_platform.coaching_relationships(id) ON DELETE CASCADE,
                coaching_session_series_id UUID,
                reason TEXT NOT NULL,
                cancelled_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                CONSTRAINT cancelled_coaching_sessions_reason
                    CHECK (reason IN ('cancelled', 'series_cancelled', 'rescheduled_away'))
            )",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.cancelled_coaching_sessions OWNER TO refactor",
        )
        .await?;
        // A relationship delete's cascade.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS cancelled_coaching_sessions_relationship_idx
             ON refactor_platform.cancelled_coaching_sessions(coaching_relationship_id)",
        )
        .await?;

        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.cancelled_coaching_session_series (
                coaching_session_series_id UUID PRIMARY KEY,
                coaching_relationship_id UUID NOT NULL REFERENCES refactor_platform.coaching_relationships(id) ON DELETE CASCADE,
                cancelled_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.cancelled_coaching_session_series OWNER TO refactor",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS cancelled_coaching_session_series_relationship_idx
             ON refactor_platform.cancelled_coaching_session_series(coaching_relationship_id)",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "DROP TABLE IF EXISTS refactor_platform.cancelled_coaching_session_series",
        )
        .await?;
        db.execute_unprepared("DROP TABLE IF EXISTS refactor_platform.cancelled_coaching_sessions")
            .await?;
        Ok(())
    }
}
