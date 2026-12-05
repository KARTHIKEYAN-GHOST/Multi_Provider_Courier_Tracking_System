//! A point in time, always UTC (`timestamptz` in PostgreSQL).
//!
//! Replaces chrono, which is unmaintained (RUSTSEC-2026-0543), with the `time` crate. The
//! value is wrapped in a type of our own so that it can only be written one way: the
//! `time` crate's own serde form is an array of numbers, which a forgotten field
//! attribute would have put into an API answer. Written exactly as chrono wrote it:
//!
//!   * in API answers: RFC 3339 with a `Z`, and as many fraction digits as needed among
//!     none, 3, 6 or 9 (`2026-11-24T10:00:00Z`, `...00.123Z`, `...00.123456Z`);
//!   * in messages (`contracts::utc_timestamp`): always six fraction digits.

use std::fmt;
use std::ops::{Add, Sub};

use serde::{Serialize, Serializer};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct Timestamp(OffsetDateTime);

impl Timestamp {
    /// Now, by this machine's clock (the Engine takes its times from PostgreSQL; this is for
    /// tests and log lines).
    pub fn now() -> Self {
        Self(OffsetDateTime::now_utc())
    }

    /// Reads RFC 3339 with any offset, and keeps the same instant in UTC. Date and time are
    /// separated by `T`, `t` or a space, as chrono required (the `time` crate takes any byte).
    pub fn parse_rfc3339(text: &str) -> Result<Self, String> {
        if !matches!(text.as_bytes().get(10), Some(b'T' | b't' | b' ')) {
            return Err("not an RFC 3339 timestamp: date and time must be separated by T".into());
        }
        OffsetDateTime::parse(text, &Rfc3339)
            .map(Self::from)
            .map_err(|e| format!("not an RFC 3339 timestamp: {e}"))
    }

    /// Microseconds since 1970-01-01T00:00:00Z.
    pub fn unix_micros(self) -> i64 {
        (self.0.unix_timestamp_nanos() / 1_000) as i64
    }

    /// `YYYY-MM-DD`, for the CLI.
    pub fn date(self) -> String {
        format!(
            "{:04}-{:02}-{:02}",
            self.0.year(),
            u8::from(self.0.month()),
            self.0.day()
        )
    }

    /// `YYYY-MM-DD HH:MM`, for the CLI.
    pub fn minute(self) -> String {
        format!(
            "{} {:02}:{:02}",
            self.date(),
            self.0.hour(),
            self.0.minute()
        )
    }

    /// RFC 3339 with a `Z` and the fraction digits chrono's `SecondsFormat::AutoSi` chose.
    pub fn to_rfc3339(self) -> String {
        let nanos = self.0.nanosecond();
        let fraction = if nanos == 0 {
            String::new()
        } else if nanos.is_multiple_of(1_000_000) {
            format!(".{:03}", nanos / 1_000_000)
        } else if nanos.is_multiple_of(1_000) {
            format!(".{:06}", nanos / 1_000)
        } else {
            format!(".{nanos:09}")
        };
        format!("{}{fraction}Z", self.seconds_part())
    }

    /// RFC 3339 with a `Z` and always six fraction digits (truncated), as messages carry it.
    pub fn to_rfc3339_micros(self) -> String {
        format!(
            "{}.{:06}Z",
            self.seconds_part(),
            self.0.nanosecond() / 1_000
        )
    }

    fn seconds_part(self) -> String {
        format!(
            "{}T{:02}:{:02}:{:02}",
            self.date(),
            self.0.hour(),
            self.0.minute(),
            self.0.second()
        )
    }
}

impl From<OffsetDateTime> for Timestamp {
    fn from(value: OffsetDateTime) -> Self {
        Self(value.to_offset(UtcOffset::UTC))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_rfc3339())
    }
}

impl Add<Duration> for Timestamp {
    type Output = Self;
    fn add(self, rhs: Duration) -> Self {
        Self(self.0 + rhs)
    }
}

impl Sub<Duration> for Timestamp {
    type Output = Self;
    fn sub(self, rhs: Duration) -> Self {
        Self(self.0 - rhs)
    }
}

impl Sub for Timestamp {
    type Output = Duration;
    fn sub(self, rhs: Self) -> Duration {
        self.0 - rhs.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        Timestamp::parse_rfc3339(text).unwrap()
    }

    #[test]
    fn written_as_chrono_wrote_it() {
        assert_eq!(
            at("2026-11-24T10:00:00Z").to_rfc3339(),
            "2026-11-24T10:00:00Z"
        );
        assert_eq!(
            at("2026-11-24T10:00:00.120Z").to_rfc3339(),
            "2026-11-24T10:00:00.120Z"
        );
        assert_eq!(
            at("2026-11-24T10:00:00.123456Z").to_rfc3339(),
            "2026-11-24T10:00:00.123456Z"
        );
        assert_eq!(
            at("2026-11-24T10:00:00.1234Z").to_rfc3339(),
            "2026-11-24T10:00:00.123400Z"
        );
        assert_eq!(
            at("2026-11-24T10:00:00.123456789Z").to_rfc3339(),
            "2026-11-24T10:00:00.123456789Z"
        );
        assert_eq!(
            serde_json::to_string(&at("0042-01-02T03:04:05Z")).unwrap(),
            "\"0042-01-02T03:04:05Z\""
        );
    }

    #[test]
    fn messages_always_carry_six_digits() {
        assert_eq!(
            at("2026-11-24T10:00:00Z").to_rfc3339_micros(),
            "2026-11-24T10:00:00.000000Z"
        );
        assert_eq!(
            at("2026-11-24T10:00:00.123456789Z").to_rfc3339_micros(),
            "2026-11-24T10:00:00.123456Z"
        );
    }

    #[test]
    fn other_offsets_become_utc() {
        assert_eq!(at("2026-11-24T15:30:00+05:30"), at("2026-11-24T10:00:00Z"));
        assert_eq!(
            at("2026-11-24T15:30:00+05:30").to_rfc3339(),
            "2026-11-24T10:00:00Z"
        );
        assert!(Timestamp::parse_rfc3339("2026-11-24 10:00:00").is_err());
        assert!(Timestamp::parse_rfc3339("2026-11-24X10:00:00Z").is_err());
        assert!(Timestamp::parse_rfc3339("2026-11-24").is_err());
    }

    #[test]
    fn arithmetic_and_cli_forms() {
        let t = at("2026-11-24T23:59:30.5Z");
        assert_eq!((t + Duration::seconds(45)).minute(), "2026-11-25 00:00");
        assert_eq!(
            t - at("2026-11-24T23:59:00Z"),
            Duration::milliseconds(30_500)
        );
        assert_eq!(t.date(), "2026-11-24");
        assert_eq!(at("1970-01-01T00:00:01.000002Z").unix_micros(), 1_000_002);
    }
}
