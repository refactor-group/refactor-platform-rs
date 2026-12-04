use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // At most one row per user; a user with no row has every setting at its default.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.user_notification_settings (
                user_id UUID PRIMARY KEY
                    REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                suggested_actions_email_enabled BOOLEAN NOT NULL DEFAULT TRUE,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
            )",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.user_notification_settings OWNER TO refactor",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS refactor_platform.user_notification_settings")
            .await?;
        Ok(())
    }
}
