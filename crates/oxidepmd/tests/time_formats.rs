//! The exact text of the times the daemon writes to its audit log, its event frames and its
//! answers, and the texts it reads times from.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use common::daemon::DaemonProc;
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_db::{AppHold, NewHold};
use oxidepmd::adapters::events::{adapter_params, AdapterEvent};
use oxidepmd::audit::{format_ts, now_ts, HoldAudit};
use serde_json::{json, Value};
use tempfile::TempDir;

#[allow(dead_code)]
mod cases {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../oxidepm-core/tests/fixtures/timestamp_cases.rs"
    ));
}

type Time = DateTime<Utc>;

fn at(secs: i64, nanos: u32) -> Time {
    DateTime::from_timestamp(secs, nanos).unwrap()
}

/// 2026-12-10T12:34:56Z
const BASE: i64 = 1_796_906_096;

/// `YYYY-MM-DDTHH:MM:SS`, then `.` and `digits` digits when `digits` is not 0, then `Z`.
fn is_utc_text(text: &str, digits: usize) -> bool {
    let b = text.as_bytes();
    let num = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let len = if digits == 0 { 20 } else { 21 + digits };
    b.len() == len
        && num(0..4)
        && b[4] == b'-'
        && num(5..7)
        && b[7] == b'-'
        && num(8..10)
        && b[10] == b'T'
        && num(11..13)
        && b[13] == b':'
        && num(14..16)
        && b[16] == b':'
        && num(17..19)
        && (digits == 0 || (b[19] == b'.' && num(20..len - 1)))
        && b[len - 1] == b'Z'
}

#[test]
fn audit_lines_are_stamped_to_the_millisecond() {
    for _ in 0..50 {
        let ts = now_ts();
        assert!(is_utc_text(&ts, 3), "{ts}");
    }
    assert!(is_utc_text("2026-11-02T09:14:07.512Z", 3));
    assert!(is_utc_text("2026-11-02T09:14:07.000Z", 3));
    assert!(!is_utc_text("2026-11-02T09:14:07Z", 3));
    assert!(!is_utc_text("2026-11-02T09:14:07.512000Z", 3));
    for ((secs, nanos), want) in [
        ((BASE, 0), "2026-12-10T12:34:56.000Z"),
        ((BASE, 1_000), "2026-12-10T12:34:56.000Z"),
        ((BASE, 100_000), "2026-12-10T12:34:56.000Z"),
        ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
        ((BASE, 123_400_000), "2026-12-10T12:34:56.123Z"),
        ((BASE, 123_456_780), "2026-12-10T12:34:56.123Z"),
        ((BASE, 123_456_789), "2026-12-10T12:34:56.123Z"),
        ((BASE, 999_999_999), "2026-12-10T12:34:56.999Z"),
        ((0, 0), "1970-01-01T00:00:00.000Z"),
        ((4_102_444_799, 500_000_000), "2099-12-31T23:59:59.500Z"),
    ] {
        assert_eq!(format_ts(at(secs, nanos)), want);
    }
}

#[test]
fn the_audit_copy_of_a_stored_hold_names_its_expiry_with_a_plus_zero_offset() {
    let stored = |expires: Option<Time>| AppHold {
        app_id: 1,
        revision: "r1".into(),
        value: NewHold {
            reason: "Maintenance".into(),
            expires,
            setter: "human:cli".into(),
            set_at: at(BASE, 0),
            gate_crash_restarts: true,
        },
    };
    for ((secs, nanos), want) in [
        ((BASE, 0), "2026-12-10T12:34:56+00:00"),
        ((BASE, 1_000), "2026-12-10T12:34:56.000001+00:00"),
        ((BASE, 120_000_000), "2026-12-10T12:34:56.120+00:00"),
        ((BASE, 123_400_000), "2026-12-10T12:34:56.123400+00:00"),
        ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789+00:00"),
        (
            (4_102_444_799, 500_000_000),
            "2099-12-31T23:59:59.500+00:00",
        ),
    ] {
        let audit = HoldAudit::stored(&stored(Some(at(secs, nanos))), "set");
        assert_eq!(audit.expires.as_deref(), Some(want));
        assert_eq!(serde_json::to_value(&audit).unwrap()["expires"], want);
    }
    assert_eq!(HoldAudit::stored(&stored(None), "set").expires, None);
}

#[test]
fn adapter_events_are_stamped_with_three_fraction_digits() {
    for ((secs, nanos), want) in [
        ((BASE, 0), "2026-12-10T12:34:56.000Z"),
        ((BASE, 1_000), "2026-12-10T12:34:56.000Z"),
        ((BASE, 120_000_000), "2026-12-10T12:34:56.120Z"),
        ((BASE, 123_400_000), "2026-12-10T12:34:56.123Z"),
        ((BASE, 999_999_999), "2026-12-10T12:34:56.999Z"),
        ((0, 0), "1970-01-01T00:00:00.000Z"),
        ((4_102_444_799, 500_000_000), "2099-12-31T23:59:59.500Z"),
    ] {
        let event = AdapterEvent {
            seq: 1,
            at: at(secs, nanos),
            kind: "started".into(),
            adapter: "guard".into(),
            version: None,
            reason: None,
        };
        let params = adapter_params(&event, None);
        assert_eq!(params.at, want);
        assert_eq!(serde_json::to_value(&params).unwrap()["at"], want);
    }
}

fn name(app: &str) -> Value {
    json!({"by": "name", "value": app})
}

fn wait_for(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + common::WAIT_CAP;
    while !done() {
        assert!(Instant::now() < deadline, "condition was not met");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn worker(daemon: &DaemonProc, dir: &Path) {
    let mut spec = AppSpec::new("worker".into(), Runtime::CMD, "sleep".into(), dir.into());
    spec.args = vec!["300".into()];
    assert_eq!(
        daemon.rpc(json!({"type": "start", "spec": spec}))["type"],
        "started"
    );
    let stopped = daemon.rpc(json!({"type": "stop", "selector": name("worker")}));
    assert_eq!(stopped["type"], "stopped", "{stopped}");
}

fn audit_lines(daemon: &DaemonProc, op: &str) -> Vec<Value> {
    let reply = daemon.rpc(json!({"type": "audit.tail", "op": op, "limit": 500}));
    assert_eq!(reply["type"], "audit_lines", "{reply}");
    reply["lines"].as_array().unwrap().clone()
}

#[test]
fn a_hold_expiry_is_kept_to_the_nanosecond_and_written_in_each_place_as_before() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    worker(&daemon, tmp.path());
    let set = daemon.rpc(json!({
        "type": "set_hold", "app": name("worker"), "reason": "Maintenance",
        "expires": "2099-12-31T16:59:59.1234-07:00"
    }));
    assert_eq!(set["type"], "ok", "{set}");

    let status = daemon.rpc(json!({"type": "status_snapshot"}));
    let row = &status["apps"][0];
    assert_eq!(row["hold_until"], "2099-12-31T23:59:59.123400Z", "{row}");

    let mut found = 0;
    wait_for(|| {
        let lines = audit_lines(&daemon, "set_hold");
        found = lines
            .iter()
            .filter(|line| line["hold"]["expires"] == "2099-12-31T23:59:59.123400+00:00")
            .count();
        for line in &lines {
            let ts = line["ts"].as_str().unwrap();
            assert!(is_utc_text(ts, 3), "{ts}");
        }
        found >= 1
    });

    let refused = daemon.rpc(json!({
        "type": "set_hold", "app": name("worker"), "reason": "Maintenance",
        "expires": "2099-12-31T23:59:59+0000"
    }));
    assert_eq!(refused["code"], "E_BAD_REQUEST", "{refused}");
}

#[test]
fn the_audit_since_filter_accepts_the_strict_rfc3339_profile() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    cases::check_timestamp_acceptance(cases::Profile::Strict, |text| {
        let reply = daemon.rpc(json!({"type": "audit.tail", "since": text, "limit": 1}));
        match reply["type"].as_str() {
            Some("audit_lines") => true,
            Some("error") if reply["code"] == "E_INVALID_SPEC" => false,
            _ => panic!("{text:?}: {reply}"),
        }
    });
}
