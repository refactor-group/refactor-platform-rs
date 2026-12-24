//! Emails about a request for a new session: asked of the coach, and declined to the requester.

use super::{templates, Email, Parties, Person, When};

/// The coachee asked for a new session. Goes to the coach.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionRequested {
    pub parties: Parties,
    /// The start they asked for.
    pub requested: When,
    /// The current year in the recipient's zone, which dates near now leave out.
    pub this_year: i32,
    /// How long they asked for.
    pub duration: String,
    /// What they wrote with the request.
    pub note: Option<String>,
    pub url: String,
}

templates!(
    SessionRequested,
    "email/session_requested.html",
    "email/session_requested.txt"
);

impl Email for SessionRequested {
    const KIND: &'static str = "session_requested";

    fn recipient(&self) -> &Person {
        &self.parties.recipient
    }

    fn organization_name(&self) -> &str {
        &self.parties.organization_name
    }

    fn subject(&self) -> String {
        format!(
            "{} asked for a new {} on {}",
            self.parties.other.full_name, self.parties.session_label, self.requested.day
        )
    }
}

/// The coach declined a request for a new session. Goes to the requester.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionRequestDeclined {
    pub parties: Parties,
    /// The start the recipient asked for.
    pub requested: When,
    /// The current year in the recipient's zone, which dates near now leave out.
    pub this_year: i32,
    /// What the coach wrote when declining.
    pub answer_note: Option<String>,
    pub url: String,
}

templates!(
    SessionRequestDeclined,
    "email/session_request_declined.html",
    "email/session_request_declined.txt"
);

impl Email for SessionRequestDeclined {
    const KIND: &'static str = "session_request_declined";

    fn recipient(&self) -> &Person {
        &self.parties.recipient
    }

    fn organization_name(&self) -> &str {
        &self.parties.organization_name
    }

    fn subject(&self) -> String {
        format!(
            "{} can't make your requested {} on {}",
            self.parties.other.full_name, self.parties.session_label, self.requested.day
        )
    }
}

#[cfg(test)]
#[path = "session_request_tests.rs"]
mod tests;
