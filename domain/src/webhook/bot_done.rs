use crate::meeting_recording::{self as recording_api, Settler};
use log::*;
use sea_orm::DatabaseConnection;
use std::sync::Arc;

/// Settles the recording of a bot that just finished, after its status moved to `Processing`.
///
/// Recall.ai sends no `recording.*` webhook when a bot never recorded, so without this the
/// recording would wait in `Processing` forever. Best-effort: a recording that cannot be
/// settled now is left for the stall sweep.
pub(crate) async fn handle(db: &Arc<DatabaseConnection>, settler: Option<Settler>, bot_id: &str) {
    let Some(settler) = settler else {
        return;
    };

    let recording = match recording_api::find_by_bot_id(db, bot_id).await {
        Ok(Some(recording)) => recording,
        Ok(None) => return,
        Err(e) => {
            warn!("bot.done: could not load the recording for bot_id={bot_id}: {e:?}");
            return;
        }
    };

    if let Err(e) = settler.settle(db, &recording).await {
        warn!(
            "bot.done: recording {} left for the stall sweep: {e:?}",
            recording.id
        );
    }
}

#[cfg(test)]
#[path = "bot_done_sqlite_tests.rs"]
mod sqlite_tests;
