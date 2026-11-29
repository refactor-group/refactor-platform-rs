use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // A deadline is naive UTC like `not_before`; every finished row has already dropped
        // its body, so the CHECK can require a body exactly while pending.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE refactor_platform.email_outbox
                    ADD COLUMN deadline TIMESTAMP NULL,
                    DROP CONSTRAINT email_outbox_pending_has_request,
                    ADD CONSTRAINT email_outbox_request_only_while_pending
                        CHECK ((state = 'pending') = (request IS NOT NULL))",
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE refactor_platform.email_outbox
                    DROP CONSTRAINT email_outbox_request_only_while_pending,
                    ADD CONSTRAINT email_outbox_pending_has_request
                        CHECK (state <> 'pending' OR request IS NOT NULL),
                    DROP COLUMN deadline",
            )
            .await?;

        Ok(())
    }
}
