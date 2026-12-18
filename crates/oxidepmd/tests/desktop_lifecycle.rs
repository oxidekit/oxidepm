//! Desktop lifecycle checks against the real daemon in a private home.

mod common;

use common::daemon::{daemon_bin, DaemonProc, Signal};
use common::Harness;
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::{getsid, Pid};
use oxidepm_core::{constants::EXIT_ALREADY_RUNNING, AppSpec, HealthCheck, Runtime};
use oxidepm_ipc::{IpcClient, Request, Response};
use serde_json::{json, Value};
use std::fs::{self, DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);
const DETACH: &str = "setsid sh -c 'echo $$ > detached.pid; exec sleep 300' </dev/null & wait";

fn app_state<'a>(status: &'a Value, name: &str) -> &'a Value {
    let app = status["apps"]
        .as_array()
        .expect("status lists apps")
        .iter()
        .find(|app| app["spec"]["name"] == name)
        .unwrap_or_else(|| panic!("{name} is missing from status: {status}"));
    &app["state"]
}

fn app_pid(status: &Value, name: &str) -> u32 {
    let state = app_state(status, name);
    assert_eq!(state["status"], "running", "{state}");
    let pid = state["pid"].as_u64().expect("running app pid") as u32;
    assert!(Harness::pid_alive(pid), "{name} pid {pid} is not live");
    pid
}

fn start_app(daemon: &DaemonProc, work: &Path, name: &str, script: &str) -> u32 {
    let spec = shell_app(work, name, script);
    submit_start(daemon, &spec);
    app_pid(&daemon.rpc(json!({"type": "status"})), name)
}

fn shell_app(work: &Path, name: &str, script: &str) -> AppSpec {
    let mut spec = AppSpec::new(name.to_owned(), Runtime::CMD, "sh".into(), work.into());
    spec.args = vec!["-c".into(), script.into()];
    spec
}

fn submit_start(daemon: &DaemonProc, spec: &AppSpec) {
    let started = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(started["type"], "started", "{started}");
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
    assert!(read_pids(&home)["members"]
        .as_array()
        .is_none_or(Vec::is_empty));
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
    // Wait for the daemon to track the descendant and finish its coalesced write.
    wait_for_member(&home, wrapper, detached);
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

#[tokio::test]
async fn stale_socket_and_unlocked_lock_file_are_recovered() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let socket = home.join("daemon.sock");
    drop(UnixListener::bind(&socket).unwrap());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        // A concurrent fork can hold the dropped listener until its child execs.
        let probe = tokio::time::timeout_at(deadline, tokio::net::UnixStream::connect(&socket))
            .await
            .expect("timed out checking the stale socket");
        match probe {
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => break,
            Err(error) if error.kind() != std::io::ErrorKind::WouldBlock => {
                panic!("checking the stale socket: {error}");
            }
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the stale socket still accepts"
        );
        tokio::time::sleep(POLL).await;
    }
    let stale_socket = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(&socket)
        .unwrap();
    let lock = home.join("oxidepmd.lock");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock)
        .unwrap();

    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();
    assert_eq!(daemon.rpc(json!({"type": "ping"}))["type"], "pong");
    assert_ne!(
        fs::metadata(&socket).unwrap().ino(),
        stale_socket.metadata().unwrap().ino()
    );
    assert_eq!(
        fs::read_to_string(lock).unwrap().trim(),
        daemon.pid().to_string()
    );
}

#[test]
fn daemon_refuses_to_replace_a_socket_with_a_live_listener() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let socket = home.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let inode = fs::metadata(&socket).unwrap().ino();

    let mut daemon = DaemonProc::spawn_unready(&home);
    let exit = daemon.wait_exit();
    assert_eq!(exit.code(), Some(EXIT_ALREADY_RUNNING));
    let stderr = daemon.stderr();
    assert!(stderr.contains("oxidepmd is already running"), "{stderr}");
    assert_eq!(fs::metadata(&socket).unwrap().ino(), inode);
    listener.set_nonblocking(true).unwrap();
    // The daemon's probe reached this listener. A fresh client must reach it too.
    listener.accept().expect("accept daemon probe");
    let _stream = UnixStream::connect(&socket).expect("connect to original listener");
    listener.accept().expect("accept fresh client");
    assert!(
        stderr.contains("daemon lock or socket is already in use"),
        "{stderr}"
    );
}

fn live_daemons(home: &Path, binary: &Path) -> Vec<u32> {
    let env_entry = [b"OXIDEPM_HOME=", home.as_os_str().as_encoded_bytes()].concat();
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let proc = entry.path();
            if fs::read_link(proc.join("exe")).ok()? != binary {
                return None;
            }
            let env = fs::read(proc.join("environ")).ok()?;
            (env.split(|&byte| byte == 0).any(|entry| entry == env_entry)
                && Harness::pid_alive(pid))
            .then_some(pid)
        })
        .collect()
}

struct AutostartCleanup<'a> {
    home: &'a Path,
    binary: &'a Path,
}

impl Drop for AutostartCleanup<'_> {
    fn drop(&mut self) {
        for pid in live_daemons(self.home, self.binary) {
            let _ = nix::sys::signal::kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_autostart_yields_one_daemon() {
    const CLIENTS: usize = 8;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let socket = home.join("daemon.sock");
    let daemon = daemon_bin().canonicalize().unwrap();
    let _cleanup = AutostartCleanup {
        home: &home,
        binary: &daemon,
    };
    let barrier = Arc::new(tokio::sync::Barrier::new(CLIENTS));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..CLIENTS {
        let barrier = Arc::clone(&barrier);
        let client = IpcClient::new(socket.clone()).with_daemon_bin(&daemon);
        tasks.spawn(async move {
            barrier.wait().await;
            client.send_autostart(&Request::Ping).await
        });
    }
    let mut replies = Vec::with_capacity(CLIENTS);
    while let Some(result) = tasks.join_next().await {
        replies.push(result.expect("autostart task"));
    }
    assert_eq!(replies.len(), CLIENTS);
    assert!(
        replies
            .iter()
            .all(|reply| matches!(reply, Ok(Response::Pong))),
        "{replies:?}"
    );

    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let peer = stream.peer_cred().unwrap().pid().expect("peer pid") as u32;
    drop(stream);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let daemons = live_daemons(&home, &daemon);
        if daemons == [peer] {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "socket peer {peer}, live daemons {daemons:?}"
        );
        tokio::time::sleep(POLL).await;
    }
    let lock_path = home.join("oxidepmd.lock");
    assert_eq!(
        fs::read_to_string(&lock_path).unwrap().trim(),
        peer.to_string()
    );
    let lock = fs::File::open(&lock_path).unwrap();
    let lock_attempt = Flock::lock(lock, FlockArg::LockExclusiveNonblock);
    assert!(
        matches!(lock_attempt, Err((_, Errno::EWOULDBLOCK))),
        "{lock_attempt:?}"
    );

    let client = IpcClient::new(socket);
    assert!(matches!(
        client.send(&Request::Kill).await.unwrap(),
        Response::Ok { .. }
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    while Harness::pid_alive(peer) {
        assert!(Instant::now() < deadline, "daemon {peer} did not exit");
        tokio::time::sleep(POLL).await;
    }
}

#[test]
fn frozen_daemon_resumes_without_touching_apps() {
    const HEALTHY_APPS: [&str; 2] = ["steady-one", "steady-two"];
    const CRASH_APP: &str = "exits-during-freeze";
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();

    let crashed = start_app(&daemon, root.path(), CRASH_APP, "exec sleep 300");
    for name in HEALTHY_APPS {
        let mut spec = shell_app(root.path(), name, "exec sleep 300");
        spec.health_check = Some(HealthCheck {
            interval_secs: 1,
            timeout_secs: 1,
            retries: 1,
            start_period_secs: 0,
            ..HealthCheck::script("exit 0")
        });
        submit_start(&daemon, &spec);
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let healthy_pids = loop {
        let status = daemon.rpc(json!({"type": "status"}));
        if HEALTHY_APPS.iter().all(|name| {
            let state = app_state(&status, name);
            state["status"] == "running"
                && state["healthy"] == true
                && state["last_health_check"].is_string()
        }) {
            break HEALTHY_APPS.map(|name| app_pid(&status, name));
        }
        assert!(
            Instant::now() < deadline,
            "health checks did not start: {status}"
        );
        thread::sleep(POLL);
    };

    daemon.signal(Signal::SIGSTOP);
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = Pid::from_raw(daemon.pid() as i32);
    let wait_flags = nix::sys::wait::WaitPidFlag::WUNTRACED | nix::sys::wait::WaitPidFlag::WNOHANG;
    loop {
        match nix::sys::wait::waitpid(pid, Some(wait_flags)).unwrap() {
            nix::sys::wait::WaitStatus::Stopped(_, Signal::SIGSTOP) => break,
            nix::sys::wait::WaitStatus::StillAlive => {}
            status => panic!("daemon did not stop: {status:?}"),
        }
        assert!(Instant::now() < deadline, "daemon did not stop");
        thread::sleep(POLL);
    }
    let frozen_until = Instant::now() + Duration::from_secs(6);
    nix::sys::signal::kill(Pid::from_raw(crashed as i32), Signal::SIGKILL).unwrap();
    while Instant::now() < frozen_until {
        for pid in healthy_pids {
            assert!(
                Harness::pid_alive(pid),
                "app {pid} exited while the daemon was frozen"
            );
        }
        thread::sleep(POLL);
    }
    assert!(!Harness::pid_alive(crashed), "app did not exit before thaw");

    let thawed_at = oxidepm_time::Timestamp::now().unix_millis();
    let thaw = Instant::now();
    let status_timeout = Duration::from_secs(2);
    daemon.signal(Signal::SIGCONT);
    let status = daemon.rpc_with_timeout(json!({"type": "status"}), status_timeout);
    assert!(
        thaw.elapsed() <= status_timeout,
        "status took {:?}",
        thaw.elapsed()
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut status = status;
    loop {
        let mut probes_finished = true;
        for (name, pid) in HEALTHY_APPS.into_iter().zip(healthy_pids) {
            let state = app_state(&status, name);
            assert_eq!(app_pid(&status, name), pid, "{state}");
            assert_eq!(state["restarts"], 0, "{state}");
            assert_eq!(state["healthy"], true, "{state}");
            assert_eq!(state["health_check_failures"], 0, "{state}");
            let last_check = state["last_health_check"].as_str().unwrap();
            let last_check = oxidepm_time::Timestamp::parse_rfc3339(last_check).unwrap();
            probes_finished &= last_check.unix_millis() >= thawed_at;
        }
        let restarted = app_state(&status, CRASH_APP);
        assert!(restarted["restarts"].as_u64().unwrap() <= 1, "{restarted}");
        if probes_finished && restarted["status"] == "running" && restarted["restarts"] == 1 {
            assert_ne!(app_pid(&status, CRASH_APP), crashed);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "apps did not settle after thaw: {status}"
        );
        thread::sleep(POLL);
        status = daemon.rpc(json!({"type": "status"}));
    }
}

#[test]
fn restart_storm_is_bounded_and_daemon_stays_responsive() {
    const APP_COUNT: usize = 12;
    const MAX_RESTARTS: u32 = 5;
    const RESTART_DELAY_MS: u64 = 100;
    const SCRIPT: &str = r#"read -r uptime idle < /proc/uptime
printf '%s %s\n' "$$" "$uptime" >> launches
while [ ! -f ../release ]; do sleep 0.02; done
exit 1"#;

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();
    let apps: Vec<_> = (0..APP_COUNT)
        .map(|index| {
            let name = format!("storm-{index}");
            let work = root.path().join(&name);
            fs::create_dir(&work).unwrap();
            let mut spec = shell_app(&work, &name, SCRIPT);
            spec.restart_mode = oxidepm_core::RestartMode::Always;
            spec.restart_policy.max_restarts = MAX_RESTARTS;
            spec.restart_policy.restart_delay_ms = RESTART_DELAY_MS;
            submit_start(&daemon, &spec);
            (name, work.join("launches"))
        })
        .collect();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !apps
        .iter()
        .all(|(_, path)| fs::read_to_string(path).is_ok_and(|text| text.ends_with('\n')))
    {
        assert!(
            Instant::now() < deadline,
            "initial app launches did not finish"
        );
        thread::sleep(POLL);
    }

    thread::scope(|scope| {
        let daemon = &daemon;
        let (done, stop) = std::sync::mpsc::channel::<()>();
        let (sampling, started) = std::sync::mpsc::channel();
        let pings = scope.spawn(move || {
            let interval = Duration::from_millis(100);
            let timeout = Duration::from_secs(1);
            let mut sampling = Some(sampling);
            loop {
                let start = Instant::now();
                let pong = daemon.rpc_with_timeout(json!({"type": "ping"}), timeout);
                let elapsed = start.elapsed();
                assert_eq!(pong["type"], "pong", "{pong}");
                assert!(elapsed <= timeout, "ping took {elapsed:?}");
                if let Some(sampling) = sampling.take() {
                    sampling.send(()).unwrap();
                }
                let wait = interval.saturating_sub(start.elapsed());
                if stop.recv_timeout(wait) != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });

        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        fs::write(root.path().join("release"), "").unwrap();
        loop {
            let status = daemon.rpc(json!({"type": "status"}));
            if apps.iter().all(|(name, _)| {
                let state = app_state(&status, name);
                state["status"] == "errored"
                    && state["restarts"] == MAX_RESTARTS
                    && state["last_error"]
                        .as_str()
                        .is_some_and(|error| error.starts_with("crash loop:"))
                    && state["pid"].is_null()
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "restart budgets did not settle: {status}"
            );
            thread::sleep(POLL);
        }
        drop(done);
        pings.join().expect("ping thread");
    });

    for (name, path) in apps {
        let launches = fs::read_to_string(path).unwrap();
        assert_eq!(
            launches.lines().count(),
            1 + MAX_RESTARTS as usize,
            "{name}: {launches}"
        );
        let mut previous_launch = None;
        for (index, line) in launches.lines().enumerate() {
            let (pid, time) = line.split_once(' ').unwrap();
            let pid = pid.parse().unwrap();
            assert!(
                !Harness::pid_alive(pid),
                "{name} still has a live process {pid}"
            );
            let (seconds, centiseconds) = time.split_once('.').unwrap();
            let launch_ms =
                seconds.parse::<u64>().unwrap() * 1000 + centiseconds.parse::<u64>().unwrap() * 10;
            if let Some(previous) = previous_launch {
                // The actor waits for the crash tracker's delay before relaunching. It
                // doubles from 100 ms to 1600 ms over these five attempts. Allow 20%
                // slack for timer jitter and the 10 ms resolution of /proc/uptime.
                let delay_ms = RESTART_DELAY_MS << (index - 1);
                let minimum_ms = delay_ms * 4 / 5;
                assert!(
                    launch_ms >= previous + minimum_ms,
                    "{name} restart {index}: launches at {previous} and {launch_ms} ms, \
                     expected a gap of at least {minimum_ms} ms (delay {delay_ms} ms)"
                );
            }
            previous_launch = Some(launch_ms);
        }
    }
}

#[test]
fn two_homes_do_not_interfere() {
    let root = tempfile::tempdir().unwrap();
    // Give each DaemonProc its own cleanup scope.
    let a = root.path().join("a");
    let b = root.path().join("b");
    for work in [&a, &b] {
        fs::create_dir(work).unwrap();
        DirBuilder::new()
            .mode(0o700)
            .create(work.join("home"))
            .unwrap();
    }
    let a_home = a.join("home");
    let mut first_a = DaemonProc::spawn(&a_home);
    let daemon_b = DaemonProc::spawn(&b.join("home"));
    first_a.wait_for_boot();
    daemon_b.wait_for_boot();

    // Use the same app name and an unqualified stop to exercise registry isolation.
    let old_a = start_app(&first_a, &a, "worker", "exec sleep 300");
    let pid_b = start_app(&daemon_b, &b, "worker", "exec sleep 300");
    assert_ne!(old_a, pid_b);

    first_a.sigkill();
    assert_eq!(first_a.wait_exit().signal(), Some(libc::SIGKILL));
    assert!(Harness::pid_alive(old_a));
    let second_a = DaemonProc::spawn(&a_home);
    second_a.wait_for_boot();
    assert_eq!(
        app_pid(&daemon_b.rpc(json!({"type": "status"})), "worker"),
        pid_b,
        "recovering home A affected home B"
    );
    let new_a = app_pid(&second_a.rpc(json!({"type": "status"})), "worker");
    assert_ne!(old_a, new_a);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Harness::pid_alive(old_a) {
        assert!(
            Instant::now() < deadline,
            "home A did not sweep PID {old_a}"
        );
        thread::sleep(POLL);
    }

    let stopped = daemon_b.rpc(json!({"type": "stop", "selector": {"by": "all"}}));
    assert_eq!(stopped["type"], "stopped", "{stopped}");
    let status = daemon_b.rpc(json!({"type": "status"}));
    let state = app_state(&status, "worker");
    assert_eq!(state["status"], "stopped", "{state}");
    assert!(state["pid"].is_null(), "{state}");
    assert!(!Harness::pid_alive(pid_b));
    assert_eq!(
        app_pid(&second_a.rpc(json!({"type": "status"})), "worker"),
        new_a,
        "stopping an app in home B affected home A"
    );
}

struct TerminalChild(std::process::Child);

impl Drop for TerminalChild {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = nix::sys::signal::killpg(Pid::from_raw(self.0.id() as i32), Signal::SIGKILL);
            let _ = self.0.wait();
        }
    }
}

struct TerminalApp<'a>(&'a Path);

impl Drop for TerminalApp<'_> {
    fn drop(&mut self) {
        if let Some(pid) = fs::read_to_string(self.0.join("app.pid"))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .filter(|pid| *pid > 0)
        {
            if fs::read_link(format!("/proc/{pid}/cwd")).as_deref().ok() == Some(self.0) {
                let _ = nix::sys::signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
        }
    }
}

fn terminal_command(program: &Path, home: &Path, work: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command
        .env("HOME", home)
        .env("OXIDEPM_HOME", home)
        .env_remove("OXIDEPM_SOCKET")
        .env_remove("OXIDEPM_ACTOR")
        .env_remove("SUDO_USER")
        .current_dir(work)
        .stdin(std::process::Stdio::null());
    command
}

#[tokio::test]
async fn closed_terminal_does_not_stop_daemon_or_apps() {
    use common::adapter_kit::cli_bin;
    use nix::sys::signal::{killpg, sigaction, sigprocmask, SaFlags, SigAction, SigHandler};
    use nix::sys::signal::{SigSet, SigmaskHow};
    use nix::unistd::getpgid;
    use std::os::unix::process::CommandExt;

    // Keep the original terminal group occupied after start returns. The shell
    // replaces itself with the real CLI following the app's logs.
    const SESSION: &str = r#"
"$1" start /bin/sh --mode cmd --cwd . --name terminal-app --no-autorestart -- -c "$2"
exec "$1" logs terminal-app --follow --out
"#;
    const APP: &str = r#"printf '%s\n' "$$" > app.pid; echo app-ready; exec sleep 300"#;

    let cli = cli_bin();
    let daemon = daemon_bin().canonicalize().unwrap();
    for signal in [Signal::SIGHUP, Signal::SIGINT] {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().canonicalize().unwrap();
        let home = work.join("home");
        DirBuilder::new().mode(0o700).create(&home).unwrap();
        let socket = home.join("daemon.sock");
        let _app = TerminalApp(&work);
        let _daemon = AutostartCleanup {
            home: &home,
            binary: &daemon,
        };
        let capture = work.join("terminal.out");
        let output = fs::File::create(&capture).unwrap();
        let stderr = output.try_clone().unwrap();
        let mut session = terminal_command(Path::new("/bin/sh"), &home, &work);
        session
            .args(["-ec", SESSION, "terminal"])
            .arg(cli)
            .arg(APP)
            .env("OXIDEPM_DAEMON_BIN", &daemon)
            .stdout(output)
            .stderr(stderr);
        // SAFETY: the child uses only async-signal-safe calls before exec.
        unsafe {
            session.pre_exec(|| {
                nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0))?;
                // A detached test runner can inherit ignored or blocked terminal signals.
                let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
                let mut signals = SigSet::empty();
                for signal in [Signal::SIGHUP, Signal::SIGINT] {
                    sigaction(signal, &default)?;
                    signals.add(signal);
                }
                sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&signals), None).map_err(Into::into)
            })
        };
        let mut terminal = TerminalChild(session.spawn().unwrap());
        let group = Pid::from_raw(terminal.0.id() as i32);

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let log = fs::read_to_string(&capture).unwrap();
            assert!(terminal.0.try_wait().unwrap().is_none(), "{log}");
            if log
                .lines()
                .any(|line| line.split_whitespace().last() == Some("app-ready"))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "terminal did not follow the app log: {log}"
            );
            tokio::time::sleep(POLL).await;
        }
        let socket_peer = || async {
            tokio::net::UnixStream::connect(&socket)
                .await
                .unwrap()
                .peer_cred()
                .unwrap()
                .pid()
                .expect("daemon peer pid")
        };
        let peer = socket_peer().await;
        let app = fs::read_to_string(work.join("app.pid"))
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert!(Harness::pid_alive(app));
        killpg(group, signal).unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let exit = loop {
            if let Some(exit) = terminal.0.try_wait().unwrap() {
                break exit;
            }
            assert!(
                Instant::now() < deadline,
                "terminal did not exit after {signal}"
            );
            tokio::time::sleep(POLL).await;
        };
        assert!(
            exit.signal() == Some(signal as i32) || (signal == Signal::SIGINT && exit.success()),
            "terminal exited with {exit} after {signal}"
        );

        assert_eq!(socket_peer().await, peer, "daemon changed after {signal}");
        assert_ne!(
            getpgid(Some(Pid::from_raw(peer))).unwrap(),
            group,
            "daemon still belongs to the terminal group"
        );
        let output = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::process::Command::from(terminal_command(cli, &home, &work))
                .args(["--json", "status"])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("status did not finish")
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        let running = &status["apps"][0];
        assert_eq!(running["name"], "terminal-app", "{status}");
        assert_eq!(running["state"], "running", "{status}");
        assert_eq!(running["pid"], app, "{status}");
        assert_eq!(running["restarts"], 0, "{status}");
        assert!(Harness::pid_alive(app), "app did not survive {signal}");
        assert_eq!(socket_peer().await, peer);

        let client =
            IpcClient::new(socket).with_timeouts(Duration::from_secs(10), Duration::from_secs(10));
        assert!(matches!(
            client.send(&Request::Kill).await.unwrap(),
            Response::Ok { .. }
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        while Harness::pid_alive(peer as u32) {
            assert!(Instant::now() < deadline, "daemon did not exit");
            tokio::time::sleep(POLL).await;
        }
        assert!(
            !Harness::pid_alive(app),
            "daemon shutdown did not stop the app"
        );
    }
}
