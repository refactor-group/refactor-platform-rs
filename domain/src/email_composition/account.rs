//! The email inviting a new user to set up their account.

use super::{templates, Email, Person};

/// The recipient was given an account in an organization by one of its administrators and has
/// yet to set a password.
#[derive(Clone, PartialEq, Eq)]
pub struct Welcome {
    pub recipient: Person,
    /// The administrator who invited them.
    pub inviter: Person,
    pub organization_name: String,
    /// What their sessions are called, for example `coaching session`.
    pub session_label: &'static str,
    pub session_label_plural: &'static str,
    /// The setup link.
    pub url: String,
    /// How long the link lasts, for example `3 days`.
    pub expires_in: String,
}

templates!(Welcome, "email/welcome.html", "email/welcome.txt");

impl Email for Welcome {
    const KIND: &'static str = "welcome";

    fn recipient(&self) -> &Person {
        &self.recipient
    }

    fn organization_name(&self) -> &str {
        &self.organization_name
    }

    fn reason(&self) -> String {
        format!(
            "you were invited to {} on Refactor Coach",
            self.organization_name
        )
    }

    fn subject(&self) -> String {
        format!("{} invited you to Refactor Coach", self.inviter.full_name)
    }
}

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// `seconds` in words: whole days, else whole hours, else minutes rounded up, for example
/// `3 days` or `1 hour`.
pub fn expires_in(seconds: u64) -> String {
    let (count, unit) = [(DAY, "day"), (HOUR, "hour")]
        .into_iter()
        .find(|(length, _)| seconds >= *length && seconds.is_multiple_of(*length))
        .map_or(
            (seconds.div_ceil(MINUTE).max(1), "minute"),
            |(length, unit)| (seconds / length, unit),
        );
    match count {
        1 => format!("1 {unit}"),
        n => format!("{n} {unit}s"),
    }
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;
