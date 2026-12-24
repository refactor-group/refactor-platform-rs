//! What the tests of every request table share.

use chrono::TimeDelta;
use sea_orm::Iterable;

use crate::requests::{Pending, Request, Status};

/// Every status a request can end in.
pub(crate) fn ended() -> Vec<Status> {
    Status::iter()
        .filter(|status| *status != Status::Pending)
        .collect()
}

/// How long a request waits before its coach is owed an email, in the coach notice tests.
pub(crate) const SETTLE: TimeDelta = TimeDelta::minutes(10);

/// Older than [`SETTLE`] and the sweep's default settle period, so a request made this long
/// ago is owed its email.
pub(crate) const PAST_THE_SETTLE: TimeDelta = TimeDelta::minutes(11);

/// `request`, which must be pending, as a [`Pending`].
pub(crate) fn pending<R: Request>(request: R) -> Pending<R> {
    Pending::verify(request).expect("the request is pending")
}
