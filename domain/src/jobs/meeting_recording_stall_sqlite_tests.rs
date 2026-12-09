//! The stall sweep against a real SQL engine: which recordings it picks up, and what its
//! writes leave in the table when the provider says what became of each bot.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use entity::meeting_recording::MeetingRecordingStatus;
use events::{DomainEvent, EventHandler};
use meeting_ai::traits::{recording_bot, transcription as transcription_trait};
use meeting_ai::types::recording::{OutputStatus, Status};
use meeting_ai::types::transcription::{Config as TranscriptConfig, Transcription};
use sea_orm::DatabaseConnection;
use service::config::Config;
use tokio::sync::oneshot;

use super::*;
use crate::test_utils::jobs::job_context;
use crate::test_utils::recording_bot::{report, Report, ReportingBot};
use crate::test_utils::sqlite::read_back::meeting_recording;
use crate::test_utils::sqlite::{
    database, seed_coaching_session, seed_meeting_recording, within_time_limit,
};
use crate::Id;

/// Older than the default stall timeout.
const STALLED: TimeDelta = TimeDelta::hours(2);
/// Within the default stall timeout.
const FRESH: TimeDelta = TimeDelta::minutes(10);
/// Older than the provider keeps a bot's media.
const EXPIRED: TimeDelta = TimeDelta::days(8);

/// Keeps every published event.
#[derive(Default)]
struct Recorder(Mutex<Vec<DomainEvent>>);

#[async_trait]
impl EventHandler for Recorder {
    async fn handle(&self, event: &DomainEvent) {
        self.0.lock().expect("the lock is free").push(event.clone());
    }
}

impl Recorder {
    fn recording_updates(&self) -> usize {
        self.0
            .lock()
            .expect("the lock is free")
            .iter()
            .filter(|e| matches!(e, DomainEvent::MeetingRecordingUpdated { .. }))
            .count()
    }
}

/// Reports the provider recording id of the first transcription it is asked for.
struct TranscriptRequests(Mutex<Option<oneshot::Sender<String>>>);

#[async_trait]
impl transcription_trait::Provider for TranscriptRequests {
    async fn create_transcription(
        &self,
        config: TranscriptConfig,
    ) -> Result<Transcription, meeting_ai::Error> {
        if let Some(asked) = self.0.lock().expect("the lock is free").take() {
            let _ = asked.send(
                config
                    .provider_options
                    .get("recall_recording_id")
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        Err(meeting_ai::Error::Provider("not started in tests".into()))
    }

    async fn get_transcription(&self, _: &str) -> Result<Transcription, meeting_ai::Error> {
        Err(meeting_ai::Error::Provider("unused".into()))
    }

    async fn delete_transcription(&self, _: &str) -> Result<(), meeting_ai::Error> {
        Ok(())
    }

    fn provider_id(&self) -> &str {
        "transcript_requests"
    }
}

/// A database with one session holding a recording in `status` with bot `bot-1`, last
/// changed `age` ago; returns the recording.
async fn stalled_recording(
    status: MeetingRecordingStatus,
    age: TimeDelta,
) -> (DatabaseConnection, Id) {
    let db = database().await;
    let (session_id, _) = seed_coaching_session(&db).await;
    let id = seed_meeting_recording(&db, session_id, status, Some("bot-1"), age).await;
    (db, id)
}

/// Runs one tick of the sweep over `db` with `bot` and `transcripts`; returns the outcome
/// and the events it published.
async fn tick(
    db: &DatabaseConnection,
    bot: Arc<ReportingBot>,
    transcripts: Option<Arc<dyn transcription_trait::Provider>>,
) -> (Outcome, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let publisher = EventPublisher::new().with_handler(recorder.clone());
    let sweep = Sweep::new(
        &Config::from_args(["test"]),
        Some(bot as Arc<dyn recording_bot::Provider>),
        transcripts,
        publisher,
    )
    .expect("a bot provider is configured");
    let outcome = sweep
        .run(&job_context(db.clone()))
        .await
        .expect("the tick runs");
    (outcome, recorder)
}

#[tokio::test]
async fn a_stalled_recording_whose_bot_recorded_nothing_fails_with_the_reason() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::Processing, STALLED).await;
        let bot = Arc::new(ReportingBot::default().reports(
            "bot-1",
            report(
                Status::Completed,
                &[],
                Some("timeout_exceeded_waiting_room"),
            ),
        ));

        let (outcome, events) = tick(&db, bot, None).await;

        let failed = meeting_recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(
            failed.error_message.as_deref(),
            Some("timeout_exceeded_waiting_room")
        );
        assert_eq!(events.recording_updates(), 1);
        assert_eq!((outcome.processed, outcome.attempted), (1, 1));
    })
    .await;
}

#[tokio::test]
async fn a_failed_recording_ends_when_the_bot_left_the_call_not_when_the_sweep_ran() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::WaitingRoom, STALLED).await;
        let left = Utc::now() - TimeDelta::minutes(100);
        let bot = Arc::new(ReportingBot::default().reports(
            "bot-1",
            report(Status::Completed, &[], None).left_call_at(left),
        ));

        tick(&db, bot, None).await;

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
async fn a_recovered_recording_ends_when_the_bot_left_the_call_and_starts_the_transcript() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::Recording, STALLED).await;
        let left = Utc::now() - TimeDelta::minutes(100);
        let bot = Arc::new(ReportingBot::default().reports(
            "bot-1",
            report(Status::Completed, &[("rec-1", OutputStatus::Done)], None).left_call_at(left),
        ));
        let (asked, requested) = oneshot::channel();
        let transcripts = Arc::new(TranscriptRequests(Mutex::new(Some(asked))));

        tick(&db, bot, Some(transcripts)).await;

        let completed = meeting_recording(&db, id).await;
        assert_eq!(completed.status, MeetingRecordingStatus::Completed);
        assert_eq!(
            completed.ended_at.map(|t| t.timestamp()),
            Some(left.timestamp())
        );
        // The transcript is requested from a spawned task.
        assert_eq!(
            requested.await.expect("a transcript was requested"),
            "rec-1"
        );
    })
    .await;
}

#[tokio::test]
async fn a_recording_older_than_the_providers_retention_fails_instead_of_transcribing() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::Processing, EXPIRED).await;
        let bot = Arc::new(ReportingBot::default().reports(
            "bot-1",
            report(Status::Completed, &[("rec-1", OutputStatus::Done)], None),
        ));
        let (asked, mut requested) = oneshot::channel();
        let transcripts = Arc::new(TranscriptRequests(Mutex::new(Some(asked))));

        tick(&db, bot, Some(transcripts)).await;

        let failed = meeting_recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(failed.error_message.as_deref(), Some("recording_expired"));
        assert!(requested.try_recv().is_err(), "no transcript was requested");
    })
    .await;
}

#[tokio::test]
async fn a_bot_the_provider_no_longer_knows_past_its_retention_fails_its_recording() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::Joining, EXPIRED).await;
        let bot = Arc::new(ReportingBot::default().reports("bot-1", Report::Gone));

        tick(&db, bot, None).await;

        let failed = meeting_recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(failed.error_message.as_deref(), Some("bot_not_found"));
    })
    .await;
}

#[tokio::test]
async fn a_bot_the_provider_does_not_know_within_its_retention_is_left_alone() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::Processing, STALLED).await;
        let bot = Arc::new(ReportingBot::default().reports("bot-1", Report::Gone));

        let (outcome, _) = tick(&db, bot, None).await;

        assert_eq!(
            meeting_recording(&db, id).await.status,
            MeetingRecordingStatus::Processing
        );
        assert_eq!((outcome.processed, outcome.attempted), (0, 1));
    })
    .await;
}

#[tokio::test]
async fn a_bot_still_in_the_call_leaves_its_recording_alone() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::Recording, STALLED).await;
        let bot = Arc::new(
            ReportingBot::default().reports("bot-1", report(Status::Recording, &[], None)),
        );

        let (outcome, events) = tick(&db, bot, None).await;

        assert_eq!(
            meeting_recording(&db, id).await.status,
            MeetingRecordingStatus::Recording
        );
        assert_eq!(events.recording_updates(), 0);
        assert_eq!((outcome.processed, outcome.attempted), (1, 1));
    })
    .await;
}

#[tokio::test]
async fn an_unreachable_provider_leaves_the_recording_alone() {
    within_time_limit(async {
        let (db, id) = stalled_recording(MeetingRecordingStatus::Processing, STALLED).await;
        let bot = Arc::new(ReportingBot::default().reports("bot-1", Report::Unreachable));

        let (outcome, _) = tick(&db, bot, None).await;

        assert_eq!(
            meeting_recording(&db, id).await.status,
            MeetingRecordingStatus::Processing
        );
        assert_eq!((outcome.processed, outcome.attempted), (0, 1));
    })
    .await;
}

#[tokio::test]
async fn a_recording_left_alone_waits_a_full_timeout_before_its_next_check() {
    within_time_limit(async {
        let (db, _) = stalled_recording(MeetingRecordingStatus::Recording, STALLED).await;
        let bot = Arc::new(
            ReportingBot::default().reports("bot-1", report(Status::Recording, &[], None)),
        );

        tick(&db, bot.clone(), None).await;
        tick(&db, bot.clone(), None).await;

        assert_eq!(bot.lookups(), 1, "the second tick found nothing due");
    })
    .await;
}

#[tokio::test]
async fn only_recordings_with_a_bot_unchanged_past_the_timeout_and_not_ended_are_checked() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        seed_meeting_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("fresh"),
            FRESH,
        )
        .await;
        seed_meeting_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Pending,
            None,
            STALLED,
        )
        .await;
        for (status, bot_id) in [
            (MeetingRecordingStatus::Completed, "completed"),
            (MeetingRecordingStatus::Failed, "failed"),
            (MeetingRecordingStatus::Cancelled, "cancelled"),
        ] {
            seed_meeting_recording(&db, session_id, status, Some(bot_id), STALLED).await;
        }
        let bot = Arc::new(ReportingBot::default());

        let (outcome, _) = tick(&db, bot.clone(), None).await;

        assert_eq!(bot.lookups(), 0, "no recording was due for a check");
        assert_eq!((outcome.processed, outcome.attempted), (0, 0));
    })
    .await;
}

#[tokio::test]
async fn a_recording_that_ended_meanwhile_is_not_failed() {
    within_time_limit(async {
        for status in [
            MeetingRecordingStatus::Completed,
            MeetingRecordingStatus::Cancelled,
        ] {
            let (db, id) = stalled_recording(status.clone(), STALLED).await;

            let failed = entity_api::meeting_recording::fail_unless_ended(
                &db,
                id,
                Some("late".to_string()),
                None,
            )
            .await
            .expect("the update runs");

            assert!(failed.is_none(), "{status:?} is kept");
            assert_eq!(meeting_recording(&db, id).await.status, status);
        }
    })
    .await;
}
