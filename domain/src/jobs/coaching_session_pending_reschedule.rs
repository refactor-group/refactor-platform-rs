//! Emails each session's net reschedule once its schedule has settled.
//!
//! A session edit records a pending reschedule instead of emailing. This sweep claims the
//! rows that have come due and writes the session-rescheduled email to the email outbox,
//! moved from the start participants were last told. A row is due once the schedule has
//! been quiet for the settle period, the first unannounced change is older than the cap, or
//! the session starts within the cap.
//!
//! Each row is written in one transaction that locks the session as an edit does, writes
//! the emails of the session as locked, restamps the notice of each participant they
//! address and settles the row; a change that landed after the claim stays pending. Only
//! participants still in the session's organization are emailed, since someone who left is
//! owed nothing. The outbox owns delivery, so a written email counts as told. A failed load
//! or write releases the row to retry, up to
//! [`coaching_session_pending_reschedule::MAX_ATTEMPTS`] times, then it is given up and the
//! regular reminder is the fallback. Writing needs no Resend template; a row is dropped
//! unsent when no email can be composed, since a pending row suppresses the session's
//! reminder.
//!
//! The same sweep writes the invites owed to participants after their relationship changed
//! kind (`coaching_session_pending_invite`): one email per row, to that participant alone,
//! under the same lease, retry and give-up rules. A participant who has left the
//! organization, a session that has passed and a series with nothing left to attend are
//! owed nothing. A session's or series' invite is written to the email outbox in one
//! transaction with its `SEQUENCE` bump and the row's completion; a failed load or write
//! releases the row to retry, and a row is dropped unsent when no email can be composed. A
//! switch can owe many invites at once, so a tick claims at most [`INVITE_BATCH`] of them.
//!
//! Last, it emails the coach of each move request and each session request that has stayed
//! pending for the settle period, so a request replaced quickly by another is emailed once,
//! about the newer one. Each is written in one transaction that takes the lock its request's
//! writes take first (the session for a move request, the relationship's pair for a session
//! request) and then the request, rechecks that the coach is still owed it, and records them
//! emailed; the email is never sent once the requested start passes, nor for a move request
//! once the session starts. A move request on a session with a reschedule participants haven't
//! been told waits until they have been. A database failure leaves the request owed for the
//! next tick, until the email could no longer be sent; any other failure would recur on every
//! tick, so the request is recorded handled unemailed and logged at ERROR, and it never holds
//! back newer ones. A failed read of one kind is logged and leaves the other kind's requests to
//! be emailed. With no email to compose the step does nothing, so no request is marked emailed.
//! A tick emails at most [`COACH_NOTICE_BATCH`] coaches of each kind.
//!
//! See [`crate::jobs`] for why this is a sweep rather than an enqueued job.

use std::fmt::{Debug, Display};
use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{NaiveDateTime, TimeDelta, Utc};
use entity_api::coaching_session_pending_invite::{self, Target};
use entity_api::coaching_session_pending_reschedule::{self, Claimed, Released, Timing};
use entity_api::request::find_due_coach_notices;
use entity_api::{
    coaching_session_move_request as move_request, coaching_session_request as session_request,
};
use log::*;
use sea_orm::DatabaseConnection;
use service::config::Config;

use crate::emails;
use crate::error::{DomainErrorKind, Error, InternalErrorKind};
use crate::jobs::{count_handled, Context, FirstRun, Job, Outcome};
use crate::request::{self, CoachNotice};
use crate::Id;

/// How often the sweep looks for due rows.
const INTERVAL: Duration = Duration::from_secs(15);

/// Most pending reschedules one tick will claim.
const BATCH: u64 = 50;

/// Most owed invites one tick will claim, so a large switch drains over several ticks.
const INVITE_BATCH: u64 = 10;

/// Most coaches one tick emails about each kind of request, so a burst drains over several
/// ticks.
const COACH_NOTICE_BATCH: u64 = 20;

/// Settle period used when the configured one does not fit a `TimeDelta`.
const DEFAULT_SETTLE: TimeDelta = TimeDelta::seconds(60);

/// Cap used when the configured one does not fit a `TimeDelta`.
const DEFAULT_SETTLE_MAX: TimeDelta = TimeDelta::seconds(300);

pub struct Sweep {
    timing: Timing,
    /// Whether emails can be composed, without which no coach is emailed.
    emails_coaches: bool,
}

impl Sweep {
    /// Builds the sweep from config.
    pub fn from_config(config: &Config) -> Self {
        Self {
            timing: Timing {
                settle: delta_or(
                    config.session_reschedule_settle(),
                    DEFAULT_SETTLE,
                    "SESSION_RESCHEDULE_SETTLE_SECONDS",
                ),
                settle_max: delta_or(
                    config.session_reschedule_settle_max(),
                    DEFAULT_SETTLE_MAX,
                    "SESSION_RESCHEDULE_SETTLE_MAX_SECONDS",
                ),
                lease: coaching_session_pending_reschedule::LEASE,
            },
            emails_coaches: emails::can_compose(
                config,
                "coaching-session-pending-reschedule",
                "request emails to coaches",
            ),
        }
    }

    /// Emails the coach of each request of kind `R` owed one at `now`; returns how many it
    /// handled of those it tried. Reads none when no email can be composed; a failed read is
    /// logged and leaves them for the next tick.
    async fn notify_coaches<R: CoachNotice>(
        &self,
        ctx: &Context,
        now: NaiveDateTime,
    ) -> (u64, u64) {
        if !self.emails_coaches {
            return (0, 0);
        }
        let (db, config) = (&*ctx.db, &ctx.config);
        let due = find_due_coach_notices::<R::Table>(db, now, self.timing.settle, COACH_NOTICE_BATCH)
            .await
            .unwrap_or_else(|e| {
                warn!(
                    "[coaching-session-pending-reschedule] could not read the {}s owed a coach email: {e:?}",
                    R::LABEL
                );
                Vec::new()
            });
        let notified = count_handled(&due, |id| {
            handled(
                request::notify_coach::<R>(db, config, *id),
                format!("email {} {id}'s coach", R::LABEL),
            )
        })
        .await;
        (notified, due.len() as u64)
    }
}

/// Writes one claimed row's reschedule and settles it together; returns whether it was
/// handled. A failure releases the row to retry.
async fn enqueue_reschedule(ctx: &Context, claimed: &Claimed) -> bool {
    let id = claimed.coaching_session_id;
    match crate::coaching_session::enqueue_reschedule(&ctx.db, &ctx.config, claimed).await {
        Ok(()) => true,
        Err(e) => {
            warn!("[coaching-session-pending-reschedule] could not write session {id}'s reschedule: {e:?}");
            retry(&ctx.db, claimed).await
        }
    }
}

/// Writes one claimed owed invite and settles its row together; returns whether it was
/// handled. A stack that composes no email settles the row unsent; any other failure releases
/// it to retry.
async fn enqueue_invite(ctx: &Context, claimed: &coaching_session_pending_invite::Claimed) -> bool {
    let (db, config) = (&*ctx.db, &ctx.config);
    let written = match claimed.target {
        Target::Session(id) => {
            crate::coaching_session::enqueue_owed_invite(db, config, id, claimed).await
        }
        Target::Series(id) => {
            crate::coaching_session_series::enqueue_owed_invite(db, config, id, claimed).await
        }
    };
    match written {
        Ok(()) => true,
        Err(e)
            if matches!(
                e.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Config)
            ) =>
        {
            warn!(
                "[coaching-session-pending-reschedule] invite {:?} to {} is dropped unsent: no email can be composed: {e:?}",
                claimed.target, claimed.user_id
            );
            complete_invite(db, claimed).await
        }
        Err(e) => {
            warn!(
                "[coaching-session-pending-reschedule] could not write invite {:?} to {}: {e:?}",
                claimed.target, claimed.user_id
            );
            retry_invite(db, claimed).await
        }
    }
}

/// Whether `work` succeeded; a failure is logged as failing to `what`.
async fn handled<T, E: Debug>(
    work: impl Future<Output = Result<T, E>>,
    what: impl Display,
) -> bool {
    work.await
        .inspect_err(|e| warn!("[coaching-session-pending-reschedule] could not {what}: {e:?}"))
        .is_ok()
}

/// Converts a configured duration, falling back to `default` when it overflows.
fn delta_or(duration: Duration, default: TimeDelta, name: &str) -> TimeDelta {
    TimeDelta::from_std(duration).unwrap_or_else(|e| {
        warn!(
            "[coaching-session-pending-reschedule] {name} is out of range, using {default}: {e:?}"
        );
        default
    })
}

/// Releases a claimed row after a failed write; returns whether it was handled.
async fn retry(db: &DatabaseConnection, claimed: &Claimed) -> bool {
    let id = claimed.coaching_session_id;
    match coaching_session_pending_reschedule::release(db, claimed).await {
        Ok(Released::Retrying) => false,
        Ok(Released::GaveUp) => {
            warn!(
                "[coaching-session-pending-reschedule] giving up on session {id}; the change will not be \
                 emailed and the reminder is the fallback"
            );
            false
        }
        Ok(Released::Superseded) => {
            info!("[coaching-session-pending-reschedule] another claim took over session {id}");
            true
        }
        Err(e) => {
            warn!("[coaching-session-pending-reschedule] could not release session {id}: {e:?}");
            false
        }
    }
}

/// Drops a claimed owed invite once sent or no longer owed; returns whether it was handled.
async fn complete_invite(
    db: &DatabaseConnection,
    claimed: &coaching_session_pending_invite::Claimed,
) -> bool {
    handled(
        coaching_session_pending_invite::complete(db, claimed),
        format!("complete invite {}", claimed.id),
    )
    .await
}

/// Releases a claimed owed invite after a failed write; returns whether it was handled.
async fn retry_invite(
    db: &DatabaseConnection,
    claimed: &coaching_session_pending_invite::Claimed,
) -> bool {
    let id = claimed.id;
    match coaching_session_pending_invite::release(db, claimed).await {
        Ok(Released::Retrying) => false,
        Ok(Released::GaveUp) => {
            warn!("[coaching-session-pending-reschedule] giving up on invite {id}");
            false
        }
        Ok(Released::Superseded) => true,
        Err(e) => {
            warn!("[coaching-session-pending-reschedule] could not release invite {id}: {e:?}");
            false
        }
    }
}

#[async_trait]
impl Job for Sweep {
    fn name(&self) -> &'static str {
        "coaching-session-pending-reschedule"
    }

    fn interval(&self) -> Duration {
        INTERVAL
    }

    fn first_run(&self) -> FirstRun {
        FirstRun::Immediately
    }

    async fn run(&self, ctx: &Context) -> Result<Outcome, Error> {
        let now = Utc::now().naive_utc();
        let claimed = coaching_session_pending_reschedule::claim_due(
            &*ctx.db,
            now,
            self.timing,
            Id::new_v4(),
            BATCH,
        )
        .await?;
        let owed =
            coaching_session_pending_invite::claim(&*ctx.db, now, Id::new_v4(), INVITE_BATCH)
                .await?;

        let rescheduled = count_handled(&claimed, |row| enqueue_reschedule(ctx, row)).await;
        let invited = count_handled(&owed, |row| enqueue_invite(ctx, row)).await;
        let (moves_notified, moves) = self.notify_coaches::<move_request::Model>(ctx, now).await;
        let (asks_notified, asks) = self
            .notify_coaches::<session_request::Model>(ctx, now)
            .await;

        Ok(Outcome::partial(
            rescheduled + invited + moves_notified + asks_notified,
            (claimed.len() + owed.len()) as u64 + moves + asks,
        ))
    }
}

#[cfg(test)]
#[path = "coaching_session_pending_reschedule_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn config(args: &[&str]) -> Config {
        let mut argv = vec!["test"];
        argv.extend_from_slice(args);
        Config::from_args(argv)
    }

    #[test]
    fn from_config_reads_timing_from_config() {
        let sweep = Sweep::from_config(&config(&[
            "--session-reschedule-settle-seconds=90",
            "--session-reschedule-settle-max-seconds=600",
        ]));

        assert_eq!(sweep.timing.settle, TimeDelta::seconds(90));
        assert_eq!(sweep.timing.settle_max, TimeDelta::seconds(600));
        assert_eq!(
            sweep.timing.lease,
            coaching_session_pending_reschedule::LEASE
        );
    }
}
