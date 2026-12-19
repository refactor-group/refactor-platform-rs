//! Recall.ai API client for recording bot management and async transcription.

use std::collections::HashSet;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use log::*;
use meeting_ai::traits::{recording_bot, transcription as transcription_trait};
use meeting_ai::types::{recording as recording_types, transcription as transcription_types};
use serde::{Deserialize, Serialize};

use crate::error::{DomainErrorKind, EntityErrorKind, Error, ExternalErrorKind, InternalErrorKind};
use crate::meeting_recording::EndReason;

/// Recall.ai provider client. Built once at startup and shared via `AppState`.
#[derive(Clone)]
pub struct Provider {
    client: reqwest::Client,
    /// Header-less rustls client for pre-signed transcript downloads.
    /// Pre-signed URLs reject extra Authorization headers, so this cannot reuse `client`.
    download_client: reqwest::Client,
    base_url: String,
}

/// How long Recall.ai keeps a recording's media, transcript included, before deleting it.
pub(crate) const RETENTION_HOURS: u32 = 168;

/// How long the bot waits in a call everyone else has left before it leaves too. Long enough
/// that a participant whose connection drops, or who switches devices, rejoins a call the bot
/// is still recording; short enough that an ended call stops recording, and billing, soon.
pub(crate) const EVERYONE_LEFT_TIMEOUT: TimeDelta = TimeDelta::minutes(3);

#[derive(Debug, Serialize)]
struct CreateBotRequest {
    meeting_url: String,
    bot_name: String,
    metadata: BotMetadata,
    recording_config: RecordingConfig,
    automatic_leave: AutomaticLeave,
}

#[derive(Debug, Serialize)]
struct AutomaticLeave {
    everyone_left_timeout: EveryoneLeftTimeout,
}

#[derive(Debug, Serialize)]
struct EveryoneLeftTimeout {
    /// Seconds.
    timeout: i64,
}

#[derive(Debug, Serialize)]
struct RecordingConfig {
    retention: Retention,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Retention {
    Timed { hours: u32 },
}

#[derive(Debug, Serialize)]
struct BotMetadata {
    coaching_session_id: String,
}

/// Response from the Recall.ai create bot endpoint.
#[derive(Debug, Deserialize)]
pub struct BotResponse {
    pub id: String,
}

#[derive(Debug, Serialize)]
struct CreateTranscriptRequest {
    provider: TranscriptProvider,
    diarization: DiarizationConfig,
}

#[derive(Debug, Serialize)]
struct TranscriptProvider {
    assembly_ai_async: AssemblyAiConfig,
}

#[derive(Debug, Serialize)]
struct AssemblyAiConfig {
    speech_models: Vec<&'static str>,
    language_detection: bool,
    sentiment_analysis: bool,
}

#[derive(Debug, Serialize)]
struct DiarizationConfig {
    use_separate_streams_when_available: bool,
}

#[derive(Debug, Deserialize)]
struct TranscriptLinks {
    download_url: Option<String>,
}

/// Recall.ai returns `status` as an object: `{"code": "processing", "message": null}`.
#[derive(Debug, Deserialize)]
struct TranscriptStatusField {
    code: Option<String>,
}

/// Response from the Recall.ai async transcript endpoints.
#[derive(Debug, Deserialize)]
pub struct TranscriptMetadata {
    pub id: String,
    status: Option<TranscriptStatusField>,
    data: Option<TranscriptLinks>,
}

impl TranscriptMetadata {
    pub fn download_url(&self) -> Option<&str> {
        self.data.as_ref()?.download_url.as_deref()
    }

    pub fn status_str(&self) -> Option<&str> {
        self.status.as_ref()?.code.as_deref()
    }
}

/// One entry in the transcript download array — all words spoken by one participant.
#[derive(Debug, Deserialize)]
pub struct ParticipantEntry {
    pub participant: Participant,
    pub language_code: Option<String>,
    pub words: Vec<TranscriptWord>,
}

#[derive(Debug, Deserialize)]
pub struct Participant {
    pub id: Option<i64>,
    pub name: Option<String>,
    pub is_host: Option<bool>,
    pub platform: Option<String>,
    pub email: Option<String>,
    pub extra_data: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct TranscriptWord {
    pub text: String,
    pub start_timestamp: Timestamp,
    pub end_timestamp: Timestamp,
}

/// Timestamp returned by Recall.ai. For async transcription `absolute` is always null;
/// use `relative` (seconds from recording start).
#[derive(Debug, Deserialize)]
pub struct Timestamp {
    pub absolute: Option<String>,
    pub relative: Option<f64>,
}

/// Response from the Recall.ai GET /bot/{id}/ endpoint.
#[derive(Debug, Deserialize)]
struct BotDetailResponse {
    id: String,
    meeting_url: Option<RecallMeetingUrl>,
    status_changes: Option<Vec<RecallBotStatusChange>>,
    #[serde(default)]
    recordings: Vec<Recording>,
}

/// A recording the bot made, as Recall.ai describes it.
#[derive(Debug, Deserialize)]
struct Recording {
    id: String,
    status: Option<RecordingStatus>,
}

/// Recall.ai returns a recording's `status` as an object: `{"code": "done", ...}`.
#[derive(Debug, Deserialize)]
struct RecordingStatus {
    code: String,
}

/// The meeting a bot joined, as Recall.ai describes it.
#[derive(Debug, Deserialize)]
struct RecallMeetingUrl {
    meeting_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecallBotStatusChange {
    code: String,
    message: Option<String>,
    sub_code: Option<String>,
    created_at: Option<DateTime<Utc>>,
}

/// Response from the Recall.ai GET /bot/ endpoint.
#[derive(Debug, Deserialize)]
struct BotListResponse {
    #[serde(default)]
    results: Vec<BotDetailResponse>,
}

// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------

fn to_meeting_ai_err(e: Error) -> meeting_ai::Error {
    match e.error_kind {
        DomainErrorKind::External(ExternalErrorKind::Network) => {
            meeting_ai::Error::Network("network error".to_string())
        }
        DomainErrorKind::External(ExternalErrorKind::Other(msg)) => {
            meeting_ai::Error::Provider(msg)
        }
        DomainErrorKind::Internal(InternalErrorKind::Config) => {
            meeting_ai::Error::Configuration("invalid configuration".to_string())
        }
        DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::NotFound)) => {
            meeting_ai::Error::NotFound("not found at Recall.ai".to_string())
        }
        other => meeting_ai::Error::Provider(format!("{other:?}")),
    }
}

/// The bot status a Recall.ai status code stands for, or `None` for a code that says nothing
/// about the bot's lifecycle, such as `recording_permission_allowed`.
fn recall_status_to_recording_status(code: &str) -> Option<recording_types::Status> {
    match code {
        "joining_call" => Some(recording_types::Status::Joining),
        "in_waiting_room" => Some(recording_types::Status::WaitingRoom),
        "in_call_not_recording" => Some(recording_types::Status::InMeeting),
        "in_call_recording" => Some(recording_types::Status::Recording),
        "recording_done" | "call_ended" => Some(recording_types::Status::Processing),
        "done" => Some(recording_types::Status::Completed),
        "fatal" => Some(recording_types::Status::Failed),
        _ => None,
    }
}

/// What became of a recording, from its Recall.ai status code.
fn recall_output_status(code: Option<&str>) -> recording_types::OutputStatus {
    match code {
        Some("done") => recording_types::OutputStatus::Done,
        Some("failed") | Some("deleted") => recording_types::OutputStatus::Failed,
        _ => recording_types::OutputStatus::InProgress,
    }
}

fn recall_transcript_status(status_str: Option<&str>) -> transcription_types::Status {
    match status_str {
        Some("processing") => transcription_types::Status::Processing,
        Some("complete") | Some("completed") => transcription_types::Status::Completed,
        Some("failed") => transcription_types::Status::Failed,
        _ => transcription_types::Status::Queued,
    }
}

/// Maximum silence gap (seconds) between same-speaker words before starting a new segment.
const SEGMENT_GAP_SECS: f64 = 1.5;

/// A call's end, read from the sub-code Recall.ai gives when its bot leaves a call or fails.
pub(crate) struct CallEnd {
    pub(crate) reason: EndReason,
    /// How long the bot stayed after the call ended, before it left.
    pub(crate) bot_stayed: TimeDelta,
}

/// Why the call ended, and how long the bot stayed after, from Recall.ai's sub-code. Recall.ai
/// adds sub-codes without notice, so any it has not documented is `Other`.
///
/// `bot_received_leave_call` is the host ending the meeting for everyone: our own stop has
/// already cancelled the recording before it asks the bot to leave. Only the everyone-left
/// wait has a known length; the bot-detection waits run from when Recall.ai decided the others
/// were bots, which it does not report, so those ends are when the bot left.
pub(crate) fn call_end(sub_code: &str) -> CallEnd {
    let reason = match sub_code {
        "timeout_exceeded_everyone_left"
        | "timeout_exceeded_only_bots_in_call"
        | "timeout_exceeded_only_bots_detected_using_participant_names"
        | "timeout_exceeded_only_bots_detected_using_participant_events" => EndReason::EveryoneLeft,
        "call_ended_by_host" | "bot_received_leave_call" => EndReason::HostEnded,
        "bot_kicked_from_call" | "bot_kicked_from_waiting_room" => EndReason::RemovedByHost,
        "timeout_exceeded_noone_joined"
        | "timeout_exceeded_waiting_room"
        | "call_ended_by_platform_waiting_room_timeout" => EndReason::NoOneJoined,
        "timeout_exceeded_silence_detected" | "call_ended_by_platform_idle" => {
            EndReason::Inactivity
        }
        "call_ended_by_platform_max_length" => EndReason::TimeLimit,
        _ => EndReason::Other,
    };
    let bot_stayed = match sub_code {
        "timeout_exceeded_everyone_left" => EVERYONE_LEFT_TIMEOUT,
        _ => TimeDelta::zero(),
    };
    CallEnd { reason, bot_stayed }
}

/// Stable per-transcription key: Recall id, else the name, else a shared "unknown" bucket.
fn participant_key(participant: &Participant) -> String {
    participant
        .id
        .map(|id| id.to_string())
        .or_else(|| {
            participant
                .name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .map(|n| format!("name:{n}"))
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Recall's stable cross-meeting Zoom id; Meet exposes none.
fn account_id(participant: &Participant) -> Option<String> {
    participant
        .extra_data
        .as_ref()?
        .get("zoom")?
        .get("conf_user_id")?
        .as_str()
        .map(str::to_string)
}

/// One provider-agnostic participant per distinct key, in first-appearance order.
fn participants_of(entries: &[ParticipantEntry]) -> Vec<transcription_types::Participant> {
    let mut seen = HashSet::new();
    entries
        .iter()
        .map(|entry| &entry.participant)
        .filter(|p| seen.insert(participant_key(p)))
        .map(|p| transcription_types::Participant {
            provider_id: participant_key(p),
            display_name: p.name.clone().filter(|n| !n.trim().is_empty()),
            is_host: p.is_host,
            platform: p.platform.clone(),
            account_id: account_id(p),
            extra_data: p.extra_data.clone(),
        })
        .collect()
}

/// Coalesces Recall.ai participant word entries into meeting-ai `Segment` objects.
///
/// Words are sorted chronologically, then grouped by participant with a gap threshold.
fn coalesce_entries(entries: Vec<ParticipantEntry>) -> Vec<transcription_types::Segment> {
    struct WordEntry {
        key: String,
        speaker: String,
        text: String,
        start_s: f64,
        end_s: f64,
    }

    let mut all_words: Vec<WordEntry> = Vec::new();
    for entry in entries {
        let key = participant_key(&entry.participant);
        let speaker = entry
            .participant
            .name
            .as_deref()
            .filter(|n| !n.is_empty())
            .map(|n| n.to_string())
            .or_else(|| entry.participant.id.map(|id| id.to_string()))
            .unwrap_or_else(|| "Unknown".to_string());

        for word in entry.words {
            let start_s = word.start_timestamp.relative.unwrap_or(0.0);
            let end_s = word.end_timestamp.relative.unwrap_or(start_s);
            all_words.push(WordEntry {
                key: key.clone(),
                speaker: speaker.clone(),
                text: word.text,
                start_s,
                end_s,
            });
        }
    }

    all_words.sort_by(|a, b| {
        a.start_s
            .partial_cmp(&b.start_s)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut segments: Vec<transcription_types::Segment> = Vec::new();
    let mut words = all_words.into_iter();
    if let Some(first) = words.next() {
        let mut seg_key = first.key;
        let mut seg_speaker = first.speaker;
        let mut seg_words: Vec<String> = vec![first.text];
        let mut seg_start = first.start_s;
        let mut seg_end = first.end_s;

        for word in words {
            let same_speaker = word.key == seg_key;
            let small_gap = word.start_s - seg_end < SEGMENT_GAP_SECS;

            if same_speaker && small_gap {
                seg_words.push(word.text);
                seg_end = word.end_s;
            } else {
                segments.push(transcription_types::Segment {
                    text: seg_words.join(" "),
                    speaker: seg_speaker,
                    participant_id: Some(seg_key),
                    start_ms: (seg_start * 1000.0) as i64,
                    end_ms: (seg_end * 1000.0) as i64,
                    confidence: 0.0,
                    words: vec![],
                });
                seg_key = word.key;
                seg_speaker = word.speaker;
                seg_words = vec![word.text];
                seg_start = word.start_s;
                seg_end = word.end_s;
            }
        }
        segments.push(transcription_types::Segment {
            text: seg_words.join(" "),
            speaker: seg_speaker,
            participant_id: Some(seg_key),
            start_ms: (seg_start * 1000.0) as i64,
            end_ms: (seg_end * 1000.0) as i64,
            confidence: 0.0,
            words: vec![],
        });
    }

    segments
}

fn bot_detail_to_info(detail: BotDetailResponse) -> recording_types::Info {
    let changes = detail.status_changes.unwrap_or_default();

    let current_status = changes
        .iter()
        .rev()
        .find_map(|c| recall_status_to_recording_status(&c.code))
        .unwrap_or(recording_types::Status::Pending);

    let ending = changes
        .iter()
        .rev()
        .find(|c| matches!(c.code.as_str(), "call_ended" | "fatal"));

    let error_message = ending
        .filter(|c| c.code == "fatal")
        .and_then(|c| c.message.clone().or_else(|| c.sub_code.clone()));

    let end_reason = ending.and_then(|c| c.sub_code.clone());

    let outputs = detail
        .recordings
        .into_iter()
        .map(|r| recording_types::Output {
            status: recall_output_status(r.status.as_ref().map(|s| s.code.as_str())),
            id: r.id,
        })
        .collect();

    let status_history = changes
        .into_iter()
        .filter_map(|c| {
            Some(recording_types::StatusChange {
                status: recall_status_to_recording_status(&c.code)?,
                timestamp: c.created_at?,
                message: c.message,
            })
        })
        .collect();

    recording_types::Info {
        id: detail.id,
        meeting_url: String::new(),
        meeting_id: detail.meeting_url.and_then(|url| url.meeting_id),
        status: current_status,
        artifacts: None,
        error_message,
        end_reason,
        outputs,
        status_history,
    }
}

// ---------------------------------------------------------------------------
// Provider: Recall.ai HTTP client
// ---------------------------------------------------------------------------

impl Provider {
    /// Construct a provider from the system API key and the API origin, such as
    /// `https://us-east-1.recall.ai`.
    pub fn new(api_key: &str, origin: &str) -> Result<Self, Error> {
        let mut headers = reqwest::header::HeaderMap::new();

        let auth_value = format!("Token {}", api_key);
        let mut header_value =
            reqwest::header::HeaderValue::from_str(&auth_value).map_err(|e| {
                warn!("Failed to create Recall.ai auth header: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                        "Invalid Recall.ai API key format".to_string(),
                    )),
                }
            })?;
        header_value.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, header_value);

        let client = tls::http_client_builder()
            .default_headers(headers)
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()?;

        let download_client = tls::http_client_builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()?;

        let base_url = format!("{origin}/api/v1");

        Ok(Self {
            client,
            download_client,
            base_url,
        })
    }

    /// Creates a Recall.ai recording bot for the given meeting URL.
    ///
    /// The `coaching_session_id` is embedded in bot metadata so that webhook handlers
    /// can route events back to the correct session without a database lookup.
    pub async fn create_bot(
        &self,
        coaching_session_id: &str,
        meeting_url: &str,
        bot_name: &str,
    ) -> Result<BotResponse, Error> {
        let url = format!("{}/bot/", self.base_url);

        let request = CreateBotRequest {
            meeting_url: meeting_url.to_string(),
            bot_name: bot_name.to_string(),
            metadata: BotMetadata {
                coaching_session_id: coaching_session_id.to_string(),
            },
            recording_config: RecordingConfig {
                retention: Retention::Timed {
                    hours: RETENTION_HOURS,
                },
            },
            automatic_leave: AutomaticLeave {
                everyone_left_timeout: EveryoneLeftTimeout {
                    timeout: EVERYONE_LEFT_TIMEOUT.num_seconds(),
                },
            },
        };

        debug!("Creating Recall.ai bot for session {}", coaching_session_id);

        let response = self
            .client
            .post(&url)
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                warn!("Failed to create Recall.ai bot: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
                }
            })?;

        if response.status().is_success() {
            let bot: BotResponse = response.json().await.map_err(|e| {
                warn!("Failed to parse Recall.ai bot response: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Other(
                        "Invalid response from Recall.ai bot API".to_string(),
                    )),
                }
            })?;
            info!("Created Recall.ai bot: {}", bot.id);
            Ok(bot)
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!("Recall.ai create bot error ({}): {}", status, error_text);
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }

    /// Removes a Recall.ai bot from an active call.
    ///
    /// Uses `POST /bot/{id}/leave_call/` which is valid for bots currently in a meeting.
    pub async fn leave_call(&self, bot_id: &str) -> Result<(), Error> {
        let url = format!("{}/bot/{}/leave_call/", self.base_url, bot_id);

        debug!("Removing Recall.ai bot {} from call", bot_id);

        let response = self.client.post(&url).send().await.map_err(|e| {
            warn!(
                "Failed to remove Recall.ai bot {} from call: {:?}",
                bot_id, e
            );
            Error {
                source: Some(Box::new(e)),
                error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
            }
        })?;

        if response.status().is_success() {
            info!("Removed Recall.ai bot {} from call", bot_id);
            Ok(())
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!("Recall.ai leave_call error ({}): {}", status, error_text);
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }

    /// Triggers async transcription for the given Recall.ai recording.
    ///
    /// `recall_recording_id` is Recall's recording UUID from the `recording.done` webhook
    /// (`data.recording.id`) — distinct from the bot ID. Uses AssemblyAI with speaker
    /// diarization and sentiment analysis. Completion is signaled via `transcript.done` webhook.
    pub async fn create_async_transcript(
        &self,
        recall_recording_id: &str,
    ) -> Result<String, Error> {
        let url = format!(
            "{}/recording/{}/create_transcript/",
            self.base_url, recall_recording_id
        );

        let request = CreateTranscriptRequest {
            provider: TranscriptProvider {
                assembly_ai_async: AssemblyAiConfig {
                    speech_models: vec!["universal-2"],
                    language_detection: true,
                    sentiment_analysis: false,
                },
            },
            diarization: DiarizationConfig {
                use_separate_streams_when_available: true,
            },
        };

        debug!(
            "Creating async transcript for recording {}",
            recall_recording_id
        );

        let response = self
            .client
            .post(&url)
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                warn!("Failed to create Recall.ai async transcript: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
                }
            })?;

        if response.status().is_success() {
            let transcript: TranscriptMetadata = response.json().await.map_err(|e| {
                warn!("Failed to parse Recall.ai transcript response: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Other(
                        "Invalid response from Recall.ai transcript API".to_string(),
                    )),
                }
            })?;
            info!("Created Recall.ai async transcript: {}", transcript.id);
            Ok(transcript.id)
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!(
                "Recall.ai async transcript error ({}): {}",
                status, error_text
            );
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }

    /// Retrieves transcript metadata (including `download_url`) after `transcript.done`.
    pub async fn get_async_transcript(
        &self,
        transcript_id: &str,
    ) -> Result<TranscriptMetadata, Error> {
        let url = format!("{}/transcript/{}/", self.base_url, transcript_id);

        debug!("Retrieving async transcript {}", transcript_id);

        let response = self.client.get(&url).send().await.map_err(|e| {
            warn!("Failed to get Recall.ai async transcript: {:?}", e);
            Error {
                source: Some(Box::new(e)),
                error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
            }
        })?;

        if response.status().is_success() {
            let transcript: TranscriptMetadata = response.json().await.map_err(|e| {
                warn!("Failed to parse Recall.ai transcript metadata: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Other(
                        "Invalid transcript metadata from Recall.ai".to_string(),
                    )),
                }
            })?;
            Ok(transcript)
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!(
                "Recall.ai get transcript error ({}): {}",
                status, error_text
            );
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }

    /// Downloads the transcript JSON from a pre-signed URL (no auth header required).
    ///
    /// Returns a participant-entry array as Recall.ai delivers it. Callers are responsible
    /// for coalescing words into speaker turns.
    pub async fn download_transcript(
        &self,
        download_url: &str,
    ) -> Result<Vec<ParticipantEntry>, Error> {
        debug!("Downloading transcript from pre-signed URL");

        let response = self
            .download_client
            .get(download_url)
            .send()
            .await
            .map_err(|e| {
                warn!("Failed to download transcript: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
                }
            })?;

        if response.status().is_success() {
            let data: Vec<ParticipantEntry> = response.json().await.map_err(|e| {
                warn!("Failed to parse transcript data: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Other(
                        "Invalid transcript JSON from download URL".to_string(),
                    )),
                }
            })?;
            Ok(data)
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!("Transcript download error ({}): {}", status, error_text);
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }

    async fn bot_detail(&self, bot_id: &str) -> Result<BotDetailResponse, Error> {
        let url = format!("{}/bot/{}/", self.base_url, bot_id);

        debug!("Retrieving Recall.ai bot detail {}", bot_id);

        let response = self.client.get(&url).send().await.map_err(|e| {
            warn!("Failed to get Recall.ai bot detail: {:?}", e);
            Error {
                source: Some(Box::new(e)),
                error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
            }
        })?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error {
                source: None,
                error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::NotFound,
                )),
            });
        }

        if response.status().is_success() {
            response.json().await.map_err(|e| {
                warn!("Failed to parse Recall.ai bot detail: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Other(
                        "Invalid bot detail response from Recall.ai".to_string(),
                    )),
                }
            })
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!("Recall.ai bot detail error ({}): {}", status, error_text);
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }

    async fn list_bots_raw(&self) -> Result<BotListResponse, Error> {
        let url = format!("{}/bot/", self.base_url);

        debug!("Listing Recall.ai bots");

        let response = self.client.get(&url).send().await.map_err(|e| {
            warn!("Failed to list Recall.ai bots: {:?}", e);
            Error {
                source: Some(Box::new(e)),
                error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
            }
        })?;

        if response.status().is_success() {
            response.json().await.map_err(|e| {
                warn!("Failed to parse Recall.ai bot list: {:?}", e);
                Error {
                    source: Some(Box::new(e)),
                    error_kind: DomainErrorKind::External(ExternalErrorKind::Other(
                        "Invalid bot list response from Recall.ai".to_string(),
                    )),
                }
            })
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!("Recall.ai bot list error ({}): {}", status, error_text);
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }

    async fn delete_transcript_raw(&self, transcript_id: &str) -> Result<(), Error> {
        let url = format!("{}/transcript/{}/", self.base_url, transcript_id);

        debug!("Deleting Recall.ai transcript {}", transcript_id);

        let response = self.client.delete(&url).send().await.map_err(|e| {
            warn!("Failed to delete Recall.ai transcript: {:?}", e);
            Error {
                source: Some(Box::new(e)),
                error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
            }
        })?;

        if response.status().is_success() {
            info!("Deleted Recall.ai transcript {}", transcript_id);
            Ok(())
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            warn!(
                "Recall.ai delete transcript error ({}): {}",
                status, error_text
            );
            Err(Error {
                source: None,
                error_kind: DomainErrorKind::External(ExternalErrorKind::Other(error_text)),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Trait implementations
// ---------------------------------------------------------------------------

#[async_trait]
impl recording_bot::Provider for Provider {
    async fn create_bot(
        &self,
        config: recording_types::Config,
    ) -> std::result::Result<recording_types::Info, meeting_ai::Error> {
        let coaching_session_id = config
            .provider_options
            .get("coaching_session_id")
            .ok_or_else(|| {
                meeting_ai::Error::Configuration(
                    "coaching_session_id required in provider_options".into(),
                )
            })?;

        let bot = self
            .create_bot(coaching_session_id, &config.meeting_url, &config.bot_name)
            .await
            .map_err(to_meeting_ai_err)?;

        Ok(recording_types::Info {
            id: bot.id,
            meeting_url: config.meeting_url,
            meeting_id: None,
            status: recording_types::Status::Pending,
            artifacts: None,
            error_message: None,
            end_reason: None,
            outputs: vec![],
            status_history: vec![],
        })
    }

    async fn get_bot_status(
        &self,
        bot_id: &str,
    ) -> std::result::Result<recording_types::Info, meeting_ai::Error> {
        let detail = self.bot_detail(bot_id).await.map_err(to_meeting_ai_err)?;
        Ok(bot_detail_to_info(detail))
    }

    async fn stop_bot(&self, bot_id: &str) -> std::result::Result<(), meeting_ai::Error> {
        self.leave_call(bot_id).await.map_err(to_meeting_ai_err)
    }

    async fn list_bots(
        &self,
        _filters: Option<recording_types::Filters>,
    ) -> std::result::Result<Vec<recording_types::Info>, meeting_ai::Error> {
        let list = self.list_bots_raw().await.map_err(to_meeting_ai_err)?;
        Ok(list.results.into_iter().map(bot_detail_to_info).collect())
    }

    fn provider_id(&self) -> &str {
        "recall_ai"
    }
}

#[async_trait]
impl transcription_trait::Provider for Provider {
    async fn create_transcription(
        &self,
        config: transcription_types::Config,
    ) -> std::result::Result<transcription_types::Transcription, meeting_ai::Error> {
        let recall_recording_id = config
            .provider_options
            .get("recall_recording_id")
            .ok_or_else(|| {
                meeting_ai::Error::Configuration(
                    "recall_recording_id required in provider_options".into(),
                )
            })?;

        let transcript_id = self
            .create_async_transcript(recall_recording_id)
            .await
            .map_err(to_meeting_ai_err)?;

        Ok(transcription_types::Transcription {
            id: transcript_id,
            status: transcription_types::Status::Queued,
            text: None,
            words: vec![],
            segments: vec![],
            participants: vec![],
            chapters: vec![],
            sentiment_analysis: vec![],
            confidence: None,
            duration_seconds: None,
            language_code: config.language_code,
            speaker_count: None,
            error_message: None,
        })
    }

    async fn get_transcription(
        &self,
        transcription_id: &str,
    ) -> std::result::Result<transcription_types::Transcription, meeting_ai::Error> {
        let metadata = self
            .get_async_transcript(transcription_id)
            .await
            .map_err(to_meeting_ai_err)?;

        let status = recall_transcript_status(metadata.status_str());

        let (participants, segments) = if let Some(url) = metadata.download_url() {
            let entries = self
                .download_transcript(url)
                .await
                .map_err(to_meeting_ai_err)?;
            (participants_of(&entries), coalesce_entries(entries))
        } else {
            (vec![], vec![])
        };

        Ok(transcription_types::Transcription {
            id: metadata.id,
            status,
            text: None,
            words: vec![],
            segments,
            participants,
            chapters: vec![],
            sentiment_analysis: vec![],
            confidence: None,
            duration_seconds: None,
            language_code: None,
            speaker_count: None,
            error_message: None,
        })
    }

    async fn delete_transcription(
        &self,
        transcription_id: &str,
    ) -> std::result::Result<(), meeting_ai::Error> {
        self.delete_transcript_raw(transcription_id)
            .await
            .map_err(to_meeting_ai_err)
    }

    fn provider_id(&self) -> &str {
        "recall_ai"
    }
}

#[cfg(test)]
#[path = "participants_tests.rs"]
mod participants_tests;

#[cfg(test)]
#[path = "bot_detail_tests.rs"]
mod bot_detail_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_ai::types::{recording as recording_types, transcription as transcription_types};
    use service::config::Config;

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn word(speaker: &str, text: &str, start: f64, end: f64) -> ParticipantEntry {
        ParticipantEntry {
            participant: Participant {
                id: None,
                name: Some(speaker.to_string()),
                is_host: None,
                platform: None,
                email: None,
                extra_data: None,
            },
            language_code: None,
            words: vec![TranscriptWord {
                text: text.to_string(),
                start_timestamp: Timestamp {
                    absolute: None,
                    relative: Some(start),
                },
                end_timestamp: Timestamp {
                    absolute: None,
                    relative: Some(end),
                },
            }],
        }
    }

    fn test_provider(base_url: &str) -> Provider {
        Provider {
            client: tls::http_client_builder().build().expect("client builds"),
            download_client: tls::http_client_builder().build().expect("client builds"),
            base_url: base_url.to_string(),
        }
    }

    // ── recall_status_to_recording_status ─────────────────────────────────────

    #[test]
    fn recall_status_maps_all_known_codes() {
        let cases = [
            ("joining_call", Some(recording_types::Status::Joining)),
            (
                "in_waiting_room",
                Some(recording_types::Status::WaitingRoom),
            ),
            (
                "in_call_not_recording",
                Some(recording_types::Status::InMeeting),
            ),
            (
                "in_call_recording",
                Some(recording_types::Status::Recording),
            ),
            ("recording_done", Some(recording_types::Status::Processing)),
            ("call_ended", Some(recording_types::Status::Processing)),
            ("done", Some(recording_types::Status::Completed)),
            ("fatal", Some(recording_types::Status::Failed)),
            ("recording_permission_allowed", None),
            ("unknown_future_code", None),
        ];
        for (code, expected) in cases {
            assert_eq!(
                recall_status_to_recording_status(code),
                expected,
                "code={}",
                code
            );
        }
    }

    // ── recall_transcript_status ──────────────────────────────────────────────

    #[test]
    fn recall_transcript_status_maps_all_known_values() {
        assert_eq!(
            recall_transcript_status(Some("processing")),
            transcription_types::Status::Processing
        );
        assert_eq!(
            recall_transcript_status(Some("complete")),
            transcription_types::Status::Completed
        );
        assert_eq!(
            recall_transcript_status(Some("completed")),
            transcription_types::Status::Completed
        );
        assert_eq!(
            recall_transcript_status(Some("failed")),
            transcription_types::Status::Failed
        );
        assert_eq!(
            recall_transcript_status(None),
            transcription_types::Status::Queued
        );
        assert_eq!(
            recall_transcript_status(Some("unknown")),
            transcription_types::Status::Queued
        );
    }

    // ── coalesce_entries ──────────────────────────────────────────────────────

    #[test]
    fn coalesce_entries_empty_input_returns_empty() {
        assert!(coalesce_entries(vec![]).is_empty());
    }

    #[test]
    fn coalesce_entries_single_word_becomes_one_segment() {
        let entries = vec![word("Alice", "Hello", 0.0, 0.5)];
        let segments = coalesce_entries(entries);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Hello");
        assert_eq!(segments[0].speaker, "Alice");
        assert_eq!(segments[0].start_ms, 0);
        assert_eq!(segments[0].end_ms, 500);
    }

    #[test]
    fn coalesce_entries_speaker_change_splits_into_two_segments() {
        let entries = vec![
            word("Alice", "Hello", 0.0, 0.5),
            word("Bob", "Goodbye", 1.0, 1.5),
        ];
        let segments = coalesce_entries(entries);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].speaker, "Alice");
        assert_eq!(segments[0].text, "Hello");
        assert_eq!(segments[1].speaker, "Bob");
        assert_eq!(segments[1].text, "Goodbye");
    }

    #[test]
    fn coalesce_entries_gap_over_threshold_splits_same_speaker() {
        // Alice speaks at 0-0.5 s, then again at 3.0 s — gap exceeds 1.5 s.
        let entries = vec![
            word("Alice", "First", 0.0, 0.5),
            word("Alice", "Second", 3.0, 3.5),
        ];
        let segments = coalesce_entries(entries);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "First");
        assert_eq!(segments[1].text, "Second");
    }

    #[test]
    fn coalesce_entries_small_gap_keeps_same_speaker_together() {
        // Gap is 0.2 s — below the 1.5 s threshold, should merge into one segment.
        let entries = vec![
            word("Alice", "One", 0.0, 0.5),
            word("Alice", "Two", 0.7, 1.2),
        ];
        let segments = coalesce_entries(entries);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "One Two");
    }

    #[test]
    fn coalesce_entries_unknown_speaker_uses_fallback_label() {
        let entry = ParticipantEntry {
            participant: Participant {
                id: None,
                name: None,
                is_host: None,
                platform: None,
                email: None,
                extra_data: None,
            },
            language_code: None,
            words: vec![TranscriptWord {
                text: "Test".to_string(),
                start_timestamp: Timestamp {
                    absolute: None,
                    relative: Some(0.0),
                },
                end_timestamp: Timestamp {
                    absolute: None,
                    relative: Some(0.5),
                },
            }],
        };
        let segments = coalesce_entries(vec![entry]);
        assert_eq!(segments[0].speaker, "Unknown");
    }

    // ── HTTP — create_bot ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_bot_returns_ok_on_success() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/bot/")
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"bot-test-123"}"#)
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider
            .create_bot("session-abc", "https://zoom.us/j/123", "Bot")
            .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().id, "bot-test-123");
    }

    // The region is not a hostname, so a request built from it fails locally.
    #[tokio::test]
    async fn create_bot_sends_to_the_configured_origin_instead_of_the_region() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/api/v1/bot/")
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"bot-test-123"}"#)
            .expect(1)
            .create_async()
            .await;
        let config = Config::from_args([
            "test_binary",
            "--recall-ai-region=127.0.0.1:9",
            &format!("--recall-ai-base-url={}", server.url()),
        ]);

        let provider =
            Provider::new("dummy-key", &config.recall_ai_base_url()).expect("provider builds");
        let result = provider
            .create_bot("session-abc", "https://zoom.us/j/123", "Bot")
            .await;

        assert!(result.is_ok(), "create_bot failed: {result:?}");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn create_bot_asks_recall_to_delete_the_recording_after_seven_days() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/bot/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "recording_config": { "retention": { "type": "timed", "hours": 168 } }
            })))
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"bot-test-123"}"#)
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider
            .create_bot("session-abc", "https://zoom.us/j/123", "Bot")
            .await;

        assert!(result.is_ok(), "the request carried no 7-day retention");
    }

    #[tokio::test]
    async fn create_bot_waits_three_minutes_in_a_call_everyone_left() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/bot/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "automatic_leave": { "everyone_left_timeout": { "timeout": 180 } }
            })))
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"bot-test-123"}"#)
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider
            .create_bot("session-abc", "https://zoom.us/j/123", "Bot")
            .await;

        assert!(result.is_ok(), "the request carried no everyone-left wait");
    }

    #[test]
    fn sub_codes_map_to_why_the_call_ended() {
        for (sub_code, reason) in [
            ("timeout_exceeded_everyone_left", EndReason::EveryoneLeft),
            (
                "timeout_exceeded_only_bots_in_call",
                EndReason::EveryoneLeft,
            ),
            (
                "timeout_exceeded_only_bots_detected_using_participant_names",
                EndReason::EveryoneLeft,
            ),
            (
                "timeout_exceeded_only_bots_detected_using_participant_events",
                EndReason::EveryoneLeft,
            ),
            ("call_ended_by_host", EndReason::HostEnded),
            ("bot_received_leave_call", EndReason::HostEnded),
            ("bot_kicked_from_call", EndReason::RemovedByHost),
            ("bot_kicked_from_waiting_room", EndReason::RemovedByHost),
            ("timeout_exceeded_noone_joined", EndReason::NoOneJoined),
            ("timeout_exceeded_waiting_room", EndReason::NoOneJoined),
            (
                "call_ended_by_platform_waiting_room_timeout",
                EndReason::NoOneJoined,
            ),
            ("timeout_exceeded_silence_detected", EndReason::Inactivity),
            ("call_ended_by_platform_idle", EndReason::Inactivity),
            ("call_ended_by_platform_max_length", EndReason::TimeLimit),
            ("meeting_not_found", EndReason::Other),
            ("a_code_recall_adds_later", EndReason::Other),
        ] {
            assert_eq!(call_end(sub_code).reason, reason, "{sub_code}");
        }
    }

    #[test]
    fn only_the_everyone_left_wait_moves_the_end_back() {
        assert_eq!(
            call_end("timeout_exceeded_everyone_left").bot_stayed,
            EVERYONE_LEFT_TIMEOUT
        );
        for sub_code in [
            "timeout_exceeded_only_bots_detected_using_participant_events",
            "timeout_exceeded_only_bots_in_call",
            "call_ended_by_host",
        ] {
            assert_eq!(
                call_end(sub_code).bot_stayed,
                TimeDelta::zero(),
                "{sub_code}"
            );
        }
    }

    #[tokio::test]
    async fn create_bot_returns_err_on_non_2xx() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/bot/")
            .with_status(422)
            .with_body("invalid meeting url")
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider.create_bot("session-abc", "bad-url", "Bot").await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err().error_kind,
            DomainErrorKind::External(ExternalErrorKind::Other(_))
        ));
    }

    #[tokio::test]
    async fn create_bot_returns_err_on_invalid_json_response() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/bot/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("not json")
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider
            .create_bot("session-abc", "https://zoom.us/j/123", "Bot")
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err().error_kind,
            DomainErrorKind::External(ExternalErrorKind::Other(_))
        ));
    }

    // ── HTTP — get_async_transcript ───────────────────────────────────────────

    #[tokio::test]
    async fn get_async_transcript_returns_ok_on_success() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/transcript/trans-123/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"id":"trans-123","status":{"code":"complete"},"data":{"download_url":null}}"#,
            )
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider.get_async_transcript("trans-123").await;

        assert!(result.is_ok());
        let meta = result.unwrap();
        assert_eq!(meta.id, "trans-123");
        assert_eq!(meta.status_str(), Some("complete"));
    }

    #[tokio::test]
    async fn get_async_transcript_returns_err_on_non_2xx() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/transcript/missing/")
            .with_status(404)
            .with_body("not found")
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider.get_async_transcript("missing").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn get_async_transcript_returns_err_on_invalid_json() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/transcript/bad-json/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("not json at all")
            .create_async()
            .await;

        let provider = test_provider(&server.url());
        let result = provider.get_async_transcript("bad-json").await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err().error_kind,
            DomainErrorKind::External(ExternalErrorKind::Other(_))
        ));
    }
}
