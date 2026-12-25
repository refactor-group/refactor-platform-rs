use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // One row per cancel of an upcoming session or series, shown to the other participant
        // until they mark it seen. The session and series ids have no foreign key: both may be
        // gone. A series cancel names no session; a one-off cancel names no series.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.coaching_session_cancellations (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                coaching_relationship_id UUID NOT NULL
                    REFERENCES refactor_platform.coaching_relationships(id) ON DELETE CASCADE,
                cancelled_by_user_id UUID NOT NULL
                    REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                coaching_session_id UUID,
                coaching_session_series_id UUID,
                session_start TIMESTAMP NOT NULL,
                cancelled_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                seen_at TIMESTAMPTZ,
                CONSTRAINT coaching_session_cancellations_names_what_was_cancelled
                    CHECK (coaching_session_id IS NOT NULL OR coaching_session_series_id IS NOT NULL)
            )",
        )
        .await?;
        // Cascading a relationship delete and reading a user's notices look rows up by
        // relationship.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_cancellations_coaching_relationship_id_idx
                ON refactor_platform.coaching_session_cancellations (coaching_relationship_id)",
        )
        .await?;
        // Cascading a user delete looks rows up by canceller.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_cancellations_cancelled_by_user_id_idx
                ON refactor_platform.coaching_session_cancellations (cancelled_by_user_id)",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.coaching_session_cancellations OWNER TO refactor",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP TABLE IF EXISTS refactor_platform.coaching_session_cancellations",
            )
            .await?;
        Ok(())
    }
}
