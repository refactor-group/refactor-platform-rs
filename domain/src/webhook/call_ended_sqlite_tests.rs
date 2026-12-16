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
use crate::Id;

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

/// A recording of bot `bot-1` in `status`; returns it.
async fn recording(db: &DatabaseConnection, status: MeetingRecordingStatus) -> Id {
    let (session_id, _) = seed_coaching_session(db).await;
    seed_meeting_recording(db, session_id, status, Some("bot-1"), TimeDelta::zero()).await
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
        call_ended(
            &db,
            &publisher,
            "timeout_exceeded_everyone_left",
            Utc::now(),
        )
        .await;

        let row = meeting_recording(&db, id).await;
        assert_eq!(row.end_reason, Some(EndReason::HostEnded));
        assert_eq!(row.ended_at, first.ended_at);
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
        assert!(row.ended_at.is_some());
    })
    .await;
}
