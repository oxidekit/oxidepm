//! Cluster start and rolling reload.

mod common;

use common::daemon::DaemonProc;
use common::*;
use oxidepm_core::actor::Via;
use oxidepm_core::{AppStatus, Error, Selector};
use oxidepm_ipc::{Envelope, Request};
use oxidepmd::handlers::RequestHandler;
use oxidepmd::policy::{PeerCred, ReqCtx};
use serde_json::json;
use std::fs;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_start_creates_parent_and_children_with_unique_names() {
    let h = Harness::new().await;
    let m = h.marker();
    let needle = format!("sleep {m}");
    h.start(h.cmd_with("clu", &format!("exec sleep {m}"), json!({ "instances": 3 })))
        .await
        .expect("start cluster");

    let mut names: Vec<String> = h.status().await.into_iter().map(|a| a.spec.name).collect();
    names.sort();
    assert_eq!(names, ["clu", "clu-0", "clu-1", "clu-2"]);

    for child in ["clu-0", "clu-1", "clu-2"] {
        let state = h.state(child).await;
        assert_eq!(state.status, AppStatus::Running, "{child}");
        assert!(Harness::pid_alive(state.pid.expect("child pid")), "{child}");
    }
    assert_eq!(
        h.state("clu").await.pid,
        None,
        "the parent has no process of its own"
    );
    assert_eq!(Harness::procs_with_cmdline(&needle).len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_children_get_sequential_ports() {
    let h = Harness::new().await;
    let m = h.marker();
    let sh = format!("echo PORT=$PORT; exec sleep {m}");
    h.start(h.cmd_with("clu-port", &sh, json!({ "instances": 3, "port": 4100 })))
        .await
        .expect("start cluster");

    for (i, port) in [4100, 4101, 4102].into_iter().enumerate() {
        let child = format!("clu-port-{i}");
        h.wait_log(&child, "out", &format!("PORT={port}")).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_reload_restarts_one_instance_at_a_time() {
    let h = Harness::new().await;
    let command = format!(
        r#"
        i=$OPM_INSTANCE_ID
        if [ ! -f "started-$i" ]; then
            trap 'while [ ! -f "stop-$i" ]; do sleep 0.01; done
                  rm -f "running-$i"
                  printf "%s stop %s\n" "$(date +%s%N)" "$i" >> events
                  exit 0' TERM
            touch "started-$i"
            printf "%s start %s\n" "$(date +%s%N)" "$i" >> events
            touch "running-$i"
            while :; do sleep 1 & wait $!; done
        fi
        printf "%s start %s\n" "$(date +%s%N)" "$i" >> events
        touch "running-$i"
        exec sleep {}
        "#,
        h.marker()
    );
    let id = h
        .start(h.cmd_with(
            "web",
            &command,
            json!({
                "instances": 3, "kill_timeout_ms": 10000,
                "health_check": {
                    "script": "test -f \"running-${OPM_APP_NAME##*-}\"",
                    "interval_secs": 1, "timeout_secs": 1, "start_period_secs": 0,
                    "expected_status": [200], "retries": 1
                }
            }),
        ))
        .await
        .unwrap();
    for i in 0..3 {
        h.wait_status(&format!("web-{i}"), AppStatus::Running).await;
    }
    let events = h.file("events");
    h.eventually("all initial starts", WAIT_CAP, || {
        Harness::line_count(&events) == 3
    })
    .await;
    let reload = h.sup.reload_outcome(id);
    let check = async {
        for i in 0..3 {
            h.wait_status(&format!("web-{i}"), AppStatus::Stopping)
                .await;
            let states = h.status().await;
            let offline: Vec<_> = states
                .iter()
                .filter(|app| {
                    app.spec.instance_id.is_some() && app.state.status != AppStatus::Running
                })
                .map(|app| app.spec.instance_id.unwrap())
                .collect();
            assert_eq!(offline, [i]);
            fs::write(h.file(&format!("stop-{i}")), "").unwrap();
        }
    };
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async { tokio::join!(reload, check) })
        .await
        .expect("reload finished");
    assert_eq!(outcome.unwrap().unwrap().status, AppStatus::Running);
    h.eventually("all replacements", WAIT_CAP, || {
        Harness::line_count(&events) == 9
    })
    .await;
    let events = fs::read_to_string(events).unwrap();
    let events: Vec<_> = events
        .lines()
        .skip(3)
        .map(|line| line.split_once(' ').unwrap())
        .collect();
    assert_eq!(
        events.iter().map(|(_, event)| *event).collect::<Vec<_>>(),
        ["stop 0", "start 0", "stop 1", "start 1", "stop 2", "start 2"]
    );
    h.stop("web").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_reload_waits_for_each_instance_to_be_healthy_before_the_next() {
    let h = Harness::new().await;
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 2,
                "health_check": {
                    "script": "[ \"$OPM_APP_NAME\" != web-0 ] || [ ! -e block ] || [ -e allow ]",
                    "interval_secs": 1,
                    "timeout_secs": 1,
                    "start_period_secs": 0,
                    "retries": 1,
                    "expected_status": [200]
                }
            }),
        ))
        .await
        .unwrap();
    let first = h.wait_status("web-0", AppStatus::Running).await.pid;
    let second = h.wait_status("web-1", AppStatus::Running).await.pid;
    fs::write(h.file("block"), "").unwrap();
    let check = async {
        h.wait_until("web-0", "unhealthy replacement", |state| {
            state.pid.is_some() && state.pid != first && state.status == AppStatus::Unhealthy
        })
        .await;
        assert_eq!(h.state("web-1").await.pid, second);
        assert_eq!(h.state("web-1").await.restarts, 0);
        fs::write(h.file("allow"), "").unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async {
        tokio::join!(h.sup.reload_outcome(id), check)
    })
    .await
    .expect("reload finished");
    assert!(outcome.unwrap().is_some());
    assert_ne!(h.state("web-1").await.pid, second);
    assert_eq!(h.state("web-0").await.status, AppStatus::Running);
    assert_eq!(h.state("web-1").await.status, AppStatus::Running);
    h.stop("web").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_and_ready_commands_run_around_each_restart_with_their_environment() {
    let h = Harness::new().await;
    let script = r#"printf '%s %s %s %s %s %s\n' "$OXIDEPM_RELOAD_PHASE" "$OXIDEPM_RELOAD_APP" "$OXIDEPM_RELOAD_INSTANCE" "${OXIDEPM_RELOAD_PORT:-empty}" "$PORT" "$FROM_APP" >> stages"#;
    let command = format!(
        r#"printf 'launch %s\n' "$OPM_INSTANCE_ID" >> stages; exec sleep {}"#,
        h.marker()
    );
    let id = h
        .start(h.cmd_with(
            "web",
            &command,
            json!({
                "instances": 2,
                "port_range": [7300, 7301],
                "env": {"FROM_APP": "value", "OXIDEPM_RELOAD_PHASE": "overridden"},
                "reload": {
                    "drain_cmd": script, "ready_cmd": script,
                    "drain_timeout_secs": 5, "ready_timeout_secs": 5
                },
                "health_check": {
                    "script": "i=${OPM_APP_NAME##*-}; [ \"$(grep -c \"^launch $i$\" stages)\" -gt \"$(grep -c \"^drain web $i \" stages)\" ]",
                    "interval_secs": 1, "timeout_secs": 1, "start_period_secs": 0,
                    "expected_status": [200], "retries": 1
                }
            }),
        ))
        .await
        .unwrap();
    for name in ["web-0", "web-1"] {
        h.wait_status(name, AppStatus::Running).await;
    }
    h.sup.reload_outcome(id).await.unwrap().unwrap();
    let stages = fs::read_to_string(h.file("stages")).unwrap();
    assert_eq!(
        stages.lines().skip(2).collect::<Vec<_>>().join("\n") + "\n",
        "drain web 0 7300 7300 value\nlaunch 0\nready web 0 7300 7300 value\n\
         drain web 1 7301 7301 value\nlaunch 1\nready web 1 7301 7301 value\n"
    );
    h.stop("web").await.unwrap();
}

fn reload_rpc(daemon: &DaemonProc, selector: serde_json::Value) -> serde_json::Value {
    daemon.rpc(json!({"type": "reload", "selector": selector}))
}

#[test]
fn a_single_app_reload_falls_back_to_restart_with_the_documented_message() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let spec = oxidepm_core::AppSpec::new(
        "web".into(),
        oxidepm_core::Runtime::CMD,
        "sleep".into(),
        tmp.path().to_path_buf(),
    )
    .with_args(vec!["335".into()]);
    assert_eq!(
        daemon.rpc(json!({"type": "start", "spec": spec}))["type"],
        "started"
    );
    let selector = json!({"by": "name", "value": "web"});
    let show = || daemon.rpc(json!({"type": "show", "selector": selector}));
    let original = show()["app"]["state"]["pid"].clone();
    let result = reload_rpc(&daemon, selector.clone());
    assert_eq!(result["kind"], "restart", "{result}");
    assert_eq!(result["count"], 1);
    assert_eq!(
        result["items"][0]["result"]["detail"],
        "Graceful reload is unavailable for 'web' because it is not a cluster. Restarting instead. Service may be interrupted."
    );
    assert!(original.is_number());
    let current = show()["app"]["state"]["pid"].clone();
    assert!(current.is_number());
    assert_ne!(current, original);
}

#[test]
fn reload_response_kind_is_rolling_restart_or_mixed() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    for (name, instances) in [("web", 2), ("worker", 1)] {
        let mut spec = oxidepm_core::AppSpec::new(
            name.into(),
            oxidepm_core::Runtime::CMD,
            "sleep".into(),
            tmp.path().to_path_buf(),
        )
        .with_args(vec!["335".into()]);
        spec.instances = instances;
        let start = daemon.rpc(json!({"type": "start", "spec": spec}));
        assert_eq!(start["type"], "started", "{start}");
    }
    for (selector, kind, count) in [
        (json!({"by": "name", "value": "web"}), "rolling", 1),
        (json!({"by": "name", "value": "worker"}), "restart", 1),
        (json!({"by": "all"}), "mixed", 2),
    ] {
        let response = reload_rpc(&daemon, selector);
        assert_eq!(response["type"], "reloaded", "{response}");
        assert_eq!(response["count"], count, "{response}");
        assert_eq!(response["kind"], kind, "{response}");
    }

    let selector = json!({"by": "name", "value": "web"});
    let stop = daemon.rpc(json!({"type": "stop", "selector": selector}));
    assert_eq!(stop["count"], 1, "{stop}");
    let response = reload_rpc(&daemon, selector);
    assert_eq!(response["kind"], "restart", "{response}");
    assert_eq!(
        response["items"][0]["result"]["detail"],
        "Graceful reload is unavailable for 'web' because no instance is running. Restarting instead. Service may be interrupted."
    );
}

async fn start_with_blocked_drain(h: &Harness) -> (u32, String) {
    let marker = h.marker();
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 2,
                "reload": {
                    "drain_cmd": format!("echo \"$OXIDEPM_RELOAD_INSTANCE\" >> drains; exec sleep {marker}"),
                    "drain_timeout_secs": 30, "ready_timeout_secs": 5
                }
            }),
        ))
        .await
        .unwrap();
    (id, marker)
}

async fn assert_no_processes(h: &Harness, marker: &str) {
    h.eventually("the marked processes to exit", WAIT_CAP, || {
        Harness::procs_with_cmdline(&format!("sleep {marker}")).is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_a_reload_cancels_the_roll_and_stops_the_cluster() {
    let h = Harness::new().await;
    let (id, marker) = start_with_blocked_drain(&h).await;
    let pids = [h.pid_of("web-0").await, h.pid_of("web-1").await];
    let check = async {
        h.wait_file(&h.file("drains")).await;
        assert_eq!(h.stop("web").await.unwrap(), 1);
    };
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async {
        tokio::join!(h.sup.reload_outcome(id), check)
    })
    .await
    .expect("stop interrupted the drain");
    assert!(outcome
        .unwrap_err()
        .to_string()
        .contains("reload aborted for 'web'"));
    for name in ["web-0", "web-1"] {
        let state = h.state(name).await;
        assert_eq!(state.status, AppStatus::Stopped);
        assert_eq!(state.pid, None);
        assert_eq!(state.restarts, 0);
    }
    assert_eq!(fs::read_to_string(h.file("drains")).unwrap(), "0\n");
    assert!(pids.into_iter().all(|pid| !Harness::pid_alive(pid)));
    assert_no_processes(&h, &marker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_drain_command_leaves_every_instance_untouched() {
    let h = Harness::new().await;
    let marker = h.marker();
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 3,
                "reload": {
                    "drain_cmd": format!(
                        "sleep {marker} & echo $! > drain-pid; echo \"$OXIDEPM_RELOAD_INSTANCE\" >> drains; exit 3"
                    )
                }
            }),
        ))
        .await
        .unwrap();
    let names = ["web-0", "web-1", "web-2"];
    let mut before = Vec::new();
    for name in names {
        before.push(h.state(name).await);
    }

    let error = h.sup.reload_outcome(id).await.unwrap_err();
    assert!(
        matches!(&error, Error::ProcessStartFailed(message) if message.contains("instance 0 drain command failed")),
        "{error}"
    );
    assert_eq!(fs::read_to_string(h.file("drains")).unwrap(), "0\n");
    for (name, previous) in names.into_iter().zip(before) {
        let current = h.state(name).await;
        assert_eq!(current.pid, previous.pid, "{name}");
        assert_eq!(current.restarts, previous.restarts, "{name}");
        assert_eq!(current.status, previous.status, "{name}");
    }
    h.stop("web").await.unwrap();

    let pid: u32 = fs::read_to_string(h.file("drain-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let remaining = Harness::procs_with_cmdline(&format!("sleep {marker}"));
    assert!(
        !Harness::pid_alive(pid),
        "drain child {pid} survived the failed reload and cluster stop: {remaining:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_command_that_times_out_aborts_and_ends_the_command_group() {
    let h = Harness::new().await;
    let marker = h.marker();
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 2,
                "reload": {
                    "drain_cmd": format!(
                        "echo \"$OXIDEPM_RELOAD_INSTANCE\" >> drains; \
                         sh -c 'trap \"\" TERM; exec sleep {marker}' & echo $! > drain-pid; wait"
                    ),
                    "drain_timeout_secs": 1
                }
            }),
        ))
        .await
        .unwrap();
    let before = [h.pid_of("web-0").await, h.pid_of("web-1").await];
    let check = h.eventually("the drain child to start", WAIT_CAP, || {
        fs::read_to_string(h.file("drain-pid"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .is_some_and(|pid| {
                fs::read_to_string(format!("/proc/{pid}/comm"))
                    .is_ok_and(|comm| comm.trim() == "sleep")
                    && Harness::procs_with_cmdline(&format!("sleep {marker}")).contains(&pid)
            })
    });
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async {
        tokio::join!(h.sup.reload_outcome(id), check)
    })
    .await
    .expect("reload finished");
    let error = outcome.unwrap_err();
    assert!(
        matches!(&error, Error::Timeout(message) if message.contains("instance 0 drain command timed out after 1 s")),
        "{error}"
    );
    assert_eq!(fs::read_to_string(h.file("drains")).unwrap(), "0\n");
    assert_eq!([h.pid_of("web-0").await, h.pid_of("web-1").await], before);
    assert_no_processes(&h, &marker).await;
    h.stop("web").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_never_becomes_healthy_aborts_with_the_instance_named_and_later_instances_untouched(
) {
    let h = Harness::new().await;
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 3,
                "health_check": {
                    "script": "[ \"$OPM_APP_NAME\" != web-0 ] || [ ! -f drained ]",
                    "interval_secs": 1, "timeout_secs": 1, "start_period_secs": 0,
                    "retries": 1, "expected_status": [200]
                },
                "reload": {
                    "drain_cmd": "touch drained",
                    "ready_cmd": "touch ready",
                    "ready_timeout_secs": 3
                }
            }),
        ))
        .await
        .unwrap();
    let mut before = Vec::new();
    for name in ["web-0", "web-1", "web-2"] {
        before.push(h.wait_status(name, AppStatus::Running).await.pid);
    }
    let error = tokio::time::timeout(WAIT_CAP, h.sup.reload_outcome(id))
        .await
        .expect("reload finished")
        .unwrap_err();
    assert!(
        matches!(&error, Error::Timeout(message) if message.contains("instance 0 did not become ready within 3 s")),
        "{error}"
    );
    let first = h.state("web-0").await;
    assert_eq!(first.status, AppStatus::Unhealthy);
    assert_ne!(first.pid, before[0]);
    assert!(Harness::pid_alive(first.pid.unwrap()));
    assert!(!h.file("ready").exists());
    for (name, pid) in ["web-1", "web-2"].into_iter().zip(&before[1..]) {
        let later = h.state(name).await;
        assert_eq!(later.pid, *pid, "{name}");
        assert_eq!(later.status, AppStatus::Running, "{name}");
        assert_eq!(later.restarts, 0, "{name}");
    }
    h.stop("web").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_ready_command_aborts_and_the_instance_stays_running() {
    let h = Harness::new().await;
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 2,
                "reload": { "ready_cmd": "echo \"$OXIDEPM_RELOAD_INSTANCE\" >> readies; exit 3" }
            }),
        ))
        .await
        .unwrap();
    let before = [h.pid_of("web-0").await, h.pid_of("web-1").await];
    let error = h.sup.reload_outcome(id).await.unwrap_err();
    assert!(
        matches!(&error, Error::ProcessStartFailed(message) if message.contains("instance 0 ready command failed")),
        "{error}"
    );
    let first = h.state("web-0").await;
    assert_eq!(first.status, AppStatus::Running);
    assert_ne!(first.pid, Some(before[0]));
    assert!(Harness::pid_alive(first.pid.unwrap()));
    assert_eq!(first.restarts, 1);
    assert_eq!(h.pid_of("web-1").await, before[1]);
    assert_eq!(fs::read_to_string(h.file("readies")).unwrap(), "0\n");
    h.stop("web").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_with_only_one_running_instance_aborts_before_touching_it() {
    for (stopped, running) in [("web-0", "web-1"), ("web-1", "web-0")] {
        let h = Harness::new().await;
        let id = h
            .start(h.cmd_with(
                "web",
                &format!("exec sleep {}", h.marker()),
                json!({ "instances": 2, "reload": { "drain_cmd": "touch drained" } }),
            ))
            .await
            .unwrap();
        assert_eq!(h.stop(stopped).await.unwrap(), 1);
        let pid = h.pid_of(running).await;

        let error = h.sup.reload_outcome(id).await.unwrap_err();
        assert!(
            matches!(&error, Error::Busy(message) if message.contains("fewer than two instances are running")),
            "{error}"
        );
        assert!(!h.file("drained").exists());
        assert_eq!(h.pid_of(running).await, pid);
        assert_eq!(h.state(running).await.restarts, 0);
        assert_eq!(h.state(stopped).await.status, AppStatus::Stopped);
        h.stop("web").await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_during_a_reload_cancels_the_roll_and_removes_the_cluster() {
    let h = Harness::new().await;
    let (id, marker) = start_with_blocked_drain(&h).await;
    let pids = [h.pid_of("web-0").await, h.pid_of("web-1").await];
    let delete = async {
        h.wait_file(&h.file("drains")).await;
        assert_eq!(h.delete("web").await.unwrap(), 1);
    };
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async {
        tokio::join!(h.sup.reload_outcome(id), delete)
    })
    .await
    .expect("delete interrupted the drain");
    assert!(
        matches!(outcome, Err(Error::Cancelled(message)) if message.contains("reload aborted for 'web'"))
    );
    assert!(h.status().await.is_empty());
    assert_eq!(fs::read_to_string(h.file("drains")).unwrap(), "0\n");
    assert!(pids.into_iter().all(|pid| !Harness::pid_alive(pid)));
    assert_no_processes(&h, &marker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_shutdown_during_a_reload_ends_the_roll_and_every_child() {
    let h = Harness::new().await;
    let (id, marker) = start_with_blocked_drain(&h).await;
    let pids = [h.pid_of("web-0").await, h.pid_of("web-1").await];
    let shutdown = async {
        h.wait_file(&h.file("drains")).await;
        h.shutdown().await;
    };
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async {
        tokio::join!(h.sup.reload_outcome(id), shutdown)
    })
    .await
    .expect("shutdown interrupted the drain");
    assert!(
        matches!(outcome, Err(Error::Cancelled(message)) if message.contains("reload aborted for 'web'"))
    );
    assert_eq!(fs::read_to_string(h.file("drains")).unwrap(), "0\n");
    assert!(pids.into_iter().all(|pid| !Harness::pid_alive(pid)));
    assert_no_processes(&h, &marker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_set_during_a_reload_stops_it_before_the_next_instance() {
    let h = Harness::new().await;
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 2,
                "reload": {
                    "ready_cmd": "echo \"$OXIDEPM_RELOAD_INSTANCE\" >> readies; while [ ! -f proceed ]; do sleep 0.05; done"
                }
            }),
        ))
        .await
        .unwrap();
    let before = [h.pid_of("web-0").await, h.pid_of("web-1").await];
    let hold = async {
        h.wait_file(&h.file("readies")).await;
        let request = Request::SetHold {
            app: Selector::ByName("web".into()),
            reason: "Scheduled maintenance".into(),
            expires: None,
            gate_crash_restarts: true,
        };
        let envelope = Envelope::new("hold", request.clone());
        let ctx = ReqCtx::new(PeerCred::default(), Via::Main, &envelope);
        RequestHandler::new(Arc::clone(&h.sup))
            .guarded(&ctx, request)
            .await
            .unwrap();
        fs::write(h.file("proceed"), "").unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async {
        tokio::join!(h.sup.reload_outcome(id), hold)
    })
    .await
    .expect("reload stopped at the hold");
    assert!(matches!(outcome, Err(Error::Busy(message)) if message.contains("app 'web' is held")));
    assert_eq!(fs::read_to_string(h.file("readies")).unwrap(), "0\n");
    assert_ne!(h.pid_of("web-0").await, before[0]);
    assert_eq!(h.state("web-0").await.status, AppStatus::Running);
    assert_eq!(h.pid_of("web-1").await, before[1]);
    assert_eq!(h.state("web-1").await.restarts, 0);
    h.stop("web").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_reload_or_restart_during_a_reload_is_refused_as_busy() {
    let h = Harness::new().await;
    let id = h
        .start(h.cmd_with(
            "web",
            &format!("exec sleep {}", h.marker()),
            json!({
                "instances": 2,
                "reload": {
                    "drain_cmd": "echo \"$OXIDEPM_RELOAD_INSTANCE\" >> drains; while [ ! -f proceed ]; do sleep 0.05; done"
                }
            }),
        ))
        .await
        .unwrap();
    let check = async {
        h.wait_file(&h.file("drains")).await;
        for error in [
            h.sup.reload_outcome(id).await.expect_err("second reload"),
            h.sup.restart(id).await.expect_err("restart during reload"),
        ] {
            assert!(
                matches!(&error, Error::Busy(message) if message == "a reload of 'web' is already running"),
                "{error}"
            );
        }
        for name in ["web-0", "web-1"] {
            let state = h.state(name).await;
            assert_eq!(state.status, AppStatus::Running);
            assert_eq!(state.restarts, 0);
        }
        fs::write(h.file("proceed"), "").unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(WAIT_CAP, async {
        tokio::join!(h.sup.reload_outcome(id), check)
    })
    .await
    .expect("the first reload finished");
    assert_eq!(outcome.unwrap().unwrap().status, AppStatus::Running);
    assert_eq!(fs::read_to_string(h.file("drains")).unwrap(), "0\n1\n");
    h.stop("web").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_crashes_while_waiting_its_turn_restarts_under_its_own_policy() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    for recover_before_turn in [false, true] {
        let h = Harness::new().await;
        let id = h
            .start(h.cmd_with(
                "web",
                &format!("exec sleep {}", h.marker()),
                json!({
                    "instances": 2,
                    "restart_policy": { "restart_delay_ms": 3000 },
                    "reload": {
                        "ready_cmd": "echo \"$OXIDEPM_RELOAD_INSTANCE\" >> readies; while [ ! -f proceed ]; do sleep 0.05; done"
                    }
                }),
            ))
            .await
            .unwrap();
        let original = h.pid_of("web-1").await;
        let check = async {
            h.wait_file(&h.file("readies")).await;
            kill(Pid::from_raw(original as i32), Signal::SIGKILL).unwrap();
            let backoff = h.wait_status("web-1", AppStatus::Backoff).await;
            assert_eq!(backoff.last_exit_signal, Some(9));
            let recovered_pid = if recover_before_turn {
                let recovered = h.wait_status("web-1", AppStatus::Running).await;
                assert_ne!(recovered.pid, Some(original));
                assert_eq!(recovered.restarts, 1);
                Some(recovered.pid.unwrap())
            } else {
                None
            };
            assert_eq!(fs::read_to_string(h.file("readies")).unwrap(), "0\n");
            fs::write(h.file("proceed"), "").unwrap();
            recovered_pid
        };
        let (outcome, recovered_pid) = tokio::time::timeout(WAIT_CAP, async {
            tokio::join!(h.sup.reload_outcome(id), check)
        })
        .await
        .expect("reload returned after the first ready command");
        if let Some(recovered_pid) = recovered_pid {
            assert_eq!(outcome.unwrap().unwrap().status, AppStatus::Running);
            assert_eq!(fs::read_to_string(h.file("readies")).unwrap(), "0\n1\n");
            let last = h.state("web-1").await;
            assert_eq!(last.status, AppStatus::Running);
            assert_ne!(last.pid, Some(recovered_pid));
            assert_eq!(last.restarts, 2);
        } else {
            let error = outcome.unwrap_err();
            assert!(
                matches!(&error, Error::Busy(message) if message.contains("instance 1 is waiting for its automatic restart")),
                "{error}"
            );
            assert_eq!(fs::read_to_string(h.file("readies")).unwrap(), "0\n");
            let recovered = h.wait_status("web-1", AppStatus::Running).await;
            assert_ne!(recovered.pid, Some(original));
            assert_eq!(recovered.restarts, 1);
        }
        h.stop("web").await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_roll_leaves_no_orphan_processes_and_no_second_instance_of_any_app() {
    let h = Harness::new().await;
    let leader = h.marker();
    let worker = h.marker();
    let command = format!(
        r#"exec 9>"lock-$OPM_INSTANCE_ID"
           flock -n 9 || {{ echo "$OPM_INSTANCE_ID" >> overlaps; exit 1; }}
           sleep {worker} &
           printf '%s %s\n' "$$" "$!" >> "pids-$OPM_INSTANCE_ID"
           exec sleep {leader}"#
    );
    let id = h
        .start(h.cmd_with("web", &command, json!({ "instances": 3 })))
        .await
        .unwrap();
    let wait_for_launches = async |count| {
        h.eventually(
            "one launch record per instance and generation",
            WAIT_CAP,
            || (0..3).all(|i| Harness::line_count(&h.file(&format!("pids-{i}"))) == count),
        )
        .await;
    };
    wait_for_launches(1).await;
    assert_eq!(
        h.sup.reload_outcome(id).await.unwrap().unwrap().status,
        AppStatus::Running
    );
    wait_for_launches(2).await;
    assert!(!h.file("overlaps").exists());
    let mut leaders = Vec::new();
    let mut workers = Vec::new();
    for i in 0..3 {
        let pids = fs::read_to_string(h.file(&format!("pids-{i}"))).unwrap();
        let pids: Vec<u32> = pids
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 4);
        assert!(!Harness::pid_alive(pids[0]));
        assert!(!Harness::pid_alive(pids[1]));
        assert_eq!(h.pid_of(&format!("web-{i}")).await, pids[2]);
        leaders.push(pids[2]);
        workers.push(pids[3]);
    }
    leaders.sort_unstable();
    workers.sort_unstable();
    h.eventually("only the current generation to be live", WAIT_CAP, || {
        Harness::procs_with_cmdline(&format!("sleep {leader}")) == leaders
            && Harness::procs_with_cmdline(&format!("sleep {worker}")) == workers
    })
    .await;
    h.stop("web").await.unwrap();
    assert_no_processes(&h, &leader).await;
    assert_no_processes(&h, &worker).await;
}
