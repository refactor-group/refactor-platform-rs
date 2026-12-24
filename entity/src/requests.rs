//! What every request table shares: where a request stands, and proof it was pending when read.

use std::ops::Deref;

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::Id;

/// Where a request stands: `pending`, waiting for an answer; `accepted` or `declined`, answered;
/// `withdrawn`, taken back by its requester or replaced by a newer request; `lapsed`, overtaken
/// before anyone answered it. Each request resource documents what its values mean for it.
#[derive(
    Debug, Clone, Copy, Eq, PartialEq, EnumIter, Deserialize, Serialize, DeriveActiveEnum, ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[sea_orm(rs_type = "String", db_type = "Text")]
#[schema(as = entity::coaching_session_move_requests::Status)]
pub enum Status {
    /// Waiting for an answer.
    #[sea_orm(string_value = "pending")]
    Pending,
    /// The request was granted.
    #[sea_orm(string_value = "accepted")]
    Accepted,
    /// The request was turned down.
    #[sea_orm(string_value = "declined")]
    Declined,
    /// The requester took the request back.
    #[sea_orm(string_value = "withdrawn")]
    Withdrawn,
    /// The request no longer applies, so nobody answered it.
    #[sea_orm(string_value = "lapsed")]
    Lapsed,
}

impl Status {
    /// The endings a requester may be told of until they mark them seen.
    pub const TOLD_TO_REQUESTER: [Self; 3] = [Self::Accepted, Self::Declined, Self::Lapsed];
}

/// A stored request: its id, who made it, and where it stands.
pub trait Request {
    /// The request's id.
    fn id(&self) -> Id;
    /// Who made the request.
    fn requester_id(&self) -> Id;
    /// Where the request stands.
    fn status(&self) -> Status;
}

/// A request that was pending when read. Only [`Pending::verify`] makes one; the writes that
/// end a request take one by value, so each check ends at most one request.
#[derive(Debug)]
pub struct Pending<R>(R);

impl<R: Request> Pending<R> {
    /// `request` as pending, or the status it ended with.
    pub fn verify(request: R) -> Result<Self, Status> {
        match request.status() {
            Status::Pending => Ok(Self(request)),
            ended => Err(ended),
        }
    }
}

impl<R> Deref for Pending<R> {
    type Target = R;

    fn deref(&self) -> &R {
        &self.0
    }
}

/// Whether `requested_start` has passed by `now`, both naive UTC; a start at `now` has passed.
pub fn time_passed(requested_start: DateTime, now: DateTime) -> bool {
    requested_start <= now
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};
    use sea_orm::Iterable;

    use super::*;

    /// A request that is only its status.
    #[derive(Debug)]
    struct Stub(Status);

    impl Request for Stub {
        fn id(&self) -> Id {
            Id::nil()
        }

        fn requester_id(&self) -> Id {
            Id::nil()
        }

        fn status(&self) -> Status {
            self.0
        }
    }

    #[test]
    fn only_a_pending_request_verifies_as_pending() {
        for status in Status::iter() {
            let verified = Pending::verify(Stub(status)).map(|request| request.status());
            let expected = match status {
                Status::Pending => Ok(Status::Pending),
                ended => Err(ended),
            };
            assert_eq!(verified, expected, "{status:?}");
        }
    }

    #[test]
    fn a_start_at_now_has_passed_and_one_a_minute_later_has_not() {
        let now = Utc::now().naive_utc();

        assert!(time_passed(now, now));
        assert!(!time_passed(now + TimeDelta::minutes(1), now));
    }
}
