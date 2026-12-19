//! Writes each assignee's reminder of the open actions due tomorrow to the email outbox.
//!
//! An action due on day D, in its assignee's zone, is reminded from the start of their
//! working hours on D-1 until D begins. Each tick re-derives what is due from the actions
//! table, so a completed action, a moved due date or a removed assignee takes effect on the
//! next tick with no work from the code paths that made the change:
//!
//! - **Due day moved.** The record holds the day it was sent for, so an action moved to
//!   another day becomes due again for it; one moved within its day does not.
//! - **Created after the reminder time.** Not reminded: it was just agreed, and the person
//!   who made it already knows.
//! - **Overdue.** Never reminded; the window closes when the due day begins, and the email
//!   carries that instant as its outbox deadline, so a late delivery never arrives on it.
//!
//! One email per assignee and organization lists everything due tomorrow, and below it the
//! assignee's actions still open from before each relationship's last session. Each email
//! is written in its own transaction, which rereads the actions, records the ones still owed
//! and writes the email for those it recorded, so a crash or a failure leaves nothing
//! recorded and the next tick tries again. The outbox owns delivery, so a written reminder
//! counts as sent.
//!
//! See [`crate::jobs`] for why this is a sweep rather than an enqueued job.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use entity_api::action_due_reminder::{self, Candidate, Earlier};
use entity_api::coaching_session::find_prior_dates;
use entity_api::error::Error as EntityApiError;
use entity_api::user::zone_or_utc;
use log::*;
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::{DatabaseConnection, TransactionTrait};
use service::config::Config;

use crate::coaching_session::recurrence::to_utc;
use crate::emails::{self, ActionsDueNotice, EarlierActions};
use crate::error::Error;
use crate::jobs::{Context, FirstRun, Job, Outcome};
use crate::status::Status;
use crate::Id;

/// How often the sweep looks for due reminders.
const INTERVAL: Duration = Duration::from_secs(15 * 60);

/// How long one tick keeps starting emails; the rest stay owed for the next tick. A third of
/// [`INTERVAL`], so a tick ends well before the next begins. It is checked between emails,
/// so an email always lists every action it owes.
const TICK_BUDGET: Duration = Duration::from_secs(5 * 60);

/// How many candidates one read returns.
const PAGE_SIZE: u64 = 500;

/// Most earlier actions one email lists per status; the rest are counted.
const EARLIER_LISTED: u64 = 5;

/// The statuses the earlier actions are listed under, in order.
const EARLIER_SECTIONS: [Status; 3] = [Status::InProgress, Status::NotStarted, Status::OnHold];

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
        tick(ctx, Utc::now(), PAGE_SIZE, TICK_BUDGET).await
    }
}

/// One tick at `now`, reading candidates `page_size` at a time: writes one email per assignee
/// and organization owed one, longest owed first, starting no new email once `budget` has
/// passed (always at least one). Counts the emails it tried; those left wait for the next
/// tick.
async fn tick(
    ctx: &Context,
    now: DateTime<Utc>,
    page_size: u64,
    budget: Duration,
) -> Result<Outcome, Error> {
    let owed = find_owed(&ctx.db, now, page_size).await?;
    if owed.is_empty() {
        return Ok(Outcome::IDLE);
    }
    let emails = by_email(&owed);
    let started = Instant::now();
    let (mut tried, mut handled) = (0, 0);
    for ((user_id, organization_id), due) in &emails {
        if tried > 0 && started.elapsed() >= budget {
            break;
        }
        tried += 1;
        if settle(ctx, *user_id, *organization_id, due, now).await {
            handled += 1;
        }
    }
    let left = emails.len() - tried;
    if left > 0 {
        info!("[action-due-reminder] out of time; {left} reminder emails left for the next tick");
    }
    Ok(Outcome::partial(handled, tried as u64))
}

/// The reminders owed at `now`, read a page at a time until the window is exhausted, so
/// candidates not owed never crowd out ones that are. A pair whose due date moved within the
/// day it was reminded for is owed nothing; its record takes the new date so it is not read
/// again.
async fn find_owed(
    db: &DatabaseConnection,
    now: DateTime<Utc>,
    page_size: u64,
) -> Result<Vec<Candidate>, Error> {
    let mut owed = Vec::new();
    let mut after = None;
    loop {
        let page = action_due_reminder::find_candidates(db, now.into(), after, page_size).await?;
        let full = page.len() as u64 == page_size;
        after = page.last().map(|c| (c.due_by, c.action_id, c.user_id));
        for moved in page.iter().filter(|c| c.sent_for_day == Some(day_of(c))) {
            restamp(db, moved).await;
        }
        owed.extend(page.into_iter().filter(|c| is_owed(c, now)));
        if !full {
            return Ok(owed);
        }
    }
}

/// Stores `moved`'s due date on its record; a failure is logged and the pair is read again.
async fn restamp(db: &DatabaseConnection, moved: &Candidate) {
    let (action_id, user_id) = (moved.action_id, moved.user_id);
    let _ = action_due_reminder::restamp(db, action_id, user_id, day_of(moved), moved.due_by)
        .await
        .inspect_err(|e| {
            warn!("[action-due-reminder] could not restamp action {action_id} for user {user_id}: {e:?}")
        });
}

/// `owed`, grouped by (assignee, organization), the one whose window opened first first, then
/// by assignee, so a backlog drains fairly before the windows close.
fn by_email(owed: &[Candidate]) -> Vec<((Id, Id), Vec<&Candidate>)> {
    let mut emails: Vec<_> = owed
        .iter()
        .fold(BTreeMap::new(), |mut emails, candidate| {
            emails
                .entry((candidate.user_id, candidate.organization_id))
                .or_insert_with(Vec::new)
                .push(candidate);
            emails
        })
        .into_iter()
        .collect();
    emails.sort_by_cached_key(|((user_id, _), due)| {
        let opened = due
            .iter()
            .filter_map(|c| window_of(c))
            .map(|w| w.start)
            .min();
        (opened, *user_id)
    });
    emails
}

/// Writes one assignee's email in one organization; returns whether it was handled. A failure
/// rolls back, leaving its actions unrecorded for the next tick.
async fn settle(
    ctx: &Context,
    user_id: Id,
    organization_id: Id,
    due: &[&Candidate],
    now: DateTime<Utc>,
) -> bool {
    write(ctx, user_id, organization_id, due, now)
        .await
        .inspect_err(|e| {
            error!("[action-due-reminder] could not write user {user_id}'s reminder in organization {organization_id}: {e:?}")
        })
        .is_ok()
}

/// Loads what the email names, then in one transaction rereads `due`, records those still
/// open, assigned, due on the same day and reachable, and writes the email for the ones it
/// recorded.
async fn write(
    ctx: &Context,
    user_id: Id,
    organization_id: Id,
    due: &[&Candidate],
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let others: HashMap<Id, Id> = due
        .iter()
        .map(|c| (c.coaching_relationship_id, other_participant(c)))
        .collect();
    let earlier = find_earlier(&ctx.db, user_id, &others, now).await?;
    let notice = ActionsDueNotice::load(
        &*ctx.db,
        &ctx.config,
        user_id,
        organization_id,
        &others,
        earlier,
        now.naive_utc(),
    )
    .await?;

    let txn = ctx.db.begin().await.map_err(EntityApiError::from)?;
    let action_ids: Vec<Id> = due.iter().map(|c| c.action_id).collect();
    let current = action_due_reminder::find_open_assigned(&txn, user_id, &action_ids).await?;
    // Each still due on the same day, with its due date as the transaction reads it.
    let still_due = due.iter().filter_map(|c| {
        current.iter().find_map(|(id, due_by)| {
            due_by
                .filter(|due_by| *id == c.action_id && day_in(*due_by, &c.timezone) == day_of(c))
                .map(|due_by| (c.action_id, c.user_id, day_of(c), due_by))
        })
    });
    let recorded: HashSet<Id> = action_due_reminder::record(&txn, still_due)
        .await?
        .into_iter()
        .collect();
    let reminded: Vec<(&Candidate, Id)> = due
        .iter()
        .filter(|c| recorded.contains(&c.action_id))
        .map(|c| (*c, other_participant(c)))
        .collect();
    if let Some(deadline) = reminded
        .first()
        .and_then(|(c, _)| window_of(c))
        .map(|w| w.end)
    {
        notice.enqueue(&txn, &reminded, deadline).await?;
    }
    txn.commit().await.map_err(EntityApiError::from)?;
    Ok(())
}

/// The recipient's actions still open from before the last session of each relationship in
/// `others`, which maps each to its other participant: one entry per status that has any, in
/// [`EARLIER_SECTIONS`] order, each oldest due first, at most [`EARLIER_LISTED`], beside how
/// many more there are.
async fn find_earlier(
    db: &DatabaseConnection,
    user_id: Id,
    others: &HashMap<Id, Id>,
    now: DateTime<Utc>,
) -> Result<Vec<EarlierActions>, Error> {
    let relationship_ids: Vec<Id> = others.keys().copied().collect();
    let before: Vec<(Id, DateTimeWithTimeZone)> =
        find_prior_dates(db, &relationship_ids, now.naive_utc())
            .await?
            .into_iter()
            .map(|(relationship_id, date)| (relationship_id, Utc.from_utc_datetime(&date).into()))
            .collect();
    if before.is_empty() {
        return Ok(Vec::new());
    }
    let found =
        action_due_reminder::find_earlier_open(db, user_id, &before, EARLIER_LISTED).await?;
    Ok(EARLIER_SECTIONS
        .into_iter()
        .filter_map(|status| {
            let listed: Vec<(Earlier, Id)> = found
                .iter()
                .filter(|earlier| earlier.status == status)
                .filter_map(|earlier| {
                    let other_id = *others.get(&earlier.coaching_relationship_id)?;
                    Some((earlier.clone(), other_id))
                })
                .collect();
            let total = listed.first()?.0.status_total;
            Some(EarlierActions {
                status,
                more: u64::try_from(total)
                    .unwrap_or_default()
                    .saturating_sub(listed.len() as u64),
                listed,
            })
        })
        .collect())
}

/// The participant of `candidate`'s relationship who is not its assignee, or the assignee
/// when they hold both seats.
fn other_participant(candidate: &Candidate) -> Id {
    if candidate.coach_id == candidate.user_id {
        candidate.coachee_id
    } else {
        candidate.coach_id
    }
}

/// The day `at` falls on in the IANA zone `timezone`.
fn day_in(at: impl Into<DateTime<Utc>>, timezone: &str) -> NaiveDate {
    at.into().with_timezone(&zone_or_utc(timezone)).date_naive()
}

/// `candidate`'s due day in its assignee's zone.
fn day_of(candidate: &Candidate) -> NaiveDate {
    day_in(candidate.due_by, &candidate.timezone)
}

/// `candidate`'s reminder window, from its assignee's zone and working hours.
fn window_of(candidate: &Candidate) -> Option<Range<DateTime<Utc>>> {
    window(
        day_of(candidate),
        zone_or_utc(&candidate.timezone),
        candidate.working_hours_start,
    )
}

/// Whether `candidate` is owed its reminder at `now`: inside its window, created before the
/// window opened, and not already reminded for its due day.
fn is_owed(candidate: &Candidate, now: DateTime<Utc>) -> bool {
    candidate.sent_for_day != Some(day_of(candidate))
        && window_of(candidate).is_some_and(|window| {
            window.contains(&now) && candidate.created_at.with_timezone(&Utc) < window.start
        })
}

/// When the reminder of an action due on `due_day` goes out to an assignee in `zone` whose
/// working day starts at `start`: from `start` on the day before until `due_day` begins, both
/// read in `zone` as a calendar does (see [`to_utc`]). `None` only at the edge of the
/// calendar.
fn window(due_day: NaiveDate, zone: Tz, start: NaiveTime) -> Option<Range<DateTime<Utc>>> {
    let instant = |local| Utc.from_utc_datetime(&to_utc(zone, local));
    Some(instant(due_day.pred_opt()?.and_time(start))..instant(due_day.and_time(NaiveTime::MIN)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::sqlite::utc;

    fn at(h: u32, min: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, min, 0).expect("a valid time")
    }

    fn zone(name: &str) -> Tz {
        name.parse().expect("a known zone")
    }

    /// The window of an action due at `due_by`, its due day read in `zone`.
    fn window_due(
        due_by: DateTime<Utc>,
        zone: Tz,
        start: NaiveTime,
    ) -> Option<Range<DateTime<Utc>>> {
        window(day_in(due_by, zone.name()), zone, start)
    }

    #[test]
    fn the_window_opens_the_working_morning_before_and_closes_at_local_midnight() {
        // Due Thursday 2026-03-05 15:00 in Chicago (CST, UTC-6).
        let window = window_due(utc(2026, 3, 5, 21, 0), zone("America/Chicago"), at(9, 0));

        assert_eq!(window, Some(utc(2026, 3, 4, 15, 0)..utc(2026, 3, 5, 6, 0)));
    }

    #[test]
    fn the_due_day_is_read_in_the_assignees_zone() {
        // 03:00 UTC on the 6th is still the evening of the 5th in New York.
        let window = window_due(utc(2026, 3, 6, 3, 0), zone("America/New_York"), at(8, 0));

        assert_eq!(window, Some(utc(2026, 3, 4, 13, 0)..utc(2026, 3, 5, 5, 0)));
    }

    #[test]
    fn a_window_across_the_spring_forward_takes_each_end_in_its_own_offset() {
        // US clocks spring forward 2026-03-08; due the 9th, so the window opens in EST
        // and closes in EDT.
        let window = window_due(utc(2026, 3, 9, 16, 0), zone("America/New_York"), at(9, 0));

        assert_eq!(window, Some(utc(2026, 3, 8, 13, 0)..utc(2026, 3, 9, 4, 0)));
    }

    #[test]
    fn a_working_start_skipped_by_the_spring_forward_reads_in_the_offset_before_the_gap() {
        // 02:30 does not exist in New York on 2026-03-08; read in EST it is 03:30 EDT.
        let window = window_due(utc(2026, 3, 9, 16, 0), zone("America/New_York"), at(2, 30));

        assert_eq!(window.map(|w| w.start), Some(utc(2026, 3, 8, 7, 30)));
    }

    #[test]
    fn a_working_start_repeated_by_the_fall_back_opens_at_its_first_occurrence() {
        // 01:30 happens twice in New York on 2026-11-01; the first is EDT, 05:30 UTC.
        let window = window_due(utc(2026, 11, 2, 16, 0), zone("America/New_York"), at(1, 30));

        assert_eq!(window.map(|w| w.start), Some(utc(2026, 11, 1, 5, 30)));
    }

    #[test]
    fn a_due_day_whose_midnight_is_skipped_closes_when_it_begins() {
        // Santiago springs forward at midnight on 2026-09-06: the day begins at 01:00 -03.
        let window = window_due(utc(2026, 9, 6, 15, 0), zone("America/Santiago"), at(9, 0));

        assert_eq!(window.map(|w| w.end), Some(utc(2026, 9, 6, 4, 0)));
    }

    #[test]
    fn a_due_date_on_new_years_day_opens_on_new_years_eve() {
        let window = window_due(utc(2027, 1, 1, 12, 0), chrono_tz::UTC, at(8, 0));

        assert_eq!(window, Some(utc(2026, 12, 31, 8, 0)..utc(2027, 1, 1, 0, 0)));
    }

    #[test]
    fn a_due_date_on_the_first_of_a_month_opens_on_the_last_day_of_the_one_before() {
        let window = window_due(utc(2026, 3, 1, 12, 0), chrono_tz::UTC, at(8, 0));

        assert_eq!(window.map(|w| w.start), Some(utc(2026, 2, 28, 8, 0)));
    }
}
