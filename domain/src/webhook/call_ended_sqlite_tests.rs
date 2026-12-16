//! A `bot.call_ended` webhook against a real SQL engine: what it leaves on the bot's recording
//! and whom it tells.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use events::{DomainEvent, EventHandler, EventPublisher};
use sea_orm::DatabaseConnection;

use super::handle;
use crate::gateway::recall_ai::EVERYONE_LEFT_TIMEOUT;
use crate::meeting_recording::{EndReason, MeetingRecordingStatus};
use crate::test_utils::sqlite::read_back::meeting_recording;
use crate::test_utils::sqlite::{
    database, seed_coaching_session, seed_meeting_recording, within_time_limit,
};
use crate::webhook::bot_status;
use crate::Id;
use entity_api::meeting_recording as recording_api;

/// Counts the events it is handed.
#[derive(Default)]
struct Recorder(Mutex<Vec<DomainEvent>>);

#[async_trait]
impl EventHandler for Recorder {
    async fn handle(&self, event: &DomainEvent) {
        self.0.lock().expect("the lock is free").push(event.clone());
    }
}

impl Recorder {
    fn count(&self) -> usize {
        self.0.lock().expect("the lock is free").len()
    }
}

/// A recording of bot `bot-1` in `status`, made an hour ago; returns it.
async fn recording(db: &DatabaseConnection, status: MeetingRecordingStatus) -> Id {
    let (session_id, _) = seed_coaching_session(db).await;
    seed_meeting_recording(db, session_id, status, Some("bot-1"), TimeDelta::hours(1)).await
}

/// Delivers `bot.call_ended` for `bot-1`, which left at `left_at` for `sub_code`.
async fn call_ended(
    db: &DatabaseConnection,
    publisher: &EventPublisher,
    sub_code: &str,
    left_at: DateTime<Utc>,
) {
    handle(db, publisher, "bot-1", Some(sub_code), Some(left_at))
        .await
        .expect("the webhook is handled");
}

#[tokio::test]
async fn a_call_everyone_left_ends_when_the_last_participant_left() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;
        let recorder = Arc::new(Recorder::default());
        let publisher = EventPublisher::new().with_handler(recorder.clone());
        let left_at = Utc::now() - TimeDelta::minutes(1);

        call_ended(&db, &publisher, "timeout_exceeded_everyone_left", left_at).await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.status, MeetingRecordingStatus::Processing);
        assert_eq!(row.end_reason, Some(EndReason::EveryoneLeft));
        assert_eq!(
            row.ended_at.map(|t| t.timestamp()),
            Some((left_at - EVERYONE_LEFT_TIMEOUT).timestamp())
        );
        assert_eq!(recorder.count(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_call_the_host_ended_ends_when_the_bot_left() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;
        let left_at = Utc::now() - TimeDelta::minutes(1);

        call_ended(&db, &EventPublisher::new(), "call_ended_by_host", left_at).await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.end_reason, Some(EndReason::HostEnded));
        assert_eq!(
            row.ended_at.map(|t| t.timestamp()),
            Some(left_at.timestamp())
        );
    })
    .await;
}

#[tokio::test]
async fn a_late_call_ended_still_records_why_a_completed_recording_ended() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Completed).await;

        call_ended(
            &db,
            &EventPublisher::new(),
            "bot_kicked_from_call",
            Utc::now(),
        )
        .await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.status, MeetingRecordingStatus::Completed);
        assert_eq!(row.ended_at, None, "an ended recording keeps its end time");
        assert_eq!(row.end_reason, Some(EndReason::RemovedByHost));
    })
    .await;
}

#[tokio::test]
async fn a_redelivered_call_ended_writes_and_tells_once() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;
        let recorder = Arc::new(Recorder::default());
        let publisher = EventPublisher::new().with_handler(recorder.clone());
        let left_at = Utc::now() - TimeDelta::minutes(1);

        call_ended(&db, &publisher, "call_ended_by_host", left_at).await;
        let first = meeting_recording(&db, id).await;
        call_ended(&db, &publisher, "call_ended_by_host", left_at).await;

        assert_eq!(meeting_recording(&db, id).await, first);
        assert_eq!(recorder.count(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_call_ended_with_no_details_still_ends_the_recording() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;

        handle(&db, &EventPublisher::new(), "bot-1", None, None)
            .await
            .expect("the webhook is handled");

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.status, MeetingRecordingStatus::Processing);
        assert_eq!(row.end_reason, Some(EndReason::Other));
        let ended_at = row.ended_at.expect("it ended").to_utc();
        assert!(Utc::now() - ended_at < TimeDelta::minutes(1), "{ended_at}");
    })
    .await;
}

#[tokio::test]
async fn a_call_end_after_bot_done_replaces_our_clock_with_the_providers_time() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;
        bot_status::handle(
            &db,
            &EventPublisher::new(),
            "bot-1",
            MeetingRecordingStatus::Processing,
        )
        .await
        .expect("bot.done is handled");
        let left_at = Utc::now() - TimeDelta::minutes(1);

        call_ended(
            &db,
            &EventPublisher::new(),
            "timeout_exceeded_everyone_left",
            left_at,
        )
        .await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.end_reason, Some(EndReason::EveryoneLeft));
        assert_eq!(
            row.ended_at.map(|t| t.timestamp()),
            Some((left_at - EVERYONE_LEFT_TIMEOUT).timestamp())
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_done_after_the_call_end_keeps_the_providers_time() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;
        let left_at = Utc::now() - TimeDelta::minutes(1);
        call_ended(&db, &EventPublisher::new(), "call_ended_by_host", left_at).await;

        bot_status::handle(
            &db,
            &EventPublisher::new(),
            "bot-1",
            MeetingRecordingStatus::Processing,
        )
        .await
        .expect("bot.done is handled");

        assert_eq!(
            meeting_recording(&db, id)
                .await
                .ended_at
                .map(|t| t.timestamp()),
            Some(left_at.timestamp())
        );
    })
    .await;
}

#[tokio::test]
async fn a_host_ending_the_meet_for_everyone_is_host_ended_not_stopped() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;

        call_ended(
            &db,
            &EventPublisher::new(),
            "bot_received_leave_call",
            Utc::now(),
        )
        .await;

        assert_eq!(
            meeting_recording(&db, id).await.end_reason,
            Some(EndReason::HostEnded)
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_recalled_from_a_failed_recording_leaves_no_reason() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Failed).await;

        call_ended(
            &db,
            &EventPublisher::new(),
            "bot_received_leave_call",
            Utc::now(),
        )
        .await;

        assert_eq!(meeting_recording(&db, id).await.end_reason, None);
    })
    .await;
}

#[tokio::test]
async fn a_call_only_bots_remained_in_ends_when_the_bot_left() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;
        let left_at = Utc::now() - TimeDelta::minutes(1);

        call_ended(
            &db,
            &EventPublisher::new(),
            "timeout_exceeded_only_bots_detected_using_participant_events",
            left_at,
        )
        .await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.end_reason, Some(EndReason::EveryoneLeft));
        assert_eq!(
            row.ended_at.map(|t| t.timestamp()),
            Some(left_at.timestamp())
        );
    })
    .await;
}

#[tokio::test]
async fn a_stop_after_the_call_ended_keeps_why_it_ended() {
    within_time_limit(async {
        let db = database().await;
        let id = recording(&db, MeetingRecordingStatus::Recording).await;
        call_ended(
            &db,
            &EventPublisher::new(),
            "call_ended_by_host",
            Utc::now(),
        )
        .await;

        let cancelled = recording_api::cancel(&db, id)
            .await
            .expect("the cancel answers")
            .expect("a processing recording is cancelled");

        assert_eq!(cancelled.status, MeetingRecordingStatus::Cancelled);
        assert_eq!(cancelled.end_reason, Some(EndReason::HostEnded));
    })
    .await;
}
