//! Writes each reminded participant's reminder of an upcoming coaching session to the email
//! outbox.
//!
//! Each tick claims the sessions whose start has entered the lead window, one claim per
//! participant the relationship's rules remind: the coachee, and both colleagues. "Due" is
//! re-derived from the sessions table every tick, so a reschedule, a cancellation, or a
//! session booked five minutes ago all take effect on the next tick with no work from the
//! code paths that made the change:
//!
//! - **Rescheduled.** The claim holds the start it was written for, so a moved session no
//!   longer matches its own claim and becomes due again. Each recipient gets a fresh
//!   reminder for the new time.
//! - **Cancelled.** The row is gone, so nothing is due. No queued job survives to fire
//!   against a session that no longer exists.
//! - **Booked on short notice.** A session starting less than the lead time after it was
//!   booked is not reminded: the scheduled-session email already gave that heads-up, and
//!   a reminder minutes later would repeat it. The test is against the notice the
//!   recipient currently has, `date - created_at`, so moving such a session far enough
//!   out restores it. That is the point rather than a leak: by the time it comes round
//!   again the original email is days old and says the wrong time.
//!
//! Each claim is then settled in its own transaction, which locks the session as an edit
//! does, checks the claim still holds, and either writes the reminder to the outbox and
//! keeps the claim or, for a session that moved after the claim, releases it. A recipient
//! no longer in the organization has the claim released; one their relationship does not
//! remind keeps it unsent. A reminder that fails to render or write releases its claim to
//! retry next tick; a stack that composes no email keeps it unsent. The outbox owns
//! delivery, so a written reminder counts as sent.
//!
//! See [`crate::jobs`] for why this is a sweep rather than an enqueued job.

use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use log::*;
use service::config::Config;

use crate::coaching_session::{self, DueReminder};
use crate::emails;
use crate::error::{DomainErrorKind, Error, InternalErrorKind};
use crate::jobs::{Context, FirstRun, Job, Outcome};

/// Most reminders one tick will claim, bounding the work a tick does. A backlog (first run
/// after a long outage, say) drains over several ticks; rows past the cap stay due.
const MAX_PER_TICK: u64 = 200;

#[cfg(all(test, feature = "mock"))]
#[path = "session_reminder_tests.rs"]
mod mock_tests;

#[cfg(test)]
#[path = "session_reminder_sqlite_tests.rs"]
mod sqlite_tests;

pub struct Sweep {
    /// How far ahead of a session its reminder goes out.
    lead: chrono::Duration,
    interval: Duration,
}

impl Sweep {
    /// Builds the sweep from config, or `None`, warning once which setting is missing, when
    /// reminders cannot be composed or the lead time is out of range.
    pub fn from_config(config: &Config) -> Option<Self> {
        if !emails::can_compose(config) {
            warn!("[session-reminder] FRONTEND_BASE_URL is not set, reminders disabled");
            return None;
        }
        let lead = chrono::Duration::from_std(config.session_reminder_lead())
            .inspect_err(|e| {
                warn!("[session-reminder] SESSION_REMINDER_LEAD_HOURS is out of range, reminders disabled: {e:?}")
            })
            .ok()?;
        Some(Self {
            lead,
            interval: config.session_reminder_poll_interval(),
        })
    }
}

/// Writes one claimed reminder; returns whether it was handled. A stack that composes no
/// email keeps the claim unsent; any other failure releases it to retry.
async fn enqueue(ctx: &Context, reminder: &DueReminder) -> bool {
    let (session, user) = (reminder.session.id, reminder.recipient_id);
    match coaching_session::enqueue_reminder(&ctx.db, &ctx.config, reminder).await {
        Ok(()) => true,
        Err(e)
            if matches!(
                e.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Config)
            ) =>
        {
            warn!("[session-reminder] session {session} to user {user} is dropped unsent: no email can be composed: {e:?}");
            true
        }
        Err(e) => {
            warn!("[session-reminder] could not write session {session} to user {user}: {e:?}");
            release(ctx, reminder).await;
            false
        }
    }
}

/// Hands a claim back so a later tick retries it. A claim left in place means the reminder
/// is never written and nothing says so, hence the warning.
async fn release(ctx: &Context, reminder: &DueReminder) {
    let (session, user) = (reminder.session.id, reminder.recipient_id);
    if let Err(e) =
        coaching_session::release_reminder_claim(&*ctx.db, session, user, reminder.claim_id).await
    {
        warn!("[session-reminder] could not release session {session} for user {user}; it will not be retried: {e:?}");
    }
}

#[async_trait]
impl Job for Sweep {
    fn name(&self) -> &'static str {
        "session-reminder"
    }

    fn interval(&self) -> Duration {
        self.interval
    }

    /// Sessions that came due while the process was down are still worth reminding
    /// about, so the first sweep runs at startup rather than a poll interval later.
    fn first_run(&self) -> FirstRun {
        FirstRun::Immediately
    }

    async fn run(&self, ctx: &Context) -> Result<Outcome, Error> {
        let due = coaching_session::claim_due_reminders(
            &*ctx.db,
            Utc::now().naive_utc(),
            self.lead,
            MAX_PER_TICK,
        )
        .await?;
        if due.is_empty() {
            return Ok(Outcome::IDLE);
        }

        let mut handled = 0;
        for reminder in &due {
            if enqueue(ctx, reminder).await {
                handled += 1;
            }
        }
        Ok(Outcome::partial(handled, due.len() as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(args: &[&str]) -> Config {
        let mut argv = vec!["test", "--frontend-base-url=https://app.example.com"];
        argv.extend_from_slice(args);
        Config::from_args(argv)
    }

    /// Without a frontend URL no reminder can be composed, so the sweep is not scheduled
    /// rather than waking every few minutes to log the same config error.
    #[test]
    fn from_config_is_none_without_a_frontend_url() {
        assert!(Sweep::from_config(&Config::from_args(["test"])).is_none());
    }

    #[test]
    fn from_config_reads_lead_and_interval() {
        let sweep = Sweep::from_config(&config(&[
            "--session-reminder-lead-hours=48",
            "--session-reminder-poll-minutes=5",
        ]))
        .expect("a frontend URL should produce a sweep");

        assert_eq!(sweep.lead, chrono::Duration::hours(48));
        assert_eq!(sweep.interval, Duration::from_secs(5 * 60));
    }

    #[test]
    fn from_config_defaults_to_a_24_hour_lead() {
        let sweep =
            Sweep::from_config(&config(&[])).expect("a frontend URL should produce a sweep");

        assert_eq!(sweep.lead, chrono::Duration::hours(24));
    }

    /// A zero poll interval would spin the sweep into a tight loop against the database,
    /// and a zero lead would make every session permanently out of window. Config clamps
    /// both; assert the clamp survives the trip through `from_config`.
    #[test]
    fn from_config_clamps_zeroes_to_something_survivable() {
        let sweep = Sweep::from_config(&config(&[
            "--session-reminder-lead-hours=0",
            "--session-reminder-poll-minutes=0",
        ]))
        .expect("a frontend URL should produce a sweep");

        assert_eq!(sweep.lead, chrono::Duration::hours(1));
        assert_eq!(sweep.interval, Duration::from_secs(60));
    }
}
