#![forbid(unsafe_code)]

//! UTC timestamps and calendar dates for OxidePM.
//!
//! Every time OxidePM stores, signs, sends or shows is in UTC, and its text form is part of the
//! contract: database rows are compared as text, audit lines are hashed, the index comment is
//! signed and adapters parse the protocol. This crate writes those texts byte for byte as OxidePM
//! always has (a fixed fraction width, `Z` or `+00:00`), reads the same texts it has always
//! accepted, and uses `jiff` for the calendar arithmetic.
//!
//! [`Timestamp`] has no `Display`: every caller names the form it writes
//! ([`Timestamp::rfc3339`], [`Timestamp::rfc3339_plus00`], [`Timestamp::display_utc`], ...).
//! Its serde form is [`Timestamp::rfc3339`] with [`Precision::Auto`], and it is read back with
//! [`Timestamp::parse_relaxed`].
//!
//! Two inputs are handled differently from the readers OxidePM used before, because a `jiff`
//! timestamp cannot hold them: a leap second (`23:59:60`) is read as the last nanosecond of
//! second 59, so it still sorts after every earlier instant of that second; and an instant
//! outside about -9999-01-02 to 9999-12-30T22:00Z is refused as out of range.

mod format;
mod parse;
mod serde_impl;

#[cfg(feature = "chrono-compat")]
mod compat;

use std::fmt;
use std::ops::{Add, AddAssign, Sub, SubAssign};
use std::str::FromStr;
use std::time::SystemTime;

pub use jiff::SignedDuration;
pub use parse::ParseError;

#[cfg(feature = "chrono-compat")]
pub use compat::OutOfRange;

const NANOS_PER_SECOND: u32 = 1_000_000_000;

/// How many fraction digits an RFC 3339 text gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Precision {
    /// None for a whole second, else 3, 6 or 9 digits: the fewest that hold the value.
    Auto,
    /// Whole seconds; the fraction is dropped.
    Secs,
    /// Always 3 digits (cut, not rounded).
    Millis,
    /// Always 6 digits (cut, not rounded).
    Micros,
    /// Always 9 digits.
    Nanos,
}

/// An instant, in UTC, with nanosecond resolution.
///
/// `Default` is the Unix epoch. Ordering is by instant.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(jiff::Timestamp);

impl Timestamp {
    /// 1970-01-01T00:00:00Z
    pub const UNIX_EPOCH: Timestamp = Timestamp(jiff::Timestamp::UNIX_EPOCH);
    /// The earliest instant this type holds (-9999-01-02T01:59:59Z).
    pub const MIN: Timestamp = Timestamp(jiff::Timestamp::MIN);
    /// The latest instant this type holds (9999-12-30T22:00:00.999999999Z).
    pub const MAX: Timestamp = Timestamp(jiff::Timestamp::MAX);

    /// The current time of the system clock.
    pub fn now() -> Timestamp {
        Timestamp(jiff::Timestamp::now())
    }

    /// `secs` seconds (rounded down) and `nanos` nanoseconds after the Unix epoch.
    ///
    /// `nanos` must be below one second, except at second 59 of a minute, where up to two seconds
    /// mean a leap second: that is held as the last nanosecond of second 59. `None` when the
    /// instant is out of range.
    pub fn from_unix(secs: i64, nanos: u32) -> Option<Timestamp> {
        let nanos = match nanos {
            n if n < NANOS_PER_SECOND => n,
            n if n < 2 * NANOS_PER_SECOND && secs.rem_euclid(60) == 59 => NANOS_PER_SECOND - 1,
            _ => return None,
        };
        jiff::Timestamp::new(secs, nanos as i32).ok().map(Timestamp)
    }

    /// `millis` milliseconds after the Unix epoch (before it when negative).
    pub fn from_unix_millis(millis: i64) -> Option<Timestamp> {
        let nanos = millis.rem_euclid(1000) as u32 * 1_000_000;
        Timestamp::from_unix(millis.div_euclid(1000), nanos)
    }

    /// The instant a system time names, when this type can hold it.
    pub fn from_system_time(time: SystemTime) -> Option<Timestamp> {
        jiff::Timestamp::try_from(time).ok().map(Timestamp)
    }

    /// Whole seconds since the Unix epoch, rounded down (also before 1970).
    pub fn unix_seconds(self) -> i64 {
        self.split().0
    }

    /// Milliseconds since the Unix epoch, rounded down (also before 1970).
    pub fn unix_millis(self) -> i64 {
        let (secs, nanos) = self.split();
        secs * 1000 + i64::from(nanos / 1_000_000)
    }

    /// The nanoseconds after [`Timestamp::unix_seconds`]: always below one second.
    pub fn subsec_nanos(self) -> u32 {
        self.split().1
    }

    fn split(self) -> (i64, u32) {
        let secs = self.0.as_second();
        let nanos = self.0.subsec_nanosecond();
        if nanos < 0 {
            (secs - 1, (nanos + NANOS_PER_SECOND as i32) as u32)
        } else {
            (secs, nanos as u32)
        }
    }

    /// `None` when the result is out of range.
    pub fn checked_add(self, duration: SignedDuration) -> Option<Timestamp> {
        self.0.checked_add(duration).ok().map(Timestamp)
    }

    /// `None` when the result is out of range.
    pub fn checked_sub(self, duration: SignedDuration) -> Option<Timestamp> {
        self.0.checked_sub(duration).ok().map(Timestamp)
    }

    /// How long after `earlier` this is (negative when it is before).
    pub fn duration_since(self, earlier: Timestamp) -> SignedDuration {
        self.0.duration_since(earlier.0)
    }

    /// The UTC calendar date.
    pub fn date(self) -> Date {
        Date(self.civil().date())
    }

    fn civil(self) -> jiff::civil::DateTime {
        jiff::tz::Offset::UTC.to_datetime(self.0)
    }

    fn fields(self) -> format::Fields {
        let dt = self.civil();
        format::Fields {
            year: i32::from(dt.year()),
            month: dt.month() as u8,
            day: dt.day() as u8,
            hour: dt.hour() as u8,
            minute: dt.minute() as u8,
            second: dt.second() as u8,
            nanos: dt.subsec_nanosecond() as u32,
        }
    }

    /// RFC 3339 with `Z`, for example `2026-12-10T12:34:56.123400Z` with [`Precision::Auto`].
    pub fn rfc3339(self, precision: Precision) -> String {
        format::rfc3339(&self.fields(), precision, true)
    }

    /// RFC 3339 with `+00:00` and the fraction of [`Precision::Auto`], for example
    /// `2026-12-10T12:34:56.123400+00:00`.
    pub fn rfc3339_plus00(self) -> String {
        format::rfc3339(&self.fields(), Precision::Auto, false)
    }

    /// `2026-12-10T12:34:56Z`: whole seconds with `Z` (the fraction is dropped).
    pub fn format_secs_z(self) -> String {
        self.strftime("%Y-%m-%dT%H:%M:%SZ")
    }

    /// The time written by a strftime-like pattern. Supported: `%Y` (four digits, with a sign
    /// outside 0 to 9999), `%m`, `%d`, `%H`, `%M`, `%S` (two digits), `%.3f`, `%.6f`, `%.9f` (a
    /// dot and that many fraction digits, cut), `%%`; any other character is copied.
    ///
    /// # Panics
    ///
    /// On any other `%` sequence: the patterns are fixed in the code that calls this.
    pub fn strftime(self, pattern: &str) -> String {
        format::strftime(&self.fields(), pattern)
    }

    /// `2026-12-10 12:34:56.123400 UTC`: a space, the fraction of [`Precision::Auto`], and ` UTC`.
    pub fn display_utc(self) -> String {
        format::display_utc(&self.fields())
    }

    /// Read RFC 3339 strictly: a four-digit year, `T`, `t` or a space between date and time,
    /// two-digit fields, an optional `.` and one or more fraction digits (the ones after the
    /// ninth are ignored), then `Z`, `z` or `+HH:MM` / `-HH:MM` (U+2212 is a minus sign too),
    /// and nothing after it. Second 60 is a leap second.
    pub fn parse_rfc3339(text: &str) -> Result<Timestamp, ParseError> {
        parse::rfc3339_strict(text).map(Timestamp)
    }

    /// Read RFC 3339 the lenient way every stored and received serde field is read: as
    /// [`Timestamp::parse_rfc3339`], and also spaces around and between the parts, fields without
    /// leading zeros, a year with a sign and any number of digits, an offset without its colon
    /// (`+0000`), and `UTC` in any case instead of an offset.
    pub fn parse_relaxed(text: &str) -> Result<Timestamp, ParseError> {
        parse::rfc3339_relaxed(text).map(Timestamp)
    }
}

impl Default for Timestamp {
    fn default() -> Timestamp {
        Timestamp::UNIX_EPOCH
    }
}

/// `2026-12-10T12:34:56.123400Z`
impl fmt::Debug for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.rfc3339(Precision::Auto))
    }
}

/// [`Timestamp::parse_relaxed`]
impl FromStr for Timestamp {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Timestamp, ParseError> {
        Timestamp::parse_relaxed(text)
    }
}

impl From<Timestamp> for SystemTime {
    fn from(time: Timestamp) -> SystemTime {
        let (secs, nanos) = time.split();
        let since = std::time::Duration::new(secs.unsigned_abs(), 0);
        let base = if secs >= 0 {
            SystemTime::UNIX_EPOCH + since
        } else {
            SystemTime::UNIX_EPOCH - since
        };
        base + std::time::Duration::from_nanos(u64::from(nanos))
    }
}

/// # Panics
///
/// When the result is out of range.
impl Add<SignedDuration> for Timestamp {
    type Output = Timestamp;

    fn add(self, duration: SignedDuration) -> Timestamp {
        self.checked_add(duration)
            .expect("`Timestamp + SignedDuration` overflowed")
    }
}

/// # Panics
///
/// When the result is out of range.
impl Sub<SignedDuration> for Timestamp {
    type Output = Timestamp;

    fn sub(self, duration: SignedDuration) -> Timestamp {
        self.checked_sub(duration)
            .expect("`Timestamp - SignedDuration` overflowed")
    }
}

impl AddAssign<SignedDuration> for Timestamp {
    fn add_assign(&mut self, duration: SignedDuration) {
        *self = *self + duration;
    }
}

impl SubAssign<SignedDuration> for Timestamp {
    fn sub_assign(&mut self, duration: SignedDuration) {
        *self = *self - duration;
    }
}

impl Sub<Timestamp> for Timestamp {
    type Output = SignedDuration;

    fn sub(self, earlier: Timestamp) -> SignedDuration {
        self.duration_since(earlier)
    }
}

/// A calendar date (proleptic Gregorian, years -9999 to 9999).
///
/// `Default` is 1970-01-01. Its text, `Display`, `Debug` and serde form is `YYYY-MM-DD` (a sign
/// and at least four digits for years before 0).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(jiff::civil::Date);

impl Date {
    /// `None` when there is no such date.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Option<Date> {
        let year = i16::try_from(year).ok()?;
        let month = i8::try_from(month).ok()?;
        let day = i8::try_from(day).ok()?;
        jiff::civil::Date::new(year, month, day).ok().map(Date)
    }

    /// Today in UTC.
    pub fn today_utc() -> Date {
        Timestamp::now().date()
    }

    pub fn year(self) -> i32 {
        i32::from(self.0.year())
    }

    pub fn month(self) -> u32 {
        self.0.month() as u32
    }

    pub fn day(self) -> u32 {
        self.0.day() as u32
    }

    /// `days` days later; `None` when out of range.
    pub fn checked_add_days(self, days: u64) -> Option<Date> {
        let hours = i64::try_from(days).ok()?.checked_mul(24)?;
        let duration = SignedDuration::try_from_hours(hours)?;
        self.0.checked_add(duration).ok().map(Date)
    }

    /// `days` days earlier; `None` when out of range.
    pub fn checked_sub_days(self, days: u64) -> Option<Date> {
        let hours = i64::try_from(days).ok()?.checked_mul(24)?;
        let duration = SignedDuration::try_from_hours(hours)?;
        self.0.checked_sub(duration).ok().map(Date)
    }

    /// Midnight UTC at the start of this date; `None` for the few dates whose midnight is before
    /// [`Timestamp::MIN`].
    pub fn at_midnight_utc(self) -> Option<Timestamp> {
        jiff::tz::Offset::UTC
            .to_timestamp(self.0.to_datetime(jiff::civil::Time::midnight()))
            .ok()
            .map(Timestamp)
    }

    /// Read a date the way every stored and received serde field is read: `YYYY-MM-DD`, also with
    /// fields without leading zeros, a year with a sign and any number of digits, and spaces
    /// around and between the parts.
    pub fn parse_ymd(text: &str) -> Result<Date, ParseError> {
        parse::date(text, parse::DateItems::Parse).map(Date)
    }

    /// Read a date with the `%Y-%m-%d` pattern: as [`Date::parse_ymd`], except that nothing may
    /// follow the day and no space may come before a `-`.
    pub fn parse_ymd_pattern(text: &str) -> Result<Date, ParseError> {
        parse::date(text, parse::DateItems::Pattern).map(Date)
    }
}

impl Default for Date {
    fn default() -> Date {
        Date(jiff::civil::Date::constant(1970, 1, 1))
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = String::with_capacity(10);
        format::write_date(&mut text, self.year(), self.month() as u8, self.day() as u8);
        f.write_str(&text)
    }
}

impl fmt::Debug for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// [`Date::parse_ymd`]
impl FromStr for Date {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Date, ParseError> {
        Date::parse_ymd(text)
    }
}
