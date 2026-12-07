//! The email listing the actions suggested from a session's conversation.

use super::{templates, Email, Parties, Person, When};

/// Actions were suggested from a session the recipient took part in; none is an action until
/// one of them accepts it.
#[derive(Clone, PartialEq, Eq)]
pub struct SuggestedActions {
    pub parties: Parties,
    /// The session's title, when it has one.
    pub title: Option<String>,
    /// When the session started, in the recipient's zone.
    pub when: When,
    /// Oldest first; never empty.
    pub items: Vec<Item>,
    pub url: String,
}

/// One suggested action, as its recipient reads it.
#[derive(Clone, PartialEq, Eq)]
pub struct Item {
    /// What the action would say.
    pub body: String,
    pub owner: For,
    pub due: When,
    /// What the existing action it may repeat says, when the model flagged one.
    pub duplicate_of: Option<String>,
}

/// Whom a suggested action is for, as its recipient reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum For {
    You,
    /// The session's other participant.
    Other,
    Both,
    /// Nobody was named.
    Nobody,
}

templates!(
    SuggestedActions,
    "email/suggested_actions.html",
    "email/suggested_actions.txt"
);

impl SuggestedActions {
    /// How many were suggested, as the copy says it: "1 suggested action", "3 suggested actions".
    pub fn suggestion_count(&self) -> String {
        match self.items.len() {
            1 => "1 suggested action".to_string(),
            count => format!("{count} suggested actions"),
        }
    }

    /// The inbox preview line, worded for one suggestion or several.
    pub fn preheader(&self) -> &'static str {
        match self.items.len() {
            1 => "Review the suggested action, then accept or dismiss it.",
            _ => "Review each suggested action, then accept or dismiss it.",
        }
    }

    /// What to do with the suggestions, worded for one or several.
    pub fn review_note(&self) -> &'static str {
        match self.items.len() {
            1 => "Review it, then accept or dismiss it.",
            _ => "Review each one, then accept or dismiss it.",
        }
    }

    /// That nothing is an action until accepted, worded for one suggestion or several.
    pub fn acceptance_note(&self) -> String {
        let other = &self.parties.other.first_name;
        match self.items.len() {
            1 => format!("It doesn't become an action until you or {other} accepts it."),
            _ => format!("Nothing becomes an action until you or {other} accepts it."),
        }
    }

    /// Whom `item` is for, as its meta line starts: "For you", "For Alex", or the full name
    /// when both share a first name.
    pub fn owner(&self, item: &Item) -> String {
        let other = &self.parties.other;
        match item.owner {
            For::You => "For you".to_string(),
            For::Other if other.first_name == self.parties.recipient.first_name => {
                format!("For {}", other.full_name)
            }
            For::Other => format!("For {}", other.first_name),
            For::Both => "For both of you".to_string(),
            For::Nobody => "Not assigned yet".to_string(),
        }
    }
}

impl Email for SuggestedActions {
    const KIND: &'static str = "suggested_actions";

    fn recipient(&self) -> &Person {
        &self.parties.recipient
    }

    fn organization_name(&self) -> &str {
        &self.parties.organization_name
    }

    fn subject(&self) -> String {
        format!(
            "{} from your session with {}",
            self.suggestion_count(),
            self.parties.other.full_name
        )
    }
}

#[cfg(test)]
#[path = "suggestion_tests.rs"]
mod tests;
