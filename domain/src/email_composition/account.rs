//! The emails about a user's account: the invitation to set it up, and a password reset.

use super::{count_of, templates, Addressee, Email, Person, FROM_DISPLAY_NAME};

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
    /// The setup link, or the dashboard when an administrator already set their password.
    pub url: String,
    /// How long the setup link lasts, for example `3 days`; `None` when `url` is the dashboard.
    pub expires_in: Option<String>,
}

templates!(Welcome, "email/welcome.html", "email/welcome.txt");

impl Email for Welcome {
    const KIND: &'static str = "welcome";

    fn addressee(&self) -> Addressee<'_> {
        Addressee {
            recipient: &self.recipient,
            organization_name: &self.organization_name,
        }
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

/// The recipient asked to reset their password.
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordReset {
    pub recipient: Person,
    /// The reset link.
    pub url: String,
    /// How long the link lasts, for example `30 minutes`.
    pub expires_in: String,
}

templates!(
    PasswordReset,
    "email/password_reset.html",
    "email/password_reset.txt"
);

impl Email for PasswordReset {
    const KIND: &'static str = "password_reset";

    /// The product as its organization. This email names none, and the value is never shown,
    /// because `reason()` is overridden.
    fn addressee(&self) -> Addressee<'_> {
        Addressee {
            recipient: &self.recipient,
            organization_name: FROM_DISPLAY_NAME,
        }
    }

    fn reason(&self) -> String {
        "a password reset was requested for your Refactor Coach account".to_string()
    }

    fn subject(&self) -> String {
        "Reset your Refactor Coach password".to_string()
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
    count_of(count, unit)
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;
