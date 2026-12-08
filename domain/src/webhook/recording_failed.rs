use crate::error::Error;
use crate::meeting_recording as recording_api;
use events::EventPublisher;
use log::*;
use sea_orm::DatabaseConnection;

/// Fails the bot's recording with the provider's `error_message`, for a `bot.fatal` or
/// `recording.failed` webhook. A recording that already ended is left alone.
pub async fn handle(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    bot_id: &str,
    error_message: Option<String>,
) -> Result<(), Error> {
    let Some(recording) = recording_api::find_by_bot_id(db, bot_id).await? else {
        warn!("bot.fatal/recording.failed: no recording for bot_id={bot_id}");
        return Ok(());
    };

    match recording_api::fail_unless_ended(db, recording.id, error_message, None).await? {
        Some(_) => {
            recording_api::publish_updated(db, event_publisher, recording.coaching_session_id).await
        }
        None => debug!(
            "bot.fatal/recording.failed: recording {} already ended; left alone",
            recording.id
        ),
    }

    Ok(())
}
