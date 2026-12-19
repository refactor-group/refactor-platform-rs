use crate::Id;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(
    Debug,
    Clone,
    Eq,
    PartialEq,
    EnumIter,
    Deserialize,
    Serialize,
    DeriveActiveEnum,
    Default,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[sea_orm(
    rs_type = "String",
    db_type = "Enum",
    enum_name = "meeting_recording_status"
)]
pub enum MeetingRecordingStatus {
    #[sea_orm(string_value = "pending")]
    #[default]
    Pending,
    #[sea_orm(string_value = "joining")]
    Joining,
    #[sea_orm(string_value = "waiting_room")]
    WaitingRoom,
    #[sea_orm(string_value = "in_meeting")]
    InMeeting,
    #[sea_orm(string_value = "recording")]
    Recording,
    #[sea_orm(string_value = "processing")]
    Processing,
    #[sea_orm(string_value = "completed")]
    Completed,
    #[sea_orm(string_value = "failed")]
    Failed,
    #[sea_orm(string_value = "cancelled")]
    Cancelled,
}

/// Why a recording's call ended.
#[derive(
    Debug, Clone, Copy, Eq, PartialEq, EnumIter, Deserialize, Serialize, DeriveActiveEnum, ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[sea_orm(rs_type = "String", db_type = "Text")]
#[schema(as = entity::meeting_recording::EndReason)]
pub enum EndReason {
    /// Every participant left; the call ended when the last one did.
    #[sea_orm(string_value = "everyone_left")]
    EveryoneLeft,
    /// The host ended the meeting for everyone.
    #[sea_orm(string_value = "host_ended")]
    HostEnded,
    /// The host removed the bot from the call or its waiting room.
    #[sea_orm(string_value = "removed_by_host")]
    RemovedByHost,
    /// Nobody joined, or the bot was never let in from the waiting room.
    #[sea_orm(string_value = "no_one_joined")]
    NoOneJoined,
    /// The call went silent or idle, so the bot left; people may still be in it.
    #[sea_orm(string_value = "inactivity")]
    Inactivity,
    /// The meeting platform's length limit ended the call.
    #[sea_orm(string_value = "time_limit")]
    TimeLimit,
    /// A participant stopped the recording.
    #[sea_orm(string_value = "stopped")]
    Stopped,
    /// Any other reason the provider gave, including ones added after this was written.
    #[sea_orm(string_value = "other")]
    Other,
}

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize, ToSchema)]
#[schema(as = entity::meeting_recording::Model)]
#[sea_orm(schema_name = "refactor_platform", table_name = "meeting_recordings")]
pub struct Model {
    #[serde(skip_deserializing)]
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Id,
    pub coaching_session_id: Id,
    /// Null while the recording bot is being dispatched.
    pub bot_id: Option<String>,
    pub status: MeetingRecordingStatus,
    /// Internal only — pre-signed video download URL from Recall.ai. Never sent to clients.
    #[serde(skip_serializing)]
    pub video_url: Option<String>,
    /// Internal only — pre-signed audio download URL from Recall.ai. Never sent to clients.
    #[serde(skip_serializing)]
    pub audio_url: Option<String>,
    pub duration_seconds: Option<i32>,
    pub started_at: Option<DateTimeWithTimeZone>,
    /// When the call ended, as the provider reports it: for `everyone_left`, when the last
    /// participant left, not when the bot followed. Our own clock only until the provider's
    /// time arrives. A stop keeps an end time already recorded.
    pub ended_at: Option<DateTimeWithTimeZone>,
    /// Why a `failed` recording failed; null otherwise.
    ///
    /// Usually a code, matched exactly:
    /// - A Recall.ai sub-code for why the bot left or stopped. Not admitted to the meeting:
    ///   `timeout_exceeded_waiting_room`, `bot_kicked_from_waiting_room`. Nobody joined:
    ///   `timeout_exceeded_noone_joined`. Not allowed to record: `recording_permission_denied`.
    ///   Other Recall.ai sub-codes, such as `meeting_not_found`, can appear.
    /// - `nothing_recorded`: the bot left without recording and gave no reason.
    /// - `recording_failed`: the bot recorded, but every recording failed or expired.
    /// - `recording_expired`: the bot recorded, but the recording is older than Recall.ai's
    ///   7-day retention or its media was deleted, so it is never transcribed late.
    /// - `bot_not_found`: Recall.ai no longer knows the bot, past that retention.
    ///
    /// Otherwise free text, not for matching: the bot could not be sent, the transcript could
    /// not be started, or "The recording bot was never dispatched."
    pub error_message: Option<String>,
    /// Why the call ended, or null when unknown: a recording from before this was recorded,
    /// or one whose bot never left a call (never dispatched, or failed to join).
    ///
    /// One of `everyone_left`, `host_ended`, `removed_by_host`, `no_one_joined` (also a bot
    /// never let in from the waiting room), `inactivity`, `time_limit`, `stopped` (a
    /// participant stopped it; only with status `cancelled`) or `other`. Set once; a value
    /// outside this list is never sent.
    pub end_reason: Option<EndReason>,
    #[serde(skip_deserializing)]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTimeWithTimeZone,
    #[serde(skip_deserializing)]
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: DateTimeWithTimeZone,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "CoachingSessions",
        from = "coaching_session_id",
        to = "id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    pub coaching_session: BelongsTo<super::coaching_sessions::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
