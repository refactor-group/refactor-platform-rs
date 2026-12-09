use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // Per-(user, action) "reviewed up to" marker: at most one row per pair.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.action_reviews (
                user_id UUID NOT NULL
                    REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                action_id UUID NOT NULL
                    REFERENCES refactor_platform.actions(id) ON DELETE CASCADE,
                last_reviewed_at TIMESTAMPTZ NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                PRIMARY KEY (user_id, action_id)
            )",
        )
        .await?;
        // Cascading an action delete looks rows up by action.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS action_reviews_action_id_idx
                ON refactor_platform.action_reviews (action_id)",
        )
        .await?;
        db.execute_unprepared("ALTER TABLE refactor_platform.action_reviews OWNER TO refactor")
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS refactor_platform.action_reviews")
            .await?;
        Ok(())
    }
}
