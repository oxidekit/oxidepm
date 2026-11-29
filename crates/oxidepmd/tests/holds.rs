//! Admission holds over the daemon socket.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::daemon::DaemonProc;
use oxidepm_core::{AppSpec, Runtime};
use serde_json::{json, Value};
use tempfile::TempDir;

fn name(app: &str) -> Value {
    json!({"by":"name","value":app})
}

fn spec(dir: &Path, app: &str) -> AppSpec {
    let mut spec = AppSpec::new(app.into(), Runtime::CMD, "sh".into(), dir.into());
    spec.args = vec![
        "-c".into(),
        format!("echo spawn >> {app}.spawns; exec sleep 300"),
    ];
    spec
}

fn start(daemon: &DaemonProc, spec: &AppSpec) -> Value {
    daemon.rpc(json!({"type":"start","spec":spec}))
}

fn hold(daemon: &DaemonProc, app: &str, expires: Option<String>) -> Value {
    daemon.rpc(json!({"type":"set_hold","app":name(app),"reason":"Maintenance","expires":expires}))
}

fn release(daemon: &DaemonProc, app: &str) -> Value {
    daemon.rpc(json!({"type":"clear_hold","app":name(app)}))
}

fn command(daemon: &DaemonProc, op: &str, app: &str) -> Value {
    daemon.rpc(json!({"type":op,"selector":name(app)}))
}

fn snapshot(daemon: &DaemonProc, app: &str) -> Value {
    let status = daemon.rpc(json!({"type":"status_snapshot"}));
    status["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == app)
        .unwrap_or_else(|| panic!("missing {app}: {status}"))
        .clone()
}

fn wait_for(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + common::WAIT_CAP;
    while !predicate() {
        assert!(Instant::now() < deadline, "condition was not met");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawns(dir: &Path, app: &str) -> usize {
    std::fs::read_to_string(dir.join(format!("{app}.spawns"))).map_or(0, |s| s.lines().count())
}

#[test]
fn held_start_reports_wait_and_launches_once_on_release() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let app = spec(tmp.path(), "worker");
    assert_eq!(start(&daemon, &app)["type"], "started");
    wait_for(|| spawns(tmp.path(), "worker") == 1);
    assert_eq!(command(&daemon, "stop", "worker")["type"], "stopped");
    let expires = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let set = hold(&daemon, "worker", Some(expires.clone()));
    assert_eq!(set["type"], "ok", "{set}");
    let mut delayed = app;
    delayed.startup_delay_ms = Some(300);
    let started = start(&daemon, &delayed);
    assert_eq!(started["status"], "waiting", "{started}");
    let row = snapshot(&daemon, "worker");
    assert_eq!(row["desired"], "running");
    assert_eq!(row["hold_reason"], "Maintenance");
    assert_eq!(
        row["hold_until"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap(),
        expires.parse::<chrono::DateTime<chrono::Utc>>().unwrap()
    );
    assert!(row["pid"].is_null());
    assert_eq!(spawns(tmp.path(), "worker"), 1);
    assert_eq!(release(&daemon, "worker")["type"], "ok");
    assert_eq!(release(&daemon, "worker")["type"], "ok");
    wait_for(|| spawns(tmp.path(), "worker") == 2);
    let row = snapshot(&daemon, "worker");
    assert!(row["hold_reason"].is_null() && row["hold_until"].is_null());
    assert_eq!(row["restarts"], 0);
}

#[test]
fn hold_keeps_a_live_child_and_refuses_restart_and_reload() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    assert_eq!(
        start(&daemon, &spec(tmp.path(), "worker"))["type"],
        "started"
    );
    let pid = snapshot(&daemon, "worker")["pid"].clone();
    assert_eq!(hold(&daemon, "worker", None)["type"], "ok");
    for op in ["restart", "reload"] {
        let reply = command(&daemon, op, "worker");
        assert!(reply.to_string().contains("E_BUSY"), "{reply}");
        let row = snapshot(&daemon, "worker");
        assert_eq!(row["pid"], pid);
        assert_eq!(row["state"], "running");
    }
    assert_eq!(release(&daemon, "worker")["type"], "ok");
    assert_eq!(snapshot(&daemon, "worker")["pid"], pid);
    assert_eq!(command(&daemon, "restart", "worker")["type"], "restarted");
    assert_ne!(snapshot(&daemon, "worker")["pid"], pid);
}

#[test]
fn stop_cancels_parked_launch_and_delete_drops_hold() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let app = spec(tmp.path(), "worker");
    assert_eq!(start(&daemon, &app)["type"], "started");
    wait_for(|| spawns(tmp.path(), "worker") == 1);
    let old = snapshot(&daemon, "worker")["id"].clone();
    command(&daemon, "stop", "worker");
    assert_eq!(hold(&daemon, "worker", None)["type"], "ok");
    assert_eq!(start(&daemon, &app)["status"], "waiting");
    command(&daemon, "stop", "worker");
    assert_eq!(snapshot(&daemon, "worker")["desired"], "stopped");
    assert_eq!(release(&daemon, "worker")["type"], "ok");
    assert_eq!(snapshot(&daemon, "worker")["state"], "stopped");
    assert_eq!(spawns(tmp.path(), "worker"), 1);
    assert_eq!(hold(&daemon, "worker", None)["type"], "ok");
    assert_eq!(command(&daemon, "delete", "worker")["type"], "deleted");
    assert_eq!(start(&daemon, &app)["status"], "running");
    let row = snapshot(&daemon, "worker");
    assert_ne!(row["id"], old);
    assert!(row["hold_reason"].is_null());
    wait_for(|| spawns(tmp.path(), "worker") == 2);
}

#[test]
fn hold_request_validates_target_reason_and_expiry() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    assert_eq!(
        start(&daemon, &spec(tmp.path(), "worker"))["type"],
        "started"
    );
    let mut cluster = spec(tmp.path(), "group");
    cluster.instances = 2;
    assert_eq!(start(&daemon, &cluster)["type"], "started");
    for (app, want) in [
        (name("missing"), "E_APP_NOT_FOUND"),
        (json!({"by":"all"}), "E_INVALID_SELECTOR"),
        (name("group-0"), "E_INVALID_SELECTOR"),
    ] {
        let reply = daemon.rpc(json!({"type":"set_hold","app":app,"reason":"Maintenance"}));
        assert_eq!(reply["code"], want, "{reply}");
    }
    for reason in [
        " ".to_string(),
        "a".repeat(257),
        "a\nb".into(),
        "a\u{2028}b".into(),
    ] {
        let reply = daemon.rpc(json!({"type":"set_hold","app":name("worker"),"reason":reason}));
        assert_eq!(reply["code"], "E_BAD_REQUEST", "{reply}");
    }
    for expires in [
        "yesterday".to_string(),
        "2000-01-01T00:00:00Z".into(),
        chrono::Utc::now().to_rfc3339(),
    ] {
        let reply = hold(&daemon, "worker", Some(expires));
        assert_eq!(reply["code"], "E_BAD_REQUEST", "{reply}");
    }
    assert_eq!(hold(&daemon, "worker", None)["type"], "ok");
    assert_eq!(snapshot(&daemon, "worker")["hold_reason"], "Maintenance");
    assert!(snapshot(&daemon, "worker")["hold_until"].is_null());
}
