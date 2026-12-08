//! Settles recordings whose provider webhooks never came.
//!
//! A recording waits on Recall.ai webhooks to leave each status. When one is lost, or never
//! sent because the bot recorded nothing, the recording would wait forever. Each tick finds
//! recordings unchanged for longer than the stall timeout and asks the provider what became
//! of their bots. Nothing is failed without the provider's word, and every write is
//! conditional on the recording not having ended, so replicas and late webhooks are safe.
//!
//! See [`crate::jobs`] for why this is a sweep rather than an enqueued job.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use futures::future::join_all;
use log::*;
use meeting_ai::traits::{recording_bot, transcription as transcription_trait};
use service::config::Config;

use crate::error::Error;
use crate::events::EventPublisher;
use crate::jobs::{Context, FirstRun, Job, Outcome};
use crate::meeting_recording::{claim_stalled, Settler};

/// Time between ticks.
const INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Most recordings one tick checks; each is a provider lookup.
const MAX_PER_TICK: u64 = 25;

/// The meeting recording stall sweep.
pub struct Sweep {
    settler: Settler,
    stalled_after: TimeDelta,
}

impl Sweep {
    /// Builds the sweep, or `None` when no recording bot provider is configured.
    pub fn new(
        config: &Config,
        recording_bot: Option<Arc<dyn recording_bot::Provider>>,
        transcription: Option<Arc<dyn transcription_trait::Provider>>,
        publisher: EventPublisher,
    ) -> Option<Self> {
        let stalled_after = TimeDelta::from_std(config.meeting_recording_stall_timeout())
            .inspect_err(|e| warn!("[meeting-recording-stall] timeout out of range, disabled: {e}"))
            .ok()?;

        Some(Self {
            settler: Settler::new(recording_bot, transcription, publisher)?,
            stalled_after,
        })
    }
}

#[async_trait]
impl Job for Sweep {
    fn name(&self) -> &'static str {
        "meeting-recording-stall"
    }

    fn interval(&self) -> Duration {
        INTERVAL
    }

    fn first_run(&self) -> FirstRun {
        FirstRun::Immediately
    }

    async fn run(&self, ctx: &Context) -> Result<Outcome, Error> {
        let unchanged_since = Utc::now() - self.stalled_after;
        let stalled = claim_stalled(&ctx.db, unchanged_since.into(), MAX_PER_TICK).await?;
        if stalled.is_empty() {
            return Ok(Outcome::IDLE);
        }

        let settled = join_all(stalled.iter().map(|recording| async {
            self.settler
                .settle(&ctx.db, recording)
                .await
                .inspect_err(|e| {
                    warn!(
                        "[meeting-recording-stall] could not settle recording {}: {e:?}",
                        recording.id
                    )
                })
                .is_ok()
        }))
        .await;

        let processed = settled.iter().filter(|ok| **ok).count() as u64;
        Ok(Outcome::partial(processed, stalled.len() as u64))
    }
}

#[cfg(test)]
#[path = "meeting_recording_stall_sqlite_tests.rs"]
mod sqlite_tests;
