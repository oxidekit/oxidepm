//! Simulate a reboot by killing the daemon and its live app processes.

use std::collections::BTreeSet;
use std::fs;

use nix::sys::signal::kill;
use nix::unistd::Pid;
use oxidepm_core::AppStatus;
use oxidepm_time::{SignedDuration, Timestamp};
use oxidepmd::supervisor::start_ticks;

use super::*;
use crate::chaos::{kill9, restart_on, wait_for, Marker};
use crate::common::Harness;

fn snapshot(daemon: &DaemonProc, name: &str) -> Value {
    let response = daemon.rpc(json!({"type": "status_snapshot"}));
    response["apps"]
        .as_array()
        .expect("snapshot apps")
        .iter()
        .find(|app| app["name"] == name)
        .unwrap_or_else(|| panic!("missing {name}: {response}"))
        .clone()
}

fn park_on_hold(daemon: &DaemonProc, spec: &AppSpec, expires: Timestamp) {
    let held = daemon.rpc(json!({
        "type": "set_hold", "app": selector(&spec.name),
        "reason": "Maintenance", "expires": expires,
    }));
    assert_eq!(held["type"], "ok", "{held}");
    let reply = start(daemon, spec);
    assert_eq!(reply["status"], "waiting", "{reply}");
    assert_waiting_on_hold(daemon, &spec.name, expires);
}

fn assert_waiting_on_hold(daemon: &DaemonProc, name: &str, expires: Timestamp) {
    let row = snapshot(daemon, name);
    assert_eq!(row["state"], "waiting", "{row}");
    assert_eq!(row["desired"], "running", "{row}");
    assert_eq!(row["hold_reason"], "Maintenance", "{row}");
    assert!(row["pid"].is_null(), "{row}");
    let until = serde_json::from_value::<Timestamp>(row["hold_until"].clone()).unwrap();
    assert_eq!(until, expires);
}

fn assert_saved_apps(daemon: &DaemonProc, expected: &[&str]) {
    let reply = daemon.rpc(json!({"type": "save"}));
    assert_eq!(reply["type"], "saved", "{reply}");
    let document: Value =
        serde_json::from_slice(&fs::read(daemon.home().join("saved.json")).unwrap()).unwrap();
    let names: BTreeSet<_> = document["apps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|app| app["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, expected.iter().copied().collect(), "{document}");
}

fn power_off(daemon: &mut DaemonProc, marker: &Marker, children: &[u32]) {
    marker.assert_pids(children);
    let identities: Vec<_> = children
        .iter()
        .map(|&pid| (pid, start_ticks(pid)))
        .collect();
    kill9(daemon);
    for (pid, ticks) in identities {
        assert_ne!(ticks, 0, "missing start time for test child {pid}");
        assert_eq!(start_ticks(pid), ticks, "test child {pid} changed identity");
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
        wait_for(&format!("test child {pid} to exit"), POLL, || {
            (!Harness::pid_alive(pid)).then_some(())
        });
    }
    marker.assert_pids(&[]);
}

fn wait_for_downtime_expiry(expires: Timestamp) {
    assert!(
        Timestamp::now() < expires,
        "hold expired before the simulated downtime"
    );
    wait_for("the hold to expire with the daemon down", POLL, || {
        (Timestamp::now() >= expires).then_some(())
    });
}

fn running_pids(daemon: &DaemonProc, names: &[&str]) -> Vec<u32> {
    names
        .iter()
        .map(|name| {
            let row = snapshot(daemon, name);
            assert_eq!(row["state"], "running", "{row}");
            assert_eq!(row["desired"], "running", "{row}");
            let pid = serde_json::from_value::<u32>(row["pid"].clone()).unwrap();
            assert!(Harness::pid_alive(pid), "{row}");
            pid
        })
        .collect()
}

fn assert_no_more_apps_to_resurrect(daemon: &DaemonProc) {
    let reply = daemon.rpc(json!({"type": "resurrect"}));
    assert_eq!(reply["type"], "resurrected", "{reply}");
    assert_eq!(reply["started"], 0, "{reply}");
    assert_eq!(reply["imported"], 0, "{reply}");
    assert_eq!(reply["failed"], json!([]), "{reply}");
}

#[test]
fn reboot_brings_back_only_desired_running_apps_with_holds_and_counts() {
    let case = Case::new();
    let mut daemon = restart_on(&case.home);
    let marker = Marker::new();
    let sleeper = |name| case.shell(name, format!("exec sleep {}", marker.duration()));

    start(&daemon, &sleeper("worker"));
    let mut cluster = sleeper("cluster");
    cluster.instances = 2;
    start(&daemon, &cluster);
    for name in ["stopped", "held", "expires"] {
        start(&daemon, &sleeper(name));
        stop(&daemon, name);
    }
    let mut crash = case.shell(
        "crash",
        format!("test -f steady || exit 1; exec sleep {}", marker.duration()),
    );
    crash.restart_policy.max_restarts = 1;
    crash.restart_policy.restart_delay_ms = 100;
    start(&daemon, &crash);
    wait_for("the crash restart budget to be spent", POLL, || {
        status(&daemon).into_iter().find(|app| {
            app.spec.name == "crash"
                && app.state.status == AppStatus::Errored
                && app.state.restarts == 1
                && app.state.last_exit_code == Some(1)
        })
    });
    assert_eq!(snapshot(&daemon, "crash")["desired"], "running");

    let future = Timestamp::now() + SignedDuration::from_hours(1);
    park_on_hold(&daemon, &sleeper("held"), future);
    let expires = Timestamp::now() + SignedDuration::from_secs(3);
    park_on_hold(&daemon, &sleeper("expires"), expires);
    assert_saved_apps(&daemon, &["cluster", "crash", "expires", "held", "worker"]);
    let old_pids = running_pids(&daemon, &["worker", "cluster-0", "cluster-1"]);
    power_off(&mut daemon, &marker, &old_pids);
    wait_for_downtime_expiry(expires);
    fs::write(case.dir().join("steady"), []).unwrap();

    let mut rebooted = restart_on(&case.home);
    let expected = ["worker", "cluster-0", "cluster-1", "crash", "expires"];
    let new_pids = running_pids(&rebooted, &expected);
    assert!(new_pids.iter().all(|pid| !old_pids.contains(pid)));
    wait_for("the restored children to exec", POLL, || {
        (marker.processes().len() == expected.len()).then_some(())
    });
    marker.assert_pids(&new_pids);
    let apps = status(&rebooted);
    assert_eq!(apps.len(), 8, "{apps:?}");
    let group = apps.iter().find(|app| app.spec.name == "cluster").unwrap();
    assert_eq!(group.spec.instances, 2);
    assert_eq!(group.state.status, AppStatus::Running);
    let stopped = snapshot(&rebooted, "stopped");
    assert_eq!(stopped["desired"], "stopped", "{stopped}");
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    assert!(stopped["pid"].is_null(), "{stopped}");
    assert_waiting_on_hold(&rebooted, "held", future);
    let expired = snapshot(&rebooted, "expires");
    assert!(
        expired["hold_reason"].is_null() && expired["hold_until"].is_null(),
        "{expired}"
    );
    let crash = &apps
        .iter()
        .find(|app| app.spec.name == "crash")
        .unwrap()
        .state;
    assert_eq!(
        crash.restarts, 0,
        "the crash counter resets on boot: {crash:?}"
    );
    assert_eq!(crash.last_exit_code, None, "{crash:?}");
    assert_no_more_apps_to_resurrect(&rebooted);
    assert_eq!(running_pids(&rebooted, &expected), new_pids);
    marker.assert_pids(&new_pids);
    shutdown(&mut rebooted);
    marker.assert_pids(&[]);
}

#[test]
fn expired_hold_does_not_survive_downtime() {
    let case = Case::new();
    let mut daemon = restart_on(&case.home);
    let marker = Marker::new();
    let spec = case.shell("worker", format!("exec sleep {}", marker.duration()));
    start(&daemon, &spec);
    stop(&daemon, "worker");
    let expires = Timestamp::now() + SignedDuration::from_secs(3);
    park_on_hold(&daemon, &spec, expires);
    power_off(&mut daemon, &marker, &[]);
    wait_for_downtime_expiry(expires);

    let mut rebooted = restart_on(&case.home);
    let row = snapshot(&rebooted, "worker");
    assert_eq!(row["state"], "running", "{row}");
    assert!(
        row["hold_reason"].is_null() && row["hold_until"].is_null(),
        "{row}"
    );
    shutdown(&mut rebooted);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let db = oxidepm_db::Database::new(&case.home.join("state.db"))
                .await
                .unwrap();
            assert!(db.holds().list().await.unwrap().is_empty());
            db.close().await;
        });
}
