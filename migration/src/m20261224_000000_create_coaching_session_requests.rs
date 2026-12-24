use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // A participant's request for a new session in a relationship at a time they pick.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.coaching_session_requests (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                coaching_relationship_id UUID NOT NULL
                    REFERENCES refactor_platform.coaching_relationships(id) ON DELETE CASCADE,
                requester_id UUID NOT NULL
                    REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                requested_start TIMESTAMP NOT NULL,
                duration_minutes SMALLINT NOT NULL,
                note VARCHAR(500),
                status TEXT NOT NULL DEFAULT 'pending'
                    CONSTRAINT coaching_session_requests_status
                    CHECK (status IN ('pending', 'accepted', 'declined', 'withdrawn', 'lapsed')),
                coaching_session_id UUID
                    REFERENCES refactor_platform.coaching_sessions(id) ON DELETE SET NULL,
                answered_by_user_id UUID
                    REFERENCES refactor_platform.users(id) ON DELETE SET NULL,
                answered_at TIMESTAMPTZ,
                answer_note VARCHAR(500),
                requester_seen_at TIMESTAMPTZ,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
            )",
        )
        .await?;
        // At most one open request per relationship.
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS coaching_session_requests_one_pending
                ON refactor_platform.coaching_session_requests (coaching_relationship_id)
                WHERE status = 'pending'",
        )
        .await?;
        // Cascading a relationship delete and reading a relationship's requests look rows up by
        // relationship.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_requests_coaching_relationship_id_idx
                ON refactor_platform.coaching_session_requests (coaching_relationship_id)",
        )
        .await?;
        // Clearing a deleted session from the requests it settled looks rows up by session.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_requests_coaching_session_id_idx
                ON refactor_platform.coaching_session_requests (coaching_session_id)",
        )
        .await?;
        // Cascading a user delete looks rows up by requester.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_requests_requester_id_idx
                ON refactor_platform.coaching_session_requests (requester_id)",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.coaching_session_requests OWNER TO refactor",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS refactor_platform.coaching_session_requests")
            .await?;
        Ok(())
    }
}
