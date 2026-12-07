//! Logs how many signed-in users have the app open, for the observability dashboard.
//!
//! Every five minutes this writes one line:
//!
//! ```text
//! [active-users] active=3 inactive=5 sse_connections=4
//! ```
//!
//! - `active`: distinct users signed in (an unexpired login session) with at least one open
//!   event stream, which every signed-in browser tab keeps open.
//! - `inactive`: distinct users signed in with no open event stream. Sessions slide with
//!   each request, so this is everyone who used the app within the session expiry window
//!   and has no tab open now.
//! - `sse_connections`: open event streams, one per tab, whether or not their session is
//!   still valid.
//!
//! The observability dashboard reads this line from Loki, so its format is a contract with
//! `refactor-platform-observability`.
//!
//! The signed-in users come from the session store's rows. Their format belongs to
//! `tower-sessions-sqlx-store` (a `Record` encoded with `rmp_serde::to_vec`, in
//! `postgres_store.rs` as of 0.14.2) and `axum-login` (its data under `axum-login.data`).
//! `decodes_the_user_a_login_stores` pins the `Record` and axum-login layouts through a real
//! login, but its store encodes the way the Postgres store does by copying it, so a store
//! upgrade that changes the encoding passes the tests: recheck `postgres_store.rs` then. A
//! record also holds the user's password hash, so neither a record nor a decoder's error
//! message is ever logged.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use domain::authorized_session;
use domain::error::Error as DomainError;
use domain::jobs::{Context, FirstRun, Job, Outcome};
use domain::Id;
use log::*;
use serde::Deserialize;
use tower_sessions::session::Record;

const INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Sessions read per query.
const PAGE: u64 = 500;

/// Where `axum-login` keeps its data in a session.
const AUTH_DATA_KEY: &str = "axum-login.data";

/// The part of `axum-login`'s session data this needs.
#[derive(Deserialize)]
struct AuthData {
    user_id: Option<Id>,
}

pub(crate) struct ActiveUsers {
    sse: Arc<::sse::Manager>,
}

impl ActiveUsers {
    pub(crate) fn new(sse: Arc<::sse::Manager>) -> Self {
        Self { sse }
    }
}

/// The users counted as active and as inactive.
#[derive(Debug, PartialEq)]
struct Counts {
    active: usize,
    inactive: usize,
}

fn count(signed_in: &HashSet<String>, connected: &HashSet<String>) -> Counts {
    let active = signed_in.intersection(connected).count();
    Counts {
        active,
        inactive: signed_in.len() - active,
    }
}

/// The user a stored session is signed in as, or `None` for a session with no one
/// signed in.
///
/// The error is a fixed description. Decoders' own messages can quote the value they
/// rejected, which here could be the session id or the password hash.
fn signed_in_user(blob: &[u8]) -> Result<Option<Id>, &'static str> {
    let record: Record = rmp_serde::from_slice(blob).map_err(|_| "not a session record")?;
    let Some(data) = record.data.get(AUTH_DATA_KEY) else {
        return Ok(None);
    };
    let data: AuthData =
        serde_json::from_value(data.clone()).map_err(|_| "unexpected axum-login.data")?;
    Ok(data.user_id)
}

#[async_trait]
impl Job for ActiveUsers {
    fn name(&self) -> &'static str {
        "active-users"
    }

    fn interval(&self) -> Duration {
        INTERVAL
    }

    /// The first count waits one interval: right after a restart the event streams have not
    /// reconnected yet, so every user would count as inactive.
    fn first_run(&self) -> FirstRun {
        FirstRun::AfterInterval
    }

    async fn run(&self, ctx: &Context) -> Result<Outcome, DomainError> {
        // Read in pages, so memory stays bounded however many sessions there are; only the
        // set of distinct users is kept across them.
        let mut signed_in = SignedIn::default();
        let mut total = 0u64;
        let mut after: Option<String> = None;
        loop {
            let page = authorized_session::unexpired_page(&ctx.db, after.as_deref(), PAGE).await?;
            total += page.len() as u64;
            for session in &page {
                signed_in.read(&session.data);
            }
            if (page.len() as u64) < PAGE {
                break;
            }
            after = page.last().map(|session| session.id.clone());
        }

        let counts = count(&signed_in.users, &self.sse.connected_user_ids());
        info!(
            "[active-users] active={} inactive={} sse_connections={}",
            counts.active,
            counts.inactive,
            self.sse.connection_count()
        );

        Ok(if signed_in.undecodable == 0 {
            Outcome::IDLE
        } else {
            Outcome::partial(total - signed_in.undecodable, total)
        })
    }
}

/// The users signed in across stored sessions, read one at a time.
#[derive(Debug, Default, PartialEq)]
struct SignedIn {
    users: HashSet<String>,
    /// Sessions that could not be read, left out of `users`.
    undecodable: u64,
}

impl SignedIn {
    /// Adds the user `blob` is signed in as, warning for the first session that can't be
    /// read.
    fn read(&mut self, blob: &[u8]) {
        match signed_in_user(blob) {
            Ok(Some(user)) => {
                self.users.insert(user.to_string());
            }
            Ok(None) => {}
            Err(reason) => {
                if self.undecodable == 0 {
                    warn!("[active-users] a session could not be read: {reason}");
                }
                self.undecodable += 1;
            }
        }
    }
}

/// [`SignedIn::read`] over every blob.
#[cfg(test)]
fn signed_in_users(blobs: &[Vec<u8>]) -> SignedIn {
    let mut signed_in = SignedIn::default();
    for blob in blobs {
        signed_in.read(blob);
    }
    signed_in
}

#[cfg(test)]
mod tests {
    use super::*;

    fn users(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn a_signed_in_user_with_a_tab_open_is_active_and_without_one_inactive() {
        let counts = count(&users(&["coach", "coachee"]), &users(&["coach"]));

        assert_eq!(
            counts,
            Counts {
                active: 1,
                inactive: 1
            }
        );
    }

    #[test]
    fn an_open_tab_without_a_session_counts_as_neither() {
        // Signed out in another tab, or the session expired under an open stream.
        let counts = count(&users(&["coach"]), &users(&["coach", "signed-out"]));

        assert_eq!(
            counts,
            Counts {
                active: 1,
                inactive: 0
            }
        );
    }

    #[test]
    fn a_session_no_one_signed_into_is_not_a_user() {
        let record = Record {
            id: Default::default(),
            data: Default::default(),
            expiry_date: time::OffsetDateTime::now_utc(),
        };
        let blob = rmp_serde::to_vec(&record).unwrap();

        assert_eq!(signed_in_user(&blob), Ok(None));
    }

    #[test]
    fn a_blob_that_is_not_a_record_is_an_error() {
        assert!(signed_in_user(b"not a record").is_err());
    }
}

#[cfg(test)]
#[path = "active_users_sqlite_tests.rs"]
mod sqlite_tests;
