//! Writes each assignee's reminder of the open actions due tomorrow to the email outbox.
//!
//! An action due on day D, in its assignee's zone, is reminded from the start of their
//! working hours on D-1 until D begins. Each tick re-derives what is due from the actions
//! table, so a completed action, a moved due date or a removed assignee takes effect on the
//! next tick with no work from the code paths that made the change:
//!
//! - **Due date moved.** The claim holds the due date it was written for, so a moved action no
//!   longer matches its claim and becomes due again for its new day.
//! - **Created after the reminder time.** Not reminded: it was just agreed, and the person
//!   who made it already knows.
//! - **Overdue.** Never reminded; the window closes when the due day begins.
//!
//! One email per assignee and organization lists everything due tomorrow. Each email's
//! claims are settled in their own transaction, which locks them, rereads the actions, writes
//! the email for those still owed and releases the rest. A failure releases the email's claims
//! to retry next tick. The outbox owns delivery, so a written reminder counts as sent.
//!
//! See [`crate::jobs`] for why this is a sweep rather than an enqueued job.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use entity_api::action_due_reminder::{self, Candidate, Claim};
use entity_api::user::zone_or_utc;
use log::*;
use sea_orm::{DatabaseConnection, TransactionTrait};
use service::config::Config;

use crate::emails::{self, ActionsDueNotice, DueActionFacts};
use crate::error::Error;
use crate::jobs::{Context, FirstRun, Job, Outcome};
use crate::{user_notification_settings, Id};

/// How often the sweep looks for due reminders.
const INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Most reminders one tick claims; the rest stay due for the next tick.
const MAX_PER_TICK: usize = 200;

/// Most candidates one tick reads. Wider than [`MAX_PER_TICK`] since most in the coarse
/// window are not yet due in their assignee's zone.
const CANDIDATES_PER_TICK: u64 = 2_000;

/// The longest a local time can be skipped by a zone's clock change, in minutes.
const LONGEST_GAP_MINUTES: i64 = 24 * 60;

#[cfg(test)]
#[path = "action_due_reminder_sqlite_tests.rs"]
mod sqlite_tests;

pub struct Sweep;

impl Sweep {
    /// The sweep, or `None`, warning once, when no reminder can be composed.
    pub fn from_config(config: &Config) -> Option<Self> {
        if !emails::can_compose(config) {
            warn!("[action-due-reminder] FRONTEND_BASE_URL is not set, reminders disabled");
            return None;
        }
        Some(Self)
    }
}

#[async_trait]
impl Job for Sweep {
    fn name(&self) -> &'static str {
        "action-due-reminder"
    }

    fn interval(&self) -> Duration {
        INTERVAL
    }

    /// Reminders that came due while the process was down are still worth sending.
    fn first_run(&self) -> FirstRun {
        FirstRun::Immediately
    }

    async fn run(&self, ctx: &Context) -> Result<Outcome, Error> {
        tick(ctx, Utc::now()).await
    }
}

/// One tick at `now`: claims every reminder owed and writes one email per assignee and
/// organization. Counts emails.
async fn tick(ctx: &Context, now: DateTime<Utc>) -> Result<Outcome, Error> {
    let candidates =
        action_due_reminder::find_candidates(&*ctx.db, now.into(), CANDIDATES_PER_TICK).await?;
    let user_ids: Vec<Id> = candidates
        .iter()
        .map(|c| c.user_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let enabled: HashSet<Id> = user_notification_settings::find_by_user_ids(&*ctx.db, &user_ids)
        .await?
        .into_iter()
        .filter(|settings| settings.action_due_reminder_email_enabled)
        .map(|settings| settings.user_id)
        .collect();
    let owed: Vec<Candidate> = candidates
        .into_iter()
        .filter(|c| enabled.contains(&c.user_id) && is_owed(c, now))
        .take(MAX_PER_TICK)
        .collect();
    if owed.is_empty() {
        return Ok(Outcome::IDLE);
    }

    let claims = action_due_reminder::claim(
        &*ctx.db,
        owed.iter().map(|c| (c.action_id, c.user_id, c.due_by)),
    )
    .await?;
    let emails = by_email(claims, &owed);
    let attempted = emails.len() as u64;
    let mut handled = 0;
    for ((user_id, organization_id), due) in &emails {
        if settle(ctx, *user_id, *organization_id, due).await {
            handled += 1;
        }
    }
    Ok(Outcome::partial(handled, attempted))
}

/// Each claim beside the candidate it was made for, grouped by (assignee, organization).
fn by_email(
    claims: Vec<Claim>,
    owed: &[Candidate],
) -> BTreeMap<(Id, Id), Vec<(Claim, &Candidate)>> {
    claims
        .into_iter()
        .filter_map(|claim| {
            owed.iter()
                .find(|c| c.action_id == claim.action_id && c.user_id == claim.user_id)
                .map(|candidate| (claim, candidate))
        })
        .fold(BTreeMap::new(), |mut emails, (claim, candidate)| {
            emails
                .entry((candidate.user_id, candidate.organization_id))
                .or_insert_with(Vec::new)
                .push((claim, candidate));
            emails
        })
}

/// Writes one assignee's email in one organization; returns whether it was handled. A failure
/// releases its claims so the next tick retries it.
async fn settle(
    ctx: &Context,
    user_id: Id,
    organization_id: Id,
    due: &[(Claim, &Candidate)],
) -> bool {
    let claim_ids: Vec<Id> = due.iter().map(|(claim, _)| claim.claim_id).collect();
    match write(ctx, user_id, organization_id, due).await {
        Ok(()) => true,
        Err(e) => {
            error!("[action-due-reminder] could not write user {user_id}'s reminder in organization {organization_id}: {e:?}");
            if let Err(release) = action_due_reminder::release(&*ctx.db, &claim_ids).await {
                warn!("[action-due-reminder] could not release user {user_id}'s claims; they will not be retried: {release:?}");
            }
            false
        }
    }
}

/// Locks `due`'s claims, keeps the actions still open, assigned and due when claimed, writes
/// their email and releases the rest, in one transaction.
async fn write(
    ctx: &Context,
    user_id: Id,
    organization_id: Id,
    due: &[(Claim, &Candidate)],
) -> Result<(), Error> {
    let other_ids: Vec<Id> = due
        .iter()
        .map(|(_, c)| other_participant(c))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let notice =
        ActionsDueNotice::load(&*ctx.db, &ctx.config, user_id, organization_id, &other_ids).await?;

    let txn = begin(&ctx.db).await?;
    let claim_ids: Vec<Id> = due.iter().map(|(claim, _)| claim.claim_id).collect();
    let held: HashSet<Id> = action_due_reminder::lock(&txn, &claim_ids)
        .await?
        .into_iter()
        .map(|claim| claim.claim_id)
        .collect();
    let action_ids: Vec<Id> = due.iter().map(|(claim, _)| claim.action_id).collect();
    let current = action_due_reminder::find_open_assigned(&txn, user_id, &action_ids).await?;
    let (owed, stale): (Vec<_>, Vec<_>) = due
        .iter()
        .filter(|(claim, _)| held.contains(&claim.claim_id))
        .partition(|(claim, _)| current.contains(&(claim.action_id, Some(claim.sent_for_due))));
    let stale_ids: Vec<Id> = stale.iter().map(|(claim, _)| claim.claim_id).collect();
    action_due_reminder::release(&txn, &stale_ids).await?;
    let facts: Vec<DueActionFacts<'_>> = owed.iter().map(|(_, c)| facts(c)).collect();
    notice.enqueue(&txn, &facts).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(())
}

async fn begin(db: &DatabaseConnection) -> Result<sea_orm::DatabaseTransaction, Error> {
    Ok(db.begin().await.map_err(entity_api::error::Error::from)?)
}

/// What the email says about `candidate`.
fn facts(candidate: &Candidate) -> DueActionFacts<'_> {
    DueActionFacts {
        body: candidate.body.as_deref(),
        goal_title: candidate.goal_title.as_deref(),
        due_by: candidate.due_by.with_timezone(&Utc),
        coaching_session_id: candidate.coaching_session_id,
        other_id: other_participant(candidate),
    }
}

/// The participant of `candidate`'s relationship who is not its assignee, or the assignee
/// when they hold both seats.
fn other_participant(candidate: &Candidate) -> Id {
    match candidate.coach_id == candidate.user_id {
        true => candidate.coachee_id,
        false => candidate.coach_id,
    }
}

/// Whether `candidate` is owed its reminder at `now`: inside its window, and created before
/// the window opened.
fn is_owed(candidate: &Candidate, now: DateTime<Utc>) -> bool {
    window(
        candidate.due_by.with_timezone(&Utc),
        zone_or_utc(&candidate.timezone),
        candidate.working_hours_start,
    )
    .is_some_and(|window| {
        window.contains(&now) && candidate.created_at.with_timezone(&Utc) < window.start
    })
}

/// When the reminder of an action due at `due_by` goes out to an assignee in `zone` whose
/// working day starts at `start`: from `start` on the day before the due day until the due
/// day begins, both read in `zone`. `None` only at the edge of the calendar.
fn window(due_by: DateTime<Utc>, zone: Tz, start: NaiveTime) -> Option<Range<DateTime<Utc>>> {
    let due_day = due_by.with_timezone(&zone).date_naive();
    let opens = local(zone, due_day.pred_opt()?.and_time(start))?;
    let closes = local(zone, due_day.and_time(NaiveTime::MIN))?;
    Some(opens..closes)
}

/// The instant `time` reads in `zone`: the earlier when a clock change repeats it, and the
/// first time after the gap when one skips it.
fn local(zone: Tz, time: NaiveDateTime) -> Option<DateTime<Utc>> {
    (0..=LONGEST_GAP_MINUTES).find_map(|minutes| {
        zone.from_local_datetime(&(time + TimeDelta::minutes(minutes)))
            .earliest()
            .map(|at| at.with_timezone(&Utc))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .expect("a valid instant")
    }

    fn at(h: u32, min: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, min, 0).expect("a valid time")
    }

    fn zone(name: &str) -> Tz {
        name.parse().expect("a known zone")
    }

    #[test]
    fn the_window_opens_the_working_morning_before_and_closes_at_local_midnight() {
        // Due Thursday 2026-03-05 15:00 in Chicago (CST, UTC-6).
        let window = window(utc(2026, 3, 5, 21, 0), zone("America/Chicago"), at(9, 0));

        assert_eq!(window, Some(utc(2026, 3, 4, 15, 0)..utc(2026, 3, 5, 6, 0)));
    }

    #[test]
    fn the_due_day_is_read_in_the_assignees_zone() {
        // 03:00 UTC on the 6th is still the evening of the 5th in New York.
        let window = window(utc(2026, 3, 6, 3, 0), zone("America/New_York"), at(8, 0));

        assert_eq!(window, Some(utc(2026, 3, 4, 13, 0)..utc(2026, 3, 5, 5, 0)));
    }

    #[test]
    fn a_window_across_the_spring_forward_takes_each_end_in_its_own_offset() {
        // US clocks spring forward 2026-03-08; due the 9th, so the window opens in EST
        // and closes in EDT.
        let window = window(utc(2026, 3, 9, 16, 0), zone("America/New_York"), at(9, 0));

        assert_eq!(window, Some(utc(2026, 3, 8, 13, 0)..utc(2026, 3, 9, 4, 0)));
    }

    #[test]
    fn a_working_start_skipped_by_the_spring_forward_opens_after_the_gap() {
        // 02:30 does not exist in New York on 2026-03-08; the window opens at 03:00 EDT.
        let window = window(utc(2026, 3, 9, 16, 0), zone("America/New_York"), at(2, 30));

        assert_eq!(window.map(|w| w.start), Some(utc(2026, 3, 8, 7, 0)));
    }

    #[test]
    fn a_working_start_repeated_by_the_fall_back_opens_at_its_first_occurrence() {
        // 01:30 happens twice in New York on 2026-11-01; the first is EDT, 05:30 UTC.
        let window = window(utc(2026, 11, 2, 16, 0), zone("America/New_York"), at(1, 30));

        assert_eq!(window.map(|w| w.start), Some(utc(2026, 11, 1, 5, 30)));
    }

    #[test]
    fn a_due_day_whose_midnight_is_skipped_closes_when_it_begins() {
        // Santiago springs forward at midnight on 2026-09-06: the day begins at 01:00 -03.
        let window = window(utc(2026, 9, 6, 15, 0), zone("America/Santiago"), at(9, 0));

        assert_eq!(window.map(|w| w.end), Some(utc(2026, 9, 6, 4, 0)));
    }

    #[test]
    fn a_due_date_on_new_years_day_opens_on_new_years_eve() {
        let window = window(utc(2027, 1, 1, 12, 0), chrono_tz::UTC, at(8, 0));

        assert_eq!(window, Some(utc(2026, 12, 31, 8, 0)..utc(2027, 1, 1, 0, 0)));
    }

    #[test]
    fn a_due_date_on_the_first_of_a_month_opens_on_the_last_day_of_the_one_before() {
        let window = window(utc(2026, 3, 1, 12, 0), chrono_tz::UTC, at(8, 0));

        assert_eq!(window.map(|w| w.start), Some(utc(2026, 2, 28, 8, 0)));
    }

    #[test]
    fn an_unskipped_local_time_reads_as_itself() {
        let time = NaiveDate::from_ymd_opt(2026, 7, 1)
            .and_then(|d| d.and_hms_opt(9, 0, 0))
            .expect("a valid time");

        assert_eq!(
            local(zone("Europe/London"), time),
            Some(utc(2026, 7, 1, 8, 0))
        );
    }
}
