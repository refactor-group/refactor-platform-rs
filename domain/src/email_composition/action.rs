//! The emails telling an assignee about their actions: one assigned, and those due tomorrow.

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

/// The recipient's open actions due tomorrow, in one organization.
#[derive(Clone, PartialEq, Eq)]
pub struct ActionsDue {
    pub recipient: Person,
    pub organization_name: String,
    /// The day they are due, in the recipient's zone.
    pub due: When,
    /// Never empty.
    pub items: Vec<DueAction>,
    /// The recipient's actions still open from before their last session, oldest due first;
    /// may be empty.
    pub earlier: Vec<EarlierAction>,
    /// How many more such actions there are than `earlier` lists.
    pub earlier_more: u64,
    /// The recipient's actions page.
    pub url: String,
}

/// One action due tomorrow, as its assignee reads it.
#[derive(Clone, PartialEq, Eq)]
pub struct DueAction {
    /// What the action says.
    pub body: String,
    /// The full name of the other participant in the action's relationship.
    pub with: String,
    /// The title of the goal it serves, when it serves one.
    pub goal: Option<String>,
    /// Its session's actions tab.
    pub url: String,
}

/// One action still open from before the recipient's last session, as they read it.
#[derive(Clone, PartialEq, Eq)]
pub struct EarlierAction {
    /// What the action says.
    pub body: String,
    /// Its status, for example `On hold`.
    pub status: String,
    /// When it was due, in the recipient's zone.
    pub due: When,
    /// The full name of the other participant in the action's relationship.
    pub with: String,
    /// Its session's actions tab.
    pub url: String,
}

templates!(
    ActionsDue,
    "email/actions_due.html",
    "email/actions_due.txt"
);

impl ActionsDue {
    /// How many are due, as the copy says it: "1 action", "3 actions".
    pub fn action_count(&self) -> String {
        match self.items.len() {
            1 => "1 action".to_string(),
            count => format!("{count} actions"),
        }
    }
}

impl Email for ActionsDue {
    const KIND: &'static str = "actions_due";

    fn recipient(&self) -> &Person {
        &self.recipient
    }

    fn organization_name(&self) -> &str {
        &self.organization_name
    }

    fn reason(&self) -> String {
        format!(
            "you have actions assigned to you with {} on Refactor Coach",
            self.organization_name
        )
    }

    fn subject(&self) -> String {
        format!("{} due tomorrow", self.action_count())
    }
}

#[cfg(test)]
#[path = "action_tests.rs"]
mod tests;
