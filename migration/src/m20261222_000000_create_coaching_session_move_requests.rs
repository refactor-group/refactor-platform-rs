use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // How many hours before a session with this coach a coachee may still ask to move it.
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.users
             ADD COLUMN IF NOT EXISTS reschedule_notice_hours SMALLINT NOT NULL DEFAULT 24",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.users
             DROP CONSTRAINT IF EXISTS users_reschedule_notice_hours,
             ADD CONSTRAINT users_reschedule_notice_hours
                 CHECK (reschedule_notice_hours BETWEEN 0 AND 720)",
        )
        .await?;

        // Session starts are stored on the minute.
        db.execute_unprepared(
            "UPDATE refactor_platform.coaching_sessions
             SET date = date_trunc('minute', date)
             WHERE date <> date_trunc('minute', date)",
        )
        .await?;

        // A participant's request for a session to start at a new time.
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS refactor_platform.coaching_session_move_requests (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                coaching_session_id UUID NOT NULL
                    REFERENCES refactor_platform.coaching_sessions(id) ON DELETE CASCADE,
                requester_id UUID NOT NULL
                    REFERENCES refactor_platform.users(id) ON DELETE CASCADE,
                requested_start TIMESTAMP NOT NULL,
                session_start_at_request TIMESTAMP NOT NULL,
                note VARCHAR(500),
                status TEXT NOT NULL DEFAULT 'pending'
                    CONSTRAINT coaching_session_move_requests_status
                    CHECK (status IN ('pending', 'accepted', 'declined', 'withdrawn', 'lapsed')),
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
        // At most one open request per session.
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS coaching_session_move_requests_one_pending
                ON refactor_platform.coaching_session_move_requests (coaching_session_id)
                WHERE status = 'pending'",
        )
        .await?;
        // Cascading a session delete and reading a session's requests look rows up by session.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_move_requests_coaching_session_id_idx
                ON refactor_platform.coaching_session_move_requests (coaching_session_id)",
        )
        .await?;
        // Cascading a user delete looks rows up by requester.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS coaching_session_move_requests_requester_id_idx
                ON refactor_platform.coaching_session_move_requests (requester_id)",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.coaching_session_move_requests OWNER TO refactor",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        // Session starts stay on the minute: the seconds `up` dropped are gone, and no code needs them.
        db.execute_unprepared(
            "DROP TABLE IF EXISTS refactor_platform.coaching_session_move_requests",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE refactor_platform.users
             DROP COLUMN IF EXISTS reschedule_notice_hours",
        )
        .await?;
        Ok(())
    }
}
