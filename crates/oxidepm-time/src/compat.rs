//! Conversions to and from chrono values, for code that still holds them.

use std::fmt;

use chrono::{DateTime, Datelike, NaiveDate, Utc};

use crate::{Date, Timestamp};

/// A chrono value outside the range of this crate's types (years before -9999 or after 9999).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfRange;

impl fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the time is out of range")
    }
}

impl std::error::Error for OutOfRange {}

impl From<Timestamp> for DateTime<Utc> {
    fn from(time: Timestamp) -> DateTime<Utc> {
        DateTime::from_timestamp(time.unix_seconds(), time.subsec_nanos())
            .expect("every timestamp is in chrono's range")
    }
}

/// A leap second becomes the last nanosecond of second 59.
impl TryFrom<DateTime<Utc>> for Timestamp {
    type Error = OutOfRange;

    fn try_from(time: DateTime<Utc>) -> Result<Timestamp, OutOfRange> {
        Timestamp::from_unix(time.timestamp(), time.timestamp_subsec_nanos()).ok_or(OutOfRange)
    }
}

impl From<Date> for NaiveDate {
    fn from(date: Date) -> NaiveDate {
        NaiveDate::from_ymd_opt(date.year(), date.month(), date.day())
            .expect("every date is in chrono's range")
    }
}

impl TryFrom<NaiveDate> for Date {
    type Error = OutOfRange;

    fn try_from(date: NaiveDate) -> Result<Date, OutOfRange> {
        Date::from_ymd(date.year(), date.month(), date.day()).ok_or(OutOfRange)
    }
}
