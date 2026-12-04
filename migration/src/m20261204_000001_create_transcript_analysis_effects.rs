use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // One row per session ever sent the suggested actions email; the insert is the claim.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.coaching_session_suggested_actions_emails (
                coaching_session_id UUID PRIMARY KEY
                    REFERENCES refactor_platform.coaching_sessions(id) ON DELETE CASCADE,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now()
            )",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.coaching_session_suggested_actions_emails OWNER TO refactor",
        )
        .await?;

        // Sessions that already have suggestions were scanned before the email existed.
        db.execute_unprepared(
            "INSERT INTO refactor_platform.coaching_session_suggested_actions_emails
                (coaching_session_id)
             SELECT DISTINCT coaching_session_id FROM refactor_platform.transcript_suggestions
             ON CONFLICT (coaching_session_id) DO NOTHING",
        )
        .await?;

        // Work owed after a completed scan, written in the scan's transaction and run by a job.
        // `not_before` and `lease_until` are naive UTC so app-side times compare in any engine.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.transcript_analysis_effects (
                id UUID PRIMARY KEY,
                transcript_analysis_id UUID NOT NULL
                    REFERENCES refactor_platform.transcript_analyses(id) ON DELETE CASCADE,
                effect TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'pending',
                attempts SMALLINT NOT NULL DEFAULT 0,
                not_before TIMESTAMP NOT NULL,
                claim_id UUID NULL,
                lease_until TIMESTAMP NULL,
                last_error TEXT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                finished_at TIMESTAMPTZ NULL,
                CONSTRAINT transcript_analysis_effects_state
                    CHECK (state IN ('pending', 'failed')),
                CONSTRAINT transcript_analysis_effects_analysis_effect_unique
                    UNIQUE (transcript_analysis_id, effect)
            )",
        )
        .await?;

        // Serves the claim's scan for due rows.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS transcript_analysis_effects_pending_idx
                ON refactor_platform.transcript_analysis_effects (not_before)
                WHERE state = 'pending'",
        )
        .await?;

        db.execute_unprepared(
            "ALTER TABLE refactor_platform.transcript_analysis_effects OWNER TO refactor",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("DROP TABLE IF EXISTS refactor_platform.transcript_analysis_effects")
            .await?;
        db.execute_unprepared(
            "DROP TABLE IF EXISTS refactor_platform.coaching_session_suggested_actions_emails",
        )
        .await?;
        Ok(())
    }
}
