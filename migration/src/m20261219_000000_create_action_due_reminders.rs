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

        // The action due reminder sweep's record, one row per (action, assignee). Holding the
        // local due day it was sent for, rather than a "sent at", re-arms it when the day moves;
        // the due date it last saw lets the sweep skip the pair until that date changes.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.action_due_reminders (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                action_id UUID NOT NULL REFERENCES refactor_platform.actions(id) ON DELETE CASCADE,
                user_id UUID NOT NULL REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                sent_for_day DATE NOT NULL,
                due_by TIMESTAMPTZ NOT NULL,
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
