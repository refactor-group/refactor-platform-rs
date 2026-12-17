//! `bot.call_ended`: the bot left the call, and the provider says why.

use chrono::{DateTime, Utc};
use log::*;
use sea_orm::DatabaseConnection;

use crate::error::Error;
use crate::gateway::recall_ai::{self, CallEnd};
use crate::meeting_recording::{self as recording_api, EndReason};

/// Longest sub-code logged as given; Recall.ai's are far shorter.
const LOGGED_SUB_CODE_CHARS: usize = 64;

/// Records the call's end on the bot's recording, in one locked write: a recording still in
/// progress moves to `Processing`, ended when the call did; it gets the reason unless it has
/// one. A redelivery changes nothing, and the participants are told only of a change.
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

    let CallEnd { reason, bot_stayed } = sub_code.map_or(
        CallEnd {
            reason: EndReason::Other,
            bot_stayed: chrono::TimeDelta::zero(),
        },
        recall_ai::call_end,
    );
    info!(
        "bot.call_ended: recording {} bot {bot_id} left the call: {:?} ({reason:?})",
        recording.id,
        sub_code.map(|code| code.chars().take(LOGGED_SUB_CODE_CHARS).collect::<String>())
    );

    let ended_at = left_at.map(|left| (left - bot_stayed).into());
    if recording_api::record_call_end(db, recording.id, ended_at, reason).await? {
        recording_api::publish_updated(db, event_publisher, recording.coaching_session_id).await;
    }
    Ok(())
}

#[cfg(test)]
#[path = "call_ended_sqlite_tests.rs"]
mod sqlite_tests;
