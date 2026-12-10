//! The exact text of every time in socket answers (also the `--json` output), and the texts they
//! are read from.

use chrono::{DateTime, Utc};
use oxidepm_core::approval::{Approval, ApprovalState};
use oxidepm_core::{AppInfo, AppSpec, AppStatus, Desired, ProcessTreeStats, RunState, Runtime};
use oxidepm_ipc::protocol::{AppStatusSnapshot, DaemonPhase, StatusHealth};
use oxidepm_ipc::Response;
use serde_json::{json, Value};

#[allow(dead_code)]
mod cases {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../oxidepm-core/tests/fixtures/timestamp_cases.rs"
    ));
}

use cases::{check_timestamp_reader, Profile};

type Time = DateTime<Utc>;

fn at(secs: i64, nanos: u32) -> Time {
    DateTime::from_timestamp(secs, nanos).unwrap()
}

fn parts(time: Time) -> (i64, u32) {
    (time.timestamp(), time.timestamp_subsec_nanos())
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

fn hello(started_at: Time) -> Response {
    Response::Hello {
        protocol_min: 1,
        protocol_max: 1,
        daemon_version: "0.6.0".into(),
        pid: 42,
        started_at,
        phase: DaemonPhase::Ready,
        features: Vec::new(),
    }
}

fn snapshot(hold_until: Option<Time>, last_check_at: Option<Time>) -> Response {
    Response::StatusSnapshot {
        apps: vec![AppStatusSnapshot {
            id: 1,
            name: "web".into(),
            state: AppStatus::Running,
            desired: Desired::Running,
            pid: Some(7),
            tree: ProcessTreeStats::default(),
            open_fds: None,
            seconds_since_output: None,
            restarts: 0,
            hold_reason: hold_until.map(|_| "Maintenance".into()),
            hold_until,
            wait_reason: None,
            health: StatusHealth {
                healthy: true,
                last_check_at,
                failures: 0,
            },
            last_exit: None,
        }],
    }
}

fn app_info(time: Time) -> AppInfo {
    let mut spec = AppSpec::new("web".into(), Runtime::CMD, "sleep".into(), "/srv".into());
    spec.created_at = time;
    let mut state = RunState::new(1);
    state.started_at = Some(time);
    state.last_health_check = Some(time);
    state.backoff_until = Some(time);
    AppInfo::new(spec, state)
}

fn approval(time: Time) -> Approval {
    Approval {
        id: format!("apr_{:032x}", 1),
        requester: "ai:publisher".into(),
        requester_via: "agent".into(),
        kind: "repo.publish".into(),
        subject: "release-notes".into(),
        subject_sha256: None,
        purpose: "Publish".into(),
        state: ApprovalState::Consumed,
        created_at: time,
        expires_at: time,
        decider: Some("human:operator".into()),
        decided_at: Some(time),
        decision_note: None,
        consumed_at: Some(time),
        handler: None,
        payload: None,
    }
}

fn value(response: &Response) -> Value {
    serde_json::to_value(response).unwrap()
}

#[test]
fn every_time_in_an_answer_is_written_with_z_and_the_shortest_si_fraction() {
    for ((secs, nanos), want) in SERIALISED {
        let time = at(*secs, *nanos);
        let text = serde_json::to_string(&hello(time)).unwrap();
        assert_eq!(
            text,
            format!(
                r#"{{"type":"hello","protocol_min":1,"protocol_max":1,"daemon_version":"0.6.0","pid":42,"started_at":"{want}","phase":{{"state":"ready"}},"features":[]}}"#
            )
        );

        let status = value(&snapshot(Some(time), Some(time)));
        assert_eq!(status["apps"][0]["hold_until"], *want);
        assert_eq!(status["apps"][0]["health"]["last_check_at"], *want);

        let shown = value(&Response::Show {
            app: app_info(time),
        });
        assert_eq!(shown["app"]["spec"]["created_at"], *want);
        for field in ["started_at", "last_health_check", "backoff_until"] {
            assert_eq!(shown["app"]["state"][field], *want, "{field}");
        }

        let approvals = value(&Response::Approvals {
            approvals: vec![approval(time)],
            next_offset: None,
        });
        for field in ["created_at", "expires_at", "decided_at", "consumed_at"] {
            assert_eq!(approvals["approvals"][0][field], *want, "{field}");
        }
    }
}

#[test]
fn absent_times_are_written_as_null() {
    let status = value(&snapshot(None, None));
    assert_eq!(status["apps"][0]["hold_until"], Value::Null);
    assert_eq!(status["apps"][0]["health"]["last_check_at"], Value::Null);
    let shown = value(&Response::Show {
        app: AppInfo::new(
            AppSpec::new("web".into(), Runtime::CMD, "sleep".into(), "/srv".into()),
            RunState::new(1),
        ),
    });
    assert_eq!(shown["app"]["state"]["started_at"], Value::Null);
    let mut pending = approval(at(BASE, 0));
    pending.decided_at = None;
    pending.consumed_at = None;
    let row = serde_json::to_value(&pending).unwrap();
    assert_eq!(row["decided_at"], Value::Null);
    assert_eq!(row["consumed_at"], Value::Null);
}

/// A reader that puts the text at `pointer` in `template` and reads the answer back.
fn read(
    template: Value,
    pointer: &'static str,
    pick: fn(&Response) -> Time,
) -> impl Fn(&str) -> Option<(i64, u32)> {
    move |text: &str| {
        let mut value = template.clone();
        *value.pointer_mut(pointer).unwrap() = json!(text);
        serde_json::from_value::<Response>(value)
            .ok()
            .map(|response| parts(pick(&response)))
    }
}

#[test]
fn answer_times_are_read_with_the_relaxed_rfc3339_profile() {
    check_timestamp_reader(
        Profile::Relaxed,
        read(value(&hello(at(0, 0))), "/started_at", |r| match r {
            Response::Hello { started_at, .. } => *started_at,
            _ => unreachable!(),
        }),
    );
    check_timestamp_reader(
        Profile::Relaxed,
        read(
            value(&snapshot(Some(at(0, 0)), None)),
            "/apps/0/hold_until",
            |r| match r {
                Response::StatusSnapshot { apps } => apps[0].hold_until.unwrap(),
                _ => unreachable!(),
            },
        ),
    );
    check_timestamp_reader(
        Profile::Relaxed,
        read(
            value(&Response::Approval {
                approval: approval(at(0, 0)),
            }),
            "/approval/created_at",
            |r| match r {
                Response::Approval { approval } => approval.created_at,
                _ => unreachable!(),
            },
        ),
    );
    check_timestamp_reader(
        Profile::Relaxed,
        read(
            value(&Response::Show {
                app: app_info(at(0, 0)),
            }),
            "/app/spec/created_at",
            |r| match r {
                Response::Show { app } => app.spec.created_at,
                _ => unreachable!(),
            },
        ),
    );
}
