//! A `bot.done` webhook against a real SQL engine: what it leaves on the bot's recording.

use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use entity::meeting_recording::{self, EndReason, MeetingRecordingStatus};
use events::EventPublisher;
use meeting_ai::traits::recording_bot;
use meeting_ai::types::recording::Status;
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use service::config::Config;

use crate::gateway::recall_ai::EVERYONE_LEFT_TIMEOUT;
use crate::test_utils::recording_bot::{report, ReportingBot};
use crate::test_utils::sqlite::read_back::meeting_recording;
use crate::test_utils::sqlite::{
    database, seed_coaching_session, seed_meeting_recording, within_time_limit,
};
use crate::webhook::{dispatch, Event};
use crate::Id;

/// A session whose recording, made an hour ago, is in a call with bot `bot-1`; returns it.
async fn recording_in_call(db: &DatabaseConnection) -> Id {
    let (session_id, _) = seed_coaching_session(db).await;
    seed_meeting_recording(
        db,
        session_id,
        MeetingRecordingStatus::WaitingRoom,
        Some("bot-1"),
        TimeDelta::hours(1),
    )
    .await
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

        let failed = meeting_recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(
            failed.error_message.as_deref(),
            Some("timeout_exceeded_waiting_room")
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_done_ends_the_recording_when_the_bot_left_not_when_the_webhook_arrived() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let id = recording_in_call(&db).await;
        let left = Utc::now() - TimeDelta::minutes(4);
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(Status::Completed, &[], None).left_call_at(left),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        assert_eq!(
            meeting_recording(&db, id)
                .await
                .ended_at
                .map(|t| t.timestamp()),
            Some(left.timestamp())
        );
    })
    .await;
}

#[tokio::test]
async fn a_failed_recordings_duration_runs_to_when_the_bot_left() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let id = recording_in_call(&db).await;
        let started = Utc::now() - TimeDelta::minutes(30);
        let mut in_call: meeting_recording::ActiveModel = meeting_recording(&db, id).await.into();
        in_call.started_at = Set(Some(started.into()));
        in_call
            .update(db.as_ref())
            .await
            .expect("started_at is set");
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(Status::Completed, &[], None).left_call_at(started + TimeDelta::minutes(26)),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        assert_eq!(
            meeting_recording(&db, id).await.duration_seconds,
            Some(26 * 60)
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
            meeting_recording(&db, id).await.status,
            MeetingRecordingStatus::Processing
        );
    })
    .await;
}

#[tokio::test]
async fn a_redelivered_bot_done_writes_nothing_to_a_processing_recording() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_meeting_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("bot-1"),
            TimeDelta::hours(1),
        )
        .await;
        let before = meeting_recording(&db, id).await;

        bot_done(&db, None).await;

        assert_eq!(
            meeting_recording(&db, id).await.updated_at,
            before.updated_at,
            "a redelivery must not hold off the stall sweep"
        );
    })
    .await;
}

#[tokio::test]
async fn a_redelivered_bot_done_still_settles_a_processing_recording() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_meeting_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("bot-1"),
            TimeDelta::zero(),
        )
        .await;
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(
                Status::Completed,
                &[],
                Some("timeout_exceeded_noone_joined"),
            ),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        assert_eq!(
            meeting_recording(&db, id).await.status,
            MeetingRecordingStatus::Failed
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_done_records_why_the_call_ended_when_no_webhook_said() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let id = recording_in_call(&db).await;
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(
                Status::Completed,
                &[],
                Some("timeout_exceeded_noone_joined"),
            ),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        assert_eq!(
            meeting_recording(&db, id).await.end_reason,
            Some(EndReason::NoOneJoined)
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_done_ends_a_call_everyone_left_when_the_last_participant_left() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let id = recording_in_call(&db).await;
        let left = Utc::now() - TimeDelta::minutes(4);
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(
                Status::Completed,
                &[],
                Some("timeout_exceeded_everyone_left"),
            )
            .left_call_at(left),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.end_reason, Some(EndReason::EveryoneLeft));
        assert_eq!(
            row.ended_at.map(|t| t.timestamp()),
            Some((left - EVERYONE_LEFT_TIMEOUT).timestamp())
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_still_processing_its_media_records_why_and_when_the_call_ended() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_meeting_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("bot-1"),
            TimeDelta::hours(1),
        )
        .await;
        let left = Utc::now() - TimeDelta::minutes(4);
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(Status::Processing, &[], Some("call_ended_by_host")).left_call_at(left),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.status, MeetingRecordingStatus::Processing);
        assert_eq!(row.end_reason, Some(EndReason::HostEnded));
        assert_eq!(row.ended_at.map(|t| t.timestamp()), Some(left.timestamp()));
    })
    .await;
}

#[tokio::test]
async fn a_bot_never_let_in_keeps_its_reason_when_its_recording_fails() {
    within_time_limit(async {
        let db = Arc::new(database().await);
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_meeting_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Pending,
            Some("bot-1"),
            TimeDelta::hours(1),
        )
        .await;
        crate::webhook::call_ended::handle(
            &db,
            &EventPublisher::new(),
            "bot-1",
            Some("timeout_exceeded_waiting_room"),
            Some(Utc::now()),
        )
        .await
        .expect("bot.call_ended is handled");
        let bot = ReportingBot::default().reports(
            "bot-1",
            report(
                Status::Completed,
                &[],
                Some("timeout_exceeded_waiting_room"),
            ),
        );

        bot_done(&db, Some(Arc::new(bot))).await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.status, MeetingRecordingStatus::Failed);
        assert_eq!(row.end_reason, Some(EndReason::NoOneJoined));
    })
    .await;
}
