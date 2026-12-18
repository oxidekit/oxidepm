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
    let expires = (oxidepm_time::Timestamp::now() + oxidepm_time::SignedDuration::from_hours(1))
        .rfc3339_plus00();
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
            .parse::<oxidepm_time::Timestamp>()
            .unwrap(),
        expires.parse::<oxidepm_time::Timestamp>().unwrap()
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
        oxidepm_time::Timestamp::now().rfc3339_plus00(),
    ] {
        let reply = hold(&daemon, "worker", Some(expires));
        assert_eq!(reply["code"], "E_BAD_REQUEST", "{reply}");
    }
    assert_eq!(hold(&daemon, "worker", None)["type"], "ok");
    assert_eq!(snapshot(&daemon, "worker")["hold_reason"], "Maintenance");
    assert!(snapshot(&daemon, "worker")["hold_until"].is_null());
}

#[test]
fn hold_and_dependency_wait_have_distinct_reasons() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let dependency = spec(tmp.path(), "database");
    let mut worker = spec(tmp.path(), "worker");
    worker.depends_on = vec!["database".into()];
    worker.depends_timeout_secs = 2;
    assert_eq!(start(&daemon, &dependency)["type"], "started");
    assert_eq!(start(&daemon, &worker)["type"], "started");
    command(&daemon, "stop", "worker");
    command(&daemon, "stop", "database");
    assert_eq!(hold(&daemon, "database", None)["type"], "ok");
    assert_eq!(start(&daemon, &dependency)["status"], "waiting");

    assert_eq!(start(&daemon, &worker)["status"], "waiting");
    assert!(snapshot(&daemon, "worker")["wait_reason"]
        .as_str()
        .unwrap()
        .contains("database"));
    assert_eq!(hold(&daemon, "worker", None)["type"], "ok");
    wait_for(|| {
        let row = snapshot(&daemon, "worker");
        row["hold_reason"] == "Maintenance" && row["wait_reason"].is_null()
    });
    let mut strict = spec(tmp.path(), "strict");
    strict.depends_on = worker.depends_on.clone();
    strict.depends_timeout_secs = 1;
    let mut open = spec(tmp.path(), "open");
    open.depends_on = worker.depends_on.clone();
    open.depends_timeout_secs = 1;
    open.depends_fail_open = true;
    assert_eq!(start(&daemon, &strict)["status"], "waiting");
    assert_eq!(start(&daemon, &open)["status"], "waiting");

    let before = spawns(tmp.path(), "worker");
    std::thread::sleep(Duration::from_millis(2100));
    assert_eq!(snapshot(&daemon, "strict")["state"], "errored");
    assert_eq!(snapshot(&daemon, "open")["state"], "running");
    assert_eq!(spawns(tmp.path(), "worker"), before);
    assert_eq!(release(&daemon, "worker")["type"], "ok");
    wait_for(|| {
        snapshot(&daemon, "worker")["wait_reason"]
            .as_str()
            .is_some_and(|s| s.contains("database"))
    });
    assert_eq!(release(&daemon, "database")["type"], "ok");
    wait_for(|| snapshot(&daemon, "worker")["state"] == "running");

    command(&daemon, "stop", "open");
    command(&daemon, "stop", "database");
    assert_eq!(hold(&daemon, "database", None)["type"], "ok");
    assert_eq!(start(&daemon, &dependency)["status"], "waiting");
    assert_eq!(hold(&daemon, "open", None)["type"], "ok");
    let before = spawns(tmp.path(), "open");
    assert_eq!(start(&daemon, &open)["status"], "waiting");
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(snapshot(&daemon, "open")["state"], "waiting");
    assert_eq!(spawns(tmp.path(), "open"), before);
}

#[test]
fn cluster_hold_applies_to_each_instance() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let mut app = spec(tmp.path(), "cluster");
    app.instances = 2;
    assert_eq!(start(&daemon, &app)["type"], "started");
    wait_for(|| spawns(tmp.path(), "cluster") == 2);
    command(&daemon, "stop", "cluster");
    assert_eq!(hold(&daemon, "cluster", None)["type"], "ok");
    let response = daemon.rpc(json!({"type":"start_batch","specs":[app]}));
    assert_eq!(response["type"], "started_batch", "{response}");
    assert!(response.to_string().contains("waiting"), "{response}");
    for app in ["cluster", "cluster-0", "cluster-1"] {
        let row = snapshot(&daemon, app);
        assert_eq!(row["state"], "waiting", "{row}");
        assert_eq!(row["hold_reason"], "Maintenance");
        assert!(row["pid"].is_null());
    }
    assert_eq!(snapshot(&daemon, "cluster")["desired"], "running");
    assert_eq!(
        command(&daemon, "restart", "cluster-0")["type"],
        "restarted"
    );
    let refused = hold(&daemon, "cluster-0", None);
    assert_eq!(refused["code"], "E_INVALID_SELECTOR");
    assert!(refused["message"].as_str().unwrap().contains("'cluster'"));
    assert_eq!(spawns(tmp.path(), "cluster"), 2);
    assert_eq!(release(&daemon, "cluster")["type"], "ok");
    wait_for(|| snapshot(&daemon, "cluster")["state"] == "running");
    wait_for(|| spawns(tmp.path(), "cluster") == 4);
}

#[test]
fn active_hold_survives_daemon_restart() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let mut daemon = DaemonProc::spawn(&home);
    let app = spec(tmp.path(), "worker");
    assert_eq!(start(&daemon, &app)["type"], "started");
    wait_for(|| spawns(tmp.path(), "worker") == 1);
    command(&daemon, "stop", "worker");
    let expires = (oxidepm_time::Timestamp::now() + oxidepm_time::SignedDuration::from_hours(1))
        .rfc3339_plus00();
    let set = daemon.rpc_on(
        &daemon.socket(),
        "hold-boot",
        Some("human:operator"),
        json!({
            "type":"set_hold","app":name("worker"),"reason":"Maintenance","expires":expires
        }),
    );
    assert_eq!(set["response"]["type"], "ok");
    assert_eq!(start(&daemon, &app)["status"], "waiting");
    assert!(!home.join("saved.json").exists());
    daemon.signal(common::daemon::Signal::SIGKILL);
    assert!(!daemon.wait_exit_for(common::WAIT_CAP).success());
    drop(daemon);
    assert!(!home.join("saved.json").exists());

    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();
    let row = snapshot(&daemon, "worker");
    assert_eq!(row["state"], "waiting", "{row}");
    assert_eq!(row["desired"], "running");
    assert_eq!(row["hold_reason"], "Maintenance");
    let actual = row["hold_until"]
        .as_str()
        .unwrap()
        .parse::<oxidepm_time::Timestamp>()
        .unwrap();
    assert_eq!(actual, expires.parse::<oxidepm_time::Timestamp>().unwrap());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = oxidepm_db::Database::new(&home.join("state.db"))
            .await
            .unwrap();
        let holds = db.holds().list().await.unwrap();
        assert_eq!(holds.len(), 1);
        assert_eq!(holds[0].value.setter, "human:operator");
        assert_eq!(holds[0].value.expires, Some(actual));
    });
    assert_eq!(spawns(tmp.path(), "worker"), 1);
    assert_eq!(release(&daemon, "worker")["type"], "ok");
    wait_for(|| spawns(tmp.path(), "worker") == 2);
}

#[test]
fn expired_holds_are_cleared_on_boot() {
    use oxidepm_core::Desired;
    use oxidepm_db::{Database, NewHold};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let db = Database::new(&home.join("state.db")).await.unwrap();
        let now = oxidepm_time::Timestamp::now();
        for (app, desired) in [("starts", Desired::Running), ("stays", Desired::Stopped)] {
            let id = db
                .apps()
                .insert_with(&spec(tmp.path(), app), None, desired)
                .await
                .unwrap();
            db.holds()
                .set(
                    id,
                    NewHold {
                        reason: "Maintenance".into(),
                        expires: Some(now - oxidepm_time::SignedDuration::from_mins(1)),
                        set_at: now - oxidepm_time::SignedDuration::from_hours(1),
                        setter: "human:operator".into(),
                        gate_crash_restarts: true,
                    },
                )
                .await
                .unwrap();
        }
        db.close().await;
    });

    let mut daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();
    assert_eq!(snapshot(&daemon, "starts")["state"], "running");
    assert_eq!(snapshot(&daemon, "stays")["state"], "stopped");
    for app in ["starts", "stays"] {
        assert!(snapshot(&daemon, app)["hold_reason"].is_null());
    }
    wait_for(|| spawns(tmp.path(), "starts") == 1);
    assert_eq!(spawns(tmp.path(), "stays"), 0);
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit_for(common::WAIT_CAP).success());
    let raw = std::fs::read_to_string(home.join("audit/audit.jsonl")).unwrap();
    let records: Vec<Value> = raw
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|record: &Value| record["op"] == "expire_hold")
        .collect();
    assert_eq!(records.len(), 2, "{raw}");
    for record in records {
        assert_eq!(record["actor"]["label"], "hold-expiry");
        assert_eq!(record["hold"]["setter"], "human:operator");
        assert_eq!(record["hold"]["outcome"], "expired");
    }
}
