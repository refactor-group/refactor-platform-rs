use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // One row per user, written once the user is first seen.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.user_activity (
                user_id UUID PRIMARY KEY
                    REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                last_login_at TIMESTAMPTZ NULL,
                last_active_at TIMESTAMPTZ NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
            )",
        )
        .await?;
        db.execute_unprepared("ALTER TABLE refactor_platform.user_activity OWNER TO refactor")
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS refactor_platform.user_activity")
            .await?;
        Ok(())
    }
}
