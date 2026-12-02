use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // What accept created, beside its id; text so a new kind needs no enum change.
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.transcript_suggestions
             ADD COLUMN IF NOT EXISTS created_entity_type TEXT",
        )
        .await?;
        // Only actions could be created before this column.
        db.execute_unprepared(
            "UPDATE refactor_platform.transcript_suggestions
             SET created_entity_type = 'action'
             WHERE created_entity_id IS NOT NULL AND created_entity_type IS NULL",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.transcript_suggestions
             ADD CONSTRAINT transcript_suggestions_created_entity_type
                 CHECK (created_entity_type IN ('action', 'agreement')),
             ADD CONSTRAINT transcript_suggestions_created_entity_pair
                 CHECK ((created_entity_id IS NULL) = (created_entity_type IS NULL))",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.transcript_suggestions
             DROP COLUMN IF EXISTS created_entity_type",
        )
        .await?;
        Ok(())
    }
}
