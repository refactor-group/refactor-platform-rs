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

/// `request`, which must be pending, as a [`Pending`].
pub(crate) fn pending<R: Request>(request: R) -> Pending<R> {
    Pending::verify(request).expect("the request is pending")
}
