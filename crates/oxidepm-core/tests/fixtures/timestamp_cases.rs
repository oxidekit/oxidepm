// Timestamp texts and what the two RFC 3339 readers in use make of them, shared by the tests of
// every place that reads a timestamp. Each entry is (text, strict, relaxed). An instant is
// (Unix seconds rounded down, nanoseconds).
//
// strict: the RFC 3339 reader used for stored and requested times (4-digit year, `T`, `t` or a
// space between date and time, any number of fraction digits with the extra ones cut, `Z`, `z` or
// a `+HH:MM` offset; U+2212 is accepted as a minus sign; nothing may follow).
// relaxed: the reader behind `str::parse` and every serde field: also spaces between the parts,
// unpadded fields, signed years, a `UTC` suffix in any case, an offset without a colon, and
// whitespace around the text.

/// (Unix seconds rounded down, nanoseconds)
pub type Instant = (i64, u32);
/// (text, strict reading, relaxed reading)
pub type Case = (&'static str, Option<Instant>, Option<Instant>);
/// (year, month, day)
pub type Ymd = (i32, u32, u32);
/// (text, `str::parse` reading, `%Y-%m-%d` reading)
pub type DateCase = (&'static str, Option<Ymd>, Option<Ymd>);

/// Accepted or refused the same way by every reader that keeps the format.
pub const TIMESTAMP_CASES: &[Case] = &[
    ("2026-12-10T12:34:56Z", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10T12:34:56z", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10T12:34:56+00:00", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10T12:34:56-00:00", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10T12:34:56-07:00", Some((1796931296, 0)), Some((1796931296, 0))),
    ("2026-12-10T12:34:56+05:45", Some((1796885396, 0)), Some((1796885396, 0))),
    ("2026-12-10T12:34:56+23:59", Some((1796819756, 0)), Some((1796819756, 0))),
    ("2026-12-10T12:34:56-23:59", Some((1796992436, 0)), Some((1796992436, 0))),
    ("2026-12-10T12:34:56+24:00", None, None),
    ("2026-12-10T12:34:56+00:60", None, None),
    ("2026-12-10T12:34:56+0000", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56-0700", None, Some((1796931296, 0))),
    ("2026-12-10T12:34:56+00", None, None),
    ("2026-12-10T12:34:56+05", None, None),
    ("2026-12-10T12:34:56+00:00:00", None, None),
    ("2026-12-10T12:34:56+05:4", None, None),
    ("2026-12-10T12:34:56+5:00", None, None),
    ("2026-12-10T12:34:56+05 30", None, Some((1796886296, 0))),
    ("2026-12-10T12:34:56+05::30", None, Some((1796886296, 0))),
    ("2026-12-10T12:34:56+05: 30", None, Some((1796886296, 0))),
    ("2026-12-10T12:34:56−07:00", Some((1796931296, 0)), Some((1796931296, 0))),
    ("2026-12-10T12:34:56−0700", None, Some((1796931296, 0))),
    ("2026-12-10T12:34:56.Z", None, None),
    ("2026-12-10T12:34:56.1Z", Some((1796906096, 100000000)), Some((1796906096, 100000000))),
    ("2026-12-10T12:34:56.123Z", Some((1796906096, 123000000)), Some((1796906096, 123000000))),
    ("2026-12-10T12:34:56.123400Z", Some((1796906096, 123400000)), Some((1796906096, 123400000))),
    ("2026-12-10T12:34:56.123400+00:00", Some((1796906096, 123400000)), Some((1796906096, 123400000))),
    ("2026-12-10T12:34:56.123400000Z", Some((1796906096, 123400000)), Some((1796906096, 123400000))),
    ("2026-12-10T12:34:56.123+00:00", Some((1796906096, 123000000)), Some((1796906096, 123000000))),
    ("2026-12-10T12:34:56.123456Z", Some((1796906096, 123456000)), Some((1796906096, 123456000))),
    ("2026-12-10T12:34:56.123456789Z", Some((1796906096, 123456789)), Some((1796906096, 123456789))),
    ("2026-12-10T12:34:56.123456789012Z", Some((1796906096, 123456789)), Some((1796906096, 123456789))),
    ("2026-12-10T12:34:56.1234567890123456789012345Z", Some((1796906096, 123456789)), Some((1796906096, 123456789))),
    ("2026-12-10T12:34:56.000Z", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10T12:34:56.000000000Z", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10T12:34:56.5-07:00", Some((1796931296, 500000000)), Some((1796931296, 500000000))),
    ("2026-12-10T12:34:56,5Z", None, None),
    ("2026-12-10T12:34:56.5", None, None),
    ("2026-12-10t12:34:56Z", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10 12:34:56Z", Some((1796906096, 0)), Some((1796906096, 0))),
    ("2026-12-10 12:34:56.123400Z", Some((1796906096, 123400000)), Some((1796906096, 123400000))),
    ("2026-12-10_12:34:56Z", None, None),
    ("2026-12-10  12:34:56Z", None, Some((1796906096, 0))),
    ("2026-12-10\t12:34:56Z", None, None),
    ("2026-12-1012:34:56Z", None, None),
    ("2026-12-10T12:34:56 Z", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56 +00:00", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56 -0700", None, Some((1796931296, 0))),
    ("2026-12-10 12:34:56 UTC", None, Some((1796906096, 0))),
    ("2026-12-10 12:34:56 utc", None, Some((1796906096, 0))),
    ("2026-12-10 12:34:56 Utc", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56UTC", None, Some((1796906096, 0))),
    ("2026-12-10 12:34:56.123400 UTC", None, Some((1796906096, 123400000))),
    ("2026-12-10 12:34:56 UTC ", None, Some((1796906096, 0))),
    ("2026-12-10 12:34:56 UTCx", None, None),
    ("2026-12-10 12:34:56 GMT", None, None),
    ("2026 - 12 - 10 T 12 : 34 : 56 Z", None, None),
    ("2026 -12-10T12:34:56Z", None, Some((1796906096, 0))),
    ("2026-12-10T12 :34:56Z", None, Some((1796906096, 0))),
    ("2026-12-10T12: 34:56Z", None, Some((1796906096, 0))),
    ("2026-12-10T12:34: 56Z", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56 .5Z", None, None),
    ("2026-12-10T12:34:56. 5Z", None, None),
    (" 2026-12-10T12:34:56Z", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56Z ", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56Z\n", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56Z\t", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56Zx", None, None),
    ("2026-12-10T12:34:56Z[UTC]", None, None),
    ("2026-12-10T12:34:56+00:00[Europe/Amsterdam]", None, None),
    ("2026-12-10T12:34:56Z00:00", None, None),
    ("2026-12-10T12:34:56A", None, None),
    ("2026-12-10T12:34:56", None, None),
    ("2026-12-10T12:34Z", None, None),
    ("2026-12-10T12Z", None, None),
    ("2026-12-10", None, None),
    ("2026-12-10T", None, None),
    ("", None, None),
    ("Z", None, None),
    ("20261210T123456Z", None, None),
    ("2026-1-10T12:34:56Z", None, Some((1768048496, 0))),
    ("2026-12-1T12:34:56Z", None, Some((1796128496, 0))),
    ("2026-12-10T1:34:56Z", None, Some((1796866496, 0))),
    ("2026-12-10T12:4:56Z", None, Some((1796904296, 0))),
    ("2026-12-10T12:34:6Z", None, Some((1796906046, 0))),
    ("26-12-10T12:34:56Z", None, Some((-61316997904, 0))),
    ("026-12-10T12:34:56Z", None, Some((-61316997904, 0))),
    ("02026-12-10T12:34:56Z", None, None),
    ("12026-12-10T12:34:56Z", None, None),
    ("+2026-12-10T12:34:56Z", None, Some((1796906096, 0))),
    ("+002026-12-10T12:34:56Z", None, Some((1796906096, 0))),
    ("-002026-12-10T12:34:56Z", None, Some((-126071897104, 0))),
    ("-0001-12-31T00:00:00Z", None, Some((-62167305600, 0))),
    ("+0000-01-01T00:00:00Z", None, Some((-62167219200, 0))),
    ("0000-01-01T00:00:00Z", Some((-62167219200, 0)), Some((-62167219200, 0))),
    ("0000-01-01T00:00:00+23:59", Some((-62167305540, 0)), Some((-62167305540, 0))),
    ("0001-01-01T00:00:00Z", Some((-62135596800, 0)), Some((-62135596800, 0))),
    ("1969-12-31T23:59:59Z", Some((-1, 0)), Some((-1, 0))),
    ("1969-12-31T23:59:59.5Z", Some((-1, 500000000)), Some((-1, 500000000))),
    ("1970-01-01T00:00:00Z", Some((0, 0)), Some((0, 0))),
    ("2099-12-31T23:59:59.5Z", Some((4102444799, 500000000)), Some((4102444799, 500000000))),
    ("9999-12-30T22:00:00Z", Some((253402207200, 0)), Some((253402207200, 0))),
    ("9999-12-30T22:00:00.999999999Z", Some((253402207200, 999999999)), Some((253402207200, 999999999))),
    ("-9999-01-02T01:59:59Z", None, Some((-377705023201, 0))),
    ("-9999-01-02T02:00:00Z", None, Some((-377705023200, 0))),
    ("2026-12-10T23:59:61Z", None, None),
    ("2026-12-10T24:00:00Z", None, None),
    ("2026-12-10T12:60:00Z", None, None),
    ("2026-02-29T00:00:00Z", None, None),
    ("2028-02-29T00:00:00Z", Some((1835395200, 0)), Some((1835395200, 0))),
    ("2100-02-29T00:00:00Z", None, None),
    ("2026-13-01T00:00:00Z", None, None),
    ("2026-00-01T00:00:00Z", None, None),
    ("2026-04-31T00:00:00Z", None, None),
    ("2026-04-00T00:00:00Z", None, None),
    ("2026/12/10T12:34:56Z", None, None),
    ("2026-12-10T12:34:5éZ", None, None),
    ("２０２６-12-10T12:34:56Z", None, None),
    ("2026-12-10\u{a0}12:34:56Z", None, None),
    ("2026-12-10T12:34:56\u{a0}UTC", None, Some((1796906096, 0))),
    ("2026-12-10 12:34:56\u{3000}UTC", None, Some((1796906096, 0))),
    ("2026-12-10T12:34:56.123456789+01:00", Some((1796902496, 123456789)), Some((1796902496, 123456789))),
];

/// A leap second (`:60`). The listed instant is second 59 plus one second of nanoseconds or more;
/// a reader may also hold it as the last nanosecond of second 59. Either way it is accepted, names
/// the listed second, and sorts after every earlier instant of that second.
pub const LEAP_SECOND_CASES: &[Case] = &[
    ("2026-12-10T23:59:60Z", Some((1796947199, 1000000000)), Some((1796947199, 1000000000))),
    ("2026-12-10T23:59:60.5Z", Some((1796947199, 1500000000)), Some((1796947199, 1500000000))),
    ("2026-12-10T23:59:60.999999999Z", Some((1796947199, 1999999999)), Some((1796947199, 1999999999))),
    ("2026-12-10T12:34:60Z", Some((1796906099, 1000000000)), Some((1796906099, 1000000000))),
    ("2026-12-10T23:59:60.5+02:00", Some((1796939999, 1500000000)), Some((1796939999, 1500000000))),
];

/// Instants after 9999-12-30T22:00:00.999999999Z or before -9999-01-02T01:59:59Z. A reader may
/// refuse them; if it accepts one, it names the listed instant.
pub const FAR_CASES: &[Case] = &[
    ("+12026-12-10T12:34:56Z", None, Some((317366426096, 0))),
    ("-12026-12-10T12:34:56Z", None, Some((-441641417104, 0))),
    ("+012026-12-10T12:34:56Z", None, Some((317366426096, 0))),
    ("9999-12-30T22:00:01Z", Some((253402207201, 0)), Some((253402207201, 0))),
    ("9999-12-31T23:59:59Z", Some((253402300799, 0)), Some((253402300799, 0))),
    ("9999-12-31T23:59:59.999999999Z", Some((253402300799, 999999999)), Some((253402300799, 999999999))),
    ("9999-12-31T23:59:59.999999999-23:59", Some((253402387139, 999999999)), Some((253402387139, 999999999))),
    ("9999-12-31T23:59:60Z", Some((253402300799, 1000000000)), Some((253402300799, 1000000000))),
    ("-9999-01-01T00:00:00Z", None, Some((-377705116800, 0))),
];

/// Calendar dates: (text, the reader behind `str::parse` and serde, the `%Y-%m-%d` pattern
/// reader). A date is (year, month, day).
pub const DATE_CASES: &[DateCase] = &[
    ("2026-12-10", Some((2026, 12, 10)), Some((2026, 12, 10))),
    ("2026-1-5", Some((2026, 1, 5)), Some((2026, 1, 5))),
    ("2026-01-05", Some((2026, 1, 5)), Some((2026, 1, 5))),
    ("26-12-10", Some((26, 12, 10)), Some((26, 12, 10))),
    ("02026-12-10", None, None),
    ("12026-12-10", None, None),
    ("+2026-12-10", Some((2026, 12, 10)), Some((2026, 12, 10))),
    ("-0001-12-31", Some((-1, 12, 31)), Some((-1, 12, 31))),
    ("-9999-01-01", Some((-9999, 1, 1)), Some((-9999, 1, 1))),
    ("0000-01-01", Some((0, 1, 1)), Some((0, 1, 1))),
    ("9999-12-31", Some((9999, 12, 31)), Some((9999, 12, 31))),
    (" 2026-12-10", Some((2026, 12, 10)), Some((2026, 12, 10))),
    ("2026-12-10 ", Some((2026, 12, 10)), None),
    ("2026-12-10\n", Some((2026, 12, 10)), None),
    ("2026 -12-10", Some((2026, 12, 10)), None),
    ("2026- 12-10", Some((2026, 12, 10)), Some((2026, 12, 10))),
    ("2026-12 -10", Some((2026, 12, 10)), None),
    ("2026-12- 10", Some((2026, 12, 10)), Some((2026, 12, 10))),
    ("2026-12-10T00:00:00Z", None, None),
    ("2026-12-10x", None, None),
    ("2026/12/10", None, None),
    ("20261210", None, None),
    ("2026-02-29", None, None),
    ("2028-02-29", Some((2028, 2, 29)), Some((2028, 2, 29))),
    ("2026-13-01", None, None),
    ("2026-12-32", None, None),
    ("2026-12-00", None, None),
    ("2026-12", None, None),
    ("", None, None),
    ("2026-012-10", None, None),
    ("2026-12-010", None, None),
    ("２０２６-12-10", None, None),
    ("2026-12-10\u{a0}", Some((2026, 12, 10)), None),
];

/// Dates after year 9999 or before year -9999. A reader may refuse them; if it accepts one, it
/// names the listed date.
pub const DATE_FAR_CASES: &[DateCase] = &[
    ("+12026-12-10", Some((12026, 12, 10)), Some((12026, 12, 10))),
];

/// The two timestamp readers in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Strict,
    Relaxed,
}

/// The two date readers in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateProfile {
    /// `str::parse` and serde.
    Parse,
    /// The `%Y-%m-%d` pattern.
    Pattern,
}


fn wanted(profile: Profile, case: &Case) -> Option<(i64, u32)> {
    match profile {
        Profile::Strict => case.1,
        Profile::Relaxed => case.2,
    }
}

/// Check a reader against every case of `profile`: `read` is the instant it makes of a text, or
/// `None` when it refuses the text.
pub fn check_timestamp_reader(profile: Profile, read: impl Fn(&str) -> Option<(i64, u32)>) {
    let mut wrong = Vec::new();
    for case in TIMESTAMP_CASES {
        let got = read(case.0);
        if got != wanted(profile, case) {
            wrong.push(format!("{:?}: {got:?}, expected {:?}", case.0, wanted(profile, case)));
        }
    }
    for case in LEAP_SECOND_CASES {
        let got = read(case.0);
        let want = wanted(profile, case);
        let ok = match (got, want) {
            (Some((second, nanos)), Some((want_second, _))) => {
                second == want_second && nanos >= 999_999_999
            }
            (None, None) => true,
            _ => false,
        };
        if !ok {
            wrong.push(format!("{:?}: {got:?}, expected {want:?}", case.0));
        }
    }
    for case in FAR_CASES {
        let got = read(case.0);
        if got.is_some() && got != wanted(profile, case) {
            wrong.push(format!("{:?}: {got:?}, expected {:?}", case.0, wanted(profile, case)));
        }
    }
    assert!(wrong.is_empty(), "{profile:?} reader:\n{}", wrong.join("\n"));
}

/// Check a reader that is only seen through a comparison: `keeps(text, since)` says whether the
/// text was read and names an instant at or after `since`.
pub fn check_timestamp_filter(profile: Profile, keeps: impl Fn(&str, (i64, u32)) -> bool) {
    let next = |(second, nanos): (i64, u32)| {
        if nanos >= 999_999_999 {
            (second + 1, 0)
        } else {
            (second, nanos + 1)
        }
    };
    let earliest = (-377_705_023_201, 0);
    let mut wrong = Vec::new();
    for case in TIMESTAMP_CASES {
        let ok = match wanted(profile, case) {
            Some(at) => keeps(case.0, at) && !keeps(case.0, next(at)),
            None => !keeps(case.0, earliest),
        };
        if !ok {
            wrong.push(format!("{:?}, expected {:?}", case.0, wanted(profile, case)));
        }
    }
    for case in LEAP_SECOND_CASES {
        let ok = match wanted(profile, case) {
            Some((second, _)) => {
                keeps(case.0, (second, 999_999_999)) && !keeps(case.0, (second + 1, 0))
            }
            None => !keeps(case.0, earliest),
        };
        if !ok {
            wrong.push(format!("{:?}, expected {:?}", case.0, wanted(profile, case)));
        }
    }
    for case in FAR_CASES {
        if let Some(at) = wanted(profile, case).filter(|_| keeps(case.0, earliest)) {
            if !(keeps(case.0, at) && !keeps(case.0, next(at))) {
                wrong.push(format!("{:?}, expected {at:?}", case.0));
            }
        }
    }
    assert!(wrong.is_empty(), "{profile:?} filter:\n{}", wrong.join("\n"));
}

/// Check that a reader accepts and refuses the texts `profile` accepts and refuses.
pub fn check_timestamp_acceptance(profile: Profile, accepts: impl Fn(&str) -> bool) {
    let mut wrong = Vec::new();
    for case in TIMESTAMP_CASES.iter().chain(LEAP_SECOND_CASES) {
        if accepts(case.0) != wanted(profile, case).is_some() {
            wrong.push(format!("{:?}, expected {:?}", case.0, wanted(profile, case)));
        }
    }
    for case in FAR_CASES {
        if accepts(case.0) && wanted(profile, case).is_none() {
            wrong.push(format!("{:?}, expected a refusal", case.0));
        }
    }
    assert!(wrong.is_empty(), "{profile:?} acceptance:\n{}", wrong.join("\n"));
}

/// Check a date reader against every case of `profile`.
pub fn check_date_reader(profile: DateProfile, read: impl Fn(&str) -> Option<(i32, u32, u32)>) {
    let pick = |case: &DateCase| match profile {
        DateProfile::Parse => case.1,
        DateProfile::Pattern => case.2,
    };
    let mut wrong = Vec::new();
    for case in DATE_CASES {
        let got = read(case.0);
        if got != pick(case) {
            wrong.push(format!("{:?}: {got:?}, expected {:?}", case.0, pick(case)));
        }
    }
    for case in DATE_FAR_CASES {
        let got = read(case.0);
        if got.is_some() && got != pick(case) {
            wrong.push(format!("{:?}: {got:?}, expected {:?}", case.0, pick(case)));
        }
    }
    assert!(wrong.is_empty(), "{profile:?} date reader:\n{}", wrong.join("\n"));
}
