//! Runs the effects completed scans owe, and purges the ones that failed for good.
//!
//! A scan records each pending effect in its own transaction and wakes this job once it
//! commits; the job also runs at startup and on a tick, for retries, lapsed leases and rows
//! another replica wrote. Each run claims due rows under a lease until a batch comes back
//! short. Each row runs in its own transaction with its completion, so the effect's writes
//! and the row's removal commit together, and a row whose claim was retaken rolls back.
//! See `crate::transcript_suggestion::effect`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use entity_api::transcript_analysis_effect::{self, purge};
use log::*;
use sea_orm::{DatabaseConnection, TransactionTrait};
use tokio::sync::Notify;

use crate::email_outbox::RetryPolicy;
use crate::error::Error;
use crate::jobs::{Context, FirstRun, Job, Outcome};
use crate::transcript_suggestion::effect::{Effect, Effects, PendingEffect};
use crate::Id;

/// The backstop between wakes.
const INTERVAL: Duration = Duration::from_secs(60);

/// Most rows one claim takes.
const BATCH: u64 = 10;

/// Attempts a row gets before it is failed for good.
const MAX_ATTEMPTS: i16 = 5;

/// How often failed rows are purged.
const PURGE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How long a failed row is kept, long enough to look into after an alert.
const FAILED_RETENTION: TimeDelta = TimeDelta::days(90);

/// Stored on a row whose effect this build does not know.
const UNKNOWN_EFFECT: &str = "unknown effect";

/// Age past which a row naming an unknown effect is failed, so it is purged and alerts.
const UNKNOWN_EFFECT_MAX_AGE: TimeDelta = TimeDelta::hours(24);

/// Runs due effects with the registered [`Effects`].
pub struct Sweep {
    effects: Arc<Effects>,
    policy: RetryPolicy,
}

impl Sweep {
    /// A sweep running `effects`, woken by their `wake`.
    pub fn new(effects: Arc<Effects>) -> Self {
        Self {
            effects,
            policy: RetryPolicy::default(),
        }
    }

    /// Runs and settles one claimed row; true when its effect ran and the row completed.
    async fn settle(&self, db: &DatabaseConnection, pending: &PendingEffect) -> bool {
        let Some(effect) = self.effects.find(&pending.effect) else {
            self.set_aside_unknown(db, pending).await;
            return false;
        };
        match attempt(db, effect.as_ref(), pending).await {
            Ok(true) => true,
            Ok(false) => {
                info!(
                    "[transcript-analysis-effects] {} {} was retaken before it completed",
                    pending.effect, pending.id
                );
                false
            }
            Err(e) => {
                // The kind only: an effect's message may name what it was writing.
                let kind = format!("domain error: {}", e.error_kind.label());
                if pending.attempts >= MAX_ATTEMPTS {
                    error!(
                        "[transcript-analysis-effects] {} {} failed: {kind}",
                        pending.effect, pending.id
                    );
                    let failed = transcript_analysis_effect::fail(
                        db,
                        pending,
                        Utc::now().naive_utc(),
                        &kind,
                    )
                    .await;
                    log_unrecorded(pending, "failure", failed);
                } else {
                    warn!(
                        "[transcript-analysis-effects] {} {} attempt {} will be retried: {kind}",
                        pending.effect, pending.id, pending.attempts
                    );
                    let wait = self.policy.backoff(pending.attempts, None);
                    release_after(db, pending, wait, &kind, false).await;
                }
                false
            }
        }
    }

    /// Fails a row naming an unknown effect once it is a day old; until then releases it
    /// without spending an attempt, waiting as long as it has been owed, within the policy.
    async fn set_aside_unknown(&self, db: &DatabaseConnection, pending: &PendingEffect) {
        let now = Utc::now().naive_utc();
        let age = now - pending.created_at;
        if age > UNKNOWN_EFFECT_MAX_AGE {
            error!(
                "[transcript-analysis-effects] {} {} failed: {UNKNOWN_EFFECT}",
                pending.effect, pending.id
            );
            let failed = transcript_analysis_effect::fail(db, pending, now, UNKNOWN_EFFECT).await;
            log_unrecorded(pending, "failure", failed);
            return;
        }
        // Likely a rollback past the build that added it; it runs once that build is back.
        warn!(
            "[transcript-analysis-effects] {} {} is not a known effect; released for later",
            pending.effect, pending.id
        );
        let wait = age.clamp(self.policy.base, self.policy.cap);
        release_after(db, pending, wait, UNKNOWN_EFFECT, true).await;
    }
}

/// Releases a held row for a later attempt after `wait`, giving back its attempt when
/// `give_back_attempt`.
async fn release_after(
    db: &DatabaseConnection,
    pending: &PendingEffect,
    wait: TimeDelta,
    error: &str,
    give_back_attempt: bool,
) {
    let now = Utc::now().naive_utc();
    let released =
        transcript_analysis_effect::release(db, pending, now, now + wait, error, give_back_attempt)
            .await;
    log_unrecorded(pending, "release", released);
}

/// Runs `effect` for `pending` and completes the row in one transaction; false, with nothing
/// written, when the claim was lost.
async fn attempt(
    db: &DatabaseConnection,
    effect: &dyn Effect,
    pending: &PendingEffect,
) -> Result<bool, Error> {
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    if let Err(e) = effect.run(&txn, pending).await {
        txn.rollback()
            .await
            .map_err(entity_api::error::Error::from)?;
        return Err(e);
    }
    if !transcript_analysis_effect::complete(&txn, pending).await? {
        txn.rollback()
            .await
            .map_err(entity_api::error::Error::from)?;
        return Ok(false);
    }
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(true)
}

/// Logs a transition that was not written; the row's lease lapses and it runs again.
fn log_unrecorded(
    pending: &PendingEffect,
    transition: &str,
    written: Result<bool, entity_api::error::Error>,
) {
    match written {
        Ok(true) => {}
        Ok(false) => info!(
            "[transcript-analysis-effects] {} {} was retaken before its {transition} was recorded",
            pending.effect, pending.id
        ),
        Err(e) => warn!(
            "[transcript-analysis-effects] recording the {transition} of {} {} failed; its \
             lease will lapse and it will run again: {e:?}",
            pending.effect, pending.id
        ),
    }
}

#[async_trait]
impl Job for Sweep {
    fn name(&self) -> &'static str {
        "transcript-analysis-effects"
    }

    fn interval(&self) -> Duration {
        INTERVAL
    }

    /// Rows a restart left are owed now.
    fn first_run(&self) -> FirstRun {
        FirstRun::Immediately
    }

    fn wake_on(&self) -> Option<Arc<Notify>> {
        Some(self.effects.ready())
    }

    async fn run(&self, ctx: &Context) -> Result<Outcome, Error> {
        let (mut processed, mut attempted) = (0, 0);
        // A settled row is gone, released into the future or failed, so each claim moves on.
        loop {
            let claimed = transcript_analysis_effect::claim(
                &*ctx.db,
                Utc::now().naive_utc(),
                self.policy.lease,
                BATCH,
                Id::new_v4(),
            )
            .await?;
            for pending in &claimed {
                attempted += 1;
                processed += u64::from(self.settle(&ctx.db, pending).await);
            }
            if (claimed.len() as u64) < BATCH {
                return Ok(Outcome::partial(processed, attempted));
            }
        }
    }
}

/// Deletes failed rows after [`FAILED_RETENTION`].
#[derive(Default)]
pub struct Purge;

#[async_trait]
impl Job for Purge {
    fn name(&self) -> &'static str {
        "transcript-analysis-effects-purge"
    }

    fn interval(&self) -> Duration {
        PURGE_INTERVAL
    }

    async fn run(&self, ctx: &Context) -> Result<Outcome, Error> {
        purge(&*ctx.db, Utc::now().naive_utc() - FAILED_RETENTION)
            .await
            .map(Outcome::processed)
            .map_err(Into::into)
    }
}

#[cfg(test)]
#[path = "transcript_analysis_effects_sqlite_tests.rs"]
mod sqlite_tests;
