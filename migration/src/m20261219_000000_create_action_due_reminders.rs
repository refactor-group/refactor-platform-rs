use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        db.execute_unprepared(
            "ALTER TABLE refactor_platform.user_notification_settings
                ADD COLUMN IF NOT EXISTS action_due_reminder_email_enabled BOOLEAN NOT NULL DEFAULT TRUE",
        )
        .await?;

        // The action due reminder sweep's claim, one row per (action, assignee). Holding the
        // due date it was sent for, rather than a "sent at", re-arms it when the date moves.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.action_due_reminders (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                action_id UUID NOT NULL REFERENCES refactor_platform.actions(id) ON DELETE CASCADE,
                user_id UUID NOT NULL REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                sent_for_due TIMESTAMPTZ NOT NULL,
                -- Regenerated on every claim, so a caller can prove the claim is still its own.
                claim_id UUID NOT NULL DEFAULT gen_random_uuid(),
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                CONSTRAINT uq_action_due_reminders_action_user UNIQUE (action_id, user_id)
            )",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.action_due_reminders OWNER TO refactor",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("DROP TABLE IF EXISTS refactor_platform.action_due_reminders")
            .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.user_notification_settings
                DROP COLUMN IF EXISTS action_due_reminder_email_enabled",
        )
        .await?;
        Ok(())
    }
}
