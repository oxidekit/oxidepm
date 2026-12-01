mod common;

use common::{daemon::DaemonProc, Harness};
use oxidepm_core::actor::Via;
use oxidepm_core::{AppSpec, AppStatus, Error, Runtime, Selector};
use oxidepm_ipc::{Envelope, Request, Response};
use oxidepmd::handlers::RequestHandler;
use oxidepmd::policy::{PeerCred, ReqCtx};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn context(via: Via, request: &Request) -> ReqCtx {
    ReqCtx::new(
        PeerCred::default(),
        via,
        &Envelope::new("reap-test", request.clone()),
    )
}

async fn request(
    handler: &RequestHandler,
    via: Via,
    request: Request,
) -> oxidepm_core::Result<Response> {
    handler.guarded(&context(via, &request), request).await
}

fn reap(selector: Selector, list: bool) -> Request {
    Request::Reap { selector, list }
}

fn daemon_with_cgroup(root: &Path, mode: &str, env: &[(&str, &str)]) -> DaemonProc {
    let home = root.join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("daemon.toml"),
        format!("reaper_cgroup = {mode:?}\n"),
    )
    .unwrap();
    let daemon = DaemonProc::spawn_with_env(&home, env);
    daemon.wait_for_boot();
    daemon
}

fn daemon_start(daemon: &DaemonProc, dir: &Path, script: &str) {
    let mut spec = AppSpec::new("worker".into(), Runtime::CMD, "sh".into(), dir.to_owned());
    spec.args = vec!["-c".into(), script.into()];
    spec.restart_policy.auto_restart = false;
    spec.kill_timeout_ms = 100;
    let response = daemon.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(response["type"], "started", "{response}");
}

fn daemon_reap(daemon: &DaemonProc, list: bool) -> Value {
    let request = serde_json::to_value(reap(Selector::All, list)).unwrap();
    let response = daemon.rpc(request);
    assert_eq!(response["type"], "reaped", "{response}");
    response
}

fn wait_for(description: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + common::WAIT_CAP;
    while !done() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn read_pid(path: PathBuf) -> u32 {
    wait_for("a complete PID file", || {
        std::fs::read_to_string(&path).is_ok_and(|text| text.ends_with('\n'))
    });
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn cgroup_mode_auto_without_delegation_falls_back_and_says_so() {
    let root = tempfile::tempdir().unwrap();
    let daemon = daemon_with_cgroup(
        root.path(),
        "auto",
        &[
            ("OXIDEPM_TEST_REAPER_CGROUP_UNAVAILABLE", "1"),
            ("RUST_LOG", "oxidepmd=info"),
        ],
    );
    assert_eq!(
        daemon
            .stderr()
            .matches("Reaper cgroup discovery unavailable")
            .count(),
        1
    );

    // The launcher provides a verifiable parent link while the grandchild is in another session.
    let hold = root.path().join("release");
    let script = "setsid sh -c 'sleep 300 & echo $! > escaped.pid; read -r _ < release' \
         </dev/null >/dev/null 2>&1 & wait $!; exit 1";
    assert!(std::process::Command::new("mkfifo")
        .arg(&hold)
        .status()
        .unwrap()
        .success());
    daemon_start(&daemon, root.path(), script);
    let escaped = read_pid(root.path().join("escaped.pid"));
    // Keep the parent link through the next regular observation before ending the launcher.
    std::thread::sleep(Duration::from_millis(750));
    std::fs::write(hold, b"\n").unwrap();
    wait_for("the detached sleeper to be listed", || {
        let response = daemon_reap(&daemon, true);
        response["method"] == "pgid/session scan" && response["jobs"][0]["pids"] == json!([escaped])
    });
    let ended = daemon_reap(&daemon, false);
    assert_eq!(ended["jobs"][0]["pids"], json!([escaped]));
    assert_eq!(ended["jobs"][0]["remaining"], json!([]));
    assert_eq!(
        daemon
            .stderr()
            .matches("Reaper cgroup discovery unavailable")
            .count(),
        1
    );
}

async fn spawn_escaped(h: &Harness, marker: &str, auto: bool) -> (u32, u32) {
    let script = h.script(
        "detach",
        "sh -c 'trap \"\" TERM; echo $$ > escaped.pid; exec sleep \"$1\"' sh \"$1\" &\n\
         while [ ! -e release ]; do sleep 0.02; done",
    );
    let app = format!(
        "setsid '{}' {marker} </dev/null >/dev/null 2>&1 &\n\
         wait $!",
        script.display()
    );
    let id = h
        .start(h.cmd_with(
            "worker",
            &app,
            json!({
                "restart_policy": {"auto_restart": false},
                "kill_timeout_ms": 100,
                "reap_on_exit": auto,
            }),
        ))
        .await
        .unwrap();
    let ready = h.file("escaped.pid");
    h.wait_file(&ready).await;
    let pid = std::fs::read_to_string(ready)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    h.sup.scan_reap_jobs();
    (id, pid)
}

async fn finish_job(h: &Harness) {
    std::fs::write(h.file("release"), b"").unwrap();
    h.wait_status("worker", AppStatus::Errored).await;
}

fn audit_contains(h: &Harness, actor: &str, op: &str, pid: u32) -> bool {
    std::fs::read_to_string(h.paths.audit_dir().join("audit.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|line| {
            line["op"] == op
                && line["actor"]["class"] == actor
                && line["targets"][0]["name"] == "worker"
                && line["reap"]["method"] == "pgid/session scan"
                && line["reap"]["pids"] == json!([pid])
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_and_reaps_an_escaped_sleeper() {
    let h = Harness::new().await;
    let handler = RequestHandler::new(h.sup.clone());
    let marker = h.marker();
    let mut unrelated = tokio::process::Command::new("sleep")
        .arg(&marker)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (id, escaped) = spawn_escaped(&h, &marker, false).await;
    let selected = Selector::ById(id);
    let response = request(&handler, Via::Main, reap(selected.clone(), true))
        .await
        .unwrap();
    assert!(matches!(response, Response::Reaped { jobs, .. } if jobs.is_empty()));
    finish_job(&h).await;

    let response = request(&handler, Via::Agent, reap(Selector::All, true))
        .await
        .unwrap();
    let Response::Reaped { method, jobs, .. } = response else {
        panic!("unexpected response: {response:?}");
    };
    assert_eq!(method, "pgid/session scan");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].pids, [escaped]);
    assert!(Harness::procs_with_cmdline(&format!("sleep {marker}")).contains(&escaped));

    let result = request(&handler, Via::Main, reap(selected, false))
        .await
        .unwrap();
    let Response::Reaped { jobs, .. } = result else {
        panic!("unexpected response: {result:?}");
    };
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].pids, [escaped]);
    assert!(jobs[0].remaining.is_empty());
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().await.unwrap();
    assert!(audit_contains(&h, "human", "reap", escaped));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_cleanup_escalates_after_the_job_exits() {
    let h = Harness::new().await;
    let _handler = RequestHandler::new(h.sup.clone());
    let marker = h.marker();
    let (_, escaped) = spawn_escaped(&h, &marker, true).await;
    // Wait for the child to exec sleep with SIGTERM ignored before ending the parent.
    h.eventually(
        "the detached sleeper has started",
        Duration::from_secs(3),
        || Harness::procs_with_cmdline(&format!("sleep {marker}")).contains(&escaped),
    )
    .await;
    finish_job(&h).await;
    h.eventually(
        "automatic cleanup ends the sleeper",
        Duration::from_secs(3),
        || !Harness::procs_with_cmdline(&format!("sleep {marker}")).contains(&escaped),
    )
    .await;
    assert!(audit_contains(&h, "system", "reap_on_exit", escaped));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reaping_uses_stop_permissions_and_ignores_holds() {
    let h = Harness::new().await;
    let handler = RequestHandler::new(h.sup.clone());
    let (id, escaped) = spawn_escaped(&h, &h.marker(), false).await;
    let selected = Selector::ById(id);
    request(
        &handler,
        Via::Main,
        Request::SetHold {
            app: selected.clone(),
            reason: "Maintenance".into(),
            expires: None,
            gate_crash_restarts: true,
        },
    )
    .await
    .unwrap();
    finish_job(&h).await;

    let end = || reap(selected.clone(), false);
    assert!(matches!(
        request(&handler, Via::Agent, end()).await,
        Err(Error::PolicyDenied(_))
    ));
    h.sup
        .set_markers(&[id], Some(true), Some(true))
        .await
        .unwrap();
    assert!(matches!(
        request(&handler, Via::Agent, end()).await,
        Err(Error::Protected(_))
    ));
    h.sup.set_markers(&[id], Some(false), None).await.unwrap();
    assert!(matches!(
        request(&handler, Via::Agent, reap(Selector::All, false)).await,
        Err(Error::PolicyDenied(_))
    ));
    let response = request(&handler, Via::Agent, end()).await.unwrap();
    assert!(matches!(response, Response::Reaped { jobs, .. }
        if jobs.len() == 1 && jobs[0].pids == [escaped] && jobs[0].remaining.is_empty()));
    assert!(audit_contains(&h, "ai", "reap", escaped));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reap_refuses_to_signal_when_the_audit_write_fails() {
    let h = Harness::new().await;
    std::fs::write(h.paths.audit_dir(), b"").unwrap();
    let handler = RequestHandler::new(h.sup.clone());
    let marker = h.marker();
    let (id, escaped) = spawn_escaped(&h, &marker, false).await;
    finish_job(&h).await;
    let selected = Selector::ById(id);
    let listed = request(&handler, Via::Main, reap(selected.clone(), true))
        .await
        .unwrap();
    assert!(matches!(listed, Response::Reaped { jobs, .. } if jobs[0].pids == [escaped]));
    let error = request(&handler, Via::Main, reap(selected, false))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::AuditUnavailable(_)));
    assert!(Harness::procs_with_cmdline(&format!("sleep {marker}")).contains(&escaped));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_running_job_is_not_scanned_every_50_ms() {
    let h = Harness::new().await;
    let before = h.sup.reap_index_reads();
    let started = std::time::Instant::now();
    h.start(h.cmd_with(
        "worker",
        "exec sleep 300",
        json!({"restart_policy": {"auto_restart": false}}),
    ))
    .await
    .unwrap();
    h.eventually(
        "the first full read of the job",
        Duration::from_millis(100),
        || h.sup.reap_index_reads() > before,
    )
    .await;
    tokio::time::sleep(Duration::from_secs(2).saturating_sub(started.elapsed())).await;
    let reads = h.sup.reap_index_reads() - before;
    assert!(reads <= 6, "{reads} full reads in two seconds");
    h.stop("worker").await.unwrap();
}

fn fifo(h: &Harness, name: &str) -> std::path::PathBuf {
    let path = h.file(name);
    let status = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

/// Let the job sit idle until the reaper has settled into its slower cadence. The extra
/// fraction of a second varies the moment of the next step against the scan schedule.
async fn stay_quiet() {
    let extra = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_millis()
        % 500;
    tokio::time::sleep(Duration::from_millis(3000 + u64::from(extra))).await;
}

async fn end_job_and_list(h: &Harness, id: u32, release: &std::path::Path, pid: u32) {
    let handler = RequestHandler::new(h.sup.clone());
    std::fs::write(release, b"\n").unwrap();
    h.wait_status("worker", AppStatus::Errored).await;
    let selected = Selector::ById(id);
    let listed = request(&handler, Via::Main, reap(selected.clone(), true))
        .await
        .unwrap();
    let Response::Reaped { jobs, .. } = listed else {
        panic!("unexpected response: {listed:?}");
    };
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].pids, [pid]);
    let ended = request(&handler, Via::Main, reap(selected, false))
        .await
        .unwrap();
    let Response::Reaped { jobs, .. } = ended else {
        panic!("unexpected response: {ended:?}");
    };
    assert_eq!(jobs[0].pids, [pid]);
    assert!(jobs[0].remaining.is_empty());
}

/// True once `pid` has exited. Some shells (dash) reap a finished background child only later,
/// so an exited process can stay visible as a zombie for a while; a zombie parents nothing.
fn has_exited(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_started_just_after_a_quiet_period_is_still_tracked() {
    let h = Harness::new().await;
    let marker = h.marker();
    let go = fifo(&h, "go");
    let release = fifo(&h, "hold");
    let detach_hold = fifo(&h, "detach-hold");
    let detach = h.script(
        "detach",
        &format!(
            "sh -c 'trap \"\" TERM; echo $$ > escaped.pid; exec sleep \"$1\"' sh \"$1\" &\n\
             read -r _ < '{}'",
            detach_hold.display()
        ),
    );
    let app = format!(
        "read -r _ < '{}'\nsetsid '{}' {marker} </dev/null >/dev/null 2>&1 &\n\
         read -r _ < '{}'\nexit 1",
        go.display(),
        detach.display(),
        release.display()
    );
    let id = h
        .start(h.cmd_with(
            "worker",
            &app,
            json!({"restart_policy": {"auto_restart": false}, "kill_timeout_ms": 100}),
        ))
        .await
        .unwrap();
    stay_quiet().await;
    std::fs::write(&go, b"\n").unwrap();
    let ready = h.file("escaped.pid");
    h.wait_file(&ready).await;
    let pid: u32 = std::fs::read_to_string(ready)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    h.eventually(
        "the detached sleeper has started",
        Duration::from_secs(3),
        || Harness::procs_with_cmdline(&format!("sleep {marker}")).contains(&pid),
    )
    .await;
    // Let the launcher leave, so the sleeper has no parent in the job when the leader exits.
    let parent: u32 = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .unwrap()
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    std::fs::write(&detach_hold, b"\n").unwrap();
    h.eventually("the launcher has left", Duration::from_secs(5), || {
        has_exited(parent)
    })
    .await;
    end_job_and_list(&h, id, &release, pid).await;
    h.eventually("the sleeper has ended", Duration::from_secs(3), || {
        !Harness::procs_with_cmdline(&format!("sleep {marker}")).contains(&pid)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_that_forks_calls_setsid_and_loses_its_parent_inside_the_slow_window_is_found() {
    let h = Harness::new().await;
    let marker = h.marker();
    let go = fifo(&h, "go");
    let release = fifo(&h, "hold");
    // The member forks a child that starts its own session, then leaves a quarter of a second
    // later: the child is an orphan in a new session before a half-second scan could see it.
    let member = format!(
        "echo $$ > member.pid\nread -r _ < '{}'\n\
         setsid sh -c 'trap \"\" TERM; echo $$ > escaped.pid; exec sleep {marker}' \
         </dev/null >/dev/null 2>&1 &\n\
         sleep 0.25\nexit 0",
        go.display()
    );
    let member = h.script("member", &member);
    let app = format!(
        "'{}' &\nwait $!\nread -r _ < '{}'\nexit 1",
        member.display(),
        release.display()
    );
    let id = h
        .start(h.cmd_with(
            "worker",
            &app,
            json!({"restart_policy": {"auto_restart": false}, "kill_timeout_ms": 100}),
        ))
        .await
        .unwrap();
    stay_quiet().await;
    std::fs::write(&go, b"\n").unwrap();
    let ready = h.file("escaped.pid");
    h.wait_file(&ready).await;
    let pid: u32 = std::fs::read_to_string(ready)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Wait until the member is gone, so the child really has lost its parent.
    let member_pid: u32 = std::fs::read_to_string(h.file("member.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    h.eventually("the member has left", Duration::from_secs(5), || {
        has_exited(member_pid)
    })
    .await;
    end_job_and_list(&h, id, &release, pid).await;
}
