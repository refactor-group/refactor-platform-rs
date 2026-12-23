use chrono::NaiveDateTime;
use domain::busy_time::Window;
use domain::Id;
use serde::Deserialize;

use crate::params::Refusal;
use crate::Error;

/// Every `/busy_times` rejection.
const INVALID_WINDOW: Refusal = Refusal("invalid_busy_times_window");

/// Query parameters for GET `/users/{user_id}/busy_times`.
///
/// Every field arrives as a string so a missing or malformed value gets the structured
/// `invalid_busy_times_window` 400 instead of axum's plain-text rejection.
#[derive(Debug, Deserialize)]
pub(crate) struct IndexParams {
    /// UTC with no offset (the form a session's `date` takes), or RFC 3339 with one.
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    pub(crate) except_session_id: Option<String>,
}

impl IndexParams {
    /// The window clamped against `now`, and the session to leave out.
    pub(crate) fn compile(&self, now: NaiveDateTime) -> Result<(Window, Option<Id>), Error> {
        let window = Window::new(
            INVALID_WINDOW.instant("from", &self.from)?,
            INVALID_WINDOW.instant("to", &self.to)?,
            now,
        )
        .map_err(|refused| INVALID_WINDOW.invalid(refused.to_string()))?;
        let except_session_id = self
            .except_session_id
            .as_deref()
            .map(|raw| INVALID_WINDOW.uuid("except_session_id", raw))
            .transpose()?;
        Ok((window, except_session_id))
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::Query;
    use axum::http::Uri;
    use chrono::{NaiveDate, TimeDelta};
    use domain::busy_time::{WindowError, MAX_AHEAD, MAX_SPAN};

    use super::*;
    use crate::error::WebErrorKind;

    const SESSION_ID: &str = "7b16a3b2-a709-4068-95d2-c1600db57cae";

    /// 2026-12-30 09:00, now in every test.
    fn now() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 30)
            .and_then(|day| day.and_hms_opt(9, 0, 0))
            .expect("a valid now")
    }

    fn at(after: TimeDelta) -> String {
        (now() + after).format("%Y-%m-%dT%H:%M:%S").to_string()
    }

    fn params(query: &str) -> IndexParams {
        let uri: Uri = format!("/?{query}").parse().expect("a valid uri");
        Query::<IndexParams>::try_from_uri(&uri)
            .expect("the query deserializes")
            .0
    }

    /// The `invalid_busy_times_window` message, or a panic for any other outcome.
    fn rejection(query: &str) -> String {
        match params(query).compile(now()) {
            Err(Error::Web(WebErrorKind::InvalidParam {
                error: "invalid_busy_times_window",
                message,
            })) => message,
            other => panic!("expected invalid_busy_times_window, got {other:?}"),
        }
    }

    /// BUSY-20
    #[test]
    fn a_full_query_compiles_into_the_window_and_session() {
        let query = format!(
            "from={}&to={}&except_session_id={SESSION_ID}",
            at(TimeDelta::hours(1)),
            at(TimeDelta::days(7))
        );
        let (window, except_session_id) = params(&query).compile(now()).expect("compiles");
        assert_eq!(
            (window.from(), window.to(), except_session_id),
            (
                now() + TimeDelta::hours(1),
                now() + TimeDelta::days(7),
                Some(SESSION_ID.parse().expect("a uuid"))
            )
        );
    }

    /// BUSY-15
    #[test]
    fn a_missing_from_is_named() {
        let query = format!("to={}", at(TimeDelta::days(1)));
        assert_eq!(rejection(&query), "`from` is required.");
    }

    /// BUSY-15
    #[test]
    fn an_unparseable_to_is_named() {
        let query = format!("from={}&to=tomorrow", at(TimeDelta::zero()));
        assert!(rejection(&query).starts_with("`to` must be a datetime"));
    }

    /// BUSY-16
    #[test]
    fn an_empty_window_is_refused() {
        let query = format!(
            "from={}&to={}",
            at(MAX_AHEAD + TimeDelta::days(1)),
            at(MAX_AHEAD + TimeDelta::days(2))
        );
        assert_eq!(rejection(&query), WindowError::Empty.to_string());
    }

    /// BUSY-14
    #[test]
    fn a_window_longer_than_the_longest_span_is_refused() {
        let query = format!(
            "from={}&to={}",
            at(TimeDelta::zero()),
            at(MAX_SPAN + TimeDelta::minutes(1))
        );
        assert_eq!(rejection(&query), WindowError::TooLong.to_string());
    }

    /// BUSY-17
    #[test]
    fn an_except_session_id_that_is_no_uuid_is_named() {
        let query = format!(
            "from={}&to={}&except_session_id=nope",
            at(TimeDelta::zero()),
            at(TimeDelta::days(1))
        );
        assert_eq!(rejection(&query), "`except_session_id` must be a UUID.");
    }
}
