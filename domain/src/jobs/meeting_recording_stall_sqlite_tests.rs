//! The stall sweep against a real SQL engine: which recordings it picks up, and what its
//! writes leave in the table when the provider says what became of each bot.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use entity::meeting_recording::{self, MeetingRecordingStatus, Model};
use events::{DomainEvent, EventHandler};
use meeting_ai::traits::{recording_bot, transcription as transcription_trait};
use meeting_ai::types::recording::{OutputStatus, Status};
use meeting_ai::types::transcription::{Config as TranscriptConfig, Transcription};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use service::config::Config;
use tokio::sync::oneshot;

use super::*;
use crate::test_utils::jobs::job_context;
use crate::test_utils::recording_bot::{report, Report, ReportingBot};
use crate::test_utils::sqlite::{database, seed_coaching_session, within_time_limit};
use crate::Id;

/// Older than the default stall timeout.
const STALLED: TimeDelta = TimeDelta::hours(2);
/// Within the default stall timeout.
const FRESH: TimeDelta = TimeDelta::minutes(10);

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

/// Inserts a recording of `session_id` in `status` with `bot_id`, last changed `age` ago.
async fn seed_recording(
    db: &DatabaseConnection,
    session_id: Id,
    status: MeetingRecordingStatus,
    bot_id: Option<&str>,
    age: TimeDelta,
) -> Id {
    let changed = Utc::now() - age;
    meeting_recording::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session_id),
        bot_id: Set(bot_id.map(str::to_owned)),
        status: Set(status),
        video_url: Set(None),
        audio_url: Set(None),
        duration_seconds: Set(None),
        started_at: Set(None),
        ended_at: Set(None),
        error_message: Set(None),
        created_at: Set(changed.into()),
        updated_at: Set(changed.into()),
    }
    .insert(db)
    .await
    .expect("the recording is seeded")
    .id
}

async fn recording(db: &DatabaseConnection, id: Id) -> Model {
    meeting_recording::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the recording reads")
        .expect("the recording exists")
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
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("bot-1"),
            STALLED,
        )
        .await;
        let bot = Arc::new(ReportingBot::default().reports(
            "bot-1",
            report(
                Status::Completed,
                &[],
                Some("timeout_exceeded_waiting_room"),
            ),
        ));

        let (outcome, events) = tick(&db, bot, None).await;

        let failed = recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(
            failed.error_message.as_deref(),
            Some("timeout_exceeded_waiting_room")
        );
        assert!(failed.ended_at.is_some(), "a failed recording has ended");
        assert_eq!(events.recording_updates(), 1);
        assert_eq!((outcome.processed, outcome.attempted), (1, 1));
    })
    .await;
}

#[tokio::test]
async fn failing_keeps_the_time_the_bot_already_left() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("bot-1"),
            STALLED,
        )
        .await;
        let left = Utc::now() - TimeDelta::hours(3);
        let mut seeded: meeting_recording::ActiveModel = recording(&db, id).await.into();
        seeded.ended_at = Set(Some(left.into()));
        seeded.update(&db).await.expect("ended_at is set");
        let bot = Arc::new(
            ReportingBot::default().reports("bot-1", report(Status::Completed, &[], None)),
        );

        tick(&db, bot, None).await;

        let failed = recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(
            failed.ended_at.map(|t| t.timestamp()),
            Some(left.timestamp())
        );
    })
    .await;
}

#[tokio::test]
async fn a_bot_the_provider_no_longer_knows_fails_its_recording() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Joining,
            Some("bot-1"),
            STALLED,
        )
        .await;
        let bot = Arc::new(ReportingBot::default().reports("bot-1", Report::Gone));

        tick(&db, bot, None).await;

        let failed = recording(&db, id).await;
        assert_eq!(failed.status, MeetingRecordingStatus::Failed);
        assert_eq!(failed.error_message.as_deref(), Some("bot_not_found"));
    })
    .await;
}

#[tokio::test]
async fn a_bot_still_in_the_call_leaves_its_recording_alone() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Recording,
            Some("bot-1"),
            STALLED,
        )
        .await;
        let bot = Arc::new(
            ReportingBot::default().reports("bot-1", report(Status::Recording, &[], None)),
        );

        let (outcome, events) = tick(&db, bot, None).await;

        assert_eq!(
            recording(&db, id).await.status,
            MeetingRecordingStatus::Recording
        );
        assert_eq!(events.recording_updates(), 0);
        assert_eq!((outcome.processed, outcome.attempted), (1, 1));
    })
    .await;
}

#[tokio::test]
async fn an_unreachable_provider_leaves_the_recording_for_the_next_tick() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("bot-1"),
            STALLED,
        )
        .await;
        let bot = Arc::new(ReportingBot::default().reports("bot-1", Report::Unreachable));

        let (outcome, _) = tick(&db, bot, None).await;

        assert_eq!(
            recording(&db, id).await.status,
            MeetingRecordingStatus::Processing
        );
        assert_eq!((outcome.processed, outcome.attempted), (0, 1));
    })
    .await;
}

#[tokio::test]
async fn a_bot_that_recorded_completes_its_recording_and_starts_the_transcript() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        let id = seed_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("bot-1"),
            STALLED,
        )
        .await;
        let bot = Arc::new(ReportingBot::default().reports(
            "bot-1",
            report(Status::Completed, &[("rec-1", OutputStatus::Done)], None),
        ));

        let (asked, requested) = oneshot::channel();
        let transcripts = Arc::new(TranscriptRequests(Mutex::new(Some(asked))));

        tick(&db, bot, Some(transcripts)).await;

        assert_eq!(
            recording(&db, id).await.status,
            MeetingRecordingStatus::Completed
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
async fn only_recordings_with_a_bot_unchanged_past_the_timeout_and_not_ended_are_checked() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        seed_recording(
            &db,
            session_id,
            MeetingRecordingStatus::Processing,
            Some("fresh"),
            FRESH,
        )
        .await;
        seed_recording(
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
            seed_recording(&db, session_id, status, Some(bot_id), STALLED).await;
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
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;
        for status in [
            MeetingRecordingStatus::Completed,
            MeetingRecordingStatus::Cancelled,
        ] {
            let id = seed_recording(&db, session_id, status.clone(), Some("bot-1"), STALLED).await;

            let failed =
                entity_api::meeting_recording::fail_unless_ended(&db, id, "late".to_string())
                    .await
                    .expect("the update runs");

            assert!(failed.is_none(), "{status:?} is kept");
            assert_eq!(recording(&db, id).await.status, status);
        }
    })
    .await;
}
