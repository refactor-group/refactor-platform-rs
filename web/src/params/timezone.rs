//! An IANA time zone named in a request, refused at the boundary when it names none.

use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

use chrono_tz::Tz;

use crate::error::WebErrorKind;
use crate::Error;

/// An IANA time zone, such as `Europe/London`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timezone(Tz);

/// A string that names no IANA time zone.
#[derive(Debug)]
pub(crate) struct InvalidTimezone(String);

impl Timezone {
    /// Its IANA name, such as `Europe/London`.
    pub(crate) fn name(self) -> &'static str {
        self.0.name()
    }
}

impl FromStr for Timezone {
    type Err = InvalidTimezone;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.parse()
            .map(Self)
            .map_err(|_| InvalidTimezone(raw.to_owned()))
    }
}

/// Its IANA name, the form stored and sent.
impl Display for Timezone {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl From<Timezone> for Tz {
    fn from(Timezone(zone): Timezone) -> Self {
        zone
    }
}

/// The `invalid_timezone` 400, naming the string sent.
impl From<InvalidTimezone> for Error {
    fn from(InvalidTimezone(raw): InvalidTimezone) -> Self {
        Error::Web(WebErrorKind::InvalidTimezone(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_string_naming_no_zone_is_refused_with_it() {
        let InvalidTimezone(raw) = "Mars/Base".parse::<Timezone>().expect_err("no such zone");

        assert_eq!(raw, "Mars/Base");
    }
}
