//! Interrupt lifecycle operations in the real daemon and check what the next daemon restores.

#[path = "common/chaos.rs"]
mod chaos;
mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use chaos::{kill9, restart_on, wait_for, DirectoryCreates, Marker, Trigger, SEEDS};
use common::daemon::{DaemonProc, Signal};
use common::Harness;
use nix::sys::stat::Mode;
use nix::unistd::mkfifo;
use oxidepm_core::{AppInfo, AppSpec, AppStatus, HealthCheck, Paths, Runtime};
use oxidepmd::supervisor::{check_saved_file, start_ticks, PidRecord};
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

struct SaveCase {
    case: Case,
    marker: Marker,
    names: BTreeSet<String>,
}

impl SaveCase {
    fn new() -> (Self, DaemonProc) {
        let case = Case::new();
        let marker = Marker::new();
        let daemon = restart_on(&case.home);
        let sleeper = |name: &str| case.shell(name, format!("exec sleep {}", marker.duration()));
        start(&daemon, sleeper("app-0"));
        let saved = daemon.rpc(json!({"type": "save"}));
        assert_eq!(saved["type"], "saved", "{saved}");

        let specs: Vec<_> = (1..20).map(|i| sleeper(&format!("app-{i}"))).collect();
        let reply = daemon.rpc(json!({"type": "start_batch", "specs": specs}));
        assert_eq!(reply["type"], "started_batch", "{reply}");
        assert!(
            reply["items"]
                .as_array()
                .expect("batch items")
                .iter()
                .all(|item| item["result"]["outcome"] == "ok"),
            "{reply}"
        );
        let names = (0..20).map(|i| format!("app-{i}")).collect();
        let save_case = Self {
            case,
            marker,
            names,
        };
        assert_running_set(&daemon, &save_case.marker, &save_case.names);
        (save_case, daemon)
    }

    fn saved(&self) -> PathBuf {
        Paths::new(self.case.home.clone()).saved()
    }

    fn saved_names(&self) -> BTreeSet<String> {
        let path = self.saved();
        check_saved_file(&path).expect("the daemon's loader can read the saved file");
        let document: Value = serde_json::from_slice(&fs::read(path).expect("read saved file"))
            .expect("parse saved file");
        let apps = document["apps"].as_array().expect("saved app list");
        let names: BTreeSet<_> = apps
            .iter()
            .map(|app| app["name"].as_str().expect("saved app name").to_owned())
            .collect();
        assert_eq!(names.len(), apps.len(), "duplicate names in saved file");
        assert!(
            names == BTreeSet::from(["app-0".into()]) || names == self.names,
            "incomplete saved app set: {names:?}"
        );
        names
    }

    fn verify_recovery(&self, old: &[PidRecord]) {
        let saved = self.saved_names();
        let backup = self.case.dir().join("backup");
        let backup_paths = Paths::new(backup.clone());
        backup_paths.ensure_home().expect("create backup home");
        fs::copy(self.saved(), backup_paths.saved()).expect("copy the saved file");

        let mut recovered = restart_on(&self.case.home);
        assert_running_set(&recovered, &self.marker, &self.names);
        for record in old {
            assert_reaped(record.pid, record.start_ticks);
        }
        assert_eq!(self.saved_names(), saved);
        shutdown(&mut recovered);

        // On the original home the registry can supply every app. With an empty database
        // only the saved file can provide the specs, so this boot checks the backup itself.
        let mut restored_backup = restart_on(&backup);
        assert_running_set(&restored_backup, &self.marker, &saved);
        shutdown(&mut restored_backup);
    }
}

fn assert_running_set(daemon: &DaemonProc, marker: &Marker, expected: &BTreeSet<String>) {
    let apps = status(daemon);
    let pids: Vec<_> = apps
        .iter()
        .map(|app| {
            assert_eq!(app.state.status, AppStatus::Running, "{app:?}");
            (
                app.spec.name.as_str(),
                app.state.pid.expect("running app pid"),
            )
        })
        .collect();
    let names: BTreeSet<_> = apps.iter().map(|app| app.spec.name.clone()).collect();
    assert_eq!(&names, expected);
    marker.assert_pids(&pids.iter().map(|&(_, pid)| pid).collect::<Vec<_>>());
    assert_pid_records(daemon, &pids);
}

#[test]
fn kill_during_save_never_leaves_a_torn_file() {
    for seed in SEEDS {
        for round in 0..6 {
            let trigger = Trigger::new(seed * 6 + round);
            let (save_case, mut daemon) = SaveCase::new();
            let old = pids(daemon.home());
            daemon.send_and_hang_up(json!({"type": "save"}));
            thread::sleep(trigger.delay(40));
            kill9(&mut daemon);
            save_case.verify_recovery(&old);
        }
    }
}

#[test]
fn save_temp_files_do_not_accumulate() {
    let (save_case, mut daemon) = SaveCase::new();
    let home = &save_case.case.home;
    // Keep the killed handles alive so their drop guards cannot sweep the recovering daemon's
    // children. This test leaves the same home in place for every save.
    let mut killed = Vec::new();
    let mut interrupted = Vec::new();
    for seed in SEEDS {
        let trigger = Trigger::new(seed);
        let mut creations = DirectoryCreates::watch(home);
        let prefix = format!(".saved.json.{}.", daemon.pid());
        thread::sleep(trigger.delay(4));
        daemon.send_and_hang_up(json!({"type": "save"}));
        let created = creations.wait_for(&prefix);
        kill9(&mut daemon);
        if let Ok(file) = fs::metadata(home.join(&created)) {
            interrupted.push((seed, created, file.len()));
        }
        killed.push(daemon);

        let saved = save_case.saved_names();
        daemon = restart_on(home);
        assert_running_set(&daemon, &save_case.marker, &save_case.names);
        assert_eq!(save_case.saved_names(), saved);
        let reply = daemon.rpc(json!({"type": "save"}));
        assert_eq!(reply["type"], "saved", "{reply}");
    }
    let mut remaining: Vec<_> = fs::read_dir(home)
        .expect("list daemon home")
        .map(|entry| entry.expect("read daemon home entry").file_name())
        .filter(|name| {
            let name = name.to_string_lossy();
            name.starts_with(".saved.json.") && name.ends_with(".tmp")
        })
        .collect();
    remaining.sort();
    shutdown(&mut daemon);
    assert!(
        remaining.is_empty(),
        "save temp files remained after daemon restart and a successful save: {remaining:?}; \
         captured after SIGKILL (seed, file, bytes): {interrupted:?}"
    );
}

#[test]
fn startup_cleans_only_daemon_write_temps() {
    let case = Case::new();
    fs::create_dir(&case.home).unwrap();
    let abandoned = [
        ".saved.json.123.0.tmp",
        ".pids.json.123.1.tmp",
        ".adapter-pids.json.123.2.tmp",
    ];
    let other_files = [
        ".saved.json.0.0.tmp",
        ".saved.json.0123.0.tmp",
        ".saved.json.123.01.tmp",
        ".saved.json.123.18446744073709551616.tmp",
        ".saved.json.123.0.1.tmp",
        ".saved.json.123.tmp",
        ".saved.json.123.0.tmp.bak",
        ".other.json.123.0.tmp",
    ];
    for name in abandoned.iter().chain(&other_files) {
        fs::write(case.home.join(name), b"contents").unwrap();
    }
    let directory = case.home.join(".saved.json.123.3.tmp");
    fs::create_dir(&directory).unwrap();
    let fifo = case.home.join(".saved.json.123.4.tmp");
    mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let target = case.dir().join("outside");
    fs::write(&target, b"contents").unwrap();
    let link = case.home.join(".saved.json.123.5.tmp");
    symlink(&target, &link).unwrap();

    let mut daemon = restart_on(&case.home);
    for name in abandoned {
        assert!(!case.home.join(name).exists(), "found {name} after startup");
    }
    for name in other_files {
        assert_eq!(fs::read(case.home.join(name)).unwrap(), b"contents");
    }
    assert!(directory.is_dir());
    assert!(fifo.exists());
    assert_eq!(fs::read_link(link).unwrap(), target);
    assert_eq!(fs::read(target).unwrap(), b"contents");
    shutdown(&mut daemon);
}
