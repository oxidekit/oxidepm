//! Reading times. The two timestamp readers and the date readers accept exactly the texts
//! OxidePM has always accepted, and refuse the rest with the same reasons.

use std::fmt;

use jiff::civil;
use jiff::tz::Offset;

/// Why a text is not a time or a date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParseError(Kind);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    OutOfRange,
    Invalid,
    TooShort,
    TooLong,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            Kind::OutOfRange => "input is out of range",
            Kind::Invalid => "input contains invalid characters",
            Kind::TooShort => "premature end of input",
            Kind::TooLong => "trailing input",
        })
    }
}

impl std::error::Error for ParseError {}

const OUT_OF_RANGE: ParseError = ParseError(Kind::OutOfRange);
const INVALID: ParseError = ParseError(Kind::Invalid);
const TOO_SHORT: ParseError = ParseError(Kind::TooShort);
const TOO_LONG: ParseError = ParseError(Kind::TooLong);

type Result<T> = std::result::Result<T, ParseError>;

/// Seconds in a day: an offset must be strictly within one day either way.
const DAY: i32 = 86_400;

/// Up to `max` ASCII digits, at least `min`.
fn number(s: &str, min: usize, max: usize) -> Result<(&str, i64)> {
    let bytes = s.as_bytes();
    if bytes.len() < min {
        return Err(TOO_SHORT);
    }
    let mut n = 0i64;
    for (i, &c) in bytes.iter().take(max).enumerate() {
        if !c.is_ascii_digit() {
            return if i < min {
                Err(INVALID)
            } else {
                Ok((&s[i..], n))
            };
        }
        n = n
            .checked_mul(10)
            .and_then(|n| n.checked_add(i64::from(c - b'0')))
            .ok_or(OUT_OF_RANGE)?;
    }
    Ok((&s[max.min(bytes.len())..], n))
}

/// The digits after a `.`: at least one, the ones after the ninth are skipped.
fn nanosecond(s: &str) -> Result<(&str, u32)> {
    const SCALE: [u32; 10] = [
        0,
        100_000_000,
        10_000_000,
        1_000_000,
        100_000,
        10_000,
        1_000,
        100,
        10,
        1,
    ];
    let before = s.len();
    let (s, value) = number(s, 1, 9)?;
    let value = value as u32 * SCALE[before - s.len()];
    Ok((s.trim_start_matches(|c: char| c.is_ascii_digit()), value))
}

fn colon(s: &str) -> Result<&str> {
    match s.as_bytes().first() {
        Some(b':') => Ok(&s[1..]),
        Some(_) => Err(INVALID),
        None => Err(TOO_SHORT),
    }
}

fn colons_or_spaces(s: &str) -> Result<&str> {
    Ok(s.trim_start_matches(|c: char| c == ':' || c.is_whitespace()))
}

/// `Z`, `z`, or a sign (`+`, `-` or U+2212), two hour digits, a separator and two minute digits.
/// The offset in seconds; hours up to 99 are read here and refused later.
fn offset(s: &str, separator: fn(&str) -> Result<&str>) -> Result<(&str, i32)> {
    if let Some(b'Z' | b'z') = s.as_bytes().first() {
        return Ok((&s[1..], 0));
    }
    let (negative, s) = match s.chars().next() {
        Some('+') => (false, &s[1..]),
        Some('-') => (true, &s[1..]),
        Some('\u{2212}') => (true, &s['\u{2212}'.len_utf8()..]),
        Some(_) => return Err(INVALID),
        None => return Err(TOO_SHORT),
    };
    let two = |s: &str| -> Result<(u8, u8)> {
        match s.as_bytes() {
            [a, b, ..] => Ok((*a, *b)),
            _ => Err(TOO_SHORT),
        }
    };
    let hours = match two(s)? {
        (h1 @ b'0'..=b'9', h2 @ b'0'..=b'9') => i32::from((h1 - b'0') * 10 + (h2 - b'0')),
        _ => return Err(INVALID),
    };
    let s = separator(&s[2..])?;
    let minutes = match two(s)? {
        (m1 @ b'0'..=b'5', m2 @ b'0'..=b'9') => i32::from((m1 - b'0') * 10 + (m2 - b'0')),
        (b'6'..=b'9', b'0'..=b'9') => return Err(OUT_OF_RANGE),
        _ => return Err(INVALID),
    };
    let seconds = hours * 3600 + minutes * 60;
    Ok((&s[2..], if negative { -seconds } else { seconds }))
}

fn date_of(year: i64, month: i64, day: i64) -> Result<civil::Date> {
    let year = i16::try_from(year)
        .ok()
        .filter(|y| (-9999..=9999).contains(y))
        .ok_or(OUT_OF_RANGE)?;
    let (month, day) = (
        i8::try_from(month).map_err(|_| OUT_OF_RANGE)?,
        i8::try_from(day).map_err(|_| OUT_OF_RANGE)?,
    );
    civil::Date::new(year, month, day).map_err(|_| OUT_OF_RANGE)
}

/// Second 60 is a leap second: held as the last nanosecond of second 59.
fn time_of(hour: i64, minute: i64, second: i64, nanos: u32) -> Result<civil::Time> {
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..=60).contains(&second) {
        return Err(OUT_OF_RANGE);
    }
    let (second, nanos) = if second == 60 {
        (59, 999_999_999)
    } else {
        (second, nanos as i32)
    };
    civil::Time::new(hour as i8, minute as i8, second as i8, nanos).map_err(|_| OUT_OF_RANGE)
}

fn instant(date: civil::Date, time: civil::Time, offset: i32) -> Result<jiff::Timestamp> {
    if offset <= -DAY || offset >= DAY {
        return Err(OUT_OF_RANGE);
    }
    Offset::from_seconds(offset)
        .and_then(|offset| offset.to_timestamp(date.to_datetime(time)))
        .map_err(|_| OUT_OF_RANGE)
}

/// RFC 3339, strictly: `YYYY-MM-DD`, `T`/`t`/space, `HH:MM:SS`, an optional fraction, an offset.
pub(crate) fn rfc3339_strict(s: &str) -> Result<jiff::Timestamp> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return Err(TOO_SHORT);
    }
    let digit = |i: usize| -> Result<i64> {
        match bytes[i] {
            c @ b'0'..=b'9' => Ok(i64::from(c - b'0')),
            _ => Err(INVALID),
        }
    };
    let expect = |i: usize, c: u8| if bytes[i] == c { Ok(()) } else { Err(INVALID) };

    let year = digit(0)? * 1000 + digit(1)? * 100 + digit(2)? * 10 + digit(3)?;
    expect(4, b'-')?;
    let month = digit(5)? * 10 + digit(6)?;
    expect(7, b'-')?;
    let day = digit(8)? * 10 + digit(9)?;
    let date = date_of(year, month, day)?;
    if !matches!(bytes[10], b't' | b'T' | b' ') {
        return Err(INVALID);
    }
    let hour = digit(11)? * 10 + digit(12)?;
    expect(13, b':')?;
    let minute = digit(14)? * 10 + digit(15)?;
    expect(16, b':')?;
    let second = digit(17)? * 10 + digit(18)?;

    let (rest, nanos) = if bytes.get(19) == Some(&b'.') {
        nanosecond(&s[20..])?
    } else {
        (&s[19..], 0)
    };
    let time = time_of(hour, minute, second, nanos)?;
    let (rest, offset) = offset(rest, colon)?;
    if !rest.is_empty() {
        return Err(TOO_LONG);
    }
    instant(date, time, offset)
}

/// A number field: leading whitespace, then up to `width` digits, or for a year a sign and any
/// number of digits.
fn numeric(s: &str, width: usize, signed: bool) -> Result<(&str, i64)> {
    let s = s.trim_start();
    if signed {
        if let Some(rest) = s.strip_prefix('-') {
            let (s, v) = number(rest, 1, usize::MAX)?;
            return Ok((s, 0i64.checked_sub(v).ok_or(OUT_OF_RANGE)?));
        }
        if let Some(rest) = s.strip_prefix('+') {
            return number(rest, 1, usize::MAX);
        }
    }
    number(s, 1, width)
}

fn literal(s: &str, c: char) -> Result<&str> {
    match s.strip_prefix(c) {
        Some(rest) => Ok(rest),
        None if s.is_empty() => Err(TOO_SHORT),
        None => Err(INVALID),
    }
}

fn in_range(value: i64, range: std::ops::RangeInclusive<i64>) -> Result<i64> {
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(OUT_OF_RANGE)
    }
}

/// Which separators the date readers allow.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateItems {
    /// Spaces before each `-` and after the day (the reader behind `str::parse`).
    Parse,
    /// The `%Y-%m-%d` pattern: no space before a `-`, nothing after the day.
    Pattern,
    /// The date part of a relaxed timestamp: spaces before each `-`, none after the day.
    Timestamp,
}

/// Year, `-`, month, `-`, day: (rest, year, month, day).
fn date_items(s: &str, items: DateItems) -> Result<(&str, i64, i64, i64)> {
    fn gap(s: &str, items: DateItems) -> &str {
        if items == DateItems::Pattern {
            s
        } else {
            s.trim_start()
        }
    }
    let (s, year) = numeric(s, 4, true)?;
    i32::try_from(year).map_err(|_| OUT_OF_RANGE)?;
    let s = literal(gap(s, items), '-')?;
    let (s, month) = numeric(s, 2, false)?;
    in_range(month, 1..=12)?;
    let s = literal(gap(s, items), '-')?;
    let (s, day) = numeric(s, 2, false)?;
    in_range(day, 1..=31)?;
    let s = if items == DateItems::Parse {
        s.trim_start()
    } else {
        s
    };
    Ok((s, year, month, day))
}

/// RFC 3339, leniently (see `Timestamp::parse_relaxed`).
pub(crate) fn rfc3339_relaxed(s: &str) -> Result<jiff::Timestamp> {
    let (s, year, month, day) = date_items(s, DateItems::Timestamp)?;
    let s = match s.as_bytes().first() {
        Some(b't' | b'T' | b' ') => &s[1..],
        Some(_) => return Err(INVALID),
        None => return Err(TOO_SHORT),
    };
    let (s, hour) = numeric(s, 2, false)?;
    in_range(hour, 0..=23)?;
    let s = literal(s.trim_start(), ':')?;
    let (s, minute) = numeric(s, 2, false)?;
    in_range(minute, 0..=59)?;
    let s = literal(s.trim_start(), ':')?;
    let (s, second) = numeric(s, 2, false)?;
    in_range(second, 0..=60)?;
    let (s, nanos) = match s.strip_prefix('.') {
        Some(rest) => nanosecond(rest)?,
        None => (s, 0),
    };
    let s = s.trim_start();
    let (s, offset) = if s.len() >= 3 && s.as_bytes()[..3].eq_ignore_ascii_case(b"UTC") {
        (&s[3..], 0)
    } else {
        offset(s, colons_or_spaces)?
    };
    if !s.trim_start().is_empty() {
        return Err(TOO_LONG);
    }
    let date = date_of(year, month, day)?;
    let time = time_of(hour, minute, second, nanos)?;
    instant(date, time, offset)
}

pub(crate) fn date(s: &str, items: DateItems) -> Result<civil::Date> {
    let (s, year, month, day) = date_items(s, items)?;
    if !s.is_empty() {
        return Err(TOO_LONG);
    }
    date_of(year, month, day)
}
