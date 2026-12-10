//! Every written form for fixed instants, the readers against the shared case table, and the two
//! places where this crate cannot hold what the text names (a leap second, and instants beyond
//! year 9999).

use oxidepm_time::{Date, Precision, SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

#[allow(dead_code)]
mod cases {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../oxidepm-core/tests/fixtures/timestamp_cases.rs"
    ));
}

fn at(secs: i64, nanos: u32) -> Timestamp {
    Timestamp::from_unix(secs, nanos).unwrap()
}

fn parts(time: Timestamp) -> (i64, u32) {
    (time.unix_seconds(), time.subsec_nanos())
}

/// 2026-12-10T12:34:56Z
const BASE: i64 = 1_796_906_096;

struct Golden {
    at: (i64, u32),
    auto: &'static str,
    secs: &'static str,
    millis: &'static str,
    micros: &'static str,
    nanos: &'static str,
    plus00: &'static str,
    log: &'static str,
    until: &'static str,
    file: &'static str,
    display: &'static str,
}

const GOLDEN: &[Golden] = &[
    Golden {
        at: (BASE, 0),
        auto: "2026-12-10T12:34:56Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.000Z",
        micros: "2026-12-10T12:34:56.000000Z",
        nanos: "2026-12-10T12:34:56.000000000Z",
        plus00: "2026-12-10T12:34:56+00:00",
        log: "2026-12-10 12:34:56.000",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56 UTC",
    },
    Golden {
        at: (BASE, 1_000),
        auto: "2026-12-10T12:34:56.000001Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.000Z",
        micros: "2026-12-10T12:34:56.000001Z",
        nanos: "2026-12-10T12:34:56.000001000Z",
        plus00: "2026-12-10T12:34:56.000001+00:00",
        log: "2026-12-10 12:34:56.000",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56.000001 UTC",
    },
    Golden {
        at: (BASE, 100_000),
        auto: "2026-12-10T12:34:56.000100Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.000Z",
        micros: "2026-12-10T12:34:56.000100Z",
        nanos: "2026-12-10T12:34:56.000100000Z",
        plus00: "2026-12-10T12:34:56.000100+00:00",
        log: "2026-12-10 12:34:56.000",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56.000100 UTC",
    },
    Golden {
        at: (BASE, 120_000_000),
        auto: "2026-12-10T12:34:56.120Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.120Z",
        micros: "2026-12-10T12:34:56.120000Z",
        nanos: "2026-12-10T12:34:56.120000000Z",
        plus00: "2026-12-10T12:34:56.120+00:00",
        log: "2026-12-10 12:34:56.120",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56.120 UTC",
    },
    Golden {
        at: (BASE, 123_400_000),
        auto: "2026-12-10T12:34:56.123400Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.123Z",
        micros: "2026-12-10T12:34:56.123400Z",
        nanos: "2026-12-10T12:34:56.123400000Z",
        plus00: "2026-12-10T12:34:56.123400+00:00",
        log: "2026-12-10 12:34:56.123",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56.123400 UTC",
    },
    Golden {
        at: (BASE, 123_456_780),
        auto: "2026-12-10T12:34:56.123456780Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.123Z",
        micros: "2026-12-10T12:34:56.123456Z",
        nanos: "2026-12-10T12:34:56.123456780Z",
        plus00: "2026-12-10T12:34:56.123456780+00:00",
        log: "2026-12-10 12:34:56.123",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56.123456780 UTC",
    },
    Golden {
        at: (BASE, 123_456_789),
        auto: "2026-12-10T12:34:56.123456789Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.123Z",
        micros: "2026-12-10T12:34:56.123456Z",
        nanos: "2026-12-10T12:34:56.123456789Z",
        plus00: "2026-12-10T12:34:56.123456789+00:00",
        log: "2026-12-10 12:34:56.123",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56.123456789 UTC",
    },
    Golden {
        at: (BASE, 999_999_999),
        auto: "2026-12-10T12:34:56.999999999Z",
        secs: "2026-12-10T12:34:56Z",
        millis: "2026-12-10T12:34:56.999Z",
        micros: "2026-12-10T12:34:56.999999Z",
        nanos: "2026-12-10T12:34:56.999999999Z",
        plus00: "2026-12-10T12:34:56.999999999+00:00",
        log: "2026-12-10 12:34:56.999",
        until: "2026-12-10 12:34 UTC",
        file: "20261210-123456",
        display: "2026-12-10 12:34:56.999999999 UTC",
    },
    Golden {
        at: (0, 0),
        auto: "1970-01-01T00:00:00Z",
        secs: "1970-01-01T00:00:00Z",
        millis: "1970-01-01T00:00:00.000Z",
        micros: "1970-01-01T00:00:00.000000Z",
        nanos: "1970-01-01T00:00:00.000000000Z",
        plus00: "1970-01-01T00:00:00+00:00",
        log: "1970-01-01 00:00:00.000",
        until: "1970-01-01 00:00 UTC",
        file: "19700101-000000",
        display: "1970-01-01 00:00:00 UTC",
    },
    Golden {
        at: (4_102_444_799, 500_000_000),
        auto: "2099-12-31T23:59:59.500Z",
        secs: "2099-12-31T23:59:59Z",
        millis: "2099-12-31T23:59:59.500Z",
        micros: "2099-12-31T23:59:59.500000Z",
        nanos: "2099-12-31T23:59:59.500000000Z",
        plus00: "2099-12-31T23:59:59.500+00:00",
        log: "2099-12-31 23:59:59.500",
        until: "2099-12-31 23:59 UTC",
        file: "20991231-235959",
        display: "2099-12-31 23:59:59.500 UTC",
    },
];

#[test]
fn every_written_form_of_the_fixed_instants() {
    for g in GOLDEN {
        let t = at(g.at.0, g.at.1);
        assert_eq!(t.rfc3339(Precision::Auto), g.auto);
        assert_eq!(t.rfc3339(Precision::Secs), g.secs);
        assert_eq!(t.rfc3339(Precision::Millis), g.millis);
        assert_eq!(t.rfc3339(Precision::Micros), g.micros);
        assert_eq!(t.rfc3339(Precision::Nanos), g.nanos);
        assert_eq!(t.rfc3339_plus00(), g.plus00);
        assert_eq!(t.format_secs_z(), g.secs);
        assert_eq!(t.strftime("%Y-%m-%dT%H:%M:%SZ"), g.secs);
        assert_eq!(t.strftime("%Y-%m-%d %H:%M:%S%.3f"), g.log);
        assert_eq!(t.strftime("%Y-%m-%d %H:%M UTC"), g.until);
        assert_eq!(t.strftime("%Y%m%d-%H%M%S"), g.file);
        assert_eq!(t.strftime("%Y-%m-%d"), &g.log[..10]);
        assert_eq!(t.display_utc(), g.display);
        assert_eq!(format!("{t:?}"), g.auto);
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            format!("\"{}\"", g.auto)
        );
        assert_eq!(t.date().to_string(), &g.log[..10]);
        assert_eq!(parts(t), g.at);
    }
}

#[test]
fn fraction_digits_are_cut_not_rounded() {
    let t = at(BASE, 999_999_999);
    assert_eq!(t.strftime("%.3f|%.6f|%.9f|%%"), ".999|.999999|.999999999|%");
}

#[test]
#[should_panic(expected = "unsupported time pattern")]
fn an_unsupported_pattern_is_a_programming_error() {
    at(BASE, 0).strftime("%A");
}

#[test]
fn years_before_zero_are_written_with_a_sign() {
    let t = Timestamp::parse_relaxed("-0001-12-31T00:00:00Z").unwrap();
    assert_eq!(t.rfc3339(Precision::Auto), "-0001-12-31T00:00:00Z");
    assert_eq!(t.display_utc(), "-0001-12-31 00:00:00 UTC");
    assert_eq!(t.strftime("%Y%m%d"), "-00011231");
    assert_eq!(t.date().to_string(), "-0001-12-31");
    assert_eq!(
        Timestamp::MIN.rfc3339(Precision::Nanos),
        "-9999-01-02T01:59:59.000000000Z"
    );
    assert_eq!(
        Timestamp::MAX.rfc3339(Precision::Nanos),
        "9999-12-30T22:00:00.999999999Z"
    );
    assert_eq!(
        Timestamp::parse_relaxed("0026-01-01T00:00:00Z")
            .unwrap()
            .rfc3339(Precision::Secs),
        "0026-01-01T00:00:00Z"
    );
}

#[test]
fn the_strict_reader_matches_the_shared_cases() {
    cases::check_timestamp_reader(cases::Profile::Strict, |text| {
        Timestamp::parse_rfc3339(text).ok().map(parts)
    });
}

#[test]
fn the_relaxed_reader_matches_the_shared_cases() {
    cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
        Timestamp::parse_relaxed(text).ok().map(parts)
    });
    cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
        text.parse::<Timestamp>().ok().map(parts)
    });
    cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
        serde_json::from_value::<Timestamp>(serde_json::json!(text))
            .ok()
            .map(parts)
    });
}

#[test]
fn the_date_readers_match_the_shared_cases() {
    let ymd = |d: Date| (d.year(), d.month(), d.day());
    cases::check_date_reader(cases::DateProfile::Parse, |text| {
        Date::parse_ymd(text).ok().map(ymd)
    });
    cases::check_date_reader(cases::DateProfile::Parse, |text| {
        serde_json::from_value::<Date>(serde_json::json!(text))
            .ok()
            .map(ymd)
    });
    cases::check_date_reader(cases::DateProfile::Pattern, |text| {
        Date::parse_ymd_pattern(text).ok().map(ymd)
    });
}

#[test]
fn refusals_give_the_same_reasons_as_before() {
    for (text, reason) in [
        ("", "premature end of input"),
        ("2026-12-10", "premature end of input"),
        ("2026-12-10T12:34:56", "premature end of input"),
        ("2026-12-10T12:34:56+05", "premature end of input"),
        ("2026/12/10T12:34:56Z", "input contains invalid characters"),
        (
            "2026-12-10T12:34:56,5Z",
            "input contains invalid characters",
        ),
        ("2026-12-10T12:34:56Zx", "trailing input"),
        ("2026-12-10T12:34:56Z ", "trailing input"),
        ("2026-02-29T00:00:00Z", "input is out of range"),
        ("2026-12-10T24:00:00Z", "input is out of range"),
        ("2026-12-10T12:34:56+24:00", "input is out of range"),
        ("2026-12-10T12:34:56+00:60", "input is out of range"),
    ] {
        let err = Timestamp::parse_rfc3339(text).unwrap_err();
        assert_eq!(err.to_string(), reason, "{text:?}");
    }
    for (text, reason) in [
        ("2026-13-10T12:34:56Z", "input is out of range"),
        (
            "2026-12-10 12:34:56 GMT",
            "input contains invalid characters",
        ),
        ("2026-12-10 12:34:56 UTCx", "trailing input"),
        ("2026-12-10", "premature end of input"),
    ] {
        let err = Timestamp::parse_relaxed(text).unwrap_err();
        assert_eq!(err.to_string(), reason, "{text:?}");
    }
    assert_eq!(
        Date::parse_ymd("2026-12-10x").unwrap_err().to_string(),
        "trailing input"
    );
    let err = serde_json::from_str::<Timestamp>("5").unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid type: integer `5`, expected an RFC 3339 formatted date and time string at line 1 column 1"
    );
    let err = serde_json::from_str::<Date>("5").unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid type: integer `5`, expected a formatted date string at line 1 column 1"
    );
}

#[test]
fn a_leap_second_is_held_as_the_last_nanosecond_of_second_59() {
    for text in [
        "2026-12-10T23:59:60Z",
        "2026-12-10T23:59:60.5Z",
        "2026-12-10T23:59:60.999999999Z",
    ] {
        for read in [Timestamp::parse_rfc3339, Timestamp::parse_relaxed] {
            let t = read(text).unwrap();
            assert_eq!(parts(t), (1_796_947_199, 999_999_999), "{text}");
            assert!(t > at(1_796_947_199, 999_999_998));
            assert!(t < at(1_796_947_200, 0));
            assert_eq!(t.rfc3339(Precision::Auto), "2026-12-10T23:59:59.999999999Z");
        }
    }
    assert_eq!(
        Timestamp::from_unix(1_796_947_199, 1_500_000_000),
        Some(at(1_796_947_199, 999_999_999))
    );
    assert_eq!(Timestamp::from_unix(1_796_947_198, 1_000_000_000), None);
    assert_eq!(Timestamp::from_unix(1_796_947_199, 2_000_000_000), None);
}

#[test]
fn instants_beyond_the_supported_range_are_refused_as_out_of_range() {
    for text in [
        "9999-12-30T22:00:01Z",
        "9999-12-31T23:59:59Z",
        "9999-12-31T23:59:60Z",
        "9999-12-31T23:59:59.999999999-23:59",
    ] {
        for read in [Timestamp::parse_rfc3339, Timestamp::parse_relaxed] {
            assert_eq!(read(text).unwrap_err().to_string(), "input is out of range");
        }
    }
    for text in [
        "+12026-12-10T12:34:56Z",
        "-12026-12-10T12:34:56Z",
        "-9999-01-01T00:00:00Z",
        "-9999-01-02T01:59:58Z",
    ] {
        let err = Timestamp::parse_relaxed(text).unwrap_err();
        assert_eq!(err.to_string(), "input is out of range", "{text}");
    }
    assert_eq!(
        Timestamp::parse_rfc3339("9999-12-30T22:00:00.999999999Z").unwrap(),
        Timestamp::MAX
    );
    assert_eq!(
        Timestamp::parse_relaxed("-9999-01-02T01:59:59Z").unwrap(),
        Timestamp::MIN
    );
    assert_eq!(
        Date::parse_ymd("+12026-12-10").unwrap_err().to_string(),
        "input is out of range"
    );
    assert_eq!(Date::from_ymd(10_000, 1, 1), None);
    assert_eq!(Timestamp::from_unix(253_402_207_201, 0), None);
    assert_eq!(Timestamp::from_unix(-377_705_023_202, 0), None);
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Row {
    at: Timestamp,
    #[serde(default)]
    until: Option<Timestamp>,
    day: Date,
    #[serde(default)]
    since: Option<Date>,
}

#[test]
fn serde_round_trips_including_optional_fields() {
    let row = Row {
        at: at(BASE, 123_400_000),
        until: Some(at(BASE, 1_000)),
        day: Date::from_ymd(2026, 12, 10).unwrap(),
        since: None,
    };
    let text = serde_json::to_string(&row).unwrap();
    assert_eq!(
        text,
        r#"{"at":"2026-12-10T12:34:56.123400Z","until":"2026-12-10T12:34:56.000001Z","day":"2026-12-10","since":null}"#
    );
    assert_eq!(serde_json::from_str::<Row>(&text).unwrap(), row);
    let lenient: Row = serde_json::from_str(
        r#"{"at":"2026-12-10 05:34:56.1234 -0700","day":"2026-12-10 ","since":"2026-1-5"}"#,
    )
    .unwrap();
    assert_eq!(lenient.at, at(BASE, 123_400_000));
    assert_eq!(lenient.until, None);
    assert_eq!(lenient.since, Date::from_ymd(2026, 1, 5));
}

#[test]
fn defaults_are_the_unix_epoch() {
    assert_eq!(Timestamp::default(), Timestamp::UNIX_EPOCH);
    assert_eq!(parts(Timestamp::default()), (0, 0));
    assert_eq!(
        format!("{:?}", Timestamp::default()),
        "1970-01-01T00:00:00Z"
    );
    assert_eq!(Date::default().to_string(), "1970-01-01");
    assert_eq!(format!("{:?}", Date::default()), "1970-01-01");
}

#[test]
fn parsed_times_with_different_offsets_are_ordered_by_instant() {
    let read = |text: &str| Timestamp::parse_rfc3339(text).unwrap();
    let mut times = [
        read("2026-12-10T12:34:56Z"),
        read("2026-12-10T05:34:56.5-07:00"),
        read("2026-12-10T13:34:55.999999999+01:00"),
        read("2026-12-11T00:00:00+11:25"),
        read("2026-12-10T12:34:56.000000001\u{2212}00:00"),
    ];
    times.sort();
    let texts: Vec<String> = times.iter().map(|t| t.rfc3339(Precision::Nanos)).collect();
    assert_eq!(
        texts,
        [
            "2026-12-10T12:34:55.999999999Z",
            "2026-12-10T12:34:56.000000000Z",
            "2026-12-10T12:34:56.000000001Z",
            "2026-12-10T12:34:56.500000000Z",
            "2026-12-10T12:35:00.000000000Z",
        ]
    );
    assert_eq!(
        read("2026-12-10T12:34:56+00:00"),
        read("2026-12-10T05:34:56-07:00")
    );
}

#[test]
fn whole_seconds_and_milliseconds_round_down_before_1970() {
    let t = Timestamp::parse_rfc3339("1969-12-31T23:59:59.5Z").unwrap();
    assert_eq!(parts(t), (-1, 500_000_000));
    assert_eq!(t.unix_millis(), -500);
    let t = Timestamp::from_unix_millis(-1).unwrap();
    assert_eq!(parts(t), (-1, 999_000_000));
    assert_eq!(t.unix_millis(), -1);
    assert_eq!(
        Timestamp::from_unix_millis(1_796_906_096_123).unwrap(),
        at(BASE, 123_000_000)
    );
    assert_eq!(at(BASE, 123_999_999).unix_millis(), 1_796_906_096_123);
}

#[test]
fn checked_arithmetic_returns_none_on_overflow() {
    let t = at(BASE, 0);
    assert_eq!(
        t.checked_add(SignedDuration::from_secs(4)),
        Some(at(BASE + 4, 0))
    );
    assert_eq!(
        t.checked_sub(SignedDuration::new(0, 1)),
        Some(at(BASE - 1, 999_999_999))
    );
    assert_eq!(Timestamp::MAX.checked_add(SignedDuration::new(0, 1)), None);
    assert_eq!(Timestamp::MIN.checked_sub(SignedDuration::new(0, 1)), None);
    assert_eq!(t.checked_add(SignedDuration::MAX), None);
    assert_eq!(at(BASE + 90, 5) - t, SignedDuration::new(90, 5));
    assert_eq!(t - at(BASE + 90, 5), SignedDuration::new(-90, -5));
    assert_eq!(t.duration_since(t), SignedDuration::ZERO);
    let mut moved = t;
    moved += SignedDuration::from_hours(24);
    moved -= SignedDuration::from_secs(1);
    assert_eq!(moved, at(BASE + 86_399, 0));
}

#[test]
#[should_panic(expected = "overflowed")]
fn adding_past_the_range_panics() {
    let _ = Timestamp::MAX + SignedDuration::new(0, 1);
}

#[test]
#[should_panic(expected = "overflowed")]
fn subtracting_past_the_range_panics() {
    let _ = Timestamp::MIN - SignedDuration::new(0, 1);
}

#[test]
fn dates_move_by_whole_days() {
    let d = Date::from_ymd(2026, 12, 10).unwrap();
    assert_eq!(d.checked_add_days(90), Date::from_ymd(2027, 3, 10));
    assert_eq!(d.checked_add_days(0), Some(d));
    assert_eq!(d.checked_sub_days(366), Date::from_ymd(2025, 12, 9));
    assert_eq!(
        Date::from_ymd(9999, 12, 31).unwrap().checked_add_days(1),
        None
    );
    assert_eq!(d.checked_add_days(u64::MAX), None);
    assert_eq!(d.at_midnight_utc(), Some(at(BASE - 45_296, 0)));
    assert_eq!(Date::from_ymd(-9999, 1, 1).unwrap().at_midnight_utc(), None);
    assert_eq!(at(BASE, 0).date(), d);
    assert_eq!(Date::from_ymd(2026, 2, 29), None);
}

#[test]
fn system_times_convert_both_ways() {
    let t = at(BASE, 123_456_789);
    let system: std::time::SystemTime = t.into();
    assert_eq!(Timestamp::from_system_time(system), Some(t));
    let before = at(-2, 250_000_000);
    let system: std::time::SystemTime = before.into();
    assert_eq!(Timestamp::from_system_time(system), Some(before));
    let now = Timestamp::now();
    assert!(now > at(BASE - 86_400 * 365, 0));
    assert_eq!(Date::today_utc(), Timestamp::now().date());
}
