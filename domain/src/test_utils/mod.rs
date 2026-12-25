//! Support code shared by `domain`'s tests. See `README.md` in this directory.

pub mod audit_event;
pub mod coaching_session_cancellation;
#[cfg(test)]
pub(crate) mod coaching_session_move_request;
pub mod coaching_session_request;
#[cfg(test)]
pub(crate) mod config;
#[cfg(test)]
pub(crate) mod email_composition;
#[cfg(test)]
pub(crate) mod email_outbox;
#[cfg(test)]
pub(crate) mod events;
#[cfg(test)]
pub(crate) mod jobs;
#[cfg(all(test, feature = "mock"))]
pub(crate) mod mock;
#[cfg(test)]
pub(crate) mod model;
#[cfg(test)]
pub(crate) mod proof;
#[cfg(test)]
pub(crate) mod recording_bot;
#[cfg(test)]
pub(crate) mod request;
pub mod sqlite;
