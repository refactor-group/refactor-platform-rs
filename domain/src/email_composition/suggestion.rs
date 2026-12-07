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
    /// The session ended within the last day, so the copy says "you just finished" rather
    /// than naming its date.
    pub just_finished: bool,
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
    pub due: Due,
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

/// When a suggested action would be due.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Due {
    /// A date, in the recipient's zone.
    Date(When),
    /// A spoken deadline no date was read from, quoted.
    Phrase(String),
    None,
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
            1 => "Review it, edit anything misinterpreted, then accept or dismiss it.",
            _ => "Review each one, edit anything misinterpreted, then accept or dismiss it.",
        }
    }

    /// That nothing is assigned until accepted, worded for one suggestion or several.
    pub fn acceptance_note(&self) -> String {
        let other = &self.parties.other.first_name;
        match self.items.len() {
            1 => format!("It doesn't become an assigned action until you or {other} accepts it."),
            _ => format!(
                "None of these become assigned actions until you or {other} accepts each one."
            ),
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
