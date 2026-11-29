//! The email telling an assignee about an action assigned to them.

use super::{templates, Actor, Email, Parties, Person, When};

/// An action was assigned to the recipient. The assigner is the recipient or the session's
/// other participant.
#[derive(Clone, PartialEq, Eq)]
pub struct ActionAssigned {
    pub parties: Parties,
    pub by: Actor,
    /// What the action says.
    pub body: String,
    /// When it is due, in the recipient's zone. `None` means it has no due date.
    pub due: Option<When>,
    /// The title of the goal it serves, when it serves one.
    pub goal: Option<String>,
    pub url: String,
}

templates!(
    ActionAssigned,
    "email/action_assigned.html",
    "email/action_assigned.txt"
);

impl Email for ActionAssigned {
    const KIND: &'static str = "action_assigned";

    fn recipient(&self) -> &Person {
        &self.parties.recipient
    }

    fn organization_name(&self) -> &str {
        &self.parties.organization_name
    }

    fn subject(&self) -> String {
        match self.by {
            Actor::Other => format!("{} assigned you an action", self.parties.other.full_name),
            Actor::You => "You assigned yourself an action".to_string(),
        }
    }
}

#[cfg(test)]
#[path = "action_tests.rs"]
mod tests;
