//! A `bot.done` webhook against a real SQL engine: what it leaves on the bot's recording.

use std::sync::Arc;

use chrono::Utc;
use entity::meeting_recording::{self, MeetingRecordingStatus};
use events::EventPublisher;
use meeting_ai::traits::recording_bot;
use meeting_ai::types::recording::Status;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use service::config::Config;

use crate::test_utils::recording_bot::{report, ReportingBot};
use crate::test_utils::sqlite::{database, seed_coaching_session, within_time_limit};
use crate::webhook::{dispatch, Event};
use crate::Id;

/// A session whose recording is in a call with bot `bot-1`; returns the recording.
async fn recording_in_call(db: &DatabaseConnection) -> Id {
    let (session_id, _) = seed_coaching_session(db).await;
    let now = Utc::now();
    meeting_recording::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session_id),
        bot_id: Set(Some("bot-1".to_string())),
        status: Set(MeetingRecordingStatus::WaitingRoom),
        video_url: Set(None),
        audio_url: Set(None),
        duration_seconds: Set(None),
        started_at: Set(None),
        ended_at: Set(None),
        error_message: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the recording is seeded")
    .id
}

/// Delivers `bot.done` for `bot-1`.
async fn bot_done(db: &Arc<DatabaseConnection>, bot: Option<Arc<ReportingBot>>) {
    dispatch(
        db,
        None,
        bot.map(|bot| bot as Arc<dyn recording_bot::Provider>),
        &Config::from_args(["test"]),
        &EventPublisher::new(),
        Event::BotStatus {
            bot_id: "bot-1".to_string(),
            status: MeetingRecordingStatus::Processing,
        },
    )
    .await
    .expect("the webhook is handled");
}

async fn recording(db: &DatabaseConnection, id: Id) -> meeting_recording::Model {
    meeting_recording::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the recording reads")
        .expect("the recording exists")
}

#[tokio::test]
async fn a_bot_done_without_recording_fails_the_recording_with_the_reason() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let id = recording_in_call(&db).await;
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(
                Status::Completed,
                &[],
                Some("timeout_exceeded_waiting_room"),
            ),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        let failed = recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(
            failed.error_message.as_deref(),
            Some("timeout_exceeded_waiting_room")
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_done_with_no_provider_to_ask_leaves_the_recording_processing() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let id = recording_in_call(&db).await;

        bot_done(&db, None).await;

        assert_eq!(
            recording(&db, id).await.status,
            MeetingRecordingStatus::Processing
        );
    })
    .await;
}
