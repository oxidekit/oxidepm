//! Interrupt lifecycle operations in the real daemon and check what the next daemon restores.

#[path = "common/chaos.rs"]
mod chaos;
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chaos::{restart_on, wait_for, Marker, Trigger, SEEDS};
use common::daemon::{DaemonProc, Signal};
use common::Harness;
use nix::sys::stat::Mode;
use nix::unistd::mkfifo;
use oxidepm_core::{AppInfo, AppSpec, AppStatus, HealthCheck, Paths, Runtime};
use oxidepmd::supervisor::{start_ticks, PidRecord};
use serde_json::json;
use tempfile::TempDir;

const POLL: Duration = Duration::from_millis(10);

struct Case {
    root: TempDir,
    home: PathBuf,
}

impl Case {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("private test directory");
        let home = root.path().join("home");
        Self { root, home }
    }

    fn dir(&self) -> &Path {
        self.root.path()
    }

    fn shell(&self, name: &str, script: String) -> AppSpec {
        AppSpec::new(
            name.into(),
            Runtime::CMD,
            "sh".into(),
            self.dir().to_owned(),
        )
        .with_args(vec!["-c".into(), script])
    }
}

fn status(daemon: &DaemonProc) -> Vec<AppInfo> {
    let reply = daemon.rpc_with_timeout(json!({"type": "status"}), Duration::from_secs(2));
    assert_eq!(reply["type"], "status", "{reply}");
    serde_json::from_value(reply["apps"].clone()).expect("parse status apps")
}

fn pid_in(daemon: &DaemonProc, name: &str, state: AppStatus) -> Option<u32> {
    status(daemon)
        .into_iter()
        .find(|app| app.spec.name == name && app.state.status == state)
        .and_then(|app| app.state.pid)
}

fn expect_running(daemon: &DaemonProc, name: &str) -> u32 {
    wait_for(&format!("{name} to be running"), POLL, || {
        pid_in(daemon, name, AppStatus::Running)
    })
}

fn pids(home: &Path) -> Vec<PidRecord> {
    let path = Paths::new(home.to_owned()).pids();
    let content = fs::read(path).expect("read pids.json");
    let file: serde_json::Value = serde_json::from_slice(&content).expect("parse pids.json");
    serde_json::from_value(file["apps"].clone()).expect("parse pid records")
}

fn assert_pid_records(daemon: &DaemonProc, expected: &[(&str, u32)]) {
    let records = pids(daemon.home());
    assert_eq!(records.len(), expected.len(), "{records:?}");
    for &(name, pid) in expected {
        assert!(
            records.iter().any(|record| {
                record.name == name
                    && record.pid == pid
                    && record.start_ticks > 0
                    && record.start_ticks == start_ticks(pid)
                    && Harness::pgid_of(pid) == u32::try_from(record.pgid).ok()
                    && Harness::pid_alive(pid)
            }),
            "missing live record for {name} ({pid}): {records:?}"
        );
    }
}

fn assert_reaped(pid: u32, ticks: u64) {
    assert!(ticks > 0, "could not identify PID {pid} before the sweep");
    wait_for(&format!("old PID {pid} to be reaped"), POLL, || {
        // A zombie still has its original start time in /proc.
        (start_ticks(pid) != ticks).then_some(())
    });
}

fn shutdown(daemon: &mut DaemonProc) {
    daemon.signal(Signal::SIGTERM);
    assert!(daemon.wait_exit().success(), "{}", daemon.stderr());
}

fn readiness(script: &str) -> HealthCheck {
    HealthCheck {
        start_period_secs: 0,
        interval_secs: 1,
        timeout_secs: 1,
        retries: 60,
        ..HealthCheck::script(script)
    }
}

#[test]
fn kill_during_start_sweeps_the_unready_child_and_restores_one_instance() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let gate = case.dir().join("ready-gate");
        mkfifo(&gate, Mode::S_IRUSR | Mode::S_IWUSR).expect("create readiness gate");
        let marker = Marker::new();
        let mut spec = case.shell(
            "app",
            format!(
                ": > spawned; read -r go < ready-gate; echo ready > app.ready; exec sleep {}",
                marker.duration()
            ),
        );
        spec.health_check = Some(readiness("test -s app.ready"));

        let mut daemon = restart_on(&case.home);
        let reply = daemon.rpc(json!({"type": "start", "spec": spec}));
        assert_eq!(reply["type"], "started", "{reply}");
        let old_pid = trigger.at(&mut daemon, "child spawned and still unready", |daemon| {
            (case.dir().join("spawned").exists() && !case.dir().join("app.ready").exists())
                .then(|| pid_in(daemon, "app", AppStatus::Starting))
                .flatten()
        });
        let old_ticks = start_ticks(old_pid);
        assert!(!case.dir().join("app.ready").exists());
        marker.assert_pids(&[old_pid]);
        assert_pid_records(&daemon, &[("app", old_pid)]);

        // A regular file in place of the FIFO lets the next child pass the readiness gate.
        let open_gate = case.dir().join("open-gate");
        fs::write(&open_gate, "go\n").expect("write open gate");
        fs::rename(open_gate, gate).expect("open gate for the next child");
        let mut recovered = restart_on(&case.home);
        let new_pid = expect_running(&recovered, "app");
        assert_ne!(new_pid, old_pid);
        assert_reaped(old_pid, old_ticks);
        marker.assert_pids(&[new_pid]);
        assert_pid_records(&recovered, &[("app", new_pid)]);
        shutdown(&mut recovered);
    }
}
