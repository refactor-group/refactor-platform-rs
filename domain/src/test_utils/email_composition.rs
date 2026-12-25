//! One sample of each composed email, for snapshots, layout checks and previews.

use crate::email_composition::action::{DueAction, DueGroup, EarlierAction, EarlierSection};
use crate::email_composition::organization::Membership;
use crate::email_composition::request::{Move, NewSession};
use crate::email_composition::series::Scope;
use crate::email_composition::session::CancelReason;
use crate::email_composition::suggestion::{For, Item};
use crate::email_composition::{
    calendar_attachments, compose, ActionAssigned, ActionsDue, Actor, AddedToOrganization, Bodies,
    Brand, Email, MoveDeclined, MoveRequested, Parties, PasswordReset, Person, SeriesCancelled,
    SeriesRescheduled, SeriesScheduled, SessionCancelled, SessionReminder, SessionRequestDeclined,
    SessionRequested, SessionRescheduled, SessionScheduled, SuggestedActions, Welcome, When,
};
use crate::email_outbox::{Attachment, OutgoingEmail};
use crate::gateway::ical::Method;

pub(crate) fn brand() -> Brand {
    Brand::new("https://app.example.com")
}

pub(crate) fn parties() -> Parties {
    Parties {
        recipient: Person {
            first_name: "Jane".into(),
            full_name: "Jane Doe".into(),
            email: "jane@example.com".into(),
        },
        other: Person {
            first_name: "Alex".into(),
            full_name: "Alex Smith".into(),
            email: "alex@example.com".into(),
        },
        session_label: "coaching session",
        session_label_plural: "coaching sessions",
        organization_name: "Acme Corp".into(),
    }
}

/// A [`When`] whose `date` reads `date`, for example `Wednesday, March 4, 2026`.
pub(crate) fn when(date: &str, day: &str, time: &str) -> When {
    let (date_without_year, year) = date.rsplit_once(", ").expect("a date with its year");
    When {
        date: date.into(),
        date_without_year: date_without_year.into(),
        year: year.parse().expect("a year"),
        day: day.into(),
        time: time.into(),
    }
}

fn march_4() -> When {
    when("Wednesday, March 4, 2026", "Wed, Mar 4", "10:00 AM")
}

const SESSION_URL: &str = "https://app.example.com/coaching-sessions/1";

/// A one-part calendar attachment with `method`.
pub(crate) fn calendar(method: &Method) -> Vec<Attachment> {
    calendar_attachments([("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n", method)])
}

pub(crate) fn session_scheduled() -> SessionScheduled {
    SessionScheduled {
        parties: parties(),
        by: Actor::Other,
        when: march_4(),
        duration: "1 hour".into(),
        url: SESSION_URL.into(),
        calendar: calendar(&Method::Request),
    }
}

pub(crate) fn session_rescheduled() -> SessionRescheduled {
    SessionRescheduled {
        parties: parties(),
        when: march_4(),
        previous: Some(when("Tuesday, March 3, 2026", "Tue, Mar 3", "4:00 PM")),
        duration: "1 hour".into(),
        url: SESSION_URL.into(),
        calendar: calendar(&Method::Request),
    }
}

pub(crate) fn session_cancelled() -> SessionCancelled {
    SessionCancelled {
        parties: parties(),
        when: march_4(),
        reason: CancelReason::Cancelled { by: Actor::Other },
        calendar: calendar(&Method::Cancel),
    }
}

pub(crate) fn session_reminder() -> SessionReminder {
    SessionReminder {
        parties: parties(),
        title: Some("Quarterly planning".into()),
        when: march_4(),
        duration: "1 hour".into(),
        url: SESSION_URL.into(),
    }
}

/// A note over two lines, with markup that must reach the HTML as text.
const NOTE: &str = "I have a <b>conflict</b> that morning.\nCould we try the afternoon?";

/// A start the sample requests ask for.
fn march_5() -> When {
    when("Thursday, March 5, 2026", "Thu, Mar 5", "2:00 PM")
}

/// Alex asked Jane, his coach, to move their session, with a note.
pub(crate) fn move_requested() -> MoveRequested {
    MoveRequested {
        parties: parties(),
        kind: Move { when: march_4() },
        requested: march_5(),
        this_year: 2026,
        note: Some(NOTE.into()),
        url: SESSION_URL.into(),
    }
}

/// Alex, Jane's coach, kept their session where it was, with a note.
pub(crate) fn move_declined() -> MoveDeclined {
    MoveDeclined {
        parties: parties(),
        kind: Move { when: march_4() },
        requested: march_5(),
        this_year: 2026,
        answer_note: Some(NOTE.into()),
        url: SESSION_URL.into(),
    }
}

/// The sample dashboard link.
pub(crate) const DASHBOARD_URL: &str = "https://app.example.com/dashboard";

/// A request for an hour-long session.
fn an_hour() -> NewSession {
    NewSession {
        duration: "1 hour".into(),
    }
}

/// Alex asked Jane, his coach, for a new hour-long session, with a note.
pub(crate) fn session_requested() -> SessionRequested {
    SessionRequested {
        parties: parties(),
        kind: an_hour(),
        requested: march_5(),
        this_year: 2026,
        note: Some(NOTE.into()),
        url: format!("{DASHBOARD_URL}?session_request=1"),
    }
}

/// Alex, Jane's coach, declined her request for a new session, with a note.
pub(crate) fn session_request_declined() -> SessionRequestDeclined {
    SessionRequestDeclined {
        parties: parties(),
        kind: an_hour(),
        requested: march_5(),
        this_year: 2026,
        answer_note: Some(NOTE.into()),
        url: DASHBOARD_URL.into(),
    }
}

pub(crate) fn series_scheduled() -> SeriesScheduled {
    SeriesScheduled {
        parties: parties(),
        by: Actor::Other,
        first: march_4(),
        last_date: "Wednesday, May 27, 2026".into(),
        duration: "1 hour".into(),
        cadence: "Weekly on Wednesday".into(),
        count: 13,
        url: SESSION_URL.into(),
        calendar: calendar(&Method::Request),
    }
}

pub(crate) fn series_rescheduled() -> SeriesRescheduled {
    SeriesRescheduled {
        parties: parties(),
        by: Actor::Other,
        scope: Scope::WholeSeries {
            previous_start: Some(when("Tuesday, March 3, 2026", "Tue, Mar 3", "4:00 PM")),
            previous_cadence: Some("Weekly on Tuesday".into()),
        },
        starts: march_4(),
        cadence: "Weekly on Wednesday".into(),
        duration: "1 hour".into(),
        last_date: "Wednesday, May 27, 2026".into(),
        count: 13,
        url: SESSION_URL.into(),
        calendar: calendar(&Method::Request),
    }
}

pub(crate) fn series_cancelled() -> SeriesCancelled {
    SeriesCancelled {
        parties: parties(),
        by: Actor::Other,
        count: 13,
        first_date: "Wednesday, March 4, 2026".into(),
        last_date: "Wednesday, May 27, 2026".into(),
        calendar: calendar(&Method::Cancel),
    }
}

pub(crate) fn series_rescheduled_from_session() -> SeriesRescheduled {
    SeriesRescheduled {
        scope: Scope::FromSession {
            first_moved_date: "Wednesday, March 4, 2026".into(),
            previous_cadence: "Weekly on Tuesday".into(),
            previous_time: "4:00 PM".into(),
        },
        count: 12,
        ..series_rescheduled()
    }
}

pub(crate) fn action_assigned() -> ActionAssigned {
    ActionAssigned {
        parties: parties(),
        by: Actor::Other,
        body: "Draft the hiring plan".into(),
        due: Some(march_4()),
        goal: Some("Grow the team".into()),
        url: format!("{SESSION_URL}?tab=actions"),
    }
}

/// Two of Jane's actions due tomorrow from her coaching with Alex, one serving a goal, ahead
/// of their next session.
pub(crate) fn actions_due() -> ActionsDue {
    let Parties {
        recipient,
        organization_name,
        ..
    } = parties();
    ActionsDue {
        recipient,
        organization_name,
        due: march_4(),
        this_year: 2026,
        groups: vec![DueGroup {
            with: "Alex Smith".into(),
            session_label: "coaching session",
            session_label_plural: "coaching sessions",
            next: Some(when("Thursday, March 5, 2026", "Thu, Mar 5", "10:00 AM")),
            items: vec![
                DueAction {
                    body: "Draft the hiring plan".into(),
                    goal: Some("Grow the team".into()),
                    url: format!("{SESSION_URL}?tab=actions"),
                },
                DueAction {
                    body: "Send the interview rubric".into(),
                    goal: None,
                    url: format!("{SESSION_URL}?tab=actions"),
                },
            ],
        }],
        earlier: Vec::new(),
        url: "https://app.example.com/actions".into(),
    }
}

/// One of Jane's actions due tomorrow from her sessions with Sam, a colleague, with no
/// session scheduled.
pub(crate) fn colleague_group() -> DueGroup {
    DueGroup {
        with: "Sam Lee".into(),
        session_label: "session",
        session_label_plural: "sessions",
        next: None,
        items: vec![DueAction {
            body: "Review the onboarding plan".into(),
            goal: None,
            url: "https://app.example.com/coaching-sessions/2?tab=actions".into(),
        }],
    }
}

/// [`actions_due`], with Jane's actions still open from before her last session: one in
/// progress, two not started and one on hold.
pub(crate) fn actions_due_with_earlier() -> ActionsDue {
    let earlier = |body: &str, date: &str, day: &str, with: &str, session: u32| EarlierAction {
        body: body.into(),
        due: when(date, day, "5:00 PM"),
        with: with.into(),
        url: format!("https://app.example.com/coaching-sessions/{session}?tab=actions"),
    };
    let section = |heading: &str, items| EarlierSection {
        heading: heading.into(),
        items,
        more: 0,
    };
    ActionsDue {
        earlier: vec![
            section(
                "In progress",
                vec![earlier(
                    "Share the team charter",
                    "Monday, February 23, 2026",
                    "Mon, Feb 23",
                    "Alex Smith",
                    1,
                )],
            ),
            section(
                "Not started",
                vec![
                    earlier(
                        "Read the onboarding guide",
                        "Tuesday, February 24, 2026",
                        "Tue, Feb 24",
                        "Sam Lee",
                        2,
                    ),
                    earlier(
                        "Book the offsite",
                        "Friday, February 27, 2026",
                        "Fri, Feb 27",
                        "Alex Smith",
                        1,
                    ),
                ],
            ),
            section(
                "On hold",
                vec![earlier(
                    "Pick a recruiting agency",
                    "Wednesday, February 25, 2026",
                    "Wed, Feb 25",
                    "Alex Smith",
                    1,
                )],
            ),
        ],
        ..actions_due()
    }
}

/// Three actions suggested from an untitled session: one for Jane due on the date it named,
/// one for Alex and one for both due on the default date, the last maybe repeating an action.
pub(crate) fn suggested_actions() -> SuggestedActions {
    SuggestedActions {
        parties: parties(),
        title: None,
        when: march_4(),
        items: vec![
            Item {
                body: "Draft the hiring plan".into(),
                owner: For::You,
                due: when("Friday, March 6, 2026", "Fri, Mar 6", "12:00 PM"),
                duplicate_of: None,
            },
            Item {
                body: "Send the interview rubric".into(),
                owner: For::Other,
                due: when("Wednesday, March 11, 2026", "Wed, Mar 11", "3:00 PM"),
                duplicate_of: None,
            },
            Item {
                body: "Agree on the first two roles".into(),
                owner: For::Both,
                due: when("Wednesday, March 11, 2026", "Wed, Mar 11", "3:00 PM"),
                duplicate_of: Some("Pick the first roles to hire".into()),
            },
        ],
        url: format!("{SESSION_URL}?tab=actions&review=suggestions"),
    }
}

pub(crate) fn added_to_organization() -> AddedToOrganization {
    let Parties {
        recipient,
        other,
        organization_name,
        ..
    } = parties();
    AddedToOrganization {
        recipient,
        inviter: other,
        organization_name,
        membership: Membership::Member,
        several_organizations: false,
        url: DASHBOARD_URL.into(),
    }
}

/// Invited to Acme Corp by Alex Smith, with coaching relationships only.
pub(crate) fn welcome() -> Welcome {
    let Parties {
        recipient,
        other,
        session_label,
        session_label_plural,
        organization_name,
    } = parties();
    Welcome {
        recipient,
        inviter: other,
        organization_name,
        session_label,
        session_label_plural,
        url: "https://app.example.com/setup/raw-token".into(),
        expires_in: Some("3 days".into()),
    }
}

/// Jane asked to reset her password.
pub(crate) fn password_reset() -> PasswordReset {
    PasswordReset {
        recipient: parties().recipient,
        url: "https://app.example.com/reset-password/raw-token".into(),
        expires_in: "30 minutes".into(),
    }
}

/// Every kind's sample, and the series reschedule from one session on, composed with
/// `brand`, beside its name.
pub(crate) fn every_email(brand: &Brand) -> Vec<(&'static str, OutgoingEmail)> {
    fn composed<E: Email>(email: &E, brand: &Brand) -> (&'static str, OutgoingEmail) {
        (E::KIND, compose(email, brand).expect("the sample composes"))
    }
    vec![
        composed(&session_scheduled(), brand),
        composed(&session_rescheduled(), brand),
        composed(&session_cancelled(), brand),
        composed(&session_reminder(), brand),
        composed(&move_requested(), brand),
        composed(&move_declined(), brand),
        composed(&session_requested(), brand),
        composed(&session_request_declined(), brand),
        composed(&series_scheduled(), brand),
        composed(&series_rescheduled(), brand),
        (
            "series_rescheduled_from_session",
            compose(&series_rescheduled_from_session(), brand).expect("the sample composes"),
        ),
        composed(&series_cancelled(), brand),
        composed(&action_assigned(), brand),
        composed(&actions_due_with_earlier(), brand),
        composed(&suggested_actions(), brand),
        composed(&added_to_organization(), brand),
        composed(&welcome(), brand),
        composed(&password_reset(), brand),
    ]
}

/// `email`'s HTML and text bodies, rendered with [`brand`].
pub(crate) fn bodies(email: &impl Bodies) -> (String, String) {
    let brand = brand();
    (
        email.html(&brand).expect("the HTML renders"),
        email.text(&brand).expect("the text renders"),
    )
}

/// Whether `email`'s HTML and text each show a note from Alex.
pub(crate) fn shows_a_note(email: &impl Bodies) -> (bool, bool) {
    let (html, text) = bodies(email);
    (
        html.contains(">Note from Alex</p>"),
        text.contains("\nNote from Alex: "),
    )
}

/// Everything `email` says, for a snapshot: its subject, its preheader and its text.
pub(crate) fn copy<E: Email>(email: &E) -> String {
    let composed = compose(email, &brand()).expect("the email composes");
    format!(
        "Subject: {}\nPreheader: {}\n\n{}\n",
        composed.subject,
        preheader(&composed.html),
        composed.text
    )
}

/// The hidden preheader of a composed email's HTML, without its padding.
fn preheader(html: &str) -> &str {
    html.split_once(r#"<div style="display: none;"#)
        .and_then(|(_, rest)| rest.split_once('>'))
        .and_then(|(_, rest)| rest.split_once('\u{200c}'))
        .map(|(preheader, _)| preheader)
        .expect("the layout has a preheader")
}
