//! Interrupt lifecycle operations in the real daemon and check what the next daemon restores.

#[path = "common/chaos.rs"]
mod chaos;
mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chaos::{restart_on, wait_for, Marker, Trigger, SEEDS};
use common::daemon::{DaemonProc, Signal};
use common::Harness;
use nix::sys::stat::Mode;
use nix::unistd::mkfifo;
use oxidepm_core::{AppInfo, AppSpec, AppStatus, HealthCheck, Paths, Runtime};
use oxidepmd::supervisor::{start_ticks, PidRecord};
use serde_json::{json, Value};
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

fn selector(name: &str) -> Value {
    json!({"by": "name", "value": name})
}

fn lifecycle(verb: &str, name: &str) -> Value {
    json!({"type": verb, "selector": selector(name)})
}

fn expect_stopped(daemon: &DaemonProc, name: &str) {
    let app = status(daemon)
        .into_iter()
        .find(|app| app.spec.name == name)
        .expect("stopped app is still registered");
    assert_eq!(app.state.status, AppStatus::Stopped, "{app:?}");
    assert_eq!(app.state.pid, None, "{app:?}");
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

fn start(daemon: &DaemonProc, spec: AppSpec) {
    let reply = daemon.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(reply["type"], "started", "{reply}");
}

fn open_gate(gate: &Path) {
    // A regular file in place of the FIFO lets the next child pass the readiness gate.
    let open_gate = gate.with_extension("open");
    fs::write(&open_gate, "go\n").expect("write open gate");
    fs::rename(open_gate, gate).expect("open gate for the next child");
}

fn release_reader(gate: &Path) {
    let mut writer = wait_for(
        "the app to open its exit gate",
        POLL,
        || match fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(gate)
        {
            Ok(writer) => Some(writer),
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => None,
            Err(error) => panic!("open {}: {error}", gate.display()),
        },
    );
    writer.write_all(b"go\n").expect("release the old process");
}

/// The first launch acknowledges SIGTERM and remains alive. The next SIGTERM (from the
/// sweep) or a write to the optional exit gate lets it end.
fn trap_app(case: &Case, marker: &Marker, exit_gate: bool) -> AppSpec {
    let fifo = Mode::S_IRUSR | Mode::S_IWUSR;
    mkfifo(&case.dir().join("idle"), fifo).expect("create idle FIFO");
    if exit_gate {
        mkfifo(&case.dir().join("exit-gate"), fifo).expect("create exit gate");
    }
    let mut spec = case.shell(
        "app",
        format!(
            "if [ -f launched ]; then exec sleep {}; fi; \
             trap ': > term-seen; trap \"exit 0\" TERM; \
                 if [ -p exit-gate ]; then read -r go < exit-gate; exit 0; fi' TERM; \
             exec 3<>idle; : > launched; while :; do read -r ignored <&3; done",
            marker.duration()
        ),
    );
    spec.kill_timeout_ms = 12_000;
    spec
}

fn assert_swept_and_restored(daemon: &DaemonProc, marker: &Marker, old: &[(&str, u32, u64)]) {
    let mut recovered = Vec::new();
    for &(name, old_pid, old_ticks) in old {
        let pid = expect_running(daemon, name);
        assert_ne!(pid, old_pid, "{name} still has its old PID");
        assert_reaped(old_pid, old_ticks);
        recovered.push((name, pid));
    }
    marker.assert_pids(&recovered.iter().map(|&(_, pid)| pid).collect::<Vec<_>>());
    assert_pid_records(daemon, &recovered);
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
        start(&daemon, spec);
        let old_pid = trigger.at(&mut daemon, "child spawned and still unready", |daemon| {
            (case.dir().join("spawned").exists() && !case.dir().join("app.ready").exists())
                .then(|| pid_in(daemon, "app", AppStatus::Starting))
                .flatten()
        });
        let old_ticks = start_ticks(old_pid);
        assert!(!case.dir().join("app.ready").exists());
        marker.assert_pids(&[old_pid]);
        assert_pid_records(&daemon, &[("app", old_pid)]);

        open_gate(&gate);
        let mut recovered = restart_on(&case.home);
        assert_swept_and_restored(&recovered, &marker, &[("app", old_pid, old_ticks)]);
        shutdown(&mut recovered);
    }
}

#[test]
fn kill_during_start_with_pending_probe_sweeps_and_restores_one_instance() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let marker = Marker::new();
        let mut spec = case.shell("app", format!("exec sleep {}", marker.duration()));
        spec.health_check = Some(readiness(": > probe-ran; test -f probe-ready"));

        let mut daemon = restart_on(&case.home);
        start(&daemon, spec);
        let old_pid = trigger.at(&mut daemon, "first readiness probe to run", |daemon| {
            if case.dir().join("probe-ran").exists() {
                pid_in(daemon, "app", AppStatus::Starting)
            } else {
                None
            }
        });
        let old_ticks = start_ticks(old_pid);
        marker.assert_pids(&[old_pid]);

        fs::write(case.dir().join("probe-ready"), "").expect("allow the readiness probe to pass");
        let mut recovered = restart_on(&case.home);
        assert_swept_and_restored(&recovered, &marker, &[("app", old_pid, old_ticks)]);
        shutdown(&mut recovered);
    }
}

#[test]
fn kill_during_start_of_second_cluster_instance_sweeps_and_restores_both_once() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let gate = case.dir().join("second-ready-gate");
        mkfifo(&gate, Mode::S_IRUSR | Mode::S_IWUSR).expect("create second instance gate");
        let marker = Marker::new();
        let mut spec = case.shell(
            "cluster",
            format!(
                "if [ \"$OPM_INSTANCE_ID\" = 1 ]; then \
                     : > second-spawned; read -r go < second-ready-gate; \
                 fi; echo ready > \"$OPM_APP_NAME.ready\"; exec sleep {}",
                marker.duration()
            ),
        );
        spec.instances = 2;
        spec.health_check = Some(readiness("test -s \"$OPM_APP_NAME.ready\""));

        let mut daemon = restart_on(&case.home);
        start(&daemon, spec);
        let first_pid = expect_running(&daemon, "cluster-0");
        let second_pid = trigger.at(
            &mut daemon,
            "the second instance to spawn and wait for readiness",
            |daemon| {
                if case.dir().join("second-spawned").exists() {
                    pid_in(daemon, "cluster-1", AppStatus::Starting)
                } else {
                    None
                }
            },
        );
        assert!(!case.dir().join("cluster-1.ready").exists());
        marker.assert_pids(&[first_pid, second_pid]);
        assert_pid_records(
            &daemon,
            &[("cluster-0", first_pid), ("cluster-1", second_pid)],
        );
        let old = [
            ("cluster-0", first_pid, start_ticks(first_pid)),
            ("cluster-1", second_pid, start_ticks(second_pid)),
        ];

        open_gate(&gate);
        let mut recovered = restart_on(&case.home);
        assert_swept_and_restored(&recovered, &marker, &old);
        shutdown(&mut recovered);
    }
}

#[test]
fn kill_during_stop_sweeps_the_child_and_keeps_the_app_stopped() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let marker = Marker::new();
        let mut daemon = restart_on(&case.home);
        start(&daemon, trap_app(&case, &marker, false));
        wait_for("the app to install its TERM trap", POLL, || {
            case.dir().join("launched").exists().then_some(())
        });
        let old_pid = expect_running(&daemon, "app");
        let old_ticks = start_ticks(old_pid);
        daemon.send_and_hang_up(lifecycle("stop", "app"));

        trigger.at(&mut daemon, "the app to acknowledge SIGTERM", |_| {
            case.dir().join("term-seen").exists().then_some(())
        });
        marker.assert_pids(&[old_pid]);
        assert_pid_records(&daemon, &[("app", old_pid)]);

        let mut recovered = restart_on(&case.home);
        expect_stopped(&recovered, "app");
        assert_reaped(old_pid, old_ticks);
        marker.assert_pids(&[]);
        assert_pid_records(&recovered, &[]);
        shutdown(&mut recovered);
    }
}

#[test]
fn kill_during_restart_between_children_restores_one_instance() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let marker = Marker::new();
        let mut daemon = restart_on(&case.home);
        start(&daemon, trap_app(&case, &marker, true));
        wait_for("the app to install its TERM trap", POLL, || {
            case.dir().join("launched").exists().then_some(())
        });
        let old_pid = expect_running(&daemon, "app");
        let old_ticks = start_ticks(old_pid);
        assert!(old_ticks > 0);
        daemon.send_and_hang_up(lifecycle("restart", "app"));
        wait_for("restart to send TERM to the old child", POLL, || {
            case.dir().join("term-seen").exists().then_some(())
        });
        let reply = daemon.rpc(json!({
            "type": "set_hold", "app": selector("app"), "reason": "Wait between launches"
        }));
        assert_eq!(reply["type"], "ok", "{reply}");
        release_reader(&case.dir().join("exit-gate"));

        trigger.at(
            &mut daemon,
            "the old child to exit and the next launch to wait",
            |daemon| {
                let waiting = status(daemon).iter().any(|app| {
                    app.spec.name == "app"
                        && app.state.status == AppStatus::Waiting
                        && app.state.pid.is_none()
                });
                (waiting && start_ticks(old_pid) != old_ticks && marker.processes().is_empty())
                    .then_some(())
            },
        );
        assert_pid_records(&daemon, &[]);

        let mut recovered = restart_on(&case.home);
        let reply = recovered.rpc(json!({"type": "clear_hold", "app": selector("app")}));
        assert_eq!(reply["type"], "ok", "{reply}");
        assert_swept_and_restored(&recovered, &marker, &[("app", old_pid, old_ticks)]);
        shutdown(&mut recovered);
    }
}

#[test]
fn kill_during_restart_sweeps_the_replacement_and_restores_one_instance() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let marker = Marker::new();
        let gate = case.dir().join("restart-gate");
        mkfifo(&gate, Mode::S_IRUSR | Mode::S_IWUSR).expect("create restart gate");
        let mut spec = case.shell(
            "app",
            format!(
                "if [ -f launched ]; then \
                     : > replacement-spawned; read -r go < restart-gate; \
                 else : > launched; fi; echo ready > app.ready; exec sleep {}",
                marker.duration()
            ),
        );
        spec.health_check = Some(readiness("test -s app.ready"));
        let mut daemon = restart_on(&case.home);
        start(&daemon, spec);
        let original = expect_running(&daemon, "app");
        let original_ticks = start_ticks(original);
        fs::remove_file(case.dir().join("app.ready")).expect("reset readiness before restart");
        daemon.send_and_hang_up(lifecycle("restart", "app"));

        let replacement = trigger.at(&mut daemon, "the replacement to spawn", |daemon| {
            if case.dir().join("replacement-spawned").exists() {
                pid_in(daemon, "app", AppStatus::Starting)
            } else {
                None
            }
        });
        assert_ne!(replacement, original);
        assert_reaped(original, original_ticks);
        let replacement_ticks = start_ticks(replacement);
        marker.assert_pids(&[replacement]);
        assert_pid_records(&daemon, &[("app", replacement)]);

        open_gate(&gate);
        let mut recovered = restart_on(&case.home);
        assert_swept_and_restored(
            &recovered,
            &marker,
            &[("app", replacement, replacement_ticks)],
        );
        shutdown(&mut recovered);
    }
}

#[test]
fn stopped_app_stays_stopped_after_a_kill_even_when_listed_in_the_saved_file() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let marker = Marker::new();
        let spec = case.shell("app", format!("exec sleep {}", marker.duration()));
        let mut daemon = restart_on(&case.home);
        start(&daemon, spec);
        let old_pid = expect_running(&daemon, "app");
        let old_ticks = start_ticks(old_pid);
        let saved = daemon.rpc(json!({"type": "save"}));
        assert_eq!(saved["type"], "saved", "{saved}");
        let stopped = daemon.rpc(lifecycle("stop", "app"));
        assert_eq!(stopped["type"], "stopped", "{stopped}");
        trigger.at(&mut daemon, "the app to be stopped and reaped", |daemon| {
            expect_stopped(daemon, "app");
            (start_ticks(old_pid) != old_ticks).then_some(())
        });

        let mut recovered = restart_on(&case.home);
        expect_stopped(&recovered, "app");
        marker.assert_pids(&[]);
        assert_pid_records(&recovered, &[]);
        shutdown(&mut recovered);
    }
}

#[test]
fn pids_json_has_no_dead_entries_after_recovery() {
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let case = Case::new();
        let gate = case.dir().join("exit-gate");
        mkfifo(&gate, Mode::S_IRUSR | Mode::S_IWUSR).expect("create exit gate");
        let marker = Marker::new();
        let spec = case.shell(
            "app",
            format!(
                "if [ -f launched ]; then exec sleep {}; fi; \
                 : > launched; read -r go < exit-gate",
                marker.duration()
            ),
        );
        let mut daemon = restart_on(&case.home);
        start(&daemon, spec);
        let old_pid = trigger.at(&mut daemon, "the first launch to be recorded", |daemon| {
            if case.dir().join("launched").exists() {
                pid_in(daemon, "app", AppStatus::Running)
            } else {
                None
            }
        });
        let old_ticks = start_ticks(old_pid);
        assert_pid_records(&daemon, &[("app", old_pid)]);
        release_reader(&gate);
        assert_reaped(old_pid, old_ticks);
        assert!(pids(&case.home).iter().any(|record| record.pid == old_pid));

        let mut recovered = restart_on(&case.home);
        assert_swept_and_restored(&recovered, &marker, &[("app", old_pid, old_ticks)]);
        shutdown(&mut recovered);
    }
}
