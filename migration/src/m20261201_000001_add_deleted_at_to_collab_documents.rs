use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Set when a document is deleted; its row stays, emptied, so a late save or reload
        // can't bring it back. Matches the collab server's startup bootstrap.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE refactor_platform.collab_documents
                 ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE refactor_platform.collab_documents DROP COLUMN IF EXISTS deleted_at",
            )
            .await?;
        Ok(())
    }
}
