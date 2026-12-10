//! Writing times. Every form here is fixed: it is stored, signed, sent or shown.

use std::fmt::Write;

use crate::Precision;

/// The UTC calendar fields of an instant.
pub(crate) struct Fields {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub nanos: u32,
}

/// Four digits for years 0 to 9999, else a sign and at least four digits.
fn write_year(out: &mut String, year: i32) {
    if (0..=9999).contains(&year) {
        write!(out, "{year:04}").unwrap();
    } else {
        write!(out, "{year:+05}").unwrap();
    }
}

fn write_two(out: &mut String, value: u8) {
    write!(out, "{value:02}").unwrap();
}

pub(crate) fn write_date(out: &mut String, year: i32, month: u8, day: u8) {
    write_year(out, year);
    out.push('-');
    write_two(out, month);
    out.push('-');
    write_two(out, day);
}

fn write_time(out: &mut String, f: &Fields) {
    write_two(out, f.hour);
    out.push(':');
    write_two(out, f.minute);
    out.push(':');
    write_two(out, f.second);
}

fn write_fraction(out: &mut String, nanos: u32, precision: Precision) {
    match precision {
        Precision::Secs => {}
        Precision::Millis => write!(out, ".{:03}", nanos / 1_000_000).unwrap(),
        Precision::Micros => write!(out, ".{:06}", nanos / 1_000).unwrap(),
        Precision::Nanos => write!(out, ".{nanos:09}").unwrap(),
        // The shortest of 0, 3, 6 or 9 digits that keeps every nonzero digit.
        Precision::Auto if nanos == 0 => {}
        Precision::Auto if nanos.is_multiple_of(1_000_000) => {
            write_fraction(out, nanos, Precision::Millis)
        }
        Precision::Auto if nanos.is_multiple_of(1_000) => {
            write_fraction(out, nanos, Precision::Micros)
        }
        Precision::Auto => write_fraction(out, nanos, Precision::Nanos),
    }
}

pub(crate) fn rfc3339(f: &Fields, precision: Precision, zulu: bool) -> String {
    let mut out = String::with_capacity(32);
    write_date(&mut out, f.year, f.month, f.day);
    out.push('T');
    write_time(&mut out, f);
    write_fraction(&mut out, f.nanos, precision);
    out.push_str(if zulu { "Z" } else { "+00:00" });
    out
}

pub(crate) fn display_utc(f: &Fields) -> String {
    let mut out = String::with_capacity(32);
    write_date(&mut out, f.year, f.month, f.day);
    out.push(' ');
    write_time(&mut out, f);
    write_fraction(&mut out, f.nanos, Precision::Auto);
    out.push_str(" UTC");
    out
}

pub(crate) fn strftime(f: &Fields, pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut rest = pattern;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let (taken, consumed) = match rest.as_bytes() {
            [b'Y', ..] => {
                write_year(&mut out, f.year);
                (true, 1)
            }
            [b'm', ..] => {
                write_two(&mut out, f.month);
                (true, 1)
            }
            [b'd', ..] => {
                write_two(&mut out, f.day);
                (true, 1)
            }
            [b'H', ..] => {
                write_two(&mut out, f.hour);
                (true, 1)
            }
            [b'M', ..] => {
                write_two(&mut out, f.minute);
                (true, 1)
            }
            [b'S', ..] => {
                write_two(&mut out, f.second);
                (true, 1)
            }
            [b'.', b'3', b'f', ..] => {
                write_fraction(&mut out, f.nanos, Precision::Millis);
                (true, 3)
            }
            [b'.', b'6', b'f', ..] => {
                write_fraction(&mut out, f.nanos, Precision::Micros);
                (true, 3)
            }
            [b'.', b'9', b'f', ..] => {
                write_fraction(&mut out, f.nanos, Precision::Nanos);
                (true, 3)
            }
            [b'%', ..] => {
                out.push('%');
                (true, 1)
            }
            _ => (false, 0),
        };
        assert!(taken, "unsupported time pattern {pattern:?}");
        rest = &rest[consumed..];
    }
    out.push_str(rest);
    out
}
