//! Emails about a request to move a session: asked of the coach, and declined to the requester.

use super::{templates, Email, Parties, Person, When};

/// The other participant asked to move a session. Goes to the coach.
#[derive(Clone, PartialEq, Eq)]
pub struct MoveRequested {
    pub parties: Parties,
    /// The session's current start.
    pub when: When,
    /// The start they asked for.
    pub requested: When,
    /// The current year in the recipient's zone, which dates near now leave out.
    pub this_year: i32,
    /// What they wrote with the request.
    pub note: Option<String>,
    pub url: String,
}

templates!(
    MoveRequested,
    "email/move_requested.html",
    "email/move_requested.txt"
);

impl Email for MoveRequested {
    const KIND: &'static str = "move_requested";

    fn recipient(&self) -> &Person {
        &self.parties.recipient
    }

    fn organization_name(&self) -> &str {
        &self.parties.organization_name
    }

    fn subject(&self) -> String {
        format!(
            "{} asked to move your {} on {}",
            self.parties.other.full_name, self.parties.session_label, self.when.day
        )
    }
}

/// The coach kept a session where it was instead of moving it. Goes to the requester.
#[derive(Clone, PartialEq, Eq)]
pub struct MoveDeclined {
    pub parties: Parties,
    /// The session's start, which stays.
    pub when: When,
    /// The start the recipient asked for.
    pub requested: When,
    /// The current year in the recipient's zone, which dates near now leave out.
    pub this_year: i32,
    /// What the coach wrote when declining.
    pub answer_note: Option<String>,
    pub url: String,
}

templates!(
    MoveDeclined,
    "email/move_declined.html",
    "email/move_declined.txt"
);

impl Email for MoveDeclined {
    const KIND: &'static str = "move_declined";

    fn recipient(&self) -> &Person {
        &self.parties.recipient
    }

    fn organization_name(&self) -> &str {
        &self.parties.organization_name
    }

    fn subject(&self) -> String {
        format!(
            "{} kept your {} on {}",
            self.parties.other.full_name, self.parties.session_label, self.when.day
        )
    }
}

#[cfg(test)]
#[path = "move_request_tests.rs"]
mod tests;
