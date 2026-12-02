//! Desktop lifecycle checks against the real daemon in a private home.

mod common;

use common::daemon::{DaemonProc, Signal};
use common::Harness;
use nix::unistd::{getsid, Pid};
use oxidepm_core::{AppSpec, Runtime};
use serde_json::{json, Value};
use std::fs::{self, DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);
const DETACH: &str = "setsid sh -c 'echo $$ > detached.pid; exec sleep 300' </dev/null & wait";

fn app_pid(status: &Value, name: &str) -> u32 {
    let app = status["apps"]
        .as_array()
        .expect("status lists apps")
        .iter()
        .find(|app| app["spec"]["name"] == name)
        .unwrap_or_else(|| panic!("{name} is missing from status: {status}"));
    assert_eq!(app["state"]["status"], "running", "{app}");
    let pid = app["state"]["pid"].as_u64().expect("running app pid") as u32;
    assert!(Harness::pid_alive(pid), "{name} pid {pid} is not live");
    pid
}

fn start_app(daemon: &DaemonProc, work: &Path, name: &str, script: &str) -> u32 {
    let mut spec = AppSpec::new(name.to_owned(), Runtime::CMD, "sh".into(), work.into());
    spec.args = vec!["-c".into(), script.into()];
    let started = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(started["type"], "started", "{started}");
    app_pid(&daemon.rpc(json!({"type": "status"})), name)
}

fn wait_for_detached_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = fs::read_to_string(path)
            .ok()
            .and_then(|text| text.strip_suffix('\n')?.parse::<i32>().ok())
        {
            let process = Pid::from_raw(pid);
            assert_eq!(getsid(Some(process)), Ok(process), "grandchild session");
            return pid as u32;
        }
        assert!(Instant::now() < deadline, "no pid in {}", path.display());
        thread::sleep(POLL);
    }
}

fn wait_for_tracking(daemon: &DaemonProc, pid: u32) {
    // Reap lists survivors of finished runs only. The open pidfd shows the live run's
    // descendant is already tracked without ending the run or changing the reap API.
    let fdinfo = format!("/proc/{}/fdinfo", daemon.pid());
    let expected = format!("Pid:\t{pid}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fs::read_dir(&fdinfo).unwrap().flatten().any(|fd| {
        fs::read_to_string(fd.path()).is_ok_and(|text| text.lines().any(|line| line == expected))
    }) {
        assert!(Instant::now() < deadline, "daemon never tracked PID {pid}");
        thread::sleep(POLL);
    }
}

fn read_pids(home: &Path) -> Value {
    serde_json::from_slice(&fs::read(home.join("pids.json")).unwrap()).unwrap()
}

fn wait_for_member(home: &Path, leader: u32, pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let expected = json!({
        "leader_pid": leader, "leader_start_ticks": oxidepmd::supervisor::start_ticks(leader),
        "pid": pid, "start_ticks": oxidepmd::supervisor::start_ticks(pid),
    });
    while !read_pids(home)["members"]
        .as_array()
        .is_some_and(|members| members.contains(&expected))
    {
        assert!(
            Instant::now() < deadline,
            "pids.json never recorded PID {pid}"
        );
        thread::sleep(POLL);
    }
}

#[test]
fn pids_file_tracks_detached_members_until_the_app_stops() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();
    let leader = start_app(&daemon, root.path(), "wrapper", DETACH);
    let detached = wait_for_detached_pid(&root.path().join("detached.pid"));
    wait_for_member(&home, leader, detached);

    let stopped = daemon.rpc(json!({ "type": "stop", "selector": { "by": "all" } }));
    assert_eq!(stopped["type"], "stopped", "{stopped}");
    assert_eq!(read_pids(&home)["members"], json!([]));
    assert!(
        Harness::pid_alive(detached),
        "normal stop leaves detached survivors for reap"
    );
}

#[test]
fn daemon_sigkill_apps_are_swept_and_resurrected_at_next_boot() {
    let root = tempfile::tempdir().expect("private test directory");
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();

    let mut first = DaemonProc::spawn(&home);
    first.wait_for_boot();
    let worker = start_app(&first, &work, "worker", "exec sleep 300");
    let wrapper = start_app(&first, &work, "wrapper", DETACH);
    let detached = wait_for_detached_pid(&work.join("detached.pid"));
    wait_for_tracking(&first, detached);
    let old_pids = [worker, wrapper, detached];

    // Keep the original filesystem inode open so it cannot be reused by the new socket.
    let socket_path = first.socket();
    let old_socket = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(&socket_path)
        .expect("open socket inode");
    first.sigkill();
    assert_eq!(first.wait_exit().signal(), Some(libc::SIGKILL));
    for pid in old_pids {
        assert!(
            Harness::pid_alive(pid),
            "pid {pid} did not survive SIGKILL of the daemon"
        );
    }
    assert!(fs::metadata(&socket_path).unwrap().file_type().is_socket());
    assert!(!home.join("saved.json").exists());

    let second = DaemonProc::spawn(&home);
    second.wait_for_boot();
    assert_eq!(second.rpc(json!({"type": "ping"}))["type"], "pong");
    assert_ne!(
        fs::metadata(&socket_path).unwrap().ino(),
        old_socket.metadata().unwrap().ino(),
        "boot replaces the stale socket"
    );

    let status = second.rpc(json!({"type": "status"}));
    let new_worker = app_pid(&status, "worker");
    let new_wrapper = app_pid(&status, "wrapper");
    assert!(
        !old_pids.contains(&new_worker),
        "worker retained an old pid"
    );
    assert!(
        !old_pids.contains(&new_wrapper),
        "wrapper retained an old pid"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let survivors: Vec<_> = old_pids
            .into_iter()
            .filter(|pid| Harness::pid_alive(*pid))
            .collect();
        if survivors.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "boot left old pids {survivors:?} alive (worker {worker}, wrapper {wrapper}, \
             detached grandchild {detached}); restored worker {new_worker} and wrapper {new_wrapper}"
        );
        thread::sleep(POLL);
    }

    let mut second = second;
    second.signal(Signal::SIGTERM);
    assert!(second.wait_exit().success());
}
