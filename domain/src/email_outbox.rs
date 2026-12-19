//! Emails written in the transaction they announce and handed to the provider by one sweep.
//!
//! A sender renders its email into an [`OutgoingEmail`], wraps it in an [`Envelope`] and
//! [`enqueue`]s it on the caller's
//! transaction, so a committed change always owes its email and a rolled-back one owes
//! none. An email carrying an expiring link is written with [`replace`] instead, under a
//! deadline, replacing any older unsent one; one that reads wrong after a known instant is
//! written with [`enqueue_until`], under that deadline. The sweep in [`crate::jobs::email_outbox`]
//! delivers each row through a [`Mailer`] under the row's own idempotency key, and
//! [`settle`] decides what the [`Receipt`] leaves behind. See
//! `docs/architecture/email_outbox.md`.

use std::fmt;
use std::slice;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{NaiveDateTime, TimeDelta, Utc};
use entity_api::email_outbox::{self, New};
use sea_orm::DatabaseTransaction;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::token_purpose::TokenPurpose;
use crate::Id;

/// An address, with the name shown beside it when there is one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mailbox {
    pub email: String,
    pub name: Option<String>,
}

/// A file sent with an email.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    /// The file's bytes, base64-encoded.
    pub content: String,
}

/// A fully rendered email, ready for any provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingEmail {
    pub from: Mailbox,
    pub to: Vec<Mailbox>,
    /// Where replies go, when not to `from`.
    pub reply_to: Option<Mailbox>,
    pub subject: String,
    pub html: String,
    /// The plain-text alternative to `html`.
    pub text: String,
    pub attachments: Vec<Attachment>,
}

/// Shows who it is between and what it carries, never its words, links or file contents.
impl fmt::Debug for OutgoingEmail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let to = self
            .to
            .iter()
            .map(|mailbox| mailbox.email.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let reply_to = self.reply_to.as_ref().map_or(String::new(), |mailbox| {
            format!(", replies to {}", mailbox.email)
        });
        let recipients = format!("from {} to {to}{reply_to}", self.from.email);
        let attachments: Vec<&str> = self
            .attachments
            .iter()
            .map(|attachment| attachment.filename.as_str())
            .collect();
        f.debug_struct("OutgoingEmail")
            .field("recipients", &recipients)
            .field("attachments", &attachments)
            .finish_non_exhaustive()
    }
}

/// The conversation an email is ordered within, per recipient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subject {
    /// Every session and series email in one coaching relationship, except the reminder.
    CoachingRelationship(Id),
    /// Every other email about one user, except those carrying an expiring link.
    User(Id),
    /// The emails carrying one user's expiring link for one purpose, so they never wait
    /// behind that user's other emails.
    Token(Id, TokenPurpose),
}

impl Subject {
    /// The stored form of this subject.
    pub fn key(&self) -> String {
        match self {
            Subject::CoachingRelationship(id) => format!("coaching_relationship/{id}"),
            Subject::User(id) => format!("user/{id}"),
            Subject::Token(id, purpose) => format!("user/{id}/{purpose}"),
        }
    }
}

/// A rendered email with the conversation it belongs to and who receives it.
#[derive(Debug)]
pub struct Envelope {
    /// Stable notification name, for logs and audit.
    pub kind: &'static str,
    pub subject: Subject,
    pub recipient_id: Id,
    pub email: OutgoingEmail,
}

impl TryFrom<Envelope> for New {
    type Error = Error;

    fn try_from(envelope: Envelope) -> Result<Self, Error> {
        Ok(New {
            kind: envelope.kind.to_string(),
            subject_key: envelope.subject.key(),
            recipient_user_id: envelope.recipient_id,
            request: serde_json::to_value(&envelope.email)?,
            deadline: None,
        })
    }
}

/// A rendered email carrying one user's expiring link, with when that link expires.
#[derive(Debug)]
pub struct TokenEnvelope {
    /// Stable notification name, for logs and audit.
    pub kind: &'static str,
    pub recipient_id: Id,
    /// What the link lets its reader do.
    pub purpose: TokenPurpose,
    pub email: OutgoingEmail,
    /// When the link expires, naive UTC; the email is never sent after it.
    pub deadline: NaiveDateTime,
}

impl TryFrom<TokenEnvelope> for New {
    type Error = Error;

    fn try_from(envelope: TokenEnvelope) -> Result<Self, Error> {
        let row = New::try_from(Envelope {
            kind: envelope.kind,
            subject: Subject::Token(envelope.recipient_id, envelope.purpose),
            recipient_id: envelope.recipient_id,
            email: envelope.email,
        })?;
        Ok(New {
            deadline: Some(envelope.deadline),
            ..row
        })
    }
}

/// Writes `envelopes` to the outbox on `txn`, in order; returns how many were written.
///
/// Takes the transaction that makes the change the emails announce, so the rows commit or
/// roll back with it. Each conversation is locked until that transaction ends, so a second
/// writer to it waits for this one to commit and stamps a later time.
pub async fn enqueue(
    txn: &DatabaseTransaction,
    envelopes: impl IntoIterator<Item = Envelope>,
) -> Result<usize, Error> {
    let rows = envelopes
        .into_iter()
        .map(New::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    let count = rows.len();
    email_outbox::lock_conversations(txn, &rows).await?;
    email_outbox::insert(txn, rows, Utc::now().naive_utc()).await?;
    Ok(count)
}

/// Writes `envelope` to the outbox on `txn` as [`enqueue`] does, never to be sent at or
/// after `deadline`, naive UTC.
///
/// For an email that reads wrong once a known instant has passed, such as a reminder that
/// something is due tomorrow. Unlike [`replace`] it supersedes nothing: a later email in the
/// conversation does not make this one useless.
pub async fn enqueue_until(
    txn: &DatabaseTransaction,
    envelope: Envelope,
    deadline: NaiveDateTime,
) -> Result<(), Error> {
    let row = New {
        deadline: Some(deadline),
        ..New::try_from(envelope)?
    };
    email_outbox::lock_conversations(txn, slice::from_ref(&row)).await?;
    email_outbox::insert(txn, vec![row], Utc::now().naive_utc()).await?;
    Ok(())
}

/// What a row an email replaced is failed with.
const SUPERSEDED: &str = "superseded by a newer email";

/// Writes `envelope` to the outbox on `txn` in its [`Subject::Token`] conversation, failing
/// every older email there that has not gone out yet.
///
/// For an email whose link a newer one makes useless. An older email already being sent
/// finishes if it can, but its deadline becomes now, so it is never sent on a retry and
/// this one is sent at once. Locks the conversation as [`enqueue`] does, so take it after
/// the change's own writes.
pub async fn replace(txn: &DatabaseTransaction, envelope: TokenEnvelope) -> Result<(), Error> {
    let row = New::try_from(envelope)?;
    email_outbox::lock_conversations(txn, slice::from_ref(&row)).await?;
    let now = Utc::now().naive_utc();
    email_outbox::supersede(txn, &row, now, SUPERSEDED).await?;
    email_outbox::insert(txn, vec![row], now).await?;
    Ok(())
}

/// What the provider made of one delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Receipt {
    /// Sent now, or already sent under this key.
    Accepted,
    /// Came at a bad time; the same request may succeed later, no sooner than `after`.
    Retry {
        after: Option<Duration>,
        error: String,
    },
    /// The request itself was refused, so sending it again gets the same answer.
    Rejected(String),
}

/// Hands one rendered email to an email provider.
#[async_trait]
pub trait Mailer: Send + Sync + 'static {
    /// Delivers `email` under idempotency `key`, so a repeat with the same key sends once.
    async fn deliver(&self, key: &str, email: &OutgoingEmail) -> Receipt;
}

/// The idempotency key of the outbox row `id`.
pub fn idempotency_key(id: Id) -> String {
    format!("email-outbox/{id}")
}

/// What a row becomes after an attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transition {
    Sent,
    Retry {
        not_before: NaiveDateTime,
        error: String,
    },
    Fail(String),
    /// Failed, since its retry could not come before its deadline; carries the provider's
    /// error.
    MissedDeadline(String),
}

/// Why a row is failed without another attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lapse {
    /// Older than the policy's max age.
    Expired,
    /// Past the deadline it was written with.
    PastDeadline,
}

impl Lapse {
    /// What the row's `last_error` records.
    pub fn reason(self) -> &'static str {
        match self {
            Lapse::Expired => "expired before it could be sent",
            Lapse::PastDeadline => "deadline passed before it could be sent",
        }
    }
}

/// How retries back off, when a row is too old to try, and how long a claim lasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Wait after the first failed attempt; doubles with each one after.
    pub base: TimeDelta,
    /// Longest wait between attempts.
    pub cap: TimeDelta,
    /// Age past which a row is failed without an attempt, inside the provider's key window.
    pub max_age: TimeDelta,
    /// How long a sweep's claim holds a row.
    pub lease: TimeDelta,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base: TimeDelta::seconds(30),
            cap: TimeDelta::minutes(30),
            max_age: TimeDelta::hours(20),
            lease: TimeDelta::minutes(5),
        }
    }
}

impl RetryPolicy {
    /// Wait after `attempts` failed attempts, or the provider's `retry_after` when longer.
    pub fn backoff(&self, attempts: i16, retry_after: Option<Duration>) -> TimeDelta {
        let doublings = u32::try_from(attempts.saturating_sub(1)).unwrap_or(0);
        let exponential = 2i32
            .checked_pow(doublings)
            .and_then(|factor| self.base.checked_mul(factor))
            .map_or(self.cap, |wait| wait.min(self.cap));
        // Any wait past `max_age` ends in expiry, so it is clamped there.
        let requested = retry_after.map_or(TimeDelta::zero(), |after| {
            TimeDelta::from_std(after).map_or(self.max_age, |after| after.min(self.max_age))
        });
        exponential.max(requested)
    }

    /// Why a row written at `created_at` with `deadline` may no longer be attempted at `now`,
    /// if so. It expires at the earlier of its max age and its deadline.
    pub fn lapsed(
        &self,
        created_at: NaiveDateTime,
        deadline: Option<NaiveDateTime>,
        now: NaiveDateTime,
    ) -> Option<Lapse> {
        let aged = created_at + self.max_age;
        let (expires_at, lapse) = deadline
            .filter(|deadline| *deadline < aged)
            .map_or((aged, Lapse::Expired), |deadline| {
                (deadline, Lapse::PastDeadline)
            });
        (now >= expires_at).then_some(lapse)
    }
}

/// What `receipt` for attempt number `attempts` at `now` leaves a row with `deadline` as.
/// A retry that could not come before the deadline fails now.
pub fn settle(
    receipt: &Receipt,
    attempts: i16,
    deadline: Option<NaiveDateTime>,
    now: NaiveDateTime,
    policy: &RetryPolicy,
) -> Transition {
    match receipt {
        Receipt::Accepted => Transition::Sent,
        Receipt::Retry { after, error } => {
            let not_before = now + policy.backoff(attempts, *after);
            if deadline.is_some_and(|deadline| not_before >= deadline) {
                Transition::MissedDeadline(error.clone())
            } else {
                Transition::Retry {
                    not_before,
                    error: error.clone(),
                }
            }
        }
        Receipt::Rejected(error) => Transition::Fail(error.clone()),
    }
}

#[cfg(test)]
#[path = "email_outbox_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "email_outbox_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(all(test, feature = "mock"))]
#[path = "email_outbox_mock_tests.rs"]
mod mock_tests;
