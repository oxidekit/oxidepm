//! The live log grant, app opt-ins and launch boundaries through the real daemon.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::daemon::{DaemonProc, Signal};
use common::fixture::{install, wait_adapter_state, wait_until, InstallSpec, Installed};
use oxidepm_core::{AppSpec, Paths, RestartMode, Runtime};
use oxidepmd::adapters::host::{AdapterHost, HostConfig};
use oxidepmd::adapters::store::AdapterStore;
use serde_json::{json, Value};
use tempfile::TempDir;

async fn service(home: &Path, name: &'static str, script: Value) -> Installed {
    install(
        home,
        InstallSpec {
            perms: Some(json!({"events": ["lifecycle", "log"]})),
            ..InstallSpec::service(name, script)
        },
    )
    .await
}

fn boot(home: &Path, fixture: &Installed) -> DaemonProc {
    let env = fixture.env();
    let env: Vec<_> = env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let daemon = DaemonProc::spawn_with_env(home, &env);
    daemon.wait_for_boot();
    daemon
}

fn app(dir: &Path, name: &str, script: &str) -> AppSpec {
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "sh".into(), dir.into());
    spec.args = vec!["-c".into(), script.into()];
    spec.restart_mode = RestartMode::Never;
    spec
}

fn start(daemon: &DaemonProc, spec: &AppSpec) -> Value {
    let reply = daemon.rpc(json!({"type":"start", "spec":spec}));
    assert_eq!(reply["type"], "started", "{reply}");
    reply
}

fn app_request(daemon: &DaemonProc, operation: &str, name: &str) -> Value {
    daemon.rpc(json!({"type":operation, "selector":{"by":"name", "value":name}}))
}

fn log_events(fixture: &Installed) -> Vec<Value> {
    fixture
        .report()
        .into_iter()
        .filter_map(|mut row| {
            if row["what"] == "frame"
                && row["dir"] == "in"
                && row["frame"]["params"]["family"] == "log"
            {
                let pid = row["pid"].clone();
                let mut event = row["frame"]["params"].take();
                event["fixture_pid"] = pid;
                Some(event)
            } else {
                None
            }
        })
        .collect()
}

fn log_lines(events: &[Value]) -> impl Iterator<Item = &Value> {
    events
        .iter()
        .flat_map(|event| event["data"]["lines"].as_array().unwrap())
}

async fn disk_contains(home: &Path, name: &str, text: &str) {
    let path = Paths::new(home).log_path(name, "out");
    assert!(
        wait_until(10, || std::fs::read_to_string(&path)
            .is_ok_and(|body| body.contains(text)))
        .await,
        "{name} did not write {text}"
    );
}

async fn received(fixture: &Installed, text: &str) {
    assert!(
        wait_until(10, || log_lines(&log_events(fixture))
            .any(|line| line["line"] == text))
        .await,
        "missing {text}: {:?}",
        log_events(fixture)
    );
}

fn shutdown(mut daemon: DaemonProc) {
    daemon.signal(Signal::SIGTERM);
    assert!(daemon.wait_exit().success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broad_host_grant_does_not_stream_without_valid_opt_in() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let fixture = service(&home, "observer", json!([])).await;
    install(
        &home,
        InstallSpec {
            perms: Some(json!({"events":["lifecycle"]})),
            ..InstallSpec::service("other", json!([]))
        },
    )
    .await;
    let daemon = boot(&home, &fixture);
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    assert!(wait_adapter_state(&daemon, "other", "ready", 20).await);
    let shape = [
        None,
        Some(("observer", json!({}))),
        Some(("observer", json!({"log_stream":false}))),
        Some(("observer", json!({"log_stream":"true"}))),
        Some((
            "observer",
            json!({"log_stream":true, "log_levels": ["no-such-level"]}),
        )),
        Some(("observer", json!({"log_stream":true, "log_levels": []}))),
        Some(("other", json!({"log_stream":true}))),
    ];
    let specs: Vec<_> = shape
        .into_iter()
        .enumerate()
        .map(|(n, options)| {
            let mut spec = app(
                dir.path(),
                &format!("quiet-{n}"),
                "printf 'ordinary disk output\\n'",
            );
            if let Some((name, options)) = options {
                spec.adapters.insert(name.into(), options);
            }
            spec
        })
        .collect();
    let reply = daemon.rpc(json!({"type":"start_batch", "specs":specs}));
    assert_eq!(reply["type"], "started_batch", "{reply}");
    for spec in &specs {
        disk_contains(&home, &spec.name, "ordinary disk output").await;
    }
    let mut yes = app(dir.path(), "streamed", "printf '[INFO] opted in\\n'");
    yes.adapters
        .insert("observer".into(), json!({"log_stream":true}));
    yes.adapters
        .insert("other".into(), json!({"log_stream":true}));
    let reply = daemon.rpc(json!({"type":"start_batch", "specs":[yes]}));
    assert_eq!(reply["type"], "started_batch", "{reply}");
    received(&fixture, "[INFO] opted in").await;
    assert!(log_events(&fixture)
        .iter()
        .all(|event| event["app"]["name"] == "streamed"));
    assert_eq!(log_events(&fixture).len(), 1);
    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_captured_during_initialization_is_not_replayed_when_the_service_is_ready() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let ready = dir.path().join("fixture-io").join("ready");
    let fixture = service(&home, "observer", json!([
        {"on":"initialize","do":[
            {"exec_shell":{"cmd":format!("while [ ! -f '{}' ]; do sleep 0.05; done", ready.display())}},
            {"reply":{"result":{"name":"observer","version":"1.0.0","protocol":1}}}
        ]}
    ])).await;
    let daemon = boot(&home, &fixture);
    let init_seen = wait_until(2, || {
        fixture
            .report()
            .iter()
            .any(|row| row["frame"]["method"] == "initialize")
    })
    .await;
    assert!(init_seen);
    let mut spec = app(
        dir.path(),
        "worker",
        "printf 'before service readiness\\n'; while [ ! -f go ]; do sleep 0.05; done; printf 'after service readiness\\n'",
    );
    spec.adapters
        .insert("observer".into(), json!({"log_stream":true}));
    start(&daemon, &spec);
    disk_contains(&home, "worker", "before service readiness").await;
    std::fs::write(ready, b"").unwrap();
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    std::fs::write(dir.path().join("go"), b"").unwrap();
    received(&fixture, "after service readiness").await;
    let events = log_events(&fixture);
    assert_eq!(log_lines(&events).count(), 1, "{events:?}");
    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reenabled_live_logs_do_not_replay_output_written_during_disconnect() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let fixture = service(&home, "observer", json!([])).await;
    let store = AdapterStore::open_or_create(&Paths::new(&home))
        .await
        .unwrap();
    let fingerprint = store
        .repo()
        .get("observer")
        .await
        .unwrap()
        .unwrap()
        .grant_fingerprint
        .unwrap();
    store.close().await;
    let daemon = boot(&home, &fixture);
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    let mut spec = app(
        dir.path(),
        "worker",
        "
        printf 'before disconnect\n'
        while [ ! -f offline ]; do sleep 0.05; done
        printf 'during disconnect\n'
        while [ ! -f online ]; do sleep 0.05; done
        printf 'after reconnect\n'
        exec sleep 90
    ",
    );
    spec.adapters
        .insert("observer".into(), json!({"log_stream":true}));
    start(&daemon, &spec);
    received(&fixture, "before disconnect").await;
    let removed = daemon.rpc(json!({"type":"adapter", "op":"disable", "name":"observer"}));
    assert_ne!(removed["type"], "error", "{removed}");
    assert!(wait_adapter_state(&daemon, "observer", "disabled", 20).await);
    std::fs::write(dir.path().join("offline"), b"").unwrap();
    disk_contains(&home, "worker", "during disconnect").await;

    let enabled = daemon.rpc(json!({
        "type":"adapter","op":"enable","name":"observer","accept":fingerprint
    }));
    assert_ne!(enabled["type"], "error", "{enabled}");
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    std::fs::write(dir.path().join("online"), b"").unwrap();
    received(&fixture, "after reconnect").await;
    let events = log_events(&fixture);
    assert_eq!(
        log_lines(&events)
            .map(|line| line["line"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["before disconnect", "after reconnect"]
    );
    assert_ne!(events[0]["fixture_pid"], events[1]["fixture_pid"]);
    assert!(events[1]["seq"].as_u64().unwrap() > events[0]["seq"].as_u64().unwrap());
    assert!(events[1].get("dropped_before").is_none());
    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_live_log_grant_must_match_the_current_release() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    service(&home, "observer", json!([])).await;
    install(
        &home,
        InstallSpec {
            perms: Some(json!({"events": ["lifecycle"]})),
            ..InstallSpec::service("lifecycle-only", json!([]))
        },
    )
    .await;
    install(
        &home,
        InstallSpec {
            perms: Some(json!({"events": ["log"]})),
            ..InstallSpec::tool("tool-only", json!([]))
        },
    )
    .await;
    let paths = Arc::new(Paths::new(home));
    let store = AdapterStore::open_or_create(&paths).await.unwrap();
    let baseline = store.repo().get("observer").await.unwrap().unwrap();
    let host = AdapterHost::load(&paths, None, HostConfig::production()).await;
    let authorized =
        |host: &AdapterHost, name| host.events().queue(name).is_some_and(|q| q.wants("log"));
    assert!(authorized(&host, "observer"));
    assert!(!authorized(&host, "lifecycle-only"));
    assert!(!authorized(&host, "tool-only"));
    drop(host);

    let mut mismatched: Value =
        serde_json::from_str(baseline.grant_json.as_ref().unwrap()).unwrap();
    mismatched["events"] = json!(["lifecycle"]);
    for grant in [
        None,
        Some("invalid json".into()),
        Some(mismatched.to_string()),
    ] {
        let mut changed = baseline.clone();
        changed.grant_json = grant;
        store.repo().update(&changed).await.unwrap();
        let host = AdapterHost::load(&paths, None, HostConfig::production()).await;
        assert!(!authorized(&host, "observer"));
    }
    let mut stale = baseline;
    stale.grant_fingerprint = Some("outdated".into());
    store.repo().update(&stale).await.unwrap();
    let host = AdapterHost::load(&paths, None, HostConfig::production()).await;
    assert!(!authorized(&host, "observer"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_app_grant_filters_cluster_lines_and_uses_instance_ids() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let fixture = service(&home, "observer", json!([])).await;
    let daemon = boot(&home, &fixture);
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    let mut spec = app(dir.path(), "cluster", "printf '[INFO] suppressed\\n[warn] unclassified\\n[WARN] port %s\\n' \"$PORT\"; exec sleep 90");
    spec.instances = 2;
    spec.port = Some(24001);
    spec.adapters.insert(
        "observer".into(),
        json!({"log_stream":true, "log_levels":["warn"]}),
    );
    let reply = start(&daemon, &spec);
    received(&fixture, "[WARN] port 24001").await;
    received(&fixture, "[WARN] port 24002").await;
    let first = log_events(&fixture);
    assert_eq!(first.len(), 2, "{first:?}");
    for (index, port) in [24001, 24002].into_iter().enumerate() {
        let name = format!("cluster-{index}");
        let event = first
            .iter()
            .find(|event| event["app"]["name"] == name)
            .unwrap();
        assert_eq!(event["app"]["id"], reply["child_ids"][index]);
        assert_eq!(
            event["data"]["lines"][0]["line"],
            format!("[WARN] port {port}")
        );
        assert_eq!(event["data"]["lines"].as_array().unwrap().len(), 1);
        assert!(event.get("dropped_before").is_none());
    }
    let restarted = app_request(&daemon, "restart", "cluster");
    assert_eq!(restarted["type"], "restarted", "{restarted}");
    assert!(wait_until(10, || log_events(&fixture).len() == 4).await);
    let all = log_events(&fixture);
    for event in &first {
        let app_id = &event["app"]["id"];
        let seq = event["seq"].as_u64().unwrap();
        assert!(all
            .iter()
            .any(|e| e["app"]["id"] == *app_id && e["seq"].as_u64().unwrap() > seq));
    }
    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_opt_in_survives_restart_but_a_saved_spec_does_not_recreate_it() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let fixture = service(&home, "observer", json!([])).await;
    let daemon = boot(&home, &fixture);
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    let script =
        "while [ ! -f trigger ]; do sleep 0.05; done; cat trigger; rm trigger; exec sleep 90";
    let mut spec = app(dir.path(), "worker", script);
    spec.adapters
        .insert("observer".into(), json!({"log_stream":true}));
    let first_id = start(&daemon, &spec)["id"].clone();
    let trigger = dir.path().join("trigger");
    std::fs::write(&trigger, "original launch\n").unwrap();
    received(&fixture, "original launch").await;
    let saved = daemon.rpc(json!({"type":"save", "force":false}));
    assert_eq!(saved["type"], "saved", "{saved}");
    shutdown(daemon);

    let daemon = boot(&home, &fixture);
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    std::fs::write(&trigger, "after registry restart\n").unwrap();
    received(&fixture, "after registry restart").await;
    let events = log_events(&fixture);
    assert_eq!(
        log_lines(&events)
            .filter(|line| line["line"] == "original launch")
            .count(),
        1
    );
    assert!(events.iter().all(|e| e["app"]["id"] == first_id));
    let deleted = app_request(&daemon, "delete", "worker");
    assert_eq!(deleted["type"], "deleted", "{deleted}");
    let restored = daemon.rpc(json!({"type":"resurrect"}));
    assert_eq!(restored["type"], "resurrected", "{restored}");
    let restored_row = daemon.rpc(json!({"type":"status_snapshot"}));
    assert_ne!(restored_row["apps"][0]["id"], first_id);
    std::fs::write(&trigger, "restored from save\n").unwrap();
    disk_contains(&home, "worker", "restored from save").await;
    let mut control = app(dir.path(), "control", "printf 'ready receiver\\n'");
    control
        .adapters
        .insert("observer".into(), json!({"log_stream":true}));
    let control_id = start(&daemon, &control)["id"].clone();
    assert!(control_id.as_u64().unwrap() > first_id.as_u64().unwrap() + 1);
    received(&fixture, "ready receiver").await;
    assert!(log_lines(&log_events(&fixture)).all(|line| line["line"] != "restored from save"));
    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_services_receive_the_same_log_lines_and_only_their_own_lifecycle_options() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let fixture = service(&home, "observer", json!([])).await;
    service(&home, "watcher", json!([])).await;
    let daemon = boot(&home, &fixture);
    for name in ["observer", "watcher"] {
        assert!(wait_adapter_state(&daemon, name, "ready", 20).await);
    }
    let mut spec = app(
        dir.path(),
        "worker",
        "printf 'a synthetic line\\n'; exec sleep 90",
    );
    for (name, canary) in [
        ("observer", "option-only-alpha"),
        ("watcher", "option-only-beta"),
    ] {
        spec.adapters
            .insert(name.into(), json!({"log_stream":true, "canary": canary}));
    }
    start(&daemon, &spec);
    assert!(wait_until(10, || log_events(&fixture).len() >= 2).await);
    let records = fixture.report();
    for (name, canary) in [
        ("observer", "option-only-alpha"),
        ("watcher", "option-only-beta"),
    ] {
        let pid = &records
            .iter()
            .find(|row| {
                row["dir"] == "in"
                    && row["frame"]["method"] == "initialize"
                    && row["frame"]["params"]["adapter"]["name"] == name
            })
            .unwrap()["pid"];
        let logs = log_events(&fixture);
        let frame = logs
            .iter()
            .find(|event| event["fixture_pid"] == *pid)
            .unwrap();
        assert!(frame.get("options").is_none(), "{frame}");
        assert!(!frame.to_string().contains("option-only"), "{frame}");
        assert_eq!(frame["data"]["lines"][0]["line"], "a synthetic line");
        let started = records
            .iter()
            .find(|row| {
                row["pid"] == *pid
                    && row["dir"] == "in"
                    && row["frame"]["params"]["kind"] == "started"
            })
            .unwrap();
        assert_eq!(
            started["frame"]["params"]["options"],
            json!({"log_stream":true, "canary":canary})
        );
    }
    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_replacement_leaves_the_subscription_and_a_new_launch_uses_its_own_env() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let fixture = service(&home, "observer", json!([])).await;
    let daemon = boot(&home, &fixture);
    assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
    let script = "printf '[WARN] %s\\n' \"$TOKEN\"; while [ ! -f trigger ]; do sleep 0.05; done; rm trigger; printf '[WARN] still subscribed\\n'; exec sleep 90";
    let mut spec = app(dir.path(), "worker", script);
    spec.env.insert("TOKEN".into(), "previous-secret".into());
    spec.adapters.insert(
        "observer".into(),
        json!({"log_stream":true, "log_levels":["warn"]}),
    );
    let id = start(&daemon, &spec)["id"].clone();
    received(&fixture, "[WARN] <redacted>").await;
    let mut replacement = spec.clone();
    replacement.adapters.insert(
        "observer".into(),
        json!({"log_stream":true, "log_levels":["error"]}),
    );
    let failed = daemon.rpc(json!({"type":"start", "spec":replacement}));
    assert_eq!(failed["type"], "error", "{failed}");
    std::fs::write(dir.path().join("trigger"), b"").unwrap();
    received(&fixture, "[WARN] still subscribed").await;
    let stopped = app_request(&daemon, "stop", "worker");
    assert_eq!(stopped["type"], "stopped", "{stopped}");

    spec.args[1] = "printf '[WARN] suppressed\\n[ERROR] %s\\n' \"$TOKEN\"; exec sleep 90".into();
    spec.env.insert("TOKEN".into(), "current-secret".into());
    spec.adapters.insert(
        "observer".into(),
        json!({"log_stream":true,"log_levels":["error"]}),
    );
    assert_eq!(start(&daemon, &spec)["id"], id);
    received(&fixture, "[ERROR] <redacted>").await;
    disk_contains(&home, "worker", "[ERROR] current-secret").await;
    let events = log_events(&fixture);
    assert!(log_lines(&events).all(|line| !line["line"].as_str().unwrap().contains("secret")));
    assert!(log_lines(&events).all(|line| line["line"] != "[WARN] suppressed"));
    shutdown(daemon);
}

/// Run explicitly to measure a paced producer with an idle, reading and stalled service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measures a paced synthetic producer using python3"]
async fn measure_live_log_throughput() {
    const PRODUCER: &str = r#"
import os
import time

while not os.path.exists('go'):
    time.sleep(0.001)

record = b'[INFO] ' + b'x' * 184 + b'\n'
batch = record * 100
start = time.monotonic()
for index in range(200):
    time.sleep(max(0, start + index * 0.005 - time.monotonic()))
    todo = memoryview(batch)
    while todo:
        todo = todo[os.write(1, todo):]
os.write(1, b'end of measurement\n')
with open('elapsed.tmp', 'w') as result:
    result.write(str(time.monotonic() - start))
os.replace('elapsed.tmp', 'elapsed')
time.sleep(3)
"#;

    fn rss(pid: u32) -> u64 {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    for (mode, enabled, stalled) in [
        ("off", false, false),
        ("active", true, false),
        ("stalled", true, true),
    ] {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let script = if stalled {
            json!([{"on":"event","times":1,"do":"deaf"}])
        } else {
            json!([])
        };
        let fixture = install(
            &home,
            InstallSpec {
                perms: Some(json!({"events":["log"]})),
                ..InstallSpec::service("observer", script)
            },
        )
        .await;
        let daemon = boot(&home, &fixture);
        assert!(wait_adapter_state(&daemon, "observer", "ready", 20).await);
        let mut spec = AppSpec::new(
            "load".into(),
            Runtime::CMD,
            "python3".into(),
            dir.path().into(),
        );
        spec.args = vec!["-c".into(), PRODUCER.into()];
        spec.restart_mode = RestartMode::Never;
        spec.adapters
            .insert("observer".into(), json!({"log_stream":enabled}));
        let start_rpc = Instant::now();
        start(&daemon, &spec);
        let start_rpc = start_rpc.elapsed();
        let baseline_rss = rss(daemon.pid());
        let mut peak_rss = baseline_rss;
        let disk = Paths::new(home.clone()).log_path("load", "out");
        let finish_bytes = 20_000 * 192;
        let until = Instant::now() + Duration::from_secs(10);
        let now = Instant::now();
        std::fs::write(dir.path().join("go"), b"").unwrap();
        let mut samples = Vec::new();
        let mut progress = 0;
        let mut disk_bytes = 0;
        let text = loop {
            let request = Instant::now();
            let state =
                daemon.rpc_with_timeout(json!({"type":"status_snapshot"}), Duration::from_secs(5));
            samples.push(request.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(state["apps"][0]["state"], "running", "{state}");
            peak_rss = peak_rss.max(rss(daemon.pid()));
            let current = disk.metadata().map_or(0, |metadata| metadata.len());
            if current > disk_bytes {
                progress += 1;
            }
            disk_bytes = current;
            if current >= finish_bytes {
                let text = std::fs::read_to_string(&disk).unwrap();
                if text.contains("end of measurement") {
                    break text;
                }
            }
            assert!(Instant::now() < until, "the {mode} producer did not finish");
            tokio::time::sleep(Duration::from_millis(40)).await;
        };
        let disk_ms = now.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(text.lines().count(), 20_001);
        assert!(
            progress > 1,
            "file capture made no progress during the measurement"
        );
        if stalled {
            assert!(fixture.report().iter().any(|r| r["what"] == "deaf"));
        }
        let wired_lines = log_lines(&log_events(&fixture)).count();
        assert_eq!(wired_lines > 0, enabled);
        let elapsed = dir.path().join("elapsed");
        assert!(wait_until(5, || elapsed.is_file()).await);
        let produced: f64 = std::fs::read_to_string(elapsed).unwrap().parse().unwrap();
        samples.sort_by(f64::total_cmp);
        let p50 = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95).div_ceil(100) - 1];
        println!(
            "{mode}: emitter {:.0} lines/s in {:.1} ms, disk {:.1} ms and {} bytes ({} progress samples), {} streamed, start {:.2} ms, status {} samples {:.2} ms p50 / {:.2} ms p95 / {:.2} ms max, RSS {} -> {} KiB",
            20_000.0 / produced, produced * 1000.0, disk_ms, disk_bytes, progress, wired_lines,
            start_rpc.as_secs_f64() * 1000.0, samples.len(), p50, p95, samples.last().unwrap(), baseline_rss, peak_rss,
        );
        shutdown(daemon);
    }
}
