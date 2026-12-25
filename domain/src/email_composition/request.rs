//! Emails about a request to move a session or for a new one: asked of the coach, and
//! declined to the requester.

use super::{templates, Addressee, Bodies, Email, Parties, When};

/// A kind of request: the outbox kinds of its emails and what only its copy shows.
pub trait Kind {
    /// The outbox kind of the email asking the coach.
    const REQUESTED: &'static str;
    /// The outbox kind of the email declining it.
    const DECLINED: &'static str;

    /// What the request asks for, which the copy branches on.
    fn ask(&self) -> Ask<'_>;
}

/// What a request asks for.
pub enum Ask<'a> {
    /// To move the session that starts at this time.
    Move(&'a When),
    /// A new session this long.
    NewSession(&'a str),
}

/// A request to move a session.
#[derive(Clone, PartialEq, Eq)]
pub struct Move {
    /// The session's current start.
    pub when: When,
}

impl Kind for Move {
    const REQUESTED: &'static str = "move_requested";
    const DECLINED: &'static str = "move_declined";

    fn ask(&self) -> Ask<'_> {
        Ask::Move(&self.when)
    }
}

/// A request for a new session.
#[derive(Clone, PartialEq, Eq)]
pub struct NewSession {
    /// How long they asked for.
    pub duration: String,
}

impl Kind for NewSession {
    const REQUESTED: &'static str = "session_requested";
    const DECLINED: &'static str = "session_request_declined";

    fn ask(&self) -> Ask<'_> {
        Ask::NewSession(&self.duration)
    }
}

/// The other participant asked the coach for a session, or to move one. Goes to the coach.
#[derive(Clone, PartialEq, Eq)]
pub struct Requested<K> {
    pub parties: Parties,
    pub kind: K,
    /// The start they asked for.
    pub requested: When,
    /// The current year in the recipient's zone, which dates near now leave out.
    pub this_year: i32,
    /// What they wrote with the request.
    pub note: Option<String>,
    pub url: String,
}

/// The other participant asked to move a session.
pub type MoveRequested = Requested<Move>;

/// The coachee asked for a new session.
pub type SessionRequested = Requested<NewSession>;

templates!(MoveRequested, "email/requested.html", "email/requested.txt");
templates!(
    SessionRequested,
    "email/requested.html",
    "email/requested.txt"
);

impl<K: Kind> Email for Requested<K>
where
    Self: Bodies,
{
    const KIND: &'static str = K::REQUESTED;

    fn addressee(&self) -> Addressee<'_> {
        (&self.parties).into()
    }

    fn subject(&self) -> String {
        let Parties {
            other,
            session_label,
            ..
        } = &self.parties;
        match self.kind.ask() {
            Ask::Move(when) => format!(
                "{} asked to move your {session_label} on {}",
                other.full_name, when.day
            ),
            Ask::NewSession(_) => format!(
                "{} asked for a new {session_label} on {}",
                other.full_name, self.requested.day
            ),
        }
    }
}

/// The coach declined a request, keeping a session where it was or not adding one. Goes to
/// the requester.
#[derive(Clone, PartialEq, Eq)]
pub struct Declined<K> {
    pub parties: Parties,
    pub kind: K,
    /// The start the recipient asked for.
    pub requested: When,
    /// The current year in the recipient's zone, which dates near now leave out.
    pub this_year: i32,
    /// What the coach wrote when declining.
    pub answer_note: Option<String>,
    pub url: String,
}

/// The coach kept a session where it was instead of moving it.
pub type MoveDeclined = Declined<Move>;

/// The coach declined a request for a new session.
pub type SessionRequestDeclined = Declined<NewSession>;

templates!(MoveDeclined, "email/declined.html", "email/declined.txt");
templates!(
    SessionRequestDeclined,
    "email/declined.html",
    "email/declined.txt"
);

impl<K: Kind> Email for Declined<K>
where
    Self: Bodies,
{
    const KIND: &'static str = K::DECLINED;

    fn addressee(&self) -> Addressee<'_> {
        (&self.parties).into()
    }

    fn subject(&self) -> String {
        let Parties {
            other,
            session_label,
            ..
        } = &self.parties;
        match self.kind.ask() {
            Ask::Move(when) => format!(
                "{} kept your {session_label} on {}",
                other.full_name, when.day
            ),
            Ask::NewSession(_) => format!(
                "{} can't make your requested {session_label} on {}",
                other.full_name, self.requested.day
            ),
        }
    }
}

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
