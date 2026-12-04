//! Work owed after a completed scan.
//!
//! Like a React effect, an effect runs after the commit and is kept out of the commit itself,
//! with `wants` as its dependency check. Unlike one, it is durable and retried: the scan
//! records a pending row in its own transaction, so a scan that rolls back owes nothing and
//! one that commits always owes it, and the `transcript-analysis-effects` job runs it.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use entity_api::transcript_analysis_effect::{insert_batch, New};
use sea_orm::DatabaseTransaction;
use tokio::sync::Notify;

use crate::error::Error;
use crate::transcript_suggestion::{Model, Target};
use crate::Id;

pub use entity_api::transcript_analysis_effect::Claimed as PendingEffect;

/// What a completed scan stored.
pub struct Completed<'a> {
    pub transcript_analysis_id: Id,
    pub coaching_session_id: Id,
    pub target: Target,
    pub suggestions: &'a [Model],
}

/// Work owed after a completed scan: recorded in the scan's transaction, run later by the job.
#[async_trait]
pub trait Effect: Send + Sync {
    /// Stable name, stored on the row.
    fn name(&self) -> &'static str;

    /// Whether this scan needs this effect.
    ///
    /// Pure: no reads, since it runs inside the scan's transaction.
    fn wants(&self, completed: &Completed<'_>) -> bool;

    /// Does the work inside the job's transaction.
    ///
    /// The job completes the row in the same transaction, so the work and the completion
    /// commit together or not at all.
    async fn run(&self, txn: &DatabaseTransaction, pending: &PendingEffect) -> Result<(), Error>;
}

/// The registered effects, and the signal that wakes the job running them.
pub struct Effects {
    effects: Vec<Arc<dyn Effect>>,
    ready: Arc<Notify>,
}

impl Effects {
    /// Registers `effects`; each needs its own name, since a row finds its effect by name.
    pub fn new(effects: Vec<Arc<dyn Effect>>) -> Self {
        Self {
            effects,
            ready: Arc::new(Notify::new()),
        }
    }

    /// Records a row for each effect that wants `completed`; returns how many.
    pub async fn enqueue(
        &self,
        txn: &DatabaseTransaction,
        completed: &Completed<'_>,
    ) -> Result<usize, Error> {
        let rows = self
            .effects
            .iter()
            .filter(|effect| effect.wants(completed))
            .map(|effect| New {
                transcript_analysis_id: completed.transcript_analysis_id,
                effect: effect.name().to_string(),
            })
            .collect();
        let inserted = insert_batch(txn, rows, Utc::now().naive_utc()).await?;
        // A batch holds one row per registered effect, far below `usize`.
        Ok(usize::try_from(inserted).unwrap_or(usize::MAX))
    }

    /// Wakes the job so rows committed just now run at once.
    ///
    /// `notify_one` keeps a permit while the job is busy, so a wake during a run is not lost.
    pub fn wake(&self) {
        self.ready.notify_one();
    }

    /// The signal [`Effects::wake`] sends, for the job's `wake_on`.
    pub fn ready(&self) -> Arc<Notify> {
        Arc::clone(&self.ready)
    }

    /// The registered effect named `name`, if any.
    pub fn find(&self, name: &str) -> Option<&Arc<dyn Effect>> {
        self.effects.iter().find(|effect| effect.name() == name)
    }
}

#[cfg(test)]
#[path = "effect_sqlite_tests.rs"]
mod sqlite_tests;
