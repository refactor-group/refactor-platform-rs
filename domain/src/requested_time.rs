//! The time rules every request for a session start checks.

use chrono::{NaiveDateTime, TimeDelta};
use sea_orm::ConnectionTrait;

use crate::busy_time::{self, Viewer};
use crate::error::{reason, Error};
use crate::{requests, Id};

/// Refuses (422) a requested start that has passed by `now`.
pub(crate) fn ensure_not_in_past(
    requested_start: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<(), Error> {
    if requests::time_passed(requested_start, now) {
        return Err(Error::invalid_because(
            reason::REQUESTED_START_IN_PAST,
            "The requested start has already passed.",
        ));
    }
    Ok(())
}

/// Refuses (409) answering a request whose `requested_start` has passed by `now`.
pub(crate) fn ensure_still_ahead(
    requested_start: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<(), Error> {
    if requests::time_passed(requested_start, now) {
        return Err(Error::conflict_because(
            reason::REQUESTED_TIME_PASSED,
            "The time this request asks for has passed.",
            serde_json::json!({}),
        ));
    }
    Ok(())
}

/// Refuses (409), with `message`, a `start` within `notice_hours` of `now`, the coach's notice.
pub(crate) fn ensure_outside_notice(
    start: NaiveDateTime,
    notice_hours: i16,
    now: NaiveDateTime,
    message: impl Into<String>,
) -> Result<(), Error> {
    if now + TimeDelta::hours(notice_hours.into()) > start {
        return Err(Error::conflict_because(
            reason::INSIDE_NOTICE_PERIOD,
            message,
            serde_json::json!({ "notice_hours": notice_hours }),
        ));
    }
    Ok(())
}

/// Refuses (409) `length` from `start` overlapping one of the viewed coach's sessions other
/// than `except_session_id`.
pub(crate) async fn ensure_coach_free(
    db: &impl ConnectionTrait,
    coach: &Viewer,
    start: NaiveDateTime,
    length: TimeDelta,
    except_session_id: Option<Id>,
) -> Result<(), Error> {
    if busy_time::is_busy(db, coach, start..start + length, except_session_id).await? {
        return Err(Error::conflict_because(
            reason::COACH_BUSY,
            "The coach already has a session at that time.",
            serde_json::json!({}),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::test_utils::sqlite::refusal;

    #[test]
    fn a_start_exactly_the_notice_away_is_outside_it() {
        let now = Utc::now().naive_utc();
        let start = now + TimeDelta::hours(24);

        assert!(ensure_outside_notice(start, 24, now, "inside").is_ok());
        let (status, details) = refusal(
            ensure_outside_notice(start - TimeDelta::minutes(1), 24, now, "inside")
                .expect_err("inside the notice"),
        );
        assert_eq!(status, 409);
        assert_eq!(details["reason"], "inside_notice_period");
        assert_eq!(details["notice_hours"], 24);
    }
}
