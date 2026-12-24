//! A datetime named in a request, read as naive UTC and refused at the boundary when it is none.

use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

use chrono::{DateTime, NaiveDateTime};

/// An instant in naive UTC, the form a session's `date` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UtcInstant(NaiveDateTime);

/// A string that is neither naive UTC nor RFC 3339 with an offset.
#[derive(Debug)]
pub(crate) struct InvalidUtcInstant;

/// An offset is converted to UTC; a datetime with none is already UTC.
impl FromStr for UtcInstant {
    type Err = InvalidUtcInstant;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        DateTime::parse_from_rfc3339(raw)
            .map(|at| at.naive_utc())
            .or_else(|_| NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f"))
            .map(Self)
            .map_err(|_| InvalidUtcInstant)
    }
}

/// What a valid value looks like, to follow the param's name.
impl Display for InvalidUtcInstant {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(
            "must be a datetime such as 2026-10-30T14:00:00 (UTC) or 2026-10-30T09:00:00-05:00",
        )
    }
}

impl From<UtcInstant> for NaiveDateTime {
    fn from(UtcInstant(at): UtcInstant) -> Self {
        at
    }
}

#[cfg(test)]
mod tests {
    use chrono::{NaiveDate, TimeDelta};

    use super::*;

    fn instant(raw: &str) -> Result<NaiveDateTime, InvalidUtcInstant> {
        raw.parse::<UtcInstant>().map(NaiveDateTime::from)
    }

    fn utc(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 30)
            .and_then(|day| day.and_hms_opt(hour, minute, 0))
            .expect("a valid datetime")
    }

    #[test]
    fn a_datetime_with_no_offset_is_read_as_utc() {
        assert_eq!(instant("2026-12-30T15:00:00").ok(), Some(utc(15, 0)));
    }

    #[test]
    fn an_offset_is_converted_to_utc() {
        for raw in [
            "2026-12-30T15:00:00Z",
            "2026-12-30T09:30:00-05:30",
            "2026-12-30T20:30:00+05:30",
        ] {
            assert_eq!(instant(raw).ok(), Some(utc(15, 0)), "{raw}");
        }
    }

    #[test]
    fn fractional_seconds_are_kept() {
        assert_eq!(
            instant("2026-12-30T15:00:00.250").ok(),
            Some(utc(15, 0) + TimeDelta::milliseconds(250))
        );
    }

    #[test]
    fn a_string_that_is_no_datetime_is_refused() {
        for raw in ["2026-12-30", "15:00", "tomorrow", ""] {
            assert!(instant(raw).is_err(), "{raw}");
        }
    }
}
