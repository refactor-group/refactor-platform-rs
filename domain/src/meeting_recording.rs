//! Business logic for meeting recording lifecycle management.

pub use entity_api::meeting_recording::{
    claim_stalled, fail_completed, fail_unless_ended, find_by_bot_id, find_by_id,
    find_latest_by_coaching_session, record_call_end, try_claim_completed, update_status,
    EndReason, MeetingRecordingStatus, Model, RecordingArtifacts,
};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use entity::{coaching_relationships, coaching_sessions, Id};
use entity_api::meeting_recording as recording_api;
use entity_api::organization;
use events::{DomainEvent, EventPublisher};
use log::*;
use meeting_ai::traits::{recording_bot, transcription as transcription_trait};
use meeting_ai::types::recording as recording_types;
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::DatabaseConnection;

use crate::error::{reason, DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::gateway::recall_ai;
use crate::organization::ensure_not_archived;

/// How long a claim may wait for its bot id before it is taken as abandoned.
const ABANDONED_CLAIM_AFTER: TimeDelta = TimeDelta::minutes(2);

/// Longest a provider lookup may take; a slower one leaves the recording for the next try.
const PROVIDER_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Stored on a recording whose bot the provider no longer knows.
const BOT_NOT_FOUND: &str = "bot_not_found";

/// Stored on a recording whose bot left without recording and gave no reason.
const NOTHING_RECORDED: &str = "nothing_recorded";

/// Stored on a recording whose bot recorded, but whose every recording failed or expired.
const RECORDING_FAILED: &str = "recording_failed";

/// Stored on a recording too old to transcribe, or whose media the provider has deleted.
const RECORDING_EXPIRED: &str = "recording_expired";

/// How long the provider keeps a bot's media. A recording older than this is never
/// transcribed late, and a bot the provider no longer knows past it has nothing left to
/// recover; one it no longer knows sooner may be a misconfigured region, not gone.
const PROVIDER_RETENTION: TimeDelta =
    TimeDelta::hours(crate::gateway::recall_ai::RETENTION_HOURS as i64);

/// Claims the session for one recording, then sends the recording bot to the session's stored
/// meeting link. A session with no link is refused with reason `no_meeting_link`, and one whose
/// link is not https with a validation error, before anything is written or sent.
///
/// The claim is committed before the bot is sent, so of two concurrent starts exactly one
/// sends a bot; the other gets a 409 with reason `recording_already_active`. A failed send
/// marks the claim `Failed`, so the session can be retried, and tells the participants. A
/// session in an archived organization is refused with `OrganizationArchived` before anything
/// is written or sent. `relationship` is the session's coaching relationship.
///
/// Everything after the claim runs in its own task, so a dropped request cannot leave a sent
/// bot without its id stored.
pub async fn start(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    provider: Option<Arc<dyn recording_bot::Provider>>,
    session: &coaching_sessions::Model,
    relationship: &coaching_relationships::Model,
) -> Result<Model, Error> {
    let session_id = session.id;
    let meeting_url = session.meeting_url.as_deref().ok_or_else(|| {
        Error::invalid_because(reason::NO_MEETING_LINK, "This session has no meeting link.")
    })?;
    entity_api::coaching_session::validate_meeting_url(Some(meeting_url))?;
    let provider = provider.ok_or_else(|| {
        warn!("Recording bot provider not configured");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
        }
    })?;

    ensure_not_archived(&organization::find_by_id(db, relationship.organization_id).await?)?;

    let abandoned_before = chrono::Utc::now() - ABANDONED_CLAIM_AFTER;
    recording_api::fail_abandoned_claims(db, session_id, abandoned_before.into()).await?;

    let claimed = recording_api::claim(db, session_id).await;
    let claim = crate::coaching_session::unless_cancelled(db, session_id, claimed)
        .await?
        .ok_or_else(|| {
            Error::conflict_because(
                reason::RECORDING_ALREADY_ACTIVE,
                "This session already has an active recording.",
                serde_json::json!({}),
            )
        })?;

    let (db, event_publisher, meeting_url) =
        (db.clone(), event_publisher.clone(), meeting_url.to_string());
    tokio::spawn(async move {
        dispatch(&db, &event_publisher, provider.as_ref(), claim, meeting_url).await
    })
    .await
    .map_err(|e| {
        warn!("Recording dispatch task for session {session_id} failed: {e}");
        Error {
            source: Some(Box::new(e)),
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "recording dispatch task failed".to_string(),
            )),
        }
    })?
}

/// Sends the bot for `claim` and stores its id, or recalls it when the claim ended meanwhile.
async fn dispatch(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    provider: &dyn recording_bot::Provider,
    claim: Model,
    meeting_url: String,
) -> Result<Model, Error> {
    let session_id = claim.coaching_session_id;
    let config = recording_types::Config {
        meeting_url,
        bot_name: "Refactor Coach".to_string(),
        webhook_url: None,
        record_video: false,
        record_audio: true,
        enable_realtime_transcription: false,
        provider_options: HashMap::from([(
            "coaching_session_id".to_string(),
            session_id.to_string(),
        )]),
    };

    let bot_info = match provider.create_bot(config).await {
        Ok(bot_info) => bot_info,
        Err(e) => {
            release_claim(db, claim.id, e.to_string()).await;
            publish_updated(db, event_publisher, session_id).await;
            return Err(Error::from(e));
        }
    };

    info!(
        "Recording bot {} created for session {}",
        bot_info.id, session_id
    );

    match recording_api::set_bot_id(db, claim.id, &bot_info.id).await {
        Ok(Some(recording)) => {
            publish_updated(db, event_publisher, session_id).await;
            Ok(recording)
        }
        Ok(None) => {
            // A stop or sweep ended the claim during dispatch; recall the bot, then keep its id.
            stop_bot(provider, &bot_info.id).await;
            Ok(recording_api::record_bot_id(db, claim.id, &bot_info.id)
                .await
                .unwrap_or_else(|e| {
                    warn!(
                        "Could not record recalled bot {} on recording {}: {e:?}",
                        bot_info.id, claim.id
                    );
                    Model {
                        bot_id: Some(bot_info.id.clone()),
                        ..claim
                    }
                }))
        }
        Err(e) => {
            stop_bot(provider, &bot_info.id).await;
            release_claim(db, claim.id, e.to_string()).await;
            publish_updated(db, event_publisher, session_id).await;
            Err(e.into())
        }
    }
}

/// Marks a claim whose bot could not be sent `Failed`, freeing the session for a retry. A
/// claim that already ended, say by a stop, keeps its status.
async fn release_claim(db: &DatabaseConnection, id: Id, error_message: String) {
    if let Err(e) = recording_api::fail_pending_claim(db, id, error_message).await {
        warn!("Could not release recording claim {id} after a failed dispatch: {e:?}");
    }
}

/// Asks the provider to remove a bot. Best-effort: a bot that already left answers an error.
async fn stop_bot(provider: &dyn recording_bot::Provider, bot_id: &str) {
    if let Err(e) = provider.stop_bot(bot_id).await {
        warn!("stop_bot failed for bot {bot_id}; it may have already left: {e}");
    }
}

/// Tells the session's participants its recording changed.
pub(crate) async fn publish_updated(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    coaching_session_id: Id,
) {
    match crate::coaching_session::find_participant_ids(db, coaching_session_id).await {
        Ok(user_ids) => {
            event_publisher
                .publish(DomainEvent::MeetingRecordingUpdated {
                    coaching_session_id,
                    notify_user_ids: user_ids,
                })
                .await;
        }
        Err(e) => warn!(
            "meeting recording: could not resolve participants for session {}: {:?}",
            coaching_session_id, e
        ),
    }
}

/// Stops the active recording bot for a coaching session.
///
/// Marks the session's latest recording `Cancelled`, then calls `stop_bot` on the provider
/// when the cancelled recording has a bot, and tells the session's participants. A recording
/// that already ended is returned unchanged, with no provider call and no event.
pub async fn stop(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    provider: Option<&dyn recording_bot::Provider>,
    session_id: Id,
) -> Result<Model, Error> {
    let recording = recording_api::find_latest_by_coaching_session(db, session_id)
        .await?
        .ok_or_else(|| Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                EntityErrorKind::NotFound,
            )),
        })?;

    if recording_api::TERMINAL_RECORDING_STATUSES.contains(&recording.status) {
        return Ok(recording);
    }

    let provider = provider.ok_or_else(|| {
        warn!("Recording bot provider not configured");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
        }
    })?;

    let Some(stopped) = recording_api::cancel(db, recording.id).await? else {
        // It ended after the read above.
        return Ok(recording_api::find_by_id(db, recording.id)
            .await?
            .unwrap_or(recording));
    };

    // A claim still being dispatched has no bot yet; `start` recalls it once the id arrives.
    if let Some(bot_id) = &stopped.bot_id {
        stop_bot(provider, bot_id).await;
        info!("Removed bot {bot_id} from call for session {session_id}");
    }

    publish_updated(db, event_publisher, session_id).await;
    Ok(stopped)
}

/// What the provider says became of a recording's bot.
#[derive(Debug, PartialEq)]
enum Verdict {
    /// The bot is still in the call, or its recording is still being processed.
    Running,
    /// The bot finished a recording, ready to transcribe, with this provider id.
    Recorded(String),
    /// The bot left without a usable recording, for this reason.
    NothingRecorded(String),
}

impl Verdict {
    fn of(info: &recording_types::Info) -> Self {
        let bot_finished = matches!(
            info.status,
            recording_types::Status::Completed | recording_types::Status::Failed
        );
        let done = info
            .outputs
            .iter()
            .rev()
            .find(|o| o.status == recording_types::OutputStatus::Done);
        let processing = info
            .outputs
            .iter()
            .any(|o| o.status == recording_types::OutputStatus::InProgress);
        // Recall drops a recording from the bot once its media expires.
        let recorded = info
            .status_history
            .iter()
            .any(|c| c.status == recording_types::Status::Recording);

        match (bot_finished, done) {
            (false, _) => Self::Running,
            (true, Some(output)) => Self::Recorded(output.id.clone()),
            (true, None) if processing => Self::Running,
            (true, None) if !info.outputs.is_empty() => {
                Self::NothingRecorded(RECORDING_FAILED.to_string())
            }
            (true, None) if recorded => Self::NothingRecorded(RECORDING_EXPIRED.to_string()),
            (true, None) => Self::NothingRecorded(
                info.end_reason
                    .clone()
                    .or_else(|| info.error_message.clone())
                    .unwrap_or_else(|| NOTHING_RECORDED.to_string()),
            ),
        }
    }
}

/// When the provider says the bot left the call: its first status after being in it.
fn left_call_at(info: &recording_types::Info) -> Option<DateTimeWithTimeZone> {
    info.status_history
        .iter()
        .find(|change| {
            matches!(
                change.status,
                recording_types::Status::Processing
                    | recording_types::Status::Completed
                    | recording_types::Status::Failed
            )
        })
        .map(|change| change.timestamp.into())
}

/// Brings a recording in line with what its bot provider reports: completes and transcribes
/// it when the bot recorded, fails it when the bot left without recording, and leaves it
/// alone while the bot is still working. Used by the `bot.done` webhook and the stall sweep.
pub(crate) struct Settler {
    recording_bot: Arc<dyn recording_bot::Provider>,
    transcription: Option<Arc<dyn transcription_trait::Provider>>,
    publisher: EventPublisher,
}

impl Settler {
    /// Builds a settler, or `None` when no recording bot provider is configured.
    pub(crate) fn new(
        recording_bot: Option<Arc<dyn recording_bot::Provider>>,
        transcription: Option<Arc<dyn transcription_trait::Provider>>,
        publisher: EventPublisher,
    ) -> Option<Self> {
        Some(Self {
            recording_bot: recording_bot?,
            transcription,
            publisher,
        })
    }

    /// Settles `recording` from its bot's state at the provider.
    ///
    /// Every write is conditional on the recording not having ended, so a stop or a webhook
    /// that lands first is kept. Fails when the provider cannot be asked; nothing is written.
    pub(crate) async fn settle(
        &self,
        db: &Arc<DatabaseConnection>,
        recording: &Model,
    ) -> Result<(), Error> {
        let Some(bot_id) = recording.bot_id.as_deref() else {
            return Ok(());
        };

        let lookup = tokio::time::timeout(
            PROVIDER_LOOKUP_TIMEOUT,
            self.recording_bot.get_bot_status(bot_id),
        )
        .await
        .map_err(|_| meeting_ai::Error::Timeout(format!("looking up bot {bot_id}")))?;

        let expired = recording.created_at.to_utc() < chrono::Utc::now() - PROVIDER_RETENTION;
        let (verdict, left_at, end_reason) = match lookup {
            Ok(info) => {
                // Set only once the bot has left the call or failed.
                let call_end = info.end_reason.as_deref().map(recall_ai::call_end);
                let bot_stayed = call_end
                    .as_ref()
                    .map_or(TimeDelta::zero(), |end| end.bot_stayed);
                let left_at = left_call_at(&info).map(|left| left - bot_stayed);
                (Verdict::of(&info), left_at, call_end.map(|end| end.reason))
            }
            Err(meeting_ai::Error::NotFound(_)) if expired => (
                Verdict::NothingRecorded(BOT_NOT_FOUND.to_string()),
                None,
                None,
            ),
            Err(e) => return Err(e.into()),
        };
        let verdict = match verdict {
            Verdict::Recorded(_) if expired => {
                Verdict::NothingRecorded(RECORDING_EXPIRED.to_string())
            }
            verdict => verdict,
        };

        // Whatever the verdict: a bot whose media is still processing has already left the
        // call. A failure here must not hold up the verdict, which the next tick retries anyway.
        let explained = match end_reason {
            Some(reason) => recording_api::record_call_end(db, recording.id, left_at, reason)
                .await
                .inspect_err(|e| {
                    warn!(
                        "Recording {}: could not record its call end: {e:?}",
                        recording.id
                    )
                })
                .unwrap_or(false),
            None => false,
        };

        let told = match verdict {
            Verdict::Running => false,
            Verdict::Recorded(output_id) => {
                info!(
                    "Recording {} finished at the provider; completing it",
                    recording.id
                );
                crate::webhook::recording_done::complete(
                    Arc::clone(db),
                    self.transcription.clone(),
                    self.publisher.clone(),
                    recording.clone(),
                    &output_id,
                    left_at,
                )
                .await?
            }
            Verdict::NothingRecorded(reason) => {
                if recording_api::fail_unless_ended(db, recording.id, Some(reason.clone()), left_at)
                    .await?
                    .is_some()
                {
                    info!(
                        "Recording {} failed: its bot left without recording ({reason})",
                        recording.id
                    );
                    publish_updated(db, &self.publisher, recording.coaching_session_id).await;
                    true
                } else {
                    false
                }
            }
        };
        if explained && !told {
            publish_updated(db, &self.publisher, recording.coaching_session_id).await;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "meeting_recording_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(test)]
#[path = "meeting_recording_verdict_tests.rs"]
mod verdict_tests;
