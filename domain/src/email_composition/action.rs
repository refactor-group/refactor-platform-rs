//! The emails telling an assignee about their actions: one assigned, and those due tomorrow.

use std::borrow::Cow;

use super::{count_of, templates, Actor, Email, Parties, Person, When};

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
    /// The current year in the recipient's zone, which dates near now leave out.
    pub this_year: i32,
    /// The actions, one group per other person, soonest next session first; never empty.
    pub groups: Vec<DueGroup>,
    /// The recipient's actions still open from before their last session, one section per
    /// status that has any: in progress, not started, on hold; may be empty.
    pub earlier: Vec<EarlierSection>,
    /// The recipient's actions page.
    pub url: String,
}

/// The actions due tomorrow from one relationship, and its next session.
#[derive(Clone, PartialEq, Eq)]
pub struct DueGroup {
    /// The full name of the relationship's other participant.
    pub with: String,
    /// What the relationship's sessions are called, singular and plural.
    pub session_label: &'static str,
    pub session_label_plural: &'static str,
    /// The relationship's next session, in the recipient's zone, when one is scheduled.
    pub next: Option<When>,
    /// Never empty.
    pub items: Vec<DueAction>,
}

impl DueGroup {
    /// How many are due in this group, with its verb: "1 action is", "2 actions are".
    pub fn actions_are(&self) -> String {
        let verb = if self.items.len() == 1 { "is" } else { "are" };
        format!("{} {verb}", actions(self.items.len()))
    }
}

/// One action due tomorrow, as its assignee reads it.
#[derive(Clone, PartialEq, Eq)]
pub struct DueAction {
    /// What the action says.
    pub body: String,
    /// The title of the goal it serves, when it serves one.
    pub goal: Option<String>,
    /// Its session's actions tab.
    pub url: String,
}

/// The recipient's earlier actions in one status.
#[derive(Clone, PartialEq, Eq)]
pub struct EarlierSection {
    /// The status, for example `On hold`.
    pub heading: String,
    /// Oldest due first; never empty.
    pub items: Vec<EarlierAction>,
    /// How many more in this status there are than `items` lists.
    pub more: u64,
}

/// One action still open from before the recipient's last session, as they read it.
#[derive(Clone, PartialEq, Eq)]
pub struct EarlierAction {
    /// What the action says.
    pub body: String,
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
    /// `when`'s full date, with its year only when that is not this year.
    pub fn near<'a>(&self, when: &'a When) -> &'a str {
        when.date_near(self.this_year)
    }

    /// `when`'s short date, with its year only when that is not this year.
    pub fn near_day<'a>(&self, when: &'a When) -> Cow<'a, str> {
        when.day_near(self.this_year)
    }
}

/// `count` actions as the copy says it: "1 action", "3 actions".
fn actions(count: usize) -> String {
    count_of(count, "action")
}

/// Whose sessions the actions in `groups` come from, as the subject says it, in their
/// relationships' session label: "coaching session with A", "coaching sessions with A and
/// B", "sessions with A, B and 2 others" when their labels differ.
fn sessions_with(groups: &[DueGroup]) -> String {
    let plural = match groups {
        [first, rest @ ..]
            if rest
                .iter()
                .all(|group| group.session_label_plural == first.session_label_plural) =>
        {
            first.session_label_plural
        }
        _ => "sessions",
    };
    match groups {
        [one] => format!("{} with {}", one.session_label, one.with),
        [first, second] => format!("{plural} with {} and {}", first.with, second.with),
        [first, second, rest @ ..] => format!(
            "{plural} with {}, {} and {}",
            first.with,
            second.with,
            count_of(rest.len(), "other")
        ),
        [] => plural.to_string(),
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
        let count = self.groups.iter().map(|group| group.items.len()).sum();
        format!(
            "{} due tomorrow from your {}",
            actions(count),
            sessions_with(&self.groups)
        )
    }
}

#[cfg(test)]
#[path = "action_tests.rs"]
mod tests;
