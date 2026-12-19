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

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use entity_api::action_due_reminder::{self, Candidate, Cursor, Earlier};
use entity_api::coaching_session::find_prior_session;
use entity_api::error::Error as EntityApiError;
use entity_api::user::zone_or_utc;
use log::*;
use sea_orm::{DatabaseConnection, TransactionTrait};
use service::config::Config;

use crate::coaching_session::recurrence::to_utc;
use crate::emails::{self, ActionsDueNotice, DueActionFacts, EarlierActionFacts, EarlierActions};
use crate::error::Error;
use crate::jobs::{Context, FirstRun, Job, Outcome};
use crate::Id;

/// How often the sweep looks for due reminders.
const INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Once a tick has found this many owed reminders it reads no further pages; the rest stay
/// due for the next tick.
const MAX_PER_TICK: usize = 200;

/// How many candidates one read returns.
const PAGE_SIZE: u64 = 500;

/// Most earlier actions one email lists; the rest are counted.
const EARLIER_LISTED: usize = 10;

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
        tick(ctx, Utc::now(), PAGE_SIZE).await
    }
}

/// One tick at `now`, reading candidates `page_size` at a time: writes one email per assignee
/// and organization owed one. Counts emails.
async fn tick(ctx: &Context, now: DateTime<Utc>, page_size: u64) -> Result<Outcome, Error> {
    let owed = find_owed(&ctx.db, now, page_size).await?;
    if owed.is_empty() {
        return Ok(Outcome::IDLE);
    }
    let emails = by_email(&owed);
    let mut handled = 0;
    for ((user_id, organization_id), due) in &emails {
        if settle(ctx, *user_id, *organization_id, due, now).await {
            handled += 1;
        }
    }
    Ok(Outcome::partial(handled, emails.len() as u64))
}

/// The reminders owed at `now`, read a page at a time until the window is exhausted or
/// [`MAX_PER_TICK`] are found, so candidates not owed never crowd out ones that are.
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
        after = page.last().map(Cursor::from);
        owed.extend(page.into_iter().filter(|c| is_owed(c, now)));
        if !full || owed.len() >= MAX_PER_TICK {
            return Ok(owed);
        }
    }
}

/// `owed`, grouped by (assignee, organization).
fn by_email(owed: &[Candidate]) -> BTreeMap<(Id, Id), Vec<&Candidate>> {
    owed.iter().fold(BTreeMap::new(), |mut emails, candidate| {
        emails
            .entry((candidate.user_id, candidate.organization_id))
            .or_insert_with(Vec::new)
            .push(candidate);
        emails
    })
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
/// open, assigned and due on the same day, and writes the email for the ones it recorded.
async fn write(
    ctx: &Context,
    user_id: Id,
    organization_id: Id,
    due: &[&Candidate],
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let other_ids: Vec<Id> = due
        .iter()
        .map(|c| other_participant(c))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let earlier = find_earlier(&ctx.db, user_id, due, now).await?;
    let notice = ActionsDueNotice::load(
        &*ctx.db,
        &ctx.config,
        user_id,
        organization_id,
        &other_ids,
        earlier,
    )
    .await?;

    let txn = ctx.db.begin().await.map_err(EntityApiError::from)?;
    let action_ids: Vec<Id> = due.iter().map(|c| c.action_id).collect();
    let current = action_due_reminder::find_open_assigned(&txn, user_id, &action_ids).await?;
    let still_due = due.iter().filter(|c| {
        current.iter().any(|(id, due_by)| {
            *id == c.action_id
                && due_by.is_some_and(|due_by| due_day(&due_by, c) == due_day(&c.due_by, c))
        })
    });
    let recorded: HashSet<Id> = action_due_reminder::record(
        &txn,
        still_due.map(|c| (c.action_id, c.user_id, due_day(&c.due_by, c))),
    )
    .await?
    .into_iter()
    .collect();
    let reminded: Vec<&Candidate> = due
        .iter()
        .filter(|c| recorded.contains(&c.action_id))
        .copied()
        .collect();
    if let Some(deadline) = reminded.first().and_then(|c| window_of(c)).map(|w| w.end) {
        let facts: Vec<DueActionFacts<'_>> = reminded.iter().map(|c| facts(c)).collect();
        notice.enqueue(&txn, &facts, deadline).await?;
    }
    txn.commit().await.map_err(EntityApiError::from)?;
    Ok(())
}

/// The recipient's actions still open from before the last session of each relationship in
/// `due`, oldest due first, at most [`EARLIER_LISTED`] beside how many more there are.
async fn find_earlier(
    db: &DatabaseConnection,
    user_id: Id,
    due: &[&Candidate],
    now: DateTime<Utc>,
) -> Result<EarlierActions, Error> {
    let relationships: HashSet<(Id, Id)> = due
        .iter()
        .map(|c| (c.coaching_relationship_id, other_participant(c)))
        .collect();
    // One pair of queries per relationship in the email, usually one.
    let mut found = Vec::new();
    for (relationship_id, other_id) in relationships {
        let Some(last) = find_prior_session(db, relationship_id, now.naive_utc()).await? else {
            continue;
        };
        let before = Utc.from_utc_datetime(&last.date).into();
        let (listed, total) = action_due_reminder::find_earlier_open(
            db,
            user_id,
            relationship_id,
            before,
            EARLIER_LISTED as u64,
        )
        .await?;
        found.push((
            listed
                .into_iter()
                .map(|earlier| earlier_facts(earlier, other_id))
                .collect(),
            total,
        ));
    }
    Ok(oldest_first(found))
}

/// The earlier actions of several relationships, each beside its total, merged oldest due
/// first and cut to [`EARLIER_LISTED`], counting the rest.
fn oldest_first(found: Vec<(Vec<EarlierActionFacts>, u64)>) -> EarlierActions {
    let total: u64 = found.iter().map(|(_, total)| total).sum();
    let mut listed: Vec<EarlierActionFacts> =
        found.into_iter().flat_map(|(listed, _)| listed).collect();
    listed.sort_by_key(|action| action.due_by);
    listed.truncate(EARLIER_LISTED);
    EarlierActions {
        more: total.saturating_sub(listed.len() as u64),
        listed,
    }
}

/// What the email says about `earlier`, an action of the relationship with `other_id`.
fn earlier_facts(earlier: Earlier, other_id: Id) -> EarlierActionFacts {
    EarlierActionFacts {
        body: earlier.body,
        status: earlier.status,
        due_by: earlier.due_by.with_timezone(&Utc),
        coaching_session_id: earlier.coaching_session_id,
        other_id,
    }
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

/// The day `due_by` falls on in `candidate`'s assignee's zone.
fn due_day(due_by: &DateTime<FixedOffset>, candidate: &Candidate) -> NaiveDate {
    due_by
        .with_timezone(&zone_or_utc(&candidate.timezone))
        .date_naive()
}

/// `candidate`'s reminder window, from its assignee's zone and working hours.
fn window_of(candidate: &Candidate) -> Option<Range<DateTime<Utc>>> {
    window(
        candidate.due_by.with_timezone(&Utc),
        zone_or_utc(&candidate.timezone),
        candidate.working_hours_start,
    )
}

/// Whether `candidate` is owed its reminder at `now`: inside its window, created before the
/// window opened, and not already reminded for its due day.
fn is_owed(candidate: &Candidate, now: DateTime<Utc>) -> bool {
    candidate.sent_for_day != Some(due_day(&candidate.due_by, candidate))
        && window_of(candidate).is_some_and(|window| {
            window.contains(&now) && candidate.created_at.with_timezone(&Utc) < window.start
        })
}

/// When the reminder of an action due at `due_by` goes out to an assignee in `zone` whose
/// working day starts at `start`: from `start` on the day before the due day until the due
/// day begins, both read in `zone` as a calendar does (see [`to_utc`]). `None` only at the
/// edge of the calendar.
fn window(due_by: DateTime<Utc>, zone: Tz, start: NaiveTime) -> Option<Range<DateTime<Utc>>> {
    let due_day = due_by.with_timezone(&zone).date_naive();
    let instant = |local| Utc.from_utc_datetime(&to_utc(zone, local));
    Some(instant(due_day.pred_opt()?.and_time(start))..instant(due_day.and_time(NaiveTime::MIN)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_working_start_skipped_by_the_spring_forward_reads_in_the_offset_before_the_gap() {
        // 02:30 does not exist in New York on 2026-03-08; read in EST it is 03:30 EDT.
        let window = window(utc(2026, 3, 9, 16, 0), zone("America/New_York"), at(2, 30));

        assert_eq!(window.map(|w| w.start), Some(utc(2026, 3, 8, 7, 30)));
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

    /// An earlier action due at `hour` on 2026-03-01, UTC.
    fn earlier_due(hour: u32) -> EarlierActionFacts {
        EarlierActionFacts {
            body: Some(format!("Due at {hour}")),
            status: crate::status::Status::OnHold,
            due_by: utc(2026, 3, 1, hour, 0),
            coaching_session_id: Id::nil(),
            other_id: Id::nil(),
        }
    }

    #[test]
    fn earlier_actions_are_merged_oldest_first_and_cut_to_ten_counting_the_rest() {
        let first: Vec<_> = (0..8).map(|hour| earlier_due(hour * 2)).collect();
        let second: Vec<_> = (0..8).map(|hour| earlier_due(hour * 2 + 1)).collect();

        let merged = oldest_first(vec![(first, 8), (second, 12)]);

        let hours: Vec<_> = merged.listed.iter().map(|a| a.due_by).collect();
        assert_eq!(
            hours,
            (0..10)
                .map(|hour| utc(2026, 3, 1, hour, 0))
                .collect::<Vec<_>>()
        );
        assert_eq!(merged.more, 10);
    }

    #[test]
    fn earlier_actions_under_the_cap_have_none_more() {
        let merged = oldest_first(vec![(vec![earlier_due(3), earlier_due(1)], 2)]);

        assert_eq!(merged.listed.len(), 2);
        assert_eq!(merged.more, 0);
    }
}
