use std::collections::HashMap;
use std::fmt::Display;
use std::future::Future;

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use entity_api::action_due_reminder::{Candidate, Earlier};
use entity_api::coaching_relationship::notify_member_ids;
use entity_api::coaching_session::find_next_dates;
use entity_api::error::Error as EntityApiError;
use futures::{future::ready, try_join, TryFutureExt};
use log::*;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use service::config::Config;

use crate::{
    actions, coaching_relationship,
    coaching_relationship_kind::{self, Kind, Seat},
    coaching_relationships,
    coaching_session_hydration::Hydrated,
    coaching_session_move_requests, coaching_session_requests, coaching_session_series,
    coaching_session_series::SeriesRule,
    coaching_sessions,
    email_composition::{
        account::{expires_in, PasswordReset, Welcome},
        action::{ActionAssigned, ActionsDue, DueAction, DueGroup, EarlierAction, EarlierSection},
        calendar_attachments, compose,
        organization::AddedToOrganization,
        request::{
            Declined, Move, MoveDeclined, MoveRequested, NewSession, Requested,
            SessionRequestDeclined, SessionRequested,
        },
        series::{Scope, SeriesCancelled, SeriesRescheduled, SeriesScheduled},
        session::{
            CancelReason, SessionCancelled, SessionReminder, SessionRescheduled, SessionScheduled,
        },
        suggestion::{For, Item, SuggestedActions},
        Actor, Brand, Email, Parties, Person, When, FROM_ADDRESS, FROM_DISPLAY_NAME,
    },
    email_outbox::{self, Attachment, Envelope, Subject, TokenEnvelope},
    error::Error,
    error::{DomainErrorKind, InternalErrorKind},
    gateway::ical::{self, DescriptionParts, OpenAction},
    goal,
    magic_link_token::Token,
    organization::{self, StatusFilter},
    organizations,
    requests::Request,
    status::Status,
    text::capitalized,
    token_purpose::TokenPurpose,
    user, user_notification_settings, users,
    users::Role,
    Id,
};

#[cfg(test)]
#[path = "emails_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "emails_sqlite_tests.rs"]
mod sqlite_tests;

/// `config`'s frontend base URL, or a config error when it names none.
fn frontend_base_url(config: &Config) -> Result<String, Error> {
    config.frontend_base_url().ok_or_else(|| Error {
        source: None,
        error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
    })
}

/// A start (assumed UTC) in the recipient's timezone, as composed emails show it.
/// Falls back to UTC, marked as such, if the timezone string is invalid.
fn session_when(date: NaiveDateTime, timezone: &str) -> When {
    let utc_dt = Utc.from_utc_datetime(&date);

    match timezone.parse::<Tz>() {
        Ok(tz) => when_at(&utc_dt.with_timezone(&tz), ""),
        Err(_) => {
            warn!("Invalid timezone '{timezone}', falling back to UTC");
            when_at(&utc_dt, " UTC")
        }
    }
}

/// The year it is at `now` (UTC) in `timezone`, which dates near now leave out.
fn this_year(timezone: &str, now: NaiveDateTime) -> i32 {
    session_when(now, timezone).year
}

/// A length of `minutes`, as emails show it: `1 hour`, `30 minutes`.
fn length(minutes: i16) -> String {
    crate::duration::Duration::from_minutes_unchecked(minutes).to_string()
}

/// `local` formatted for an email, with `zone_suffix` after the time.
fn when_at<Z: TimeZone>(local: &DateTime<Z>, zone_suffix: &str) -> When
where
    Z::Offset: Display,
{
    let date_without_year = local.format("%A, %B %-d").to_string();
    When {
        date: format!("{date_without_year}, {}", local.year()),
        date_without_year,
        year: local.year(),
        day: local.format("%a, %b %-d").to_string(),
        time: format!("{}{zone_suffix}", local.format("%-I:%M %p")),
    }
}

/// True when an edit changes something the invite carries, so the calendar needs a fresh
/// `.ics` under the next `SEQUENCE`.
///
/// Lives here rather than with the session entity because it is a statement about invite
/// content, not about the session: `title` qualifies only because it rides in the `.ics`
/// DESCRIPTION. Anything added to an invite has to be added here too.
///
/// Known gap: the DESCRIPTION also carries topics, goals, and open actions, which are
/// edited through their own endpoints and so cannot be seen by a before/after comparison
/// of the session row. Editing those does not currently re-send.
///
/// Must stay pure and synchronous. The caller runs it inside the update transaction to
/// decide whether to bump `SEQUENCE`, which commits with the edit; the email that follows
/// is best-effort and cannot be what makes the decision.
pub fn affects_invite(old: &coaching_sessions::Model, new: &coaching_sessions::Model) -> bool {
    old.date != new.date
        || old.duration_minutes != new.duration_minutes
        || old.meeting_url != new.meeting_url
        || old.title != new.title
}

/// True when an edit moved the session in time, so the participants earn a "has been
/// rescheduled" notification. Every field here is also in [`affects_invite`], so a send
/// always rides on an edit that already bumped `SEQUENCE`.
pub fn affects_schedule(old: &coaching_sessions::Model, new: &coaching_sessions::Model) -> bool {
    old.date != new.date || old.duration_minutes != new.duration_minutes
}

/// The two people on a coaching session, carried as one named value rather than as an
/// adjacent pair of `&users::Model`. A transposed pair still type-checks and would swap
/// every "your coach" / "your coachee" phrase in the copy without failing a build.
pub(crate) struct Participants<'a> {
    pub(crate) coach: &'a users::Model,
    pub(crate) coachee: &'a users::Model,
    /// The relationship's kind, which names each participant's role.
    pub(crate) kind: coaching_relationship_kind::Kind,
}

/// The participants of a send and which of them it may reach: those still in the
/// relationship's organization.
pub(crate) struct Audience<'a> {
    pub(crate) participants: &'a Participants<'a>,
    pub(crate) member_ids: &'a [Id],
}

/// One addressee of a per-recipient send, plus the other party as that recipient sees them.
struct Recipient<'a> {
    user: &'a users::Model,
    other_user: &'a users::Model,
    /// How the copy refers to the session, from the relationship's kind.
    session_label: &'static str,
    /// The plural of `session_label`, for the series copy.
    session_label_plural: &'static str,
}

impl Recipient<'_> {
    /// This copy's parties, in `organization`.
    fn parties(&self, organization: &organizations::Model) -> Parties {
        Parties {
            recipient: Person::from(self.user),
            other: Person::from(self.other_user),
            session_label: self.session_label,
            session_label_plural: self.session_label_plural,
            organization_name: organization.name.clone(),
        }
    }

    /// This recipient's facts in `organization`, carrying `calendar`.
    fn copy(
        &self,
        organization: &organizations::Model,
        calendar: Vec<Attachment>,
    ) -> RecipientCopy {
        RecipientCopy {
            parties: self.parties(organization),
            recipient_id: self.user.id,
            timezone: self.user.timezone.clone(),
            calendar,
        }
    }
}

const TOKEN_PLACEHOLDER: &str = "{token}";
const SESSION_ID_PLACEHOLDER: &str = "{session_id}";

/// `UID` domain. Not a sending address: RFC 5545 only requires global uniqueness.
const UID_DOMAIN: &str = "myrefactor.com";

/// The zone a series this schedule owner publishes now is written in, after the `VTIMEZONE`
/// fallback, so expansion and the emitted `DTSTART;TZID` always agree.
pub(crate) fn publication_zone(owner: &users::Model) -> Tz {
    ical::emitted_zone(user::timezone(owner))
}

/// The zone a series' invites are written in: the one it was published in.
fn series_zone(series: &coaching_session_series::Model) -> Result<Tz, Error> {
    Ok(serde_json::from_value::<SeriesRule>(series.rule.clone())?.zone())
}

/// The zone for an invite about `session`: its series' when it is an occurrence of one,
/// so `RECURRENCE-ID` names an instance in the zone the calendar expanded.
async fn invite_zone(
    db: &impl ConnectionTrait,
    session: &coaching_sessions::Model,
    owner: &users::Model,
) -> Result<Tz, Error> {
    match (
        session.coaching_session_series_id,
        session.ical_recurrence_id,
    ) {
        (Some(series_id), Some(_)) => {
            series_zone(&coaching_session_series::find_by_id(db, series_id).await?)
        }
        _ => Ok(user::timezone(owner)),
    }
}

/// A globally unique, stable `UID` for a calendar event. Stability is the whole
/// mechanism: a client matches an update to the event it supersedes by `UID`.
fn ics_uid(id: Id) -> String {
    format!("{id}@{UID_DOMAIN}")
}

/// The event title as it appears on a calendar: coachee first, then coach.
fn session_summary(coach: &users::Model, coachee: &users::Model) -> String {
    format!("{} / {}", coachee.short_name(), coach.short_name())
}

/// The platform organizes every invite: calendar clients only apply updates when the
/// `ORGANIZER` matches the sending address.
fn platform_organizer() -> ical::Participant<'static> {
    ical::Participant::new(FROM_DISPLAY_NAME, FROM_ADDRESS)
}

/// A user as a calendar participant. The mapping lives here rather than on
/// `ical::Participant` so the builder stays free of entity types.
fn participant(user: &users::Model) -> ical::Participant<'_> {
    let name = user.preferred_name();
    ical::Participant::new(&name, &user.email)
}

/// Coach first, then coachee, so both humans see each other in the guest list.
fn session_attendees<'a>(
    coach: &'a users::Model,
    coachee: &'a users::Model,
) -> Vec<ical::Participant<'a>> {
    vec![participant(coach), participant(coachee)]
}

/// Groups the base URL and path template for building session links in emails.
struct SessionUrlBuilder {
    base_url: String,
    path_template: String,
}

impl SessionUrlBuilder {
    fn build(&self, placeholder: &str, value: &str) -> String {
        let path = self.path_template.replace(placeholder, value);
        format!("{}{}", self.base_url, path)
    }

    /// The page of session `id`.
    fn session(&self, id: Id) -> String {
        self.build(SESSION_ID_PLACEHOLDER, &id.to_string())
    }

    /// The page itself, for a path with no placeholder.
    fn url(&self) -> String {
        format!("{}{}", self.base_url, self.path_template)
    }

    /// The page, for [`DASHBOARD_PATH`], opened on session request `id`.
    fn session_request(&self, id: Id) -> String {
        format!("{}?session_request={id}", self.url())
    }
}

/// Build the single-session invite `.ics` body. Pure: `dtstamp` is injected so the
/// output is deterministic for a given input.
fn build_session_invite_ics(
    coach: &users::Model,
    coachee: &users::Model,
    session: &coaching_sessions::Model,
    description: String,
    dtstamp: chrono::NaiveDateTime,
    anchor_tz: Tz,
) -> Result<String, Error> {
    let invite = ical::IcsInvite {
        uid: ics_uid(session.id),
        sequence: session.ical_sequence,
        method: ical::Method::Request,
        status: ical::EventStatus::Confirmed,
        summary: session_summary(coach, coachee),
        description,
        anchor_tz,
        dtstamp,
        start: session.date,
        duration_minutes: session.duration_minutes,
        organizer: platform_organizer(),
        attendees: session_attendees(coach, coachee),
        location_url: session.meeting_url.clone(),
        recurrence: None,
        recurrence_id: None,
        exdates: Vec::new(),
    };
    ical::build(&invite)
}

/// Build the `.ics` body that moves ONE occurrence of a recurring series. Addressed by
/// the series `UID` plus the occurrence's original start as `RECURRENCE-ID`, so clients
/// override the existing instance instead of creating a standalone duplicate.
/// Pure: `dtstamp` is injected.
fn build_occurrence_reschedule_ics(
    coach: &users::Model,
    coachee: &users::Model,
    session: &coaching_sessions::Model,
    series_id: Id,
    series_zone: Tz,
    description: String,
    dtstamp: chrono::NaiveDateTime,
) -> Result<String, Error> {
    let invite = ical::IcsInvite {
        uid: ics_uid(series_id),
        sequence: session.ical_sequence,
        method: ical::Method::Request,
        status: ical::EventStatus::Confirmed,
        summary: session_summary(coach, coachee),
        description,
        anchor_tz: series_zone,
        dtstamp,
        // The NEW start; `recurrence_id` keeps addressing the original slot.
        start: session.date,
        duration_minutes: session.duration_minutes,
        organizer: platform_organizer(),
        attendees: session_attendees(coach, coachee),
        location_url: session.meeting_url.clone(),
        recurrence: None,
        recurrence_id: session.ical_recurrence_id,
        exdates: Vec::new(),
    };
    ical::build(&invite)
}

/// What an email write did for one participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    Failed,
    /// Not sent: no longer a member of the relationship's organization.
    NoLongerAMember,
}

/// What a session email did for each participant.
///
/// Each participant's copy is written or skipped on its own, and each participant's notice is
/// their own, so a single "it worked" would record notice for someone who was never told.
#[derive(Debug, PartialEq, Eq)]
pub struct Delivered {
    pub coachee: Delivery,
    pub coach: Delivery,
}

impl Delivered {
    /// What writing emails to `written` did for each participant of `relationship`: written is
    /// sent, outside `reach` is no longer a member, and anyone else in `reach` failed.
    pub(crate) fn of_written(
        relationship: &coaching_relationships::Model,
        reach: &[Id],
        written: &[Id],
    ) -> Self {
        let delivery = |id: Id| match (written.contains(&id), reach.contains(&id)) {
            (true, _) => Delivery::Sent,
            (false, false) => Delivery::NoLongerAMember,
            (false, true) => Delivery::Failed,
        };
        Self {
            coachee: delivery(relationship.coachee_id),
            coach: delivery(relationship.coach_id),
        }
    }

    /// What this send did for each participant it owed, coachee seat first: everyone but the
    /// owner of the schedule of a session `scheduler_id` scheduled, who already knows it.
    pub fn owed(
        &self,
        relationship: &coaching_relationships::Model,
        scheduler_id: Id,
    ) -> Vec<(Seat, Delivery)> {
        let owner = relationship.schedule_owner_seat(scheduler_id);
        [(Seat::CoacheeId, self.coachee), (Seat::CoachId, self.coach)]
            .into_iter()
            .filter(|(seat, _)| *seat != owner)
            .collect()
    }

    /// Whether everyone this send owed has it or is no longer a member, so nothing is left to
    /// retry.
    pub fn settles(&self, relationship: &coaching_relationships::Model, scheduler_id: Id) -> bool {
        self.owed(relationship, scheduler_id)
            .iter()
            .all(|(_, delivery)| *delivery != Delivery::Failed)
    }
}

impl<'a> Participants<'a> {
    /// Whose zone anchors the invites for `session`: its schedule owner, given who scheduled it.
    pub(crate) fn schedule_owner(&self, session: &coaching_sessions::Model) -> &'a users::Model {
        let scheduler_seat = [(self.coach, Seat::CoachId), (self.coachee, Seat::CoacheeId)]
            .into_iter()
            .find_map(|(user, seat)| (user.id == session.scheduled_by_user_id).then_some(seat));
        match self.kind.rules().schedule_owner().seat(scheduler_seat) {
            Seat::CoachId => self.coach,
            Seat::CoacheeId => self.coachee,
        }
    }

    /// Both participants, for a send that reaches them regardless of membership.
    fn ids(&self) -> [Id; 2] {
        [self.coach.id, self.coachee.id]
    }

    /// The `.ics` DESCRIPTION line naming the pair, which both participants read: the coach
    /// seat's role and name when the seats differ, else both names under their shared role.
    fn description_line(&self) -> String {
        let label = capitalized(self.kind.rules().role(Seat::CoachId).as_str());
        let coach = self.coach.preferred_name();
        match self.kind.seats_differ() {
            true => format!("{label}: {coach}"),
            false => format!("{label}s: {coach} and {}", self.coachee.preferred_name()),
        }
    }

    /// Each participant's copy, coachee first, labelled with their role.
    fn copies(&self) -> [(coaching_relationship_kind::Role, Recipient<'a>); 2] {
        let rules = self.kind.rules();
        let coach_role = rules.role(coaching_relationship_kind::Seat::CoachId);
        let coachee_role = rules.role(coaching_relationship_kind::Seat::CoacheeId);
        [
            (
                coachee_role,
                Recipient {
                    user: self.coachee,
                    other_user: self.coach,
                    session_label: rules.session_label(),
                    session_label_plural: rules.session_label_plural(),
                },
            ),
            (
                coach_role,
                Recipient {
                    user: self.coach,
                    other_user: self.coachee,
                    session_label: rules.session_label(),
                    session_label_plural: rules.session_label_plural(),
                },
            ),
        ]
    }

    /// `.ics` DESCRIPTION for a cancelled session. It only identifies the event, so no topics,
    /// goals, or actions are loaded.
    fn session_cancelled_description(&self) -> String {
        format!(
            "This {} has been cancelled.",
            self.kind.rules().session_label()
        )
    }

    /// `.ics` DESCRIPTION for a cancelled series.
    fn series_cancelled_description(&self) -> String {
        format!(
            "This recurring {} series has been cancelled.",
            self.kind.rules().session_label()
        )
    }
}

/// The invite for one session.
///
/// A session inside a series is addressed as an override of its occurrence, under the
/// series `UID` plus a `RECURRENCE-ID` naming which one. A series member materialized
/// before `ical_recurrence_id` existed has no occurrence to override: its series was never
/// published to any calendar, so from a client's point of view it is simply an event that
/// has not been sent yet. It goes out self-contained under its own `UID`, on the same path
/// a standalone session takes. Addressing it that way rather than through the series `UID`
/// is what keeps it from acting on the wrong instance.
///
/// `description` is passed through to whichever builder runs, so it moves exactly once.
fn build_session_ics(
    session: &coaching_sessions::Model,
    description: String,
    build_occurrence: impl FnOnce(Id, String) -> Result<String, Error>,
    build_standalone: impl FnOnce(String) -> Result<String, Error>,
) -> Result<String, Error> {
    match (
        session.coaching_session_series_id,
        session.ical_recurrence_id,
    ) {
        (Some(series_id), Some(_)) => build_occurrence(series_id, description),
        _ => build_standalone(description),
    }
}

/// Build the single-session cancellation `.ics` body. Pure: `dtstamp` is injected so the
/// output is deterministic for a given input. Keeps the invite's `UID` and `DTSTART` so
/// calendar clients match the cancellation to the event they already hold.
fn build_session_cancel_ics(
    coach: &users::Model,
    coachee: &users::Model,
    session: &coaching_sessions::Model,
    description: String,
    dtstamp: chrono::NaiveDateTime,
    sequence: i32,
    anchor_tz: Tz,
) -> Result<String, Error> {
    let invite = ical::IcsInvite {
        uid: ics_uid(session.id),
        // Passed in rather than read off the row. The usual delete bumps it inside the
        // transaction, but a series-level delete removes the row without one and bumps in
        // memory instead. Either way the cancellation has to outrank the invite it
        // supersedes, or a client drops it as a duplicate.
        sequence,
        method: ical::Method::Cancel,
        status: ical::EventStatus::Cancelled,
        summary: session_summary(coach, coachee),
        description,
        anchor_tz,
        dtstamp,
        start: session.date,
        duration_minutes: session.duration_minutes,
        organizer: platform_organizer(),
        attendees: session_attendees(coach, coachee),
        location_url: session.meeting_url.clone(),
        recurrence: None,
        recurrence_id: None,
        exdates: Vec::new(),
    };
    ical::build(&invite)
}

/// Build the `.ics` body that cancels ONE occurrence of a recurring series. Addressed by
/// the series `UID` plus the occurrence's original start as `RECURRENCE-ID`, so clients
/// remove the instance they already hold. Pure: `dtstamp` is injected.
fn build_occurrence_cancel_ics(
    coach: &users::Model,
    coachee: &users::Model,
    session: &coaching_sessions::Model,
    series_id: Id,
    series_zone: Tz,
    description: String,
    dtstamp: chrono::NaiveDateTime,
) -> Result<String, Error> {
    let invite = ical::IcsInvite {
        uid: ics_uid(series_id),
        // Already bumped by the caller inside the delete transaction, so the cancellation
        // outranks any edit that committed alongside it.
        sequence: session.ical_sequence,
        method: ical::Method::Cancel,
        status: ical::EventStatus::Cancelled,
        summary: session_summary(coach, coachee),
        description,
        anchor_tz: series_zone,
        dtstamp,
        start: session.date,
        duration_minutes: session.duration_minutes,
        organizer: platform_organizer(),
        attendees: session_attendees(coach, coachee),
        location_url: session.meeting_url.clone(),
        recurrence: None,
        recurrence_id: session.ical_recurrence_id,
        exdates: Vec::new(),
    };
    ical::build(&invite)
}

/// Why a session's participants are told its calendar event is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cancellation {
    /// This user cancelled the session.
    By(Id),
    /// A series edit replaced the standalone event a legacy member left on calendars.
    Superseded,
}

impl Cancellation {
    /// The reason as `recipient_id` reads it.
    fn reason_for(self, recipient_id: Id) -> CancelReason {
        match self {
            Cancellation::By(actor_id) => CancelReason::Cancelled {
                by: Actor::of(actor_id, recipient_id),
            },
            Cancellation::Superseded => CancelReason::Superseded,
        }
    }
}

/// `email` composed into an envelope for `recipient_id`, or `None` once a failure is logged:
/// a recipient whose copy won't render is skipped rather than failing the change.
fn envelope<E: Email>(
    brand: &Brand,
    email: &E,
    subject: Subject,
    recipient_id: Id,
) -> Option<Envelope> {
    compose(email, brand)
        .inspect_err(|e| {
            warn!(
                "Skipping the {} email to user {recipient_id}: it failed to compose: {e:?}",
                E::KIND
            )
        })
        .ok()
        .map(|email| Envelope {
            kind: E::KIND,
            subject,
            recipient_id,
            email,
            deadline: None,
        })
}

/// The calendar part for `session` under `method`: its invite carrying `description`, or its
/// cancellation. A session inside a series is addressed as an override of its occurrence in
/// `zone`, the zone from [`invite_zone`]; anything else is anchored to its schedule owner.
/// `session` must already carry the `SEQUENCE` that outranks the event's last invite.
fn session_ics(
    participants: &Participants<'_>,
    session: &coaching_sessions::Model,
    method: &ical::Method,
    description: String,
    zone: Tz,
) -> Result<String, Error> {
    let Participants { coach, coachee, .. } = *participants;
    let dtstamp = Utc::now().naive_utc();
    let owner_zone = user::timezone(participants.schedule_owner(session));
    match method {
        ical::Method::Request => build_session_ics(
            session,
            description,
            |series_id, description| {
                build_occurrence_reschedule_ics(
                    coach,
                    coachee,
                    session,
                    series_id,
                    zone,
                    description,
                    dtstamp,
                )
            },
            |description| {
                build_session_invite_ics(coach, coachee, session, description, dtstamp, owner_zone)
            },
        ),
        ical::Method::Cancel => build_session_ics(
            session,
            description,
            |series_id, description| {
                build_occurrence_cancel_ics(
                    coach,
                    coachee,
                    session,
                    series_id,
                    zone,
                    description,
                    dtstamp,
                )
            },
            |description| {
                build_session_cancel_ics(
                    coach,
                    coachee,
                    session,
                    description,
                    dtstamp,
                    session.ical_sequence,
                    owner_zone,
                )
            },
        ),
    }
}

/// What a request for a new session asks for, as its emails show it.
fn new_session(request: &coaching_session_requests::Model) -> NewSession {
    NewSession {
        duration: length(request.duration_minutes),
    }
}

/// One participant's facts, formatted for them, that every relationship email is built from.
pub(crate) struct RecipientCopy {
    pub(crate) parties: Parties,
    pub(crate) recipient_id: Id,
    /// The recipient's zone, which every start in their copy is shown in.
    pub(crate) timezone: String,
    pub(crate) calendar: Vec<Attachment>,
}

impl RecipientCopy {
    /// `start` (UTC) in the recipient's zone.
    fn when(&self, start: NaiveDateTime) -> When {
        session_when(start, &self.timezone)
    }

    /// The current year in the recipient's zone, which dates near now leave out.
    fn this_year(&self) -> i32 {
        this_year(&self.timezone, Utc::now().naive_utc())
    }

    /// The action-assigned email about `action`, serving the goal titled `goal`, which
    /// `assigner_id` assigned, opened at `url`. Its due date is shown in the recipient's zone.
    pub(crate) fn action_assigned(
        self,
        action: &actions::Model,
        assigner_id: Id,
        goal: Option<String>,
        url: String,
    ) -> ActionAssigned {
        ActionAssigned {
            by: Actor::of(assigner_id, self.recipient_id),
            body: action.body.clone().unwrap_or_default(),
            due: action.due_by.map(|due| self.when(due.naive_utc())),
            parties: self.parties,
            goal,
            url,
        }
    }

    /// The suggested actions email listing `actions`, suggested from `session` and reviewed
    /// at `url`. Each due date is shown in the recipient's zone.
    pub(crate) fn suggested_actions(
        self,
        session: &coaching_sessions::Model,
        actions: &[SuggestedAction],
        url: String,
    ) -> SuggestedActions {
        SuggestedActions {
            title: session.title.clone(),
            when: self.when(session.date),
            items: actions.iter().map(|action| self.item(action)).collect(),
            parties: self.parties,
            url,
        }
    }

    /// The session-requested email about `request`, reviewed at `url`, with the requested
    /// start in the recipient's zone.
    pub(crate) fn session_requested(
        self,
        request: &coaching_session_requests::Model,
        url: String,
    ) -> SessionRequested {
        self.requested(
            new_session(request),
            request.requested_start,
            request.note.clone(),
            url,
        )
    }

    /// The session-request-declined email about `request`, opened at `url`, with the requested
    /// start in the recipient's zone.
    pub(crate) fn session_request_declined(
        self,
        request: &coaching_session_requests::Model,
        url: String,
    ) -> SessionRequestDeclined {
        self.declined(
            new_session(request),
            request.requested_start,
            request.answer_note.clone(),
            url,
        )
    }

    /// The email asking the coach for a request of `kind` for `start`, with `note`, reviewed
    /// at `url`.
    fn requested<K>(
        self,
        kind: K,
        start: NaiveDateTime,
        note: Option<String>,
        url: String,
    ) -> Requested<K> {
        Requested {
            requested: self.when(start),
            this_year: self.this_year(),
            parties: self.parties,
            kind,
            note,
            url,
        }
    }

    /// The email declining a request of `kind` for `start`, with `answer_note`, opened at
    /// `url`.
    fn declined<K>(
        self,
        kind: K,
        start: NaiveDateTime,
        answer_note: Option<String>,
        url: String,
    ) -> Declined<K> {
        Declined {
            requested: self.when(start),
            this_year: self.this_year(),
            parties: self.parties,
            kind,
            answer_note,
            url,
        }
    }

    /// `action` as the recipient reads it.
    fn item(&self, action: &SuggestedAction) -> Item {
        let mine = action.assignee_ids.contains(&self.recipient_id);
        let theirs = action
            .assignee_ids
            .iter()
            .any(|id| *id != self.recipient_id);
        Item {
            body: action.body.clone(),
            owner: match (mine, theirs) {
                (true, true) => For::Both,
                (true, false) => For::You,
                (false, true) => For::Other,
                (false, false) => For::Nobody,
            },
            due: self.when(action.due),
            duplicate_of: action.duplicate_of.clone(),
        }
    }
}

/// One participant's facts about a session, formatted for them, that each session email is
/// built from.
pub(crate) struct SessionCopy {
    copy: RecipientCopy,
    when: When,
}

impl SessionCopy {
    /// `copy` about `session`, with its start in the recipient's zone.
    fn of(copy: RecipientCopy, session: &coaching_sessions::Model) -> Self {
        Self {
            when: copy.when(session.date),
            copy,
        }
    }

    /// The session-cancelled email, for `cancellation`.
    pub(crate) fn cancelled(self, cancellation: Cancellation) -> SessionCancelled {
        SessionCancelled {
            reason: cancellation.reason_for(self.copy.recipient_id),
            parties: self.copy.parties,
            when: self.when,
            calendar: self.copy.calendar,
        }
    }

    /// The session-scheduled email for a session `scheduler_id` scheduled, lasting `duration`
    /// and opened at `url`.
    pub(crate) fn scheduled(
        self,
        scheduler_id: Id,
        duration: String,
        url: String,
    ) -> SessionScheduled {
        SessionScheduled {
            by: Actor::of(scheduler_id, self.copy.recipient_id),
            parties: self.copy.parties,
            when: self.when,
            duration,
            url,
            calendar: self.copy.calendar,
        }
    }

    /// The session-rescheduled email for a session lasting `duration` and opened at `url`,
    /// moved from `previous` when its start moved.
    pub(crate) fn rescheduled(
        self,
        previous: Option<NaiveDateTime>,
        duration: String,
        url: String,
    ) -> SessionRescheduled {
        SessionRescheduled {
            previous: previous.map(|start| self.copy.when(start)),
            parties: self.copy.parties,
            when: self.when,
            duration,
            url,
            calendar: self.copy.calendar,
        }
    }

    /// The move-requested email about `request`, opened at `url`, with both starts in the
    /// recipient's zone.
    pub(crate) fn move_requested(
        self,
        request: &coaching_session_move_requests::Model,
        url: String,
    ) -> MoveRequested {
        self.copy.requested(
            Move { when: self.when },
            request.requested_start,
            request.note.clone(),
            url,
        )
    }

    /// The move-declined email about `request`, opened at `url`, with both starts in the
    /// recipient's zone.
    pub(crate) fn move_declined(
        self,
        request: &coaching_session_move_requests::Model,
        url: String,
    ) -> MoveDeclined {
        self.copy.declined(
            Move { when: self.when },
            request.requested_start,
            request.answer_note.clone(),
            url,
        )
    }

    /// The session-reminder email about `session`, lasting `duration` and opened at `url`.
    pub(crate) fn reminder(
        self,
        session: &coaching_sessions::Model,
        duration: String,
        url: String,
    ) -> SessionReminder {
        SessionReminder {
            parties: self.copy.parties,
            title: session.title.clone(),
            when: self.when,
            duration,
            url,
        }
    }
}

/// The email `email_for` builds for each participant `audience` may reach, coachee first,
/// each from their copy carrying `calendar`, in the conversation of `relationship_id`. A
/// copy that fails to compose is logged and skipped.
fn recipient_envelopes<E: Email>(
    brand: &Brand,
    audience: &Audience<'_>,
    organization: &organizations::Model,
    relationship_id: Id,
    calendar: &[Attachment],
    email_for: impl Fn(RecipientCopy) -> E,
) -> Vec<Envelope> {
    audience
        .participants
        .copies()
        .iter()
        .filter(|(_, to)| audience.member_ids.contains(&to.user.id))
        .filter_map(|(_, to)| {
            let email = email_for(to.copy(organization, calendar.to_vec()));
            envelope(
                brand,
                &email,
                Subject::CoachingRelationship(relationship_id),
                to.user.id,
            )
        })
        .collect()
}

/// The email for each of `parties`' participants that `reach` names, with no calendar part, in
/// the conversation of `relationship_id`.
fn relationship_envelopes<E: Email>(
    composing: &Composing,
    parties: &InviteParties,
    relationship_id: Id,
    reach: &[Id],
    email_for: impl Fn(RecipientCopy) -> E,
) -> Vec<Envelope> {
    recipient_envelopes(
        &composing.brand,
        &Audience {
            participants: &parties.participants(),
            member_ids: reach,
        },
        &parties.organization,
        relationship_id,
        &[],
        email_for,
    )
}

/// The email for each of `parties`' participants that `reach` names, each in their own
/// conversation, so they never wait behind a session's invites.
fn personal_envelopes<E: Email>(
    composing: &Composing,
    parties: &InviteParties,
    relationship_id: Id,
    reach: &[Id],
    email_for: impl Fn(RecipientCopy) -> E,
) -> Vec<Envelope> {
    relationship_envelopes(composing, parties, relationship_id, reach, email_for)
        .into_iter()
        .map(|envelope| Envelope {
            subject: Subject::User(envelope.recipient_id),
            ..envelope
        })
        .collect()
}

/// The session-cancelled email for each participant `audience` may reach, carrying the
/// `CANCEL` for `session`'s event. `zone` is the zone from [`invite_zone`]. `session` must
/// already carry the `SEQUENCE` that outranks the event's last invite.
fn session_cancelled_envelopes(
    brand: &Brand,
    audience: &Audience<'_>,
    session: &coaching_sessions::Model,
    organization: &organizations::Model,
    cancellation: Cancellation,
    zone: Tz,
) -> Result<Vec<Envelope>, Error> {
    calendar_envelopes(
        brand,
        audience,
        session,
        organization,
        &ical::Method::Cancel,
        audience.participants.session_cancelled_description(),
        zone,
        |copy| copy.cancelled(cancellation),
    )
}

/// The email `email_for` builds for each participant `audience` may reach, carrying
/// `session`'s `.ics` under `method` with `description`.
#[allow(clippy::too_many_arguments)]
fn calendar_envelopes<E: Email>(
    brand: &Brand,
    audience: &Audience<'_>,
    session: &coaching_sessions::Model,
    organization: &organizations::Model,
    method: &ical::Method,
    description: String,
    zone: Tz,
    email_for: impl Fn(SessionCopy) -> E,
) -> Result<Vec<Envelope>, Error> {
    let ics = session_ics(audience.participants, session, method, description, zone)?;
    Ok(recipient_envelopes(
        brand,
        audience,
        organization,
        session.coaching_relationship_id,
        &calendar_attachments([(ics.as_str(), method)]),
        |copy| email_for(SessionCopy::of(copy, session)),
    ))
}

/// What an invite's `.ics` DESCRIPTION lists beside the session itself.
#[derive(Default)]
pub(crate) struct Agenda {
    topics: Vec<String>,
    goal_titles: Vec<String>,
    open_actions: Vec<OpenAction>,
}

impl Agenda {
    /// What session `id` holds now.
    async fn of(db: &DatabaseConnection, id: Id) -> Result<Self, Error> {
        let (topics, goals, actions) = try_join!(
            entity_api::coaching_session_topic::find_by_coaching_session_id(db, id),
            entity_api::coaching_session_goal::find_in_progress_goals_by_coaching_session_id(
                db, id
            ),
            entity_api::action::find_open_by_coaching_session_id(db, id),
        )?;
        Ok(Self {
            topics: topics.into_iter().map(|topic| topic.body).collect(),
            goal_titles: goals.into_iter().filter_map(|goal| goal.title).collect(),
            open_actions: actions
                .into_iter()
                .filter_map(|action| {
                    action.body.map(|body| OpenAction {
                        body,
                        due_by: action.due_by.map(|due| due.naive_utc()),
                    })
                })
                .collect(),
        })
    }

    /// What hydrating a new session carried into it. A new session has no actions.
    pub(crate) fn carried(hydrated: &Hydrated) -> Self {
        Self {
            topics: hydrated
                .topics
                .iter()
                .map(|topic| topic.body.clone())
                .collect(),
            goal_titles: hydrated
                .goals
                .iter()
                .filter_map(|goal| goal.title.clone())
                .collect(),
            open_actions: Vec::new(),
        }
    }

    /// The DESCRIPTION of `session`'s invite, opened at `url`.
    fn description(
        &self,
        participants: &Participants<'_>,
        session: &coaching_sessions::Model,
        organization: &organizations::Model,
        url: String,
    ) -> String {
        ical::compose_description(&DescriptionParts {
            session_url: url,
            title: session.title.as_deref(),
            participants: &participants.description_line(),
            organization_name: &organization.name,
            topics: &self.topics,
            goal_titles: &self.goal_titles,
            open_actions: &self.open_actions,
            anchor_tz: user::timezone(participants.schedule_owner(session)),
        })
    }
}

/// The calendar part a session email carries.
pub(crate) enum Calendar<'a> {
    /// The session's invite, its DESCRIPTION listing the agenda.
    Invite(&'a Agenda),
    /// The session's cancellation.
    Cancel,
}

impl Calendar<'_> {
    fn method(&self) -> ical::Method {
        match self {
            Calendar::Invite(_) => ical::Method::Request,
            Calendar::Cancel => ical::Method::Cancel,
        }
    }
}

/// Where a session's emails open: its page.
const SESSION_PAGE_PATH: &str = "/coaching-sessions/{session_id}";

/// Where an action-assigned email opens: its session's actions tab.
const ACTION_PAGE_PATH: &str = "/coaching-sessions/{session_id}?tab=actions";

/// Where a suggested actions email opens: its session's suggestions, on the actions tab.
const SUGGESTIONS_PAGE_PATH: &str =
    "/coaching-sessions/{session_id}?tab=actions&review=suggestions";

/// Where an actions-due email's button opens: the recipient's actions.
const ACTIONS_PATH: &str = "/actions";

/// Where an added-to-organization or session request email opens.
const DASHBOARD_PATH: &str = "/dashboard";

/// Whether `config` composes emails, the check every composed email's sender makes first.
/// When it does not, warns once, under `tag`, that `what` is disabled.
pub(crate) fn can_compose(config: &Config, tag: &str, what: &str) -> bool {
    Composing::of(config)
        .inspect_err(|_| warn!("[{tag}] FRONTEND_BASE_URL is not set, {what} disabled"))
        .is_ok()
}

/// What a load returned, or `None` once its failure is logged as failing to load `what`,
/// which costs only the email.
fn loaded_or_warned<T>(loaded: Result<T, Error>, what: impl Display) -> Option<T> {
    loaded
        .inspect_err(|e| warn!("Failed to load the {what}: {e:?}"))
        .ok()
}

/// What every composed email needs from config: the brand, and where a session's page is.
struct Composing {
    brand: Brand,
    page: SessionUrlBuilder,
}

impl Composing {
    /// Read from `config`. Checked before any load, so a stack that composes no email loads
    /// nothing.
    fn of(config: &Config) -> Result<Self, Error> {
        Self::at(config, SESSION_PAGE_PATH)
    }

    /// Read from `config`, with a session's page at `path_template`.
    fn at(config: &Config, path_template: &str) -> Result<Self, Error> {
        let base_url = frontend_base_url(config)?;
        Ok(Self {
            brand: Brand::new(&base_url),
            page: SessionUrlBuilder {
                base_url,
                path_template: path_template.to_owned(),
            },
        })
    }

    /// How long `session` lasts and where it opens, as its emails show them.
    fn length_and_link(&self, session: &coaching_sessions::Model) -> (String, String) {
        (
            length(session.duration_minutes),
            self.page.session(session.id),
        )
    }
}

/// What a session's emails name, loaded before the transaction that changes the session, so
/// that transaction only renders and writes them.
pub(crate) struct SessionNotice {
    composing: Composing,
    parties: InviteParties,
    /// The participants the emails may reach.
    reach: Vec<Id>,
    /// The zone from [`invite_zone`].
    zone: Tz,
}

/// Writes `envelopes` to the outbox on `txn`; returns who they address.
/// Writes `email` to `recipient_id` alone, in their own conversation, on `txn`, never to be sent
/// at or after `deadline`. Fails when it does not render.
async fn write_one<E: Email>(
    txn: &DatabaseTransaction,
    brand: &Brand,
    email: &E,
    recipient_id: Id,
    deadline: Option<NaiveDateTime>,
) -> Result<(), Error> {
    let envelope = Envelope {
        kind: E::KIND,
        subject: Subject::User(recipient_id),
        recipient_id,
        email: compose(email, brand)?,
        deadline,
    };
    write(txn, vec![envelope]).await.map(|_| ())
}

async fn write(txn: &DatabaseTransaction, envelopes: Vec<Envelope>) -> Result<Vec<Id>, Error> {
    let recipients = envelopes.iter().map(|e| e.recipient_id).collect();
    email_outbox::enqueue(txn, envelopes).await?;
    Ok(recipients)
}

/// Whether removing `session` at `now` announces a cancellation: only an upcoming one does.
fn owes_cancellation(session: &coaching_sessions::Model, now: NaiveDateTime) -> bool {
    session.date >= now
}

impl SessionNotice {
    /// Loads what `session`'s cancellation names, or `None` when a load failed, which is
    /// logged and costs only the email. Both participants are told, members or not: a removed
    /// member still holds the event. Whether an email is owed at all is decided later, from
    /// the row the removing transaction locked.
    pub(crate) async fn cancellation(
        db: &DatabaseConnection,
        config: &Config,
        session: &coaching_sessions::Model,
    ) -> Option<Self> {
        let load = async {
            let composing = Composing::of(config)?;
            let (parties, reach) =
                InviteParties::everyone(db, session.coaching_relationship_id).await?;
            Self::load(db, composing, parties, reach, session).await
        };
        loaded_or_warned(
            load.await,
            format_args!("session cancelled emails for session {}", session.id),
        )
    }

    /// Loads what the invite of `draft`, a session of `relationship` in `organization` about
    /// to be created, names for `reach`, or `None` when a load failed, which is logged and
    /// costs only the email. Its agenda is what creating it carries in, given when it is
    /// written.
    pub(crate) async fn scheduled(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        organization: &organizations::Model,
        reach: &[Id],
        draft: &coaching_sessions::Model,
    ) -> Option<Self> {
        let load = async {
            let composing = Composing::of(config)?;
            let parties = InviteParties::of(db, relationship, organization.clone()).await?;
            Self::load(db, composing, parties, reach.to_vec(), draft).await
        };
        loaded_or_warned(
            load.await,
            format_args!(
                "session scheduled emails for relationship {}",
                relationship.id
            ),
        )
    }

    /// Loads what `session`'s invite, as it stands, names for `reach`, and its agenda.
    pub(crate) async fn invite(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        reach: Vec<Id>,
        session: &coaching_sessions::Model,
    ) -> Result<(Self, Agenda), Error> {
        let composing = Composing::of(config)?;
        try_join!(
            async {
                let parties = InviteParties::load(db, relationship).await?;
                Self::load(db, composing, parties, reach, session).await
            },
            Agenda::of(db, session.id),
        )
    }

    async fn load(
        db: &DatabaseConnection,
        composing: Composing,
        parties: InviteParties,
        reach: Vec<Id>,
        session: &coaching_sessions::Model,
    ) -> Result<Self, Error> {
        let zone = invite_zone(db, session, parties.participants().schedule_owner(session)).await?;
        Ok(Self {
            composing,
            parties,
            reach,
            zone,
        })
    }

    /// Builds each copy of `session`'s session-scheduled email: `scheduler_id` scheduled it.
    pub(crate) fn scheduled_by(
        &self,
        session: &coaching_sessions::Model,
        scheduler_id: Id,
    ) -> impl Fn(SessionCopy) -> SessionScheduled {
        let (duration, url) = self.composing.length_and_link(session);
        move |copy| copy.scheduled(scheduler_id, duration.clone(), url.clone())
    }

    /// Builds each copy of `session`'s session-rescheduled email, told last at `announced`:
    /// it names that start only when the session no longer starts there.
    pub(crate) fn rescheduled(
        &self,
        session: &coaching_sessions::Model,
        announced: NaiveDateTime,
    ) -> impl Fn(SessionCopy) -> SessionRescheduled {
        let (duration, url) = self.composing.length_and_link(session);
        let previous = (announced != session.date).then_some(announced);
        move |copy| copy.rescheduled(previous, duration.clone(), url.clone())
    }

    /// Renders the email `email_for` builds for each participant this notice reaches, about
    /// `session` as the writing transaction holds it, carrying `calendar`. Rendering reads
    /// nothing; a copy that fails to render is logged and skipped.
    pub(crate) fn envelopes<E: Email>(
        &self,
        session: &coaching_sessions::Model,
        calendar: &Calendar<'_>,
        email_for: impl Fn(SessionCopy) -> E,
    ) -> Vec<Envelope> {
        let participants = self.parties.participants();
        let method = calendar.method();
        let description = match calendar {
            Calendar::Invite(agenda) => agenda.description(
                &participants,
                session,
                &self.parties.organization,
                self.composing.page.session(session.id),
            ),
            Calendar::Cancel => participants.session_cancelled_description(),
        };
        calendar_envelopes(
            &self.composing.brand,
            &Audience {
                participants: &participants,
                member_ids: &self.reach,
            },
            session,
            &self.parties.organization,
            &method,
            description,
            self.zone,
            email_for,
        )
        .inspect_err(|e| {
            warn!(
                "Failed to render the {} emails for session {}: {e:?}",
                E::KIND,
                session.id
            )
        })
        .unwrap_or_default()
    }

    /// Writes the emails [`Self::envelopes`] renders on `txn`; returns who they address.
    /// Only the write fails `txn`.
    pub(crate) async fn enqueue<E: Email>(
        &self,
        txn: &DatabaseTransaction,
        session: &coaching_sessions::Model,
        calendar: &Calendar<'_>,
        email_for: impl Fn(SessionCopy) -> E,
    ) -> Result<Vec<Id>, Error> {
        write(txn, self.envelopes(session, calendar, email_for)).await
    }

    /// [`Self::envelopes`], or an error when any participant this notice reaches has no copy.
    pub(crate) fn envelopes_for_all<E: Email>(
        &self,
        session: &coaching_sessions::Model,
        calendar: &Calendar<'_>,
        email_for: impl Fn(SessionCopy) -> E,
    ) -> Result<Vec<Envelope>, Error> {
        require_all(
            &self.reach,
            self.envelopes(session, calendar, email_for),
            E::KIND,
        )
    }

    /// Writes [`Self::envelopes_for_all`] on `txn`; returns who they address. Fails unless
    /// every participant this notice reaches has a copy.
    pub(crate) async fn enqueue_all<E: Email>(
        &self,
        txn: &DatabaseTransaction,
        session: &coaching_sessions::Model,
        calendar: &Calendar<'_>,
        email_for: impl Fn(SessionCopy) -> E,
    ) -> Result<Vec<Id>, Error> {
        write(txn, self.envelopes_for_all(session, calendar, email_for)?).await
    }

    /// Writes both participants' cancellations of `cancelled`, the row the removing
    /// transaction locked, carrying the outranking `SEQUENCE`. A session already past owes
    /// nothing: removing it is housekeeping, not a cancellation.
    pub(crate) async fn enqueue_cancellation(
        &self,
        txn: &DatabaseTransaction,
        cancelled: &coaching_sessions::Model,
        cancellation: Cancellation,
    ) -> Result<(), Error> {
        if !owes_cancellation(cancelled, Utc::now().naive_utc()) {
            return Ok(());
        }
        self.enqueue(txn, cancelled, &Calendar::Cancel, |copy| {
            copy.cancelled(cancellation)
        })
        .await
        .map(|_| ())
    }
}

/// `envelopes`, or an error naming `kind` when anyone in `reach` has no copy.
fn require_all(reach: &[Id], envelopes: Vec<Envelope>, kind: &str) -> Result<Vec<Envelope>, Error> {
    let missing: Vec<Id> = reach
        .iter()
        .copied()
        .filter(|id| envelopes.iter().all(|e| e.recipient_id != *id))
        .collect();
    match missing.is_empty() {
        true => Ok(envelopes),
        false => Err(Error::internal(format!(
            "the {kind} emails to {missing:?} did not render"
        ))),
    }
}

/// What an action's assignment emails name, loaded before the transaction that assigns it, so
/// that transaction only renders and writes them.
pub(crate) struct AssignmentNotice {
    composing: Composing,
    parties: InviteParties,
    relationship_id: Id,
    /// The participants still in the organization, the only assignees it may reach.
    members: Vec<Id>,
    /// The title of the action's goal, when it has a titled one.
    goal: Option<String>,
}

impl AssignmentNotice {
    /// Loads what assigning an action in `relationship`, serving `goal_id`, to `assignees`
    /// names, before the transaction that assigns it, since a failed read inside it would abort
    /// it. `None` when there is no assignee, or when a load failed, which is logged and costs
    /// only the email.
    pub(crate) async fn of(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        goal_id: Option<Id>,
        assignees: &[Id],
    ) -> Option<Self> {
        if assignees.is_empty() {
            return None;
        }
        let load = async {
            let composing = Composing::at(config, ACTION_PAGE_PATH)?;
            let (parties, members) = InviteParties::with_members(db, relationship).await?;
            Ok(Self {
                composing,
                parties,
                relationship_id: relationship.id,
                members,
                goal: goal_title(db, goal_id).await,
            })
        };
        loaded_or_warned(
            load.await,
            format_args!(
                "action assigned emails for relationship {}",
                relationship.id
            ),
        )
    }

    /// Writes the action-assigned email of `action`, which `assigner_id`, one of the
    /// relationship's participants, assigned, to each of `assignees` still in the organization,
    /// in each assignee's own conversation, when `notice` was loaded. Call it after the action's own writes, so the outbox's conversation
    /// lock is taken last. A copy that fails to render is logged and costs only the email; only
    /// the write fails `txn`.
    pub(crate) async fn enqueue(
        notice: Option<&Self>,
        txn: &DatabaseTransaction,
        action: &actions::Model,
        assignees: &[Id],
        assigner_id: Id,
    ) -> Result<(), Error> {
        let Some(notice) = notice else {
            return Ok(());
        };
        if !notice.parties.participants().ids().contains(&assigner_id) {
            warn!(
                "Skipping the action assigned emails: assigner {assigner_id} is not a participant"
            );
            return Ok(());
        }
        let (reach, skipped): (Vec<Id>, Vec<Id>) =
            assignees.iter().partition(|id| notice.members.contains(id));
        skipped.iter().for_each(|id| {
            debug!("Skipping the action assigned email to {id}: not a member of the organization")
        });
        let url = notice.composing.page.session(action.coaching_session_id);
        let emails = personal_envelopes(
            &notice.composing,
            &notice.parties,
            notice.relationship_id,
            &reach,
            |copy| copy.action_assigned(action, assigner_id, notice.goal.clone(), url.clone()),
        );
        write(txn, emails).await.map(|_| ())
    }
}

/// What a request's emails name, loaded before the transaction that writes one, so that
/// transaction only renders and writes it.
pub(crate) struct RequestNotice {
    composing: Composing,
    parties: InviteParties,
    relationship_id: Id,
}

impl RequestNotice {
    /// Loads what the move-requested email in `relationship` names, as [`Self::load`] does.
    pub(crate) async fn of_move(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
    ) -> Result<Self, Error> {
        Self::load(db, config, relationship, SESSION_PAGE_PATH).await
    }

    /// Loads what the session-requested email in `relationship` names, as [`Self::load`] does.
    pub(crate) async fn of_session_request(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
    ) -> Result<Self, Error> {
        Self::load(db, config, relationship, DASHBOARD_PATH).await
    }

    /// Loads what a request email in `relationship`, opening a page at `path_template`, names.
    /// Reads nothing when no email can be composed. Whom it may reach is the caller's to decide.
    async fn load(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        path_template: &str,
    ) -> Result<Self, Error> {
        let composing = Composing::at(config, path_template)?;
        let parties = InviteParties::load(db, relationship).await?;
        Ok(Self {
            composing,
            parties,
            relationship_id: relationship.id,
        })
    }

    /// Writes the move-requested email about `request`, pending on `session` as the writing
    /// transaction locked it, as [`Self::write_to_coach`] does, never to be sent once the
    /// session starts or the requested start passes, whichever comes first.
    pub(crate) async fn enqueue_move(
        &self,
        txn: &DatabaseTransaction,
        session: &coaching_sessions::Model,
        request: &coaching_session_move_requests::Model,
    ) -> Result<(), Error> {
        self.write_to_coach(
            txn,
            session.date.min(request.requested_start),
            |copy, page| {
                SessionCopy::of(copy, session).move_requested(request, page.session(session.id))
            },
        )
        .await
    }

    /// Writes the session-requested email about `request`, as the writing transaction locked
    /// it, as [`Self::write_to_coach`] does, never to be sent once the requested start passes.
    pub(crate) async fn enqueue_session_request(
        &self,
        txn: &DatabaseTransaction,
        request: &coaching_session_requests::Model,
    ) -> Result<(), Error> {
        self.write_to_coach(txn, request.requested_start, |copy, page| {
            copy.session_requested(request, page.session_request(request.id))
        })
        .await
    }

    /// Writes the email `email_for` builds from the coach's copy and the notice's page to the
    /// relationship's coach alone, never to be sent after `deadline`. Fails when it does not
    /// render.
    async fn write_to_coach<E: Email>(
        &self,
        txn: &DatabaseTransaction,
        deadline: NaiveDateTime,
        email_for: impl Fn(RecipientCopy, &SessionUrlBuilder) -> E,
    ) -> Result<(), Error> {
        let coach = [self.parties.participants().coach.id];
        let emails = self
            .envelopes(&coach, |copy| email_for(copy, &self.composing.page))
            .into_iter()
            .map(|envelope| Envelope {
                deadline: Some(deadline),
                ..envelope
            })
            .collect();
        write(txn, require_all(&coach, emails, E::KIND)?)
            .await
            .map(|_| ())
    }

    /// The email `email_for` builds for each of `reach` from their copy, in the relationship's
    /// conversation.
    fn envelopes<E: Email>(
        &self,
        reach: &[Id],
        email_for: impl Fn(RecipientCopy) -> E,
    ) -> Vec<Envelope> {
        relationship_envelopes(
            &self.composing,
            &self.parties,
            self.relationship_id,
            reach,
            email_for,
        )
    }
}

/// What a declined email names: its request's [`RequestNotice`] and the participants still in
/// the organization, the only ones it may reach.
pub(crate) struct DeclinedNotice {
    notice: RequestNotice,
    members: Vec<Id>,
}

impl DeclinedNotice {
    /// Loads what the move-declined email in `relationship` names, as [`Self::of`] does.
    pub(crate) async fn of_move(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
    ) -> Option<Self> {
        Self::of(
            db,
            relationship,
            RequestNotice::of_move(db, config, relationship),
            "move declined",
        )
        .await
    }

    /// Loads what the session-request-declined email in `relationship` names, as [`Self::of`]
    /// does.
    pub(crate) async fn of_session_request(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
    ) -> Option<Self> {
        Self::of(
            db,
            relationship,
            RequestNotice::of_session_request(db, config, relationship),
            "session request declined",
        )
        .await
    }

    /// The request `notice` loads and the members of `relationship`, the `what` email's names,
    /// or `None` when a load failed, which is logged and costs only the email.
    async fn of(
        db: &DatabaseConnection,
        relationship: &coaching_relationships::Model,
        notice: impl Future<Output = Result<RequestNotice, Error>>,
        what: &str,
    ) -> Option<Self> {
        let load = async {
            let notice = notice.await?;
            let members = notify_member_ids(db, relationship).await?;
            Ok(Self { notice, members })
        };
        loaded_or_warned(
            load.await,
            format_args!("{what} emails for relationship {}", relationship.id),
        )
    }

    /// Writes the move-declined email about `declined` on `session`, as the declining
    /// transaction locked it, as [`Self::write_to_requester`] does.
    pub(crate) async fn enqueue_move(
        notice: Option<&Self>,
        txn: &DatabaseTransaction,
        session: &coaching_sessions::Model,
        declined: &coaching_session_move_requests::Model,
    ) -> Result<(), Error> {
        Self::write_to_requester(notice, txn, declined, |copy, page| {
            SessionCopy::of(copy, session).move_declined(declined, page.session(session.id))
        })
        .await
    }

    /// Writes the session-request-declined email about `declined`, as
    /// [`Self::write_to_requester`] does.
    pub(crate) async fn enqueue_session_request(
        notice: Option<&Self>,
        txn: &DatabaseTransaction,
        declined: &coaching_session_requests::Model,
    ) -> Result<(), Error> {
        Self::write_to_requester(notice, txn, declined, |copy, page| {
            copy.session_request_declined(declined, page.url())
        })
        .await
    }

    /// Writes the email `email_for` builds about `declined`, the row the decline wrote, from
    /// the requester's copy and the notice's page, to its requester while they are still in
    /// the organization, when `notice` was loaded. Call it after the decline's write, so the
    /// outbox's conversation lock is taken last. A copy that fails to render is logged and
    /// costs only the email; only the write fails `txn`.
    async fn write_to_requester<E: Email>(
        notice: Option<&Self>,
        txn: &DatabaseTransaction,
        declined: &impl Request,
        email_for: impl Fn(RecipientCopy, &SessionUrlBuilder) -> E,
    ) -> Result<(), Error> {
        let requester = declined.requester_id();
        let Some(Self { notice, .. }) = notice.filter(|notice| notice.members.contains(&requester))
        else {
            return Ok(());
        };
        let emails = notice.envelopes(&[requester], |copy| email_for(copy, &notice.composing.page));
        write(txn, emails).await.map(|_| ())
    }
}

/// One action suggested from a session, as the suggested actions email lists it.
pub(crate) struct SuggestedAction {
    pub(crate) body: String,
    /// Whom it is for; empty when nobody was named.
    pub(crate) assignee_ids: Vec<Id>,
    /// When it is due, naive UTC: the date read from it, else the default the app shows.
    pub(crate) due: NaiveDateTime,
    /// What the existing action it may repeat says.
    pub(crate) duplicate_of: Option<String>,
}

/// The earlier actions in one status an actions-due email lists, oldest due first, each
/// beside the other participant of its relationship, and how many more there are.
pub(crate) struct EarlierActions {
    pub(crate) status: Status,
    pub(crate) listed: Vec<(Earlier, Id)>,
    pub(crate) more: u64,
}

/// One other person's actions due tomorrow, as an actions-due email gathers them.
struct PersonActions {
    /// The kind of the first action's relationship.
    first_kind: Kind,
    /// The earliest next session across their relationships, with its relationship's kind.
    next: Option<(NaiveDateTime, Kind)>,
    /// The latest due date among the actions.
    last_due: NaiveDateTime,
    /// The actions, in order.
    items: Vec<DueAction>,
}

/// What one recipient's actions-due email in one organization names, loaded before the
/// transaction that writes it.
pub(crate) struct ActionsDueNotice {
    composing: Composing,
    actions_url: String,
    recipient: users::Model,
    organization_name: String,
    /// The other participants the email names, by id.
    others: HashMap<Id, users::Model>,
    /// Each relationship's next session, by relationship, when one is scheduled.
    next: HashMap<Id, NaiveDateTime>,
    /// The current year in the recipient's zone.
    this_year: i32,
    /// One entry per status that has any, in the order the email lists them.
    earlier: Vec<EarlierActions>,
}

impl ActionsDueNotice {
    /// Loads what `recipient_id`'s actions-due email in `organization_id` names at `now`, for
    /// actions in `relationships`, which maps each to its other participant, listing `earlier`
    /// below them.
    pub(crate) async fn load(
        db: &impl ConnectionTrait,
        config: &Config,
        recipient_id: Id,
        organization_id: Id,
        relationships: &HashMap<Id, Id>,
        earlier: Vec<EarlierActions>,
        now: NaiveDateTime,
    ) -> Result<Self, Error> {
        let composing = Composing::at(config, ACTION_PAGE_PATH)?;
        let actions_url = Composing::at(config, ACTIONS_PATH)?.page.url();
        let recipient = user::find_by_id_without_roles(db, recipient_id).await?;
        let organization_name = organization::find_by_id(db, organization_id).await?.name;
        let other_ids: Vec<Id> = relationships.values().copied().collect();
        let others = user::find_by_ids(db, &other_ids)
            .await?
            .into_iter()
            .map(|other| (other.id, other))
            .collect();
        let relationship_ids: Vec<Id> = relationships.keys().copied().collect();
        let next = find_next_dates(db, &relationship_ids, now)
            .await?
            .into_iter()
            .collect();
        let this_year = this_year(&recipient.timezone, now);
        Ok(Self {
            composing,
            actions_url,
            recipient,
            organization_name,
            others,
            next,
            this_year,
            earlier,
        })
    }

    /// Writes the email listing `actions`, all due on one day and each beside the other
    /// participant of its relationship, on `txn`, in the recipient's own conversation, never
    /// to be sent at or after `deadline`, when the due day begins. Writes nothing for no
    /// actions; fails when it does not render, so it is retried.
    pub(crate) async fn enqueue(
        &self,
        txn: &DatabaseTransaction,
        actions: &[(&Candidate, Id)],
        deadline: DateTime<Utc>,
    ) -> Result<(), Error> {
        let Some((first, _)) = actions.first() else {
            return Ok(());
        };
        let by_person = actions.iter().fold(
            HashMap::<Id, PersonActions>::new(),
            |mut groups, (action, other_id)| {
                let group = groups.entry(*other_id).or_insert_with(|| PersonActions {
                    first_kind: action.kind,
                    next: None,
                    last_due: action.due_by.naive_utc(),
                    items: Vec::new(),
                });
                let this_next = self.next.get(&action.coaching_relationship_id);
                group.next = group
                    .next
                    .into_iter()
                    .chain(this_next.map(|date| (*date, action.kind)))
                    .min_by_key(|(date, _)| *date);
                group.last_due = group.last_due.max(action.due_by.naive_utc());
                group.items.push(self.item(action));
                groups
            },
        );
        let mut groups: Vec<(Option<NaiveDateTime>, DueGroup)> = by_person
            .into_iter()
            .map(|(other_id, person)| {
                // A next session strictly before the last action falls due is not "before
                // then"; one at that time is, as an action due at the session's start.
                let next = person.next.filter(|(date, _)| *date >= person.last_due);
                let rules = next.map_or(person.first_kind, |(_, kind)| kind).rules();
                let next = next.map(|(date, _)| date);
                let group = DueGroup {
                    with: self.name_of(other_id),
                    session_label: rules.session_label(),
                    session_label_plural: rules.session_label_plural(),
                    next: next.map(|date| session_when(date, &self.recipient.timezone)),
                    items: person.items,
                };
                (next, group)
            })
            .collect();
        // Soonest next session first, those with none last, then by name.
        groups.sort_by_key(|(next, group)| (next.is_none(), *next, group.with.clone()));
        let email = ActionsDue {
            recipient: Person::from(&self.recipient),
            organization_name: self.organization_name.clone(),
            due: session_when(first.due_by.naive_utc(), &self.recipient.timezone),
            this_year: self.this_year,
            groups: groups.into_iter().map(|(_, group)| group).collect(),
            earlier: self
                .earlier
                .iter()
                .map(|section| EarlierSection {
                    heading: capitalized(&section.status.to_string().to_lowercase()),
                    items: section
                        .listed
                        .iter()
                        .map(|(action, other_id)| self.earlier_item(action, *other_id))
                        .collect(),
                    more: section.more,
                })
                .collect(),
            url: self.actions_url.clone(),
        };
        write_one(
            txn,
            &self.composing.brand,
            &email,
            self.recipient.id,
            Some(deadline.naive_utc()),
        )
        .await
    }

    /// `action` as the recipient reads it.
    fn item(&self, action: &Candidate) -> DueAction {
        DueAction {
            body: action.body.clone().unwrap_or_default(),
            goal: action.goal_title.clone(),
            url: self.composing.page.session(action.coaching_session_id),
        }
    }

    /// The earlier `action`, shared with `other_id`, as the recipient reads it.
    fn earlier_item(&self, action: &Earlier, other_id: Id) -> EarlierAction {
        EarlierAction {
            body: action.body.clone().unwrap_or_default(),
            due: session_when(action.due_by.naive_utc(), &self.recipient.timezone),
            with: self.name_of(other_id),
            url: self.composing.page.session(action.coaching_session_id),
        }
    }

    /// The full name of other participant `id`.
    fn name_of(&self, id: Id) -> String {
        self.others
            .get(&id)
            .map(|other| Person::from(other).full_name)
            .unwrap_or_default()
    }
}

/// What a session's suggested actions emails name, loaded in the transaction that writes them.
pub(crate) struct SuggestedActionsNotice {
    composing: Composing,
    parties: InviteParties,
    relationship_id: Id,
    /// The participants still in the organization with the email turned on.
    reach: Vec<Id>,
}

impl SuggestedActionsNotice {
    /// Loads what the emails about a session in `relationship_id` name, on `txn`.
    pub(crate) async fn load(
        txn: &DatabaseTransaction,
        config: &Config,
        relationship_id: Id,
    ) -> Result<Self, Error> {
        let composing = Composing::at(config, SUGGESTIONS_PAGE_PATH)?;
        let relationship = coaching_relationship::find_by_id(txn, relationship_id).await?;
        let (parties, members) = InviteParties::with_members(txn, &relationship).await?;
        let reach = user_notification_settings::find_by_user_ids(txn, &members)
            .await?
            .into_iter()
            .filter(|settings| settings.suggested_actions_email_enabled)
            .map(|settings| settings.user_id)
            .collect();
        Ok(Self {
            composing,
            parties,
            relationship_id,
            reach,
        })
    }

    /// Writes the suggested actions email listing `actions`, suggested from `session`, to each
    /// participant it may reach, in each one's own conversation. A copy that fails to render
    /// is logged and costs only that email; only the write fails `txn`.
    pub(crate) async fn enqueue(
        &self,
        txn: &DatabaseTransaction,
        session: &coaching_sessions::Model,
        actions: &[SuggestedAction],
    ) -> Result<(), Error> {
        let url = self.composing.page.session(session.id);
        let emails = personal_envelopes(
            &self.composing,
            &self.parties,
            self.relationship_id,
            &self.reach,
            |copy| copy.suggested_actions(session, actions, url.clone()),
        );
        write(txn, emails).await.map(|_| ())
    }
}

/// Writes the email telling `user` that `inviter` added them to `organization` as `role`, on
/// `txn`, in their own conversation. Call it after the membership's own writes, so the outbox's
/// conversation lock is taken last. Writes nothing when they added themselves. A stack that
/// composes no email, or a copy that fails to render, is logged and costs only the email; only
/// the read of their active organizations and the write fail `txn`.
pub(crate) async fn enqueue_added_to_organization(
    txn: &DatabaseTransaction,
    config: &Config,
    user: &users::Model,
    inviter: &users::Model,
    organization: &organizations::Model,
    role: Role,
) -> Result<(), Error> {
    if inviter.id == user.id {
        return Ok(());
    }
    let Ok(composing) = Composing::at(config, DASHBOARD_PATH).inspect_err(|e| {
        warn!(
            "Skipping the added to organization email to user {}: it cannot be composed: {e:?}",
            user.id
        )
    }) else {
        return Ok(());
    };
    let email = AddedToOrganization {
        recipient: Person::from(user),
        inviter: Person::from(inviter),
        organization_name: organization.name.clone(),
        membership: role.into(),
        several_organizations: organization::find_by_user(txn, user.id, StatusFilter::Active)
            .await?
            .len()
            > 1,
        url: composing.page.url(),
    };
    email_outbox::enqueue(
        txn,
        envelope(&composing.brand, &email, Subject::User(user.id), user.id),
    )
    .await
    .map(drop)
}

/// The welcome email a new member gets: around a setup link, or, when an administrator
/// already set their password, linking to the dashboard with no setup link, since a setup link
/// cannot replace a password.
pub(crate) enum Welcoming {
    Setup(MagicLinkEmail),
    SignIn(Envelope),
}

impl Welcoming {
    /// Composes the welcome `inviter` sends `user`, whom they gave an account in
    /// `organization` with relationships of `kinds`, touching no database. `None`, logged, when
    /// the stack composes no email, the setup link's lifetime is out of range, or the copy fails
    /// to render.
    pub(crate) fn new_member(
        config: &Config,
        user: &users::Model,
        inviter: &users::Model,
        organization: &organizations::Model,
        kinds: &[Kind],
    ) -> Option<Self> {
        let welcoming = if user.password.is_some() {
            Composing::at(config, DASHBOARD_PATH).map(|composing| {
                let email = welcome(
                    user,
                    inviter,
                    organization,
                    kinds,
                    composing.page.url(),
                    None,
                );
                envelope(&composing.brand, &email, Subject::User(user.id), user.id)
                    .map(Self::SignIn)
            })
        } else {
            MagicLinkEmail::welcome(config, user, inviter, organization, kinds)
                .map(|email| Some(Self::Setup(email)))
        };
        welcoming
            .inspect_err(|e| {
                warn!(
                    "Skipping the welcome email to user {}: it cannot be composed: {e:?}",
                    user.id
                )
            })
            .ok()
            .flatten()
    }

    /// Writes this on `txn`, storing the setup link when it carries one. Call it after the
    /// change's own writes and audit events, as [`MagicLinkEmail::enqueue`] says.
    pub(crate) async fn enqueue(self, txn: &DatabaseTransaction) -> Result<(), Error> {
        match self {
            Self::Setup(email) => email.enqueue(txn).await,
            Self::SignIn(envelope) => email_outbox::enqueue(txn, [envelope]).await.map(drop),
        }
    }
}

/// The welcome `inviter` sends `user` for `organization`, with relationships of `kinds`,
/// linking to `url`, a setup link lasting `expires_in` or the dashboard when that is `None`.
fn welcome(
    user: &users::Model,
    inviter: &users::Model,
    organization: &organizations::Model,
    kinds: &[Kind],
    url: String,
    expires_in: Option<String>,
) -> Welcome {
    let (session_label, session_label_plural) = welcome_session_labels(kinds);
    Welcome {
        recipient: Person::from(user),
        inviter: Person::from(inviter),
        organization_name: organization.name.clone(),
        session_label,
        session_label_plural,
        url,
        expires_in,
    }
}

/// What the welcome email calls a session, singular and plural, when the invitee's
/// relationships share no one kind.
const WELCOME_SESSION_LABELS: (&str, &str) = ("session", "sessions");

/// The session labels `kinds` share, singular and plural, or [`WELCOME_SESSION_LABELS`] when
/// there are none or they differ.
fn welcome_session_labels(kinds: &[Kind]) -> (&'static str, &'static str) {
    kinds
        .split_first()
        .filter(|(first, rest)| rest.iter().all(|kind| kind == *first))
        .map_or(WELCOME_SESSION_LABELS, |(kind, _)| {
            let rules = kind.rules();
            (rules.session_label(), rules.session_label_plural())
        })
}

/// An email composed around a new magic link, not yet written.
pub(crate) struct MagicLinkEmail {
    envelope: TokenEnvelope,
    token: Token,
}

impl MagicLinkEmail {
    /// Composes the email inviting `user`, whom `inviter` gave an account in `organization` with
    /// relationships of `kinds`, around a new setup link, touching no database. Fails when
    /// `config` composes no email, its link lifetime is out of range, or the copy fails to
    /// render.
    pub(crate) fn welcome(
        config: &Config,
        user: &users::Model,
        inviter: &users::Model,
        organization: &organizations::Model,
        kinds: &[Kind],
    ) -> Result<Self, Error> {
        Self::compose(
            config,
            user,
            TokenPurpose::Setup,
            config.magic_link_email_url_path(),
            config.magic_link_expiry_seconds(),
            |url, expires_in| welcome(user, inviter, organization, kinds, url, Some(expires_in)),
        )
    }

    /// Composes the email letting `user` choose a new password around a new reset link,
    /// touching no database. Fails as [`Self::welcome`] does.
    pub(crate) fn password_reset(config: &Config, user: &users::Model) -> Result<Self, Error> {
        Self::compose(
            config,
            user,
            TokenPurpose::PasswordReset,
            config.password_reset_email_url_path(),
            config.password_reset_token_expiry_seconds(),
            |url, expires_in| PasswordReset {
                recipient: Person::from(user),
                url,
                expires_in,
            },
        )
    }

    /// Composes the email `email` builds from a new `purpose` link for `user` at `path_template`
    /// and that link's `expiry_seconds` lifetime in words, beside the link's token.
    fn compose<E: Email>(
        config: &Config,
        user: &users::Model,
        purpose: TokenPurpose,
        path_template: &str,
        expiry_seconds: u64,
        email: impl FnOnce(String, String) -> E,
    ) -> Result<Self, Error> {
        let composing = Composing::at(config, path_template)?;
        let token = Token::generate(expiry_seconds)?;
        let email = email(
            composing.page.build(TOKEN_PLACEHOLDER, &token.raw),
            expires_in(expiry_seconds),
        );
        Ok(Self {
            envelope: TokenEnvelope {
                kind: E::KIND,
                recipient_id: user.id,
                purpose,
                email: compose(&email, &composing.brand)?,
                deadline: token.expires_at.naive_utc(),
            },
            token,
        })
    }

    /// Writes this on `txn` in its user's conversation for its link's purpose, failing any older
    /// email there not yet sent, then stores its token, ending any older link of that purpose.
    /// The email is never sent after the token expires. Call it after the change's own writes
    /// and audit events, so the outbox's conversation lock is taken last. That lock comes before
    /// the token, so a concurrent request waits for this one to commit and then ends its link.
    pub(crate) async fn enqueue(self, txn: &DatabaseTransaction) -> Result<(), Error> {
        let Self { envelope, token } = self;
        let (recipient_id, purpose) = (envelope.recipient_id, envelope.purpose);
        email_outbox::replace(txn, envelope).await?;
        token.store(txn, recipient_id, purpose).await
    }

    /// Writes this and stores its token as [`Self::enqueue`] does, in a transaction of its own
    /// on `db`.
    pub(crate) async fn enqueue_alone(self, db: &DatabaseConnection) -> Result<(), Error> {
        let txn = db.begin().await.map_err(EntityApiError::from)?;
        self.enqueue(&txn).await?;
        txn.commit().await.map_err(EntityApiError::from)?;
        Ok(())
    }
}

/// The title of goal `id`, when there is one and it has a title. A failed read is logged and
/// leaves the goal out of the email.
async fn goal_title(db: &DatabaseConnection, id: Option<Id>) -> Option<String> {
    goal::find_by_id(db, id?)
        .await
        .inspect_err(|e| warn!("Failed to read goal {id:?} for an action assigned email: {e:?}"))
        .ok()?
        .title
}

/// Whether a claimed reminder is owed, and to which seat when it is.
pub(crate) enum Reminder {
    Owed(Seat),
    /// Their relationship does not remind them.
    NotReminded,
    /// They are no longer in the relationship's organization.
    NotAMember,
}

impl Reminder {
    /// Whether `recipient_id` is owed a reminder of a session in `relationship_id`, as `db`
    /// reads the relationship and its members now.
    pub(crate) async fn of(
        db: &impl ConnectionTrait,
        relationship_id: Id,
        recipient_id: Id,
    ) -> Result<Self, Error> {
        let relationship = coaching_relationship::find_by_id(db, relationship_id).await?;
        let Some(seat) = reminded_seat(&relationship, recipient_id) else {
            return Ok(Self::NotReminded);
        };
        Ok(
            match notify_member_ids(db, &relationship)
                .await?
                .contains(&recipient_id)
            {
                true => Self::Owed(seat),
                false => Self::NotAMember,
            },
        )
    }
}

/// What a session's reminders name, loaded before the transaction that writes one, so that
/// transaction only checks, renders and writes it.
pub(crate) struct ReminderNotice {
    composing: Composing,
    parties: InviteParties,
}

impl ReminderNotice {
    /// Loads what `session`'s reminders name. Reads nothing when no email can be composed.
    pub(crate) async fn load(
        db: &DatabaseConnection,
        config: &Config,
        session: &coaching_sessions::Model,
    ) -> Result<Self, Error> {
        let composing = Composing::of(config)?;
        let relationship =
            coaching_relationship::find_by_id(db, session.coaching_relationship_id).await?;
        Ok(Self {
            composing,
            parties: InviteParties::load(db, &relationship).await?,
        })
    }

    /// Writes the reminder of `session`, as the writing transaction holds it, to the user in
    /// `seat`, on `txn`, in their own conversation so it never waits behind the relationship's
    /// other emails. Fails when it does not render, so it is retried.
    pub(crate) async fn enqueue(
        &self,
        txn: &DatabaseTransaction,
        session: &coaching_sessions::Model,
        seat: Seat,
    ) -> Result<(), Error> {
        let [(_, coachee), (_, coach)] = self.parties.participants().copies();
        let to = match seat {
            Seat::CoachId => coach,
            Seat::CoacheeId => coachee,
        };
        let (duration, url) = self.composing.length_and_link(session);
        let reminder = SessionCopy::of(to.copy(&self.parties.organization, Vec::new()), session)
            .reminder(session, duration, url);
        write_one(txn, &self.composing.brand, &reminder, to.user.id, None).await
    }
}

/// The seat of `relationship` that `user_id` holds and its rules remind, checked by seat
/// since a self-coached coachee also holds the coach seat.
fn reminded_seat(relationship: &coaching_relationships::Model, user_id: Id) -> Option<Seat> {
    let rules = relationship.kind.rules();
    [
        (Seat::CoachId, relationship.coach_id),
        (Seat::CoacheeId, relationship.coachee_id),
    ]
    .into_iter()
    .find(|&(seat, id)| id == user_id && rules.is_reminded(seat))
    .map(|(seat, _)| seat)
}

/// A series' upcoming sessions in start order, never empty: what its emails count and date.
pub(crate) struct Upcoming<'a> {
    first: &'a coaching_sessions::Model,
    last: &'a coaching_sessions::Model,
    all: &'a [coaching_sessions::Model],
}

impl<'a> Upcoming<'a> {
    /// `sessions`, in start order, or `None` when there are none.
    pub(crate) fn of(sessions: &'a [coaching_sessions::Model]) -> Option<Self> {
        Some(Self {
            first: sessions.first()?,
            last: sessions.last()?,
            all: sessions,
        })
    }
}

/// One participant's facts about a series, formatted for them, that each series email is
/// built from.
pub(crate) struct SeriesCopy(RecipientCopy);

impl SeriesCopy {
    /// The series-scheduled email for `upcoming`, which `scheduler_id` scheduled, repeating as
    /// `cadence` and opened at `url`, each date read from its own start in the recipient's zone.
    pub(crate) fn scheduled(
        self,
        scheduler_id: Id,
        upcoming: &Upcoming<'_>,
        cadence: &str,
        url: &str,
    ) -> SeriesScheduled {
        let Self(copy) = self;
        SeriesScheduled {
            by: Actor::of(scheduler_id, copy.recipient_id),
            first: copy.when(upcoming.first.date),
            last_date: copy.when(upcoming.last.date).date,
            duration: length(upcoming.first.duration_minutes),
            cadence: cadence.to_owned(),
            count: upcoming.all.len(),
            url: url.to_owned(),
            parties: copy.parties,
            calendar: copy.calendar,
        }
    }

    /// The series-cancelled email for `upcoming`, the sessions `actor_id` cancelled, each date
    /// read from its own start in the recipient's zone.
    pub(crate) fn cancelled(self, actor_id: Id, upcoming: &Upcoming<'_>) -> SeriesCancelled {
        let Self(copy) = self;
        SeriesCancelled {
            by: Actor::of(actor_id, copy.recipient_id),
            count: upcoming.all.len(),
            first_date: copy.when(upcoming.first.date).date,
            last_date: copy.when(upcoming.last.date).date,
            parties: copy.parties,
            calendar: copy.calendar,
        }
    }

    /// The series-rescheduled email for `moved`, the sessions `actor_id` moved, now repeating as
    /// `cadence` and opened at `url`, naming what changed from `previous`. Each date and time is
    /// read from its own start in the recipient's zone.
    pub(crate) fn rescheduled(
        self,
        actor_id: Id,
        moved: &Upcoming<'_>,
        cadence: &str,
        previous: &PreviousSchedule,
        url: &str,
    ) -> SeriesRescheduled {
        let Self(copy) = self;
        let starts = copy.when(moved.first.date);
        SeriesRescheduled {
            by: Actor::of(actor_id, copy.recipient_id),
            scope: match previous {
                PreviousSchedule::WholeSeries {
                    start,
                    cadence: before,
                } => Scope::WholeSeries {
                    previous_start: (*start != moved.first.date).then(|| copy.when(*start)),
                    previous_cadence: (before != cadence).then(|| before.clone()),
                },
                PreviousSchedule::FromSession {
                    start,
                    cadence: before,
                } => Scope::FromSession {
                    first_moved_date: copy.when(*start).date,
                    previous_cadence: before.clone(),
                    previous_time: copy.when(*start).time,
                },
            },
            starts,
            cadence: cadence.to_owned(),
            duration: length(moved.first.duration_minutes),
            last_date: copy.when(moved.last.date).date,
            count: moved.all.len(),
            url: url.to_owned(),
            parties: copy.parties,
            calendar: copy.calendar,
        }
    }
}

/// How a rescheduled series stood before, as its email compares it.
pub(crate) enum PreviousSchedule {
    /// Every upcoming session moved: where the first one started, and the old cadence.
    WholeSeries {
        start: NaiveDateTime,
        cadence: String,
    },
    /// One session and every one after it moved: where that session started, and the old
    /// cadence.
    FromSession {
        start: NaiveDateTime,
        cadence: String,
    },
}

/// The calendar parts a series email carries.
pub(crate) enum SeriesCalendar<'a> {
    /// The series' invite in a shape, linking to the first of the upcoming sessions, then a
    /// cancellation for each standalone event a legacy member among the replaced sessions left
    /// behind.
    Invite(
        SeriesInviteShape<'a>,
        &'a Upcoming<'a>,
        &'a [coaching_sessions::Model],
    ),
    /// The series' cancellation, then one for each standalone event a legacy member among
    /// the cancelled sessions left behind.
    Cancel(&'a Upcoming<'a>),
}

/// `calendar`'s parts for `series`, carrying `description` and stamped `dtstamp`, as
/// attachments. `series` must already carry the `SEQUENCE` that outranks its last invite. A
/// standalone cancellation that fails to build is logged and left out; only the series' own
/// parts fail the whole.
fn series_calendar(
    participants: &Participants<'_>,
    series: &coaching_session_series::Model,
    calendar: &SeriesCalendar<'_>,
    description: String,
    dtstamp: NaiveDateTime,
) -> Result<Vec<Attachment>, Error> {
    match calendar {
        SeriesCalendar::Invite(shape, upcoming, replaced) => series_invite_parts(
            participants,
            series,
            upcoming.first,
            shape,
            replaced,
            description,
            dtstamp,
        ),
        SeriesCalendar::Cancel(upcoming) => {
            let cancel = build_series_cancel_ics(
                participants.coach,
                participants.coachee,
                upcoming.first,
                series,
                description,
                dtstamp,
            )?;
            let orphans = build_orphan_cancels(participants, upcoming.all, dtstamp);
            Ok(calendar_attachments(
                std::iter::once(&cancel)
                    .chain(&orphans)
                    .map(|part| (part.as_str(), &ical::Method::Cancel)),
            ))
        }
    }
}

/// The DESCRIPTION of a series' invite: it links to `first`, its first upcoming session, and
/// lists `goal_titles`, that session's in-progress goals.
fn series_description(
    participants: &Participants<'_>,
    organization: &organizations::Model,
    url: String,
    goal_titles: &[String],
    first: &coaching_sessions::Model,
) -> String {
    ical::compose_description(&DescriptionParts {
        session_url: url,
        title: None,
        participants: &participants.description_line(),
        organization_name: &organization.name,
        topics: &[],
        goal_titles,
        open_actions: &[],
        anchor_tz: user::timezone(participants.schedule_owner(first)),
    })
}

/// What a series' emails name, loaded before the transaction that changes the series, so
/// that transaction only renders and writes them.
pub(crate) struct SeriesNotice {
    composing: Composing,
    parties: InviteParties,
    /// The participants the emails may reach.
    reach: Vec<Id>,
    /// The in-progress goals of the series' first upcoming session, which its invite lists.
    goal_titles: Vec<String>,
}

impl SeriesNotice {
    /// Loads what the invite of a series about to be created in `relationship` names for
    /// `reach`, or `None` when a load failed, which is logged and costs only the email. A new
    /// series has no goals yet.
    pub(crate) async fn scheduled(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        reach: Vec<Id>,
    ) -> Option<Self> {
        let load = async {
            let composing = Composing::of(config)?;
            let parties = InviteParties::load(db, relationship).await?;
            Ok(Self {
                composing,
                parties,
                reach,
                goal_titles: Vec::new(),
            })
        };
        loaded_or_warned(
            load.await,
            format_args!(
                "series scheduled emails for relationship {}",
                relationship.id
            ),
        )
    }

    /// Loads what a series' invite, as it stands, names for `reach`, and the goals the first of
    /// `upcoming` holds.
    pub(crate) async fn invite(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        reach: Vec<Id>,
        upcoming: &Upcoming<'_>,
    ) -> Result<Self, Error> {
        Self::loading(db, config, relationship, reach, Some(upcoming.first.id)).await
    }

    /// Loads what a reschedule of a series in `relationship` names for `reach`, and the goals
    /// `anchor`, a session that outlives the reschedule, holds now, or `None` when a load
    /// failed, which is logged and costs only the email.
    pub(crate) async fn rescheduled(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        reach: Vec<Id>,
        anchor: Id,
    ) -> Option<Self> {
        loaded_or_warned(
            Self::loading(db, config, relationship, reach, Some(anchor)).await,
            format_args!(
                "series rescheduled emails for relationship {}",
                relationship.id
            ),
        )
    }

    /// Loads what a series' emails in `relationship` name for `reach`, with the goals `anchor`
    /// holds.
    async fn loading(
        db: &DatabaseConnection,
        config: &Config,
        relationship: &coaching_relationships::Model,
        reach: Vec<Id>,
        anchor: Option<Id>,
    ) -> Result<Self, Error> {
        let composing = Composing::of(config)?;
        let (parties, goal_titles) = try_join!(
            InviteParties::load(db, relationship),
            in_progress_goal_titles(db, anchor),
        )?;
        Ok(Self {
            composing,
            parties,
            reach,
            goal_titles,
        })
    }

    /// Loads what the cancellation of a series in relationship `relationship_id` names, or
    /// `None` when a load failed, which is logged and costs only the email. Both participants
    /// are told, members or not: a removed member still holds the events.
    pub(crate) async fn cancellation(
        db: &DatabaseConnection,
        config: &Config,
        relationship_id: Id,
    ) -> Option<Self> {
        let load = async {
            let composing = Composing::of(config)?;
            let (parties, reach) = InviteParties::everyone(db, relationship_id).await?;
            Ok(Self {
                composing,
                parties,
                reach,
                goal_titles: Vec::new(),
            })
        };
        loaded_or_warned(
            load.await,
            format_args!("series cancelled emails for relationship {relationship_id}"),
        )
    }

    /// Renders the email `email_for` builds for each participant this notice reaches, about
    /// `series` as the writing transaction holds it, carrying `calendar`. Rendering reads
    /// nothing; a calendar that fails to build costs every copy, and a copy that fails to
    /// render is skipped, each logged.
    pub(crate) fn envelopes<E: Email>(
        &self,
        series: &coaching_session_series::Model,
        calendar: &SeriesCalendar<'_>,
        email_for: impl Fn(SeriesCopy) -> E,
    ) -> Vec<Envelope> {
        let participants = self.parties.participants();
        let description = match calendar {
            SeriesCalendar::Invite(_, upcoming, _) => series_description(
                &participants,
                &self.parties.organization,
                self.composing.page.session(upcoming.first.id),
                &self.goal_titles,
                upcoming.first,
            ),
            SeriesCalendar::Cancel(_) => participants.series_cancelled_description(),
        };
        series_calendar(
            &participants,
            series,
            calendar,
            description,
            Utc::now().naive_utc(),
        )
        .map(|attachments| {
            recipient_envelopes(
                &self.composing.brand,
                &Audience {
                    participants: &participants,
                    member_ids: &self.reach,
                },
                &self.parties.organization,
                series.coaching_relationship_id,
                &attachments,
                |copy| email_for(SeriesCopy(copy)),
            )
        })
        .inspect_err(|e| {
            warn!(
                "Failed to render the {} emails for series {}: {e:?}",
                E::KIND,
                series.id
            )
        })
        .unwrap_or_default()
    }

    /// [`Self::envelopes`] of the email `email_for` builds from each copy and `series`' cadence,
    /// carrying `calendar`. A rule that does not read costs every copy, logged.
    fn cadenced_envelopes<E: Email>(
        &self,
        series: &coaching_session_series::Model,
        calendar: &SeriesCalendar<'_>,
        email_for: impl Fn(SeriesCopy, &str) -> E,
    ) -> Vec<Envelope> {
        serde_json::from_value::<SeriesRule>(series.rule.clone())
            .map(|rule| {
                let cadence = rule.recurrence.summary();
                self.envelopes(series, calendar, |copy| email_for(copy, &cadence))
            })
            .inspect_err(|e| {
                warn!(
                    "Failed to render the {} emails for series {}: {e:?}",
                    E::KIND,
                    series.id
                )
            })
            .unwrap_or_default()
    }

    /// [`Self::envelopes`] of the series-scheduled email about `upcoming`, carrying `series`'
    /// invite in `shape`, which `scheduler_id` scheduled.
    fn scheduled_envelopes(
        &self,
        series: &coaching_session_series::Model,
        shape: SeriesInviteShape<'_>,
        upcoming: &Upcoming<'_>,
        scheduler_id: Id,
    ) -> Vec<Envelope> {
        let url = self.composing.page.session(upcoming.first.id);
        self.cadenced_envelopes(
            series,
            &SeriesCalendar::Invite(shape, upcoming, &[]),
            |copy, cadence| copy.scheduled(scheduler_id, upcoming, cadence, &url),
        )
    }

    /// The series-scheduled emails of `series` as it stands, a snapshot of `rows`, every
    /// session linked to it, naming whoever scheduled the first of `upcoming`.
    fn invite_envelopes(
        &self,
        series: &coaching_session_series::Model,
        rows: &[coaching_sessions::Model],
        upcoming: &Upcoming<'_>,
    ) -> Vec<Envelope> {
        let snapshot = SeriesInviteShape::Snapshot {
            rows,
            split_from: None,
            previous_overrides: None,
        };
        self.scheduled_envelopes(
            series,
            snapshot,
            upcoming,
            upcoming.first.scheduled_by_user_id,
        )
    }

    /// Writes each participant's series-scheduled email for `series`, whose `sessions`
    /// `scheduler_id` just created, carrying its invite. A copy that fails to render is logged
    /// and costs only the email; only the write fails `txn`.
    pub(crate) async fn enqueue_scheduled(
        &self,
        txn: &DatabaseTransaction,
        series: &coaching_session_series::Model,
        sessions: &[coaching_sessions::Model],
        scheduler_id: Id,
    ) -> Result<(), Error> {
        let Some(upcoming) = Upcoming::of(sessions) else {
            return Ok(());
        };
        let emails =
            self.scheduled_envelopes(series, SeriesInviteShape::Master, &upcoming, scheduler_id);
        write(txn, emails).await.map(|_| ())
    }

    /// Writes [`Self::invite_envelopes`] on `txn`; returns who they address. Fails unless every
    /// participant this notice reaches has a copy.
    pub(crate) async fn enqueue_invite(
        &self,
        txn: &DatabaseTransaction,
        series: &coaching_session_series::Model,
        rows: &[coaching_sessions::Model],
        upcoming: &Upcoming<'_>,
    ) -> Result<Vec<Id>, Error> {
        let emails = self.invite_envelopes(series, rows, upcoming);
        write(
            txn,
            require_all(&self.reach, emails, SeriesScheduled::KIND)?,
        )
        .await
    }

    /// Writes each participant's cancellation of `series`, as the removing transaction bumped
    /// it, naming `cancelled`, the upcoming sessions it locked and removed, which `actor_id`
    /// cancelled. Nothing upcoming owes nothing. Only the write fails `txn`.
    pub(crate) async fn enqueue_cancellation(
        &self,
        txn: &DatabaseTransaction,
        series: &coaching_session_series::Model,
        cancelled: &[coaching_sessions::Model],
        actor_id: Id,
    ) -> Result<(), Error> {
        let Some(upcoming) = Upcoming::of(cancelled) else {
            return Ok(());
        };
        let emails = self.envelopes(series, &SeriesCalendar::Cancel(&upcoming), |copy| {
            copy.cancelled(actor_id, &upcoming)
        });
        write(txn, emails).await.map(|_| ())
    }

    /// Each participant's series-rescheduled email about `change`, carrying the series' invite
    /// and a `CANCEL` for each standalone event a legacy member it replaced left, then a
    /// [`Cancellation::Superseded`] email per such upcoming event for each participant without
    /// a series email: with nothing moved, both of them. Rendering reads nothing; a copy that
    /// fails to render is logged and skipped.
    pub(crate) fn rescheduled_envelopes(&self, change: &SeriesRescheduling<'_>) -> Vec<Envelope> {
        let rescheduled = Upcoming::of(change.moved)
            .map(|moved| {
                let url = self.composing.page.session(moved.first.id);
                self.cadenced_envelopes(
                    change.series,
                    &SeriesCalendar::Invite(change.shape, &moved, change.replaced),
                    |copy, cadence| {
                        copy.rescheduled(change.by, &moved, cadence, &change.previous, &url)
                    },
                )
            })
            .unwrap_or_default();
        let participants = self.parties.participants();
        // A member whose series copy failed to render keeps their old event rather than lose it.
        let untold: Vec<Id> = participants
            .ids()
            .into_iter()
            .filter(|id| change.moved.is_empty() || !self.reach.contains(id))
            .collect();
        let superseded = orphan_cancel_envelopes(
            &self.composing.brand,
            &Audience {
                participants: &participants,
                member_ids: &untold,
            },
            upcoming_orphans(change.replaced),
            &self.parties.organization,
        );
        rescheduled.into_iter().chain(superseded).collect()
    }

    /// Writes [`Self::rescheduled_envelopes`] on `txn` in one batch; returns who the series
    /// emails address. Only the write fails `txn`.
    pub(crate) async fn enqueue_rescheduled(
        &self,
        txn: &DatabaseTransaction,
        change: &SeriesRescheduling<'_>,
    ) -> Result<Vec<Id>, Error> {
        let emails = self.rescheduled_envelopes(change);
        let told = emails
            .iter()
            .filter(|e| e.kind == SeriesRescheduled::KIND)
            .map(|e| e.recipient_id)
            .collect();
        write(txn, emails).await?;
        Ok(told)
    }
}

/// A series reschedule as the writing transaction holds it, which its emails describe.
pub(crate) struct SeriesRescheduling<'a> {
    /// The series now holding the moved sessions, carrying its bumped `SEQUENCE`.
    pub(crate) series: &'a coaching_session_series::Model,
    /// The invite the emails carry.
    pub(crate) shape: SeriesInviteShape<'a>,
    /// The sessions it moved or created, in start order.
    pub(crate) moved: &'a [coaching_sessions::Model],
    /// Every session whose calendar event it supersedes, as it was.
    pub(crate) replaced: &'a [coaching_sessions::Model],
    pub(crate) previous: PreviousSchedule,
    /// Who rescheduled it.
    pub(crate) by: Id,
}

/// The titles of the in-progress goals session `id` holds, or none without a session.
async fn in_progress_goal_titles(
    db: &DatabaseConnection,
    id: Option<Id>,
) -> Result<Vec<String>, Error> {
    let Some(id) = id else {
        return Ok(Vec::new());
    };
    Ok(
        entity_api::coaching_session_goal::find_in_progress_goals_by_coaching_session_id(db, id)
            .await?
            .into_iter()
            .filter_map(|goal| goal.title)
            .collect(),
    )
}

/// Build the series invite `.ics` body (VEVENT + RRULE). Pure: `dtstamp` injected.
fn build_series_invite_ics(
    coach: &users::Model,
    coachee: &users::Model,
    first_session: &coaching_sessions::Model,
    series: &coaching_session_series::Model,
    description: String,
    dtstamp: chrono::NaiveDateTime,
) -> Result<String, Error> {
    let rule: SeriesRule = serde_json::from_value(series.rule.clone())?;
    let invite = ical::IcsInvite {
        uid: ics_uid(series.id),
        sequence: series.ical_sequence,
        method: ical::Method::Request,
        status: ical::EventStatus::Confirmed,
        summary: session_summary(coach, coachee),
        description,
        anchor_tz: rule.zone(),
        dtstamp,
        start: first_session.date,
        duration_minutes: first_session.duration_minutes,
        organizer: platform_organizer(),
        attendees: session_attendees(coach, coachee),
        location_url: first_session.meeting_url.clone(),
        recurrence: Some(rule.recurrence),
        recurrence_id: None,
        exdates: Vec::new(),
    };
    ical::build(&invite)
}

/// An occurrence of a series that already carries an override on calendars, which the next
/// invite has to replace even if its new member sits on the rule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ReissuedOverride {
    pub(crate) slot: NaiveDateTime,
    /// The `SEQUENCE` the existing override was sent with; the replacement must exceed it.
    pub(crate) sequence: i32,
}

/// Build the series `.ics` as it stands today: the master (RRULE) with an EXDATE per
/// deleted slot, plus an override VEVENT per moved or resized member and per `reissued`
/// slot. A member is a row whose `ical_recurrence_id` is one of the rule's slots; every
/// other row is ignored. Pure: `dtstamp` injected.
fn build_series_snapshot_ics(
    coach: &users::Model,
    coachee: &users::Model,
    series: &coaching_session_series::Model,
    members: &[coaching_sessions::Model],
    reissued: &[ReissuedOverride],
    description: &str,
    dtstamp: chrono::NaiveDateTime,
) -> Result<String, Error> {
    let rule: SeriesRule = serde_json::from_value(series.rule.clone())?;
    let anchor_tz = rule.zone();
    let slots = rule.slots()?;
    let start = *slots
        .first()
        .ok_or_else(|| Error::internal("Cannot build series snapshot: rule produced no slots"))?;

    let slotted: Vec<(NaiveDateTime, Option<&coaching_sessions::Model>)> = slots
        .iter()
        .map(|slot| {
            let member = members.iter().find(|m| m.ical_recurrence_id == Some(*slot));
            (*slot, member)
        })
        .collect();

    let base = || ical::IcsInvite {
        uid: ics_uid(series.id),
        sequence: series.ical_sequence,
        method: ical::Method::Request,
        status: ical::EventStatus::Confirmed,
        summary: session_summary(coach, coachee),
        description: description.to_owned(),
        anchor_tz,
        dtstamp,
        start,
        duration_minutes: rule.duration_minutes,
        organizer: platform_organizer(),
        attendees: session_attendees(coach, coachee),
        location_url: None,
        recurrence: None,
        recurrence_id: None,
        exdates: Vec::new(),
    };

    let master = ical::IcsInvite {
        location_url: slotted
            .iter()
            .filter_map(|(_, member)| *member)
            .min_by_key(|member| member.date)
            .and_then(|member| member.meeting_url.clone()),
        recurrence: Some(rule.recurrence.clone()),
        exdates: slotted
            .iter()
            .filter(|(_, member)| member.is_none())
            .map(|(slot, _)| *slot)
            .collect(),
        ..base()
    };

    let master_url = master.location_url.clone();
    let outranked = |slot: NaiveDateTime| {
        reissued
            .iter()
            .filter(|old| old.slot == slot)
            .map(|old| old.sequence)
            .max()
    };
    let overrides = slotted.iter().filter_map(|(slot, member)| {
        member
            .filter(|m| {
                // Zoom-style per-session links must not inherit another session's URL; an
                // unassigned URL keeps the series' one.
                let own_url = m
                    .meeting_url
                    .as_deref()
                    .is_some_and(|url| Some(url) != master_url.as_deref());
                m.date != *slot
                    || m.duration_minutes != rule.duration_minutes
                    || own_url
                    || outranked(*slot).is_some()
            })
            .map(|m| ical::IcsInvite {
                // Google drops an override whose SEQUENCE trails its master, or the
                // override it replaces.
                sequence: m
                    .ical_sequence
                    .max(series.ical_sequence)
                    .max(outranked(*slot).map_or(0, |old| old.saturating_add(1))),
                start: m.date,
                duration_minutes: m.duration_minutes,
                location_url: m.meeting_url.clone(),
                recurrence_id: Some(*slot),
                ..base()
            })
    });

    let invites: Vec<ical::IcsInvite> = std::iter::once(master).chain(overrides).collect();
    ical::build_calendar(&invites)
}

/// `series`' invite in `shape` as calendar parts, each carrying `description`, stamped
/// `dtstamp`: the invite, the series it split from, then a `CANCEL` for each standalone event a
/// legacy member among `replaced` left behind and for each override the invite no longer
/// addresses. `first` is its first session, which a master invite starts at.
fn series_invite_parts(
    participants: &Participants<'_>,
    series: &coaching_session_series::Model,
    first: &coaching_sessions::Model,
    shape: &SeriesInviteShape<'_>,
    replaced: &[coaching_sessions::Model],
    description: String,
    dtstamp: NaiveDateTime,
) -> Result<Vec<Attachment>, Error> {
    let Participants { coach, coachee, .. } = *participants;
    let (invite, split_from, stale_cancels) = match shape {
        SeriesInviteShape::Master => (
            build_series_invite_ics(coach, coachee, first, series, description, dtstamp)?,
            None,
            Vec::new(),
        ),
        SeriesInviteShape::Snapshot {
            rows,
            split_from,
            previous_overrides,
        } => {
            let (reissued, stale) = previous_overrides
                .map(|previous| retire_previous_overrides(previous.series, previous.rows, series))
                .transpose()?
                .unwrap_or_default();
            let snapshot = |from: &SeriesRows<'_>, reissued: &[ReissuedOverride]| {
                build_series_snapshot_ics(
                    coach,
                    coachee,
                    from.series,
                    from.rows,
                    reissued,
                    &description,
                    dtstamp,
                )
            };
            (
                snapshot(&SeriesRows { series, rows }, &reissued)?,
                split_from.map(|from| snapshot(&from, &[])).transpose()?,
                previous_overrides
                    .map(|previous| {
                        build_stale_override_cancels(
                            participants,
                            &SeriesRows {
                                series: previous.series,
                                rows: &stale,
                            },
                            dtstamp,
                        )
                    })
                    .unwrap_or_default(),
            )
        }
    };
    // The replaced rows are gone from the database, but any standalone events they put on
    // calendars outlive them and are addressed by nothing the new invite carries.
    let orphan_cancels = build_orphan_cancels(participants, replaced, dtstamp);
    Ok(calendar_attachments(
        std::iter::once(&invite)
            .chain(&split_from)
            .map(|part| (part.as_str(), &ical::Method::Request))
            .chain(
                orphan_cancels
                    .iter()
                    .chain(&stale_cancels)
                    .map(|part| (part.as_str(), &ical::Method::Cancel)),
            ),
    ))
}

/// Which `.ics` a series email carries.
#[derive(Clone, Copy)]
pub(crate) enum SeriesInviteShape<'a> {
    /// The master VEVENT only (create and reschedule).
    Master,
    /// The series as it stands today, built from every row linked to the series. After a
    /// split it also carries the series it split from, so calendars drop the occurrences
    /// the new series took over.
    Snapshot {
        rows: &'a [coaching_sessions::Model],
        split_from: Option<SeriesRows<'a>>,
        /// Rows, as they were, that may hold an override under the series they were
        /// published in. Each is replaced where the snapshot reuses its address, else
        /// cancelled.
        previous_overrides: Option<SeriesRows<'a>>,
    },
}

/// A series and every row linked to it, which its snapshot is built from.
#[derive(Clone, Copy)]
pub(crate) struct SeriesRows<'a> {
    pub(crate) series: &'a coaching_session_series::Model,
    pub(crate) rows: &'a [coaching_sessions::Model],
}

/// Who an invite for a relationship goes to, and the organization it names.
pub(crate) struct InviteParties {
    coach: users::Model,
    coachee: users::Model,
    kind: coaching_relationship_kind::Kind,
    pub(crate) organization: organizations::Model,
}

impl InviteParties {
    pub(crate) async fn load(
        db: &impl ConnectionTrait,
        relationship: &coaching_relationships::Model,
    ) -> Result<Self, Error> {
        Self::loading(
            db,
            relationship,
            organization::find_by_id(db, relationship.organization_id).map_err(Error::from),
        )
        .await
    }

    /// The parties of relationship `id`, and both participants as whom to reach, members or
    /// not: a removed member still holds the events a cancellation clears.
    pub(crate) async fn everyone(
        db: &impl ConnectionTrait,
        id: Id,
    ) -> Result<(Self, Vec<Id>), Error> {
        let parties = Self::load(db, &coaching_relationship::find_by_id(db, id).await?).await?;
        let reach = parties.participants().ids().to_vec();
        Ok((parties, reach))
    }

    /// The parties of `relationship`, and those of its participants still in its organization,
    /// the only ones its emails may reach. Read one after another, so the caller holds one
    /// pooled connection.
    pub(crate) async fn with_members(
        db: &impl ConnectionTrait,
        relationship: &coaching_relationships::Model,
    ) -> Result<(Self, Vec<Id>), Error> {
        let parties = Self::load(db, relationship).await?;
        let members = notify_member_ids(db, relationship).await?;
        Ok((parties, members))
    }

    /// The parties of `relationship`, whose `organization` the caller already holds.
    pub(crate) async fn of(
        db: &impl ConnectionTrait,
        relationship: &coaching_relationships::Model,
        organization: organizations::Model,
    ) -> Result<Self, Error> {
        Self::loading(db, relationship, ready(Ok(organization))).await
    }

    /// Reads both participants beside `organization`.
    async fn loading(
        db: &impl ConnectionTrait,
        relationship: &coaching_relationships::Model,
        organization: impl Future<Output = Result<organizations::Model, Error>>,
    ) -> Result<Self, Error> {
        let (coach, coachee, organization) = try_join!(
            user::find_by_id_without_roles(db, relationship.coach_id).map_err(Error::from),
            user::find_by_id_without_roles(db, relationship.coachee_id).map_err(Error::from),
            organization,
        )?;
        Ok(Self {
            coach,
            coachee,
            kind: relationship.kind,
            organization,
        })
    }

    pub(crate) fn participants(&self) -> Participants<'_> {
        Participants {
            coach: &self.coach,
            coachee: &self.coachee,
            kind: self.kind,
        }
    }
}

/// Build the series cancellation `.ics` body (VEVENT + RRULE). Pure: `dtstamp` injected.
/// Keeps the invite's `UID`, `DTSTART`, and `RRULE` so calendar clients match the
/// cancellation to the recurring event they already hold.
fn build_series_cancel_ics(
    coach: &users::Model,
    coachee: &users::Model,
    first_session: &coaching_sessions::Model,
    series: &coaching_session_series::Model,
    description: String,
    dtstamp: chrono::NaiveDateTime,
) -> Result<String, Error> {
    let rule: SeriesRule = serde_json::from_value(series.rule.clone())?;
    let invite = ical::IcsInvite {
        uid: ics_uid(series.id),
        // Already bumped by the caller inside the delete transaction, so the cancellation
        // outranks any edit that committed alongside it.
        sequence: series.ical_sequence,
        method: ical::Method::Cancel,
        status: ical::EventStatus::Cancelled,
        summary: session_summary(coach, coachee),
        description,
        anchor_tz: rule.zone(),
        dtstamp,
        start: first_session.date,
        duration_minutes: first_session.duration_minutes,
        organizer: platform_organizer(),
        attendees: session_attendees(coach, coachee),
        location_url: first_session.meeting_url.clone(),
        recurrence: Some(rule.recurrence),
        recurrence_id: None,
        exdates: Vec::new(),
    };
    ical::build(&invite)
}

/// True when a series member was last invited under its own `UID` rather than as an
/// occurrence of its series.
///
/// `ical_sequence > 0` with no `ical_recurrence_id` is that history: the row predates
/// `ical_recurrence_id`, so every invite for it went out self-contained, and the bump says
/// at least one was built and sent. Nothing else addresses the event such an invite
/// creates, so a series-level operation that deletes the row has to cancel it by name or
/// it strands on calendars at a time the meeting is no longer at.
///
/// The counter is a proxy, not proof: it advances when the edit commits, while the send
/// that follows is best-effort. A failed send therefore leaves a row that looks invited
/// and no event anywhere. Erring that way is deliberate, because a `CANCEL` for a `UID`
/// no calendar holds is a silent no-op, whereas the opposite mistake strands a real event
/// permanently.
fn is_orphaned_standalone(session: &coaching_sessions::Model) -> bool {
    session.coaching_session_series_id.is_some()
        && session.ical_recurrence_id.is_none()
        && session.ical_sequence > 0
}

/// The `SEQUENCE` a cancellation for `session` must carry to outrank the invite that
/// placed its event.
///
/// Bumped in memory rather than in the database because the row is being deleted by the
/// same operation, so nothing will ever read it back.
fn orphan_cancel_sequence(session: &coaching_sessions::Model) -> i32 {
    session.ical_sequence.saturating_add(1)
}

/// Build the `CANCEL` that clears the standalone event a legacy member left behind, for
/// every session in `sessions` that has one. Sessions with nothing on a calendar are
/// skipped, so the usual series carries no extra attachments at all.
fn build_orphan_cancels(
    participants: &Participants<'_>,
    sessions: &[coaching_sessions::Model],
    dtstamp: chrono::NaiveDateTime,
) -> Vec<String> {
    sessions
        .iter()
        .filter(|session| is_orphaned_standalone(session))
        .filter_map(|session| {
            // One unbuildable cancellation must not cost the series email it rides on.
            build_session_cancel_ics(
                participants.coach,
                participants.coachee,
                session,
                participants.session_cancelled_description(),
                dtstamp,
                orphan_cancel_sequence(session),
                user::timezone(participants.schedule_owner(session)),
            )
            .inspect_err(|e| {
                warn!(
                    "Could not build the standalone cancellation for session {}, so its \
                     calendar event will linger: {e:?}",
                    session.id
                )
            })
            .ok()
        })
        .collect()
}

/// Sort the overrides `previous` published for `rows` by what `current`'s invite does with
/// each address. Kept under the same `UID` at one of `current`'s slots: replaced there, by an
/// override outranking the old one's `SEQUENCE` (the larger of the session's and the
/// series'). Otherwise (a split, or a slot the new rule lacks): stale, to be cancelled.
/// A cancel at a reused address would remove the occurrence the invite re-sends.
pub(crate) fn retire_previous_overrides(
    previous: &coaching_session_series::Model,
    rows: &[coaching_sessions::Model],
    current: &coaching_session_series::Model,
) -> Result<(Vec<ReissuedOverride>, Vec<coaching_sessions::Model>), Error> {
    let slots = serde_json::from_value::<SeriesRule>(current.rule.clone())?.slots()?;
    let reused = |session: &&coaching_sessions::Model| {
        previous.id == current.id
            && session
                .ical_recurrence_id
                .is_some_and(|slot| slots.contains(&slot))
    };
    let (kept, stale): (
        Vec<&coaching_sessions::Model>,
        Vec<&coaching_sessions::Model>,
    ) = rows.iter().partition(reused);
    Ok((
        kept.into_iter()
            .filter_map(|session| {
                session.ical_recurrence_id.map(|slot| ReissuedOverride {
                    slot,
                    sequence: session.ical_sequence.max(previous.ical_sequence),
                })
            })
            .collect(),
        stale.into_iter().cloned().collect(),
    ))
}

/// Build the `CANCEL` for each override in `stale`, addressed by its series' `UID` and the
/// occurrence it overrode, so a calendar drops an exception the new invite no longer
/// carries. Its `SEQUENCE` outranks the override's, which was the larger of the session's
/// and the series'. One unbuildable cancellation is skipped rather than costing the email.
fn build_stale_override_cancels(
    participants: &Participants<'_>,
    stale: &SeriesRows<'_>,
    dtstamp: chrono::NaiveDateTime,
) -> Vec<String> {
    let Ok(rule) =
        serde_json::from_value::<SeriesRule>(stale.series.rule.clone()).inspect_err(|e| {
            warn!(
                "Could not read the rule of series {}, so its stale overrides will linger: {e:?}",
                stale.series.id
            )
        })
    else {
        return Vec::new();
    };
    stale
        .rows
        .iter()
        .filter_map(|session| {
            let outranking = coaching_sessions::Model {
                ical_sequence: session
                    .ical_sequence
                    .max(stale.series.ical_sequence)
                    .saturating_add(1),
                ..session.clone()
            };
            build_occurrence_cancel_ics(
                participants.coach,
                participants.coachee,
                &outranking,
                stale.series.id,
                rule.zone(),
                participants.session_cancelled_description(),
                dtstamp,
            )
            .inspect_err(|e| {
                warn!(
                    "Could not build the override cancellation for session {}, so its \
                     calendar exception will linger: {e:?}",
                    session.id
                )
            })
            .ok()
        })
        .collect()
}

/// The legacy members of `sessions` whose standalone event is still ahead: a past one is
/// housekeeping, not something to cancel.
fn upcoming_orphans(
    sessions: &[coaching_sessions::Model],
) -> impl Iterator<Item = &coaching_sessions::Model> {
    let now = Utc::now().naive_utc();
    sessions
        .iter()
        .filter(move |session| is_orphaned_standalone(session) && session.date >= now)
}

/// A copy of `session` whose `SEQUENCE` outranks the standalone invite that placed its event.
fn orphan_cancel(session: &coaching_sessions::Model) -> coaching_sessions::Model {
    coaching_sessions::Model {
        ical_sequence: orphan_cancel_sequence(session),
        ..session.clone()
    }
}

/// A [`Cancellation::Superseded`] email per orphan in `orphans`, for each participant
/// `audience` may reach. One orphan that fails to build is logged and skipped.
fn orphan_cancel_envelopes<'s>(
    brand: &Brand,
    audience: &Audience<'_>,
    orphans: impl IntoIterator<Item = &'s coaching_sessions::Model>,
    organization: &organizations::Model,
) -> Vec<Envelope> {
    orphans
        .into_iter()
        .flat_map(|orphan| {
            // An orphan is standalone, so its invite was anchored to its schedule owner.
            let zone = user::timezone(audience.participants.schedule_owner(orphan));
            session_cancelled_envelopes(
                brand,
                audience,
                &orphan_cancel(orphan),
                organization,
                Cancellation::Superseded,
                zone,
            )
            .inspect_err(|e| {
                warn!(
                    "Could not cancel the standalone event of session {}, so it will linger: \
                     {e:?}",
                    orphan.id
                )
            })
            .unwrap_or_default()
        })
        .collect()
}
