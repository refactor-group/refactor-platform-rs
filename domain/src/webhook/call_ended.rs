//! `bot.call_ended`: the bot left the call, and the provider says why.

use chrono::{DateTime, Utc};
use log::*;
use sea_orm::DatabaseConnection;

use crate::error::Error;
use crate::gateway::recall_ai;
use crate::meeting_recording::{
    self as recording_api, call_ended_at, EndReason, MeetingRecordingStatus, RecordingArtifacts,
};

/// Moves the bot's recording to `Processing`, ended when the call did, and records why the
/// call ended. A redelivery, or one that arrives after the recording ended, writes nothing
/// more than the reason it may still lack, and tells the participants only when it wrote.
pub async fn handle(
    db: &DatabaseConnection,
    event_publisher: &events::EventPublisher,
    bot_id: &str,
    sub_code: Option<&str>,
    left_at: Option<DateTime<Utc>>,
) -> Result<(), Error> {
    let Some(recording) = recording_api::find_by_bot_id(db, bot_id).await? else {
        warn!("bot.call_ended: no recording for bot_id={bot_id}");
        return Ok(());
    };

    let reason = sub_code.map_or(EndReason::Other, recall_ai::end_reason);
    info!(
        "bot.call_ended: recording {} bot {bot_id} left the call: {} ({reason:?})",
        recording.id,
        sub_code.unwrap_or("no sub_code")
    );

    // A recording already `Processing` has an end time from the webhook that moved it.
    let moved = match recording.status {
        MeetingRecordingStatus::Processing => None,
        _ => {
            let ended_at = call_ended_at(reason, left_at.unwrap_or_else(Utc::now).into());
            recording_api::update_status(
                db,
                recording.id,
                MeetingRecordingStatus::Processing,
                RecordingArtifacts {
                    ended_at: Some(ended_at),
                    ..Default::default()
                },
            )
            .await?
        }
    };
    let explained = recording_api::set_end_reason(db, recording.id, reason).await?;

    if moved.is_some() || explained {
        recording_api::publish_updated(db, event_publisher, recording.coaching_session_id).await;
    }
    Ok(())
}

#[cfg(test)]
#[path = "call_ended_sqlite_tests.rs"]
mod sqlite_tests;
