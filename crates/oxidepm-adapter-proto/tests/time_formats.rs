//! The exact text of the times in the index, its signature comment and live log lines, and the
//! texts they are read from.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use oxidepm_adapter_proto::messages::{LogLevel, LogLine, LogStream};
use oxidepm_adapter_proto::{
    check_trusted_comment, trusted_comment_for, Artifact, Index, IndexAdapter, Kind, Release,
    SignedBy,
};
use serde_json::{json, Value};

#[allow(dead_code)]
mod cases {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../oxidepm-core/tests/fixtures/timestamp_cases.rs"
    ));
}

use cases::{check_date_reader, check_timestamp_reader, DateProfile, Profile};

type Time = DateTime<Utc>;
type Day = NaiveDate;

fn at(secs: i64, nanos: u32) -> Time {
    DateTime::from_timestamp(secs, nanos).unwrap()
}

fn parts(time: Time) -> (i64, u32) {
    (time.timestamp(), time.timestamp_subsec_nanos())
}

fn day(year: i32, month: u32, day: u32) -> Day {
    NaiveDate::from_ymd_opt(year, month, day).unwrap()
}

fn ymd(date: Day) -> (i32, u32, u32) {
    use chrono::Datelike;
    (date.year(), date.month(), date.day())
}

/// 2026-12-10T12:34:56Z
const BASE: i64 = 1_796_906_096;

/// (instant, serialised with `Z` and the shortest of 0, 3, 6 or 9 fraction digits)
const SERIALISED: &[((i64, u32), &str)] = &[
    ((BASE, 0), "2026-12-10T12:34:56Z"),
    ((BASE, 1_000), "2026-12-10T12:34:56.000001Z"),
    ((BASE, 100_000), "2026-12-10T12:34:56.000100Z"),
    ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
    ((BASE, 123_400_000), "2026-12-10T12:34:56.123400Z"),
    ((BASE, 123_456_780), "2026-12-10T12:34:56.123456780Z"),
    ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789Z"),
    ((BASE, 999_999_999), "2026-12-10T12:34:56.999999999Z"),
    ((0, 0), "1970-01-01T00:00:00Z"),
    ((4_102_444_799, 500_000_000), "2099-12-31T23:59:59.500Z"),
];

fn index(generated: Time, expires: Time) -> Index {
    Index {
        schema: 1,
        sequence: 42,
        generated,
        expires,
        revoked: Vec::new(),
        adapters: Vec::new(),
    }
}

fn release(released: Day) -> Release {
    let artifact = Artifact {
        url: "https://example.invalid/check-1.0.0.tar.gz".into(),
        size: 1,
        sha256: "0".repeat(64),
        exe_sha256: "1".repeat(64),
        manifest_sha256: None,
        file_sha256: BTreeMap::new(),
    };
    Release {
        version: "1.0.0".into(),
        released,
        min_daemon: "0.1.0".into(),
        protocol: vec![1],
        yanked: false,
        yank_reason: None,
        artifacts: BTreeMap::from([("x86_64-unknown-linux-gnu".to_string(), artifact)]),
    }
}

#[test]
fn the_signed_comment_names_the_generated_second_without_a_fraction() {
    for ((secs, nanos), want) in [
        (
            (BASE, 0),
            "index sequence=42 generated=2026-12-10T12:34:56Z",
        ),
        (
            (BASE, 123_456_789),
            "index sequence=42 generated=2026-12-10T12:34:56Z",
        ),
        (
            (BASE, 999_999_999),
            "index sequence=42 generated=2026-12-10T12:34:56Z",
        ),
        ((0, 0), "index sequence=42 generated=1970-01-01T00:00:00Z"),
        (
            (4_102_444_799, 500_000_000),
            "index sequence=42 generated=2099-12-31T23:59:59Z",
        ),
    ] {
        let generated = at(secs, nanos);
        let index = index(generated, at(secs + 86_400, 0));
        assert_eq!(trusted_comment_for(&index), want);
    }
}

#[test]
fn a_comment_written_by_earlier_releases_is_still_accepted() {
    let index = index(at(BASE, 123_400_000), at(BASE + 86_400, 0));
    let signed = |comment: &str| SignedBy {
        key_id: "0123456789ABCDEF".into(),
        trusted_comment: comment.into(),
    };
    check_trusted_comment(
        &index,
        &signed("index sequence=42 generated=2026-12-10T12:34:56Z"),
    )
    .unwrap();
    for other in [
        "index sequence=42 generated=2026-12-10T12:34:56.123400Z",
        "index sequence=42 generated=2026-12-10T12:34:56+00:00",
        "index sequence=42 generated=2026-12-10 12:34:56 UTC",
    ] {
        assert!(
            check_trusted_comment(&index, &signed(other)).is_err(),
            "{other}"
        );
    }
}

#[test]
fn index_times_serialise_with_z_and_the_shortest_si_fraction() {
    for ((secs, nanos), want) in SERIALISED {
        let mut index = index(at(*secs, *nanos), at(*secs, *nanos));
        index.adapters.push(IndexAdapter {
            name: "check".into(),
            kind: Kind::Service,
            tags: Vec::new(),
            summary: "Checks".into(),
            description: String::new(),
            releases: vec![release(day(2026, 12, 10))],
        });
        let text = serde_json::to_string(&index).unwrap();
        let expected = format!(
            concat!(
                r#"{{"schema":1,"sequence":42,"generated":"{t}","expires":"{t}","revoked":[],"#,
                r#""adapters":[{{"name":"check","kind":"service","tags":[],"summary":"Checks","#,
                r#""description":"","releases":[{{"version":"1.0.0","released":"2026-12-10","#,
                r#""min_daemon":"0.1.0","protocol":[1],"yanked":false,"yank_reason":null,"#,
                r#""artifacts":{{"x86_64-unknown-linux-gnu":{{"url":"https://example.invalid/check-1.0.0.tar.gz","#,
                r#""size":1,"sha256":"{zero}","exe_sha256":"{one}"}}}}}}]}}]}}"#
            ),
            t = want,
            zero = "0".repeat(64),
            one = "1".repeat(64),
        );
        assert_eq!(text, expected);
    }
}

#[test]
fn pretty_index_json_and_signed_comment_are_pinned_byte_for_byte() {
    let mut idx = index(at(BASE, 0), at(BASE + 90 * 86_400, 0));
    idx.sequence = 5;
    idx.adapters.push(IndexAdapter {
        name: "check".into(),
        kind: Kind::Service,
        tags: vec!["dev".into()],
        summary: "Checks".into(),
        description: String::new(),
        releases: vec![release(day(2026, 12, 10))],
    });
    let mut body = serde_json::to_vec_pretty(&idx).unwrap();
    body.push(b'\n');
    let expected = format!(
        concat!(
            "{{\n",
            "  \"schema\": 1,\n",
            "  \"sequence\": 5,\n",
            "  \"generated\": \"2026-12-10T12:34:56Z\",\n",
            "  \"expires\": \"2027-03-10T12:34:56Z\",\n",
            "  \"revoked\": [],\n",
            "  \"adapters\": [\n",
            "    {{\n",
            "      \"name\": \"check\",\n",
            "      \"kind\": \"service\",\n",
            "      \"tags\": [\n",
            "        \"dev\"\n",
            "      ],\n",
            "      \"summary\": \"Checks\",\n",
            "      \"description\": \"\",\n",
            "      \"releases\": [\n",
            "        {{\n",
            "          \"version\": \"1.0.0\",\n",
            "          \"released\": \"2026-12-10\",\n",
            "          \"min_daemon\": \"0.1.0\",\n",
            "          \"protocol\": [\n",
            "            1\n",
            "          ],\n",
            "          \"yanked\": false,\n",
            "          \"yank_reason\": null,\n",
            "          \"artifacts\": {{\n",
            "            \"x86_64-unknown-linux-gnu\": {{\n",
            "              \"url\": \"https://example.invalid/check-1.0.0.tar.gz\",\n",
            "              \"size\": 1,\n",
            "              \"sha256\": \"{zero}\",\n",
            "              \"exe_sha256\": \"{one}\"\n",
            "            }}\n",
            "          }}\n",
            "        }}\n",
            "      ]\n",
            "    }}\n",
            "  ]\n",
            "}}\n",
        ),
        zero = "0".repeat(64),
        one = "1".repeat(64),
    );
    assert_eq!(String::from_utf8(body).unwrap(), expected);
    assert_eq!(
        trusted_comment_for(&idx),
        "index sequence=5 generated=2026-12-10T12:34:56Z"
    );
}

#[test]
fn release_dates_serialise_as_year_month_day() {
    for (date, want) in [
        (day(2026, 12, 10), "2026-12-10"),
        (day(2026, 1, 5), "2026-01-05"),
        (day(1, 1, 1), "0001-01-01"),
        (day(0, 1, 1), "0000-01-01"),
        (day(9999, 12, 31), "9999-12-31"),
    ] {
        assert_eq!(
            serde_json::to_value(release(date)).unwrap()["released"],
            want
        );
        assert_eq!(date.to_string(), want);
    }
}

fn fixture(generated: &str, expires: &str, released: &str) -> Vec<u8> {
    json!({
        "schema": 1, "sequence": 7, "generated": generated, "expires": expires,
        "adapters": [{
            "name": "check", "kind": "service", "summary": "Checks",
            "releases": [{
                "version": "1.0.0", "released": released, "min_daemon": "0.1.0", "protocol": [1],
                "artifacts": {"x86_64-unknown-linux-gnu": {
                    "url": "https://example.invalid/check-1.0.0.tar.gz", "size": 1,
                    "sha256": "0".repeat(64), "exe_sha256": "1".repeat(64)
                }}
            }]
        }]
    })
    .to_string()
    .into_bytes()
}

#[test]
fn a_fixture_index_parses_and_serialises_to_a_stable_text() {
    for (generated, expires, released, want_generated, want_expires, want_released) in [
        (
            "2026-11-20T10:00:00Z",
            "2027-01-20T10:00:00Z",
            "2026-11-20",
            (1_795_168_800, 0),
            "2027-01-20T10:00:00Z",
            "2026-11-20",
        ),
        (
            "2026-11-20T10:00:00.5Z",
            "2027-01-20T11:00:00.1234+01:00",
            "2026-1-5",
            (1_795_168_800, 500_000_000),
            "2027-01-20T10:00:00.123400Z",
            "2026-01-05",
        ),
        (
            "2026-11-20 10:00:00.000000001 UTC",
            "2027-01-20T03:00:00-0700",
            "2026-11-20",
            (1_795_168_800, 1),
            "2027-01-20T10:00:00Z",
            "2026-11-20",
        ),
    ] {
        let parsed = Index::parse(&fixture(generated, expires, released)).unwrap();
        assert_eq!(parts(parsed.generated), want_generated);
        let bytes = serde_json::to_vec(&parsed).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["expires"], want_expires);
        assert_eq!(
            value["adapters"][0]["releases"][0]["released"],
            want_released
        );
        let again = Index::parse(&bytes).unwrap();
        assert_eq!(again, parsed);
        assert_eq!(serde_json::to_vec(&again).unwrap(), bytes);
    }
}

#[test]
fn an_expired_index_names_its_expiry_in_utc() {
    for ((secs, nanos), want) in [
        ((BASE, 0), "the index expired at 2026-12-10 12:34:56 UTC"),
        (
            (BASE, 123_400_000),
            "the index expired at 2026-12-10 12:34:56.123400 UTC",
        ),
        (
            (BASE, 120_000_000),
            "the index expired at 2026-12-10 12:34:56.120 UTC",
        ),
        (
            (BASE, 123_456_789),
            "the index expired at 2026-12-10 12:34:56.123456789 UTC",
        ),
        ((0, 0), "the index expired at 1970-01-01 00:00:00 UTC"),
    ] {
        let expires = at(secs, nanos);
        let index = index(at(secs - 86_400, 0), expires);
        let err = index.check_fresh(expires, None).unwrap_err();
        assert_eq!(err.detail, want);
        index.check_fresh(at(secs - 1, 0), None).unwrap();
    }
}

fn log_line(ts: Time) -> LogLine {
    LogLine {
        stream: LogStream::Stdout,
        seq: 3,
        ts,
        level: LogLevel::Info,
        line: "ready".into(),
        untrusted: true,
    }
}

#[test]
fn log_line_times_serialise_with_z_and_the_shortest_si_fraction() {
    for ((secs, nanos), want) in SERIALISED {
        let text = serde_json::to_string(&log_line(at(*secs, *nanos))).unwrap();
        assert_eq!(
            text,
            format!(
                r#"{{"stream":"stdout","seq":3,"ts":"{want}","level":"info","line":"ready","untrusted":true}}"#
            )
        );
    }
}

#[test]
fn index_and_log_line_times_are_read_with_the_relaxed_rfc3339_profile() {
    check_timestamp_reader(Profile::Relaxed, |text| {
        let mut value = serde_json::to_value(index(at(0, 0), at(1, 0))).unwrap();
        value["generated"] = json!(text);
        serde_json::from_value::<Index>(value)
            .ok()
            .map(|index| parts(index.generated))
    });
    check_timestamp_reader(Profile::Relaxed, |text| {
        let mut value = serde_json::to_value(log_line(at(0, 0))).unwrap();
        value["ts"] = json!(text);
        serde_json::from_value::<LogLine>(value)
            .ok()
            .map(|line| parts(line.ts))
    });
}

#[test]
fn release_dates_are_read_with_the_relaxed_date_profile() {
    check_date_reader(DateProfile::Parse, |text| {
        let mut value = serde_json::to_value(release(day(2026, 12, 10))).unwrap();
        value["released"] = json!(text);
        serde_json::from_value::<Release>(value)
            .ok()
            .map(|release| ymd(release.released))
    });
}
