//! Dynamic cluster scaling: scale up/down, limits, persistence, rollback, policy, holds, audit,
//! orphan checks, and concurrent scale + restart stress.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use common::daemon::DaemonProc;
use common::*;
use oxidepm_core::{AppInfo, AppSpec, AppStatus, Error, Runtime, Selector};
use serde_json::{json, Value};
use tempfile::TempDir;

fn cluster(h: &Harness, name: &str, marker: &str, instances: u32, extra: Value) -> AppSpec {
    let mut base = json!({ "instances": instances });
    if let (Some(dst), Some(src)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    h.cmd_with(name, &format!("exec sleep {marker}"), base)
}

fn sleepers(marker: &str) -> Vec<u32> {
    Harness::procs_with_cmdline(&format!("sleep {marker}"))
}

async fn wait_for_sleepers(h: &Harness, marker: &str, count: usize) {
    h.eventually(
        "cluster instances to reach expected process count",
        Duration::from_secs(5),
        || sleepers(marker).len() == count,
    )
    .await;
}

fn break_launch_of(h: &Harness, name: &str) {
    let path = h.paths.log_path(name, "out");
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir_all(&path).expect("block log file with directory");
}

async fn show_app(h: &Harness, name: &str) -> AppInfo {
    h.sup
        .show(&Selector::ByName(name.into()))
        .await
        .expect("show")
        .unwrap_or_else(|| panic!("app '{name}' not found"))
}

async fn names(h: &Harness) -> Vec<String> {
    let mut names: Vec<String> = h.status().await.into_iter().map(|a| a.spec.name).collect();
    names.sort();
    names
}

async fn db_rows(h: &Harness) -> Vec<String> {
    use sqlx::Row;
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", h.paths.db().display()))
        .await
        .expect("open db");
    let mut names: Vec<String> = sqlx::query("SELECT name FROM apps")
        .fetch_all(&pool)
        .await
        .expect("read rows")
        .iter()
        .map(|r| r.get::<String, _>(0))
        .collect();
    pool.close().await;
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_up_adds_instances_with_the_next_ports_and_names() {
    let h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(&h, "api", &m, 2, json!({ "port": 5100 })))
        .await
        .expect("start cluster");
    wait_for_sleepers(&h, &m, 2).await;

    let outcome = h.sup.scale(id, 4).await.expect("scale up").unwrap();
    assert_eq!((outcome.from, outcome.to), (2, 4));
    assert_eq!(outcome.added, vec!["api-2", "api-3"]);
    assert!(outcome.removed.is_empty());

    wait_for_sleepers(&h, &m, 4).await;
    assert_eq!(names(&h).await, ["api", "api-0", "api-1", "api-2", "api-3"]);
    assert_eq!(
        db_rows(&h).await,
        ["api", "api-0", "api-1", "api-2", "api-3"]
    );
    for (idx, expected_port) in [(0, 5100), (1, 5101), (2, 5102), (3, 5103)] {
        let info = show_app(&h, &format!("api-{idx}")).await;
        assert_eq!(info.spec.port, Some(expected_port));
        assert_eq!(
            info.spec.env.get("PORT").map(String::as_str),
            Some(expected_port.to_string().as_str())
        );
        assert_eq!(info.state.status, AppStatus::Running);
    }
    let parent = show_app(&h, "api").await;
    assert_eq!(parent.spec.instances, 4);
    assert_eq!(parent.state.status, AppStatus::Running);

    h.stop("all").await.expect("stop all");
    wait_for_sleepers(&h, &m, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_down_removes_the_highest_instances_and_ends_their_processes() {
    let h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(&h, "web", &m, 4, json!({ "port": 5200 })))
        .await
        .expect("start cluster");
    wait_for_sleepers(&h, &m, 4).await;
    let pid0 = h.pid_of("web-0").await;
    let pid1 = h.pid_of("web-1").await;

    let outcome = h.sup.scale(id, 2).await.expect("scale down").unwrap();
    assert_eq!((outcome.from, outcome.to), (4, 2));
    assert_eq!(outcome.removed, vec!["web-3", "web-2"]);
    assert!(outcome.added.is_empty());

    wait_for_sleepers(&h, &m, 2).await;
    assert_eq!(names(&h).await, ["web", "web-0", "web-1"]);
    assert_eq!(db_rows(&h).await, ["web", "web-0", "web-1"]);
    assert_eq!(h.pid_of("web-0").await, pid0, "web-0 stays untouched");
    assert_eq!(h.pid_of("web-1").await, pid1, "web-1 stays untouched");
    assert_eq!(show_app(&h, "web").await.spec.instances, 2);

    h.stop("all").await.expect("stop all");
    wait_for_sleepers(&h, &m, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_to_the_same_count_changes_nothing() {
    let h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(&h, "same", &m, 2, json!({})))
        .await
        .expect("start");
    wait_for_sleepers(&h, &m, 2).await;
    let pid0 = h.pid_of("same-0").await;
    let pid1 = h.pid_of("same-1").await;

    let outcome = h.sup.scale(id, 2).await.expect("scale noop").unwrap();
    assert_eq!((outcome.from, outcome.to), (2, 2));
    assert!(outcome.added.is_empty() && outcome.removed.is_empty());
    assert_eq!(h.pid_of("same-0").await, pid0);
    assert_eq!(h.pid_of("same-1").await, pid1);

    h.stop("all").await.expect("stop all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_a_stopped_cluster_creates_stopped_instances() {
    let h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(&h, "parked", &m, 2, json!({ "port": 5300 })))
        .await
        .expect("start");
    wait_for_sleepers(&h, &m, 2).await;
    h.stop("parked").await.expect("stop cluster");
    h.wait_status("parked", AppStatus::Stopped).await;
    wait_for_sleepers(&h, &m, 0).await;

    let outcome = h.sup.scale(id, 4).await.expect("scale stopped").unwrap();
    assert_eq!((outcome.from, outcome.to), (2, 4));
    assert_eq!(outcome.added, vec!["parked-2", "parked-3"]);
    assert_eq!(
        names(&h).await,
        ["parked", "parked-0", "parked-1", "parked-2", "parked-3"]
    );
    assert!(sleepers(&m).is_empty(), "stopped cluster starts nothing");
    for idx in 0..4 {
        assert_eq!(
            h.state(&format!("parked-{idx}")).await.status,
            AppStatus::Stopped
        );
    }
    assert_eq!(h.state("parked").await.status, AppStatus::Stopped);

    // Starting the scaled cluster with the new count starts all 4 instances.
    h.start(cluster(&h, "parked", &m, 4, json!({ "port": 5300 })))
        .await
        .expect("start scaled cluster");
    wait_for_sleepers(&h, &m, 4).await;
    h.stop("all").await.expect("stop all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_refuses_a_single_app_zero_and_too_many() {
    let h = Harness::new().await;
    let m = h.marker();
    let single_id = h
        .start(h.cmd("solo", &format!("exec sleep {m}")))
        .await
        .expect("start solo");
    let err = h.sup.scale(single_id, 2).await.expect_err("single app");
    assert!(matches!(err, Error::InvalidSpec(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("'solo' is a single app; scale applies to clusters"),
        "{err}"
    );

    let cluster_id = h
        .start(cluster(&h, "pool", &m, 2, json!({ "port": 65534 })))
        .await
        .expect("start pool");

    let zero = h.sup.scale(cluster_id, 0).await.expect_err("zero");
    assert!(matches!(zero, Error::InvalidSpec(_)), "{zero:?}");

    let too_many = h
        .sup
        .scale(cluster_id, oxidepm_core::validate::MAX_INSTANCES + 1)
        .await
        .expect_err("too many");
    assert!(matches!(too_many, Error::InvalidSpec(_)), "{too_many:?}");

    // Base port 65534 fits 2 instances (65534, 65535), not 3.
    let overflow = h
        .sup
        .scale(cluster_id, 3)
        .await
        .expect_err("base port overflow");
    assert!(matches!(overflow, Error::InvalidSpec(_)), "{overflow:?}");

    h.stop("all").await.expect("stop all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_respects_the_port_range() {
    let h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(
            &h,
            "ranged",
            &m,
            2,
            json!({ "port_range": [5400, 5402] }),
        ))
        .await
        .expect("start ranged");

    // 3 fits (5400, 5401, 5402)
    let ok = h.sup.scale(id, 3).await.expect("scale within range").unwrap();
    assert_eq!((ok.from, ok.to), (2, 3));
    assert_eq!(show_app(&h, "ranged-2").await.spec.port, Some(5402));

    // 4 exceeds range size 3
    let err = h.sup.scale(id, 4).await.expect_err("exceeds range");
    assert!(matches!(err, Error::InvalidSpec(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("the port range of 'ranged' has room for 3 instances"),
        "{err}"
    );
    assert_eq!(names(&h).await, ["ranged", "ranged-0", "ranged-1", "ranged-2"]);

    h.stop("all").await.expect("stop all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_survives_a_daemon_restart_and_resurrect() {
    let mut h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(&h, "persist", &m, 2, json!({ "port": 5500 })))
        .await
        .expect("start");
    wait_for_sleepers(&h, &m, 2).await;

    h.sup.scale(id, 3).await.expect("scale to 3");
    wait_for_sleepers(&h, &m, 3).await;
    h.sup.save(false).await.expect("save");

    // Daemon restart + resurrect keeps all 3 instances.
    h.restart_daemon().await;
    assert!(sleepers(&m).is_empty());
    h.sup.resurrect().await.expect("resurrect after restart");
    wait_for_sleepers(&h, &m, 3).await;
    assert_eq!(
        names(&h).await,
        ["persist", "persist-0", "persist-1", "persist-2"]
    );
    assert_eq!(show_app(&h, "persist").await.spec.instances, 3);

    // Delete all and resurrect from saved.json recreates 3 instances.
    h.delete("all").await.expect("delete all");
    wait_for_sleepers(&h, &m, 0).await;
    h.sup.resurrect().await.expect("resurrect from saved.json");
    wait_for_sleepers(&h, &m, 3).await;
    assert_eq!(
        names(&h).await,
        ["persist", "persist-0", "persist-1", "persist-2"]
    );

    // Scaling down to 1 survives daemon restart as a cluster (can still scale back up).
    let id = show_app(&h, "persist").await.spec.id;
    h.sup.scale(id, 1).await.expect("scale down to 1");
    wait_for_sleepers(&h, &m, 1).await;
    h.restart_daemon().await;
    h.sup.resurrect().await.expect("resurrect 1-instance cluster");
    wait_for_sleepers(&h, &m, 1).await;
    assert_eq!(names(&h).await, ["persist", "persist-0"]);
    let id = show_app(&h, "persist").await.spec.id;
    h.sup.scale(id, 2).await.expect("scale 1-instance cluster back to 2");
    wait_for_sleepers(&h, &m, 2).await;
    assert_eq!(names(&h).await, ["persist", "persist-0", "persist-1"]);

    h.stop("all").await.expect("stop all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_up_failure_leaves_no_rows_and_no_processes() {
    let h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(&h, "rollback", &m, 2, json!({})))
        .await
        .expect("start");
    wait_for_sleepers(&h, &m, 2).await;

    // Make rollback-2 fail launch while rollback-3 can spawn: both must be rolled back.
    break_launch_of(&h, "rollback-2");

    let err = h
        .sup
        .scale(id, 4)
        .await
        .expect_err("scale up with blocked log should fail");
    assert!(!err.to_string().is_empty());

    wait_for_sleepers(&h, &m, 2).await;
    assert_eq!(names(&h).await, ["rollback", "rollback-0", "rollback-1"]);
    assert_eq!(db_rows(&h).await, ["rollback", "rollback-0", "rollback-1"]);
    assert_eq!(show_app(&h, "rollback").await.spec.instances, 2);

    h.stop("all").await.expect("stop all");
    wait_for_sleepers(&h, &m, 0).await;
}

#[test]
fn ai_scale_needs_ai_control_and_unprotected() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let mut spec = AppSpec::new(
        "svc".into(),
        Runtime::CMD,
        "sleep".into(),
        tmp.path().into(),
    );
    spec.args = vec!["300".into()];
    spec.instances = 2;
    assert_eq!(
        daemon.rpc(json!({"type": "start", "spec": spec}))["type"],
        "started"
    );

    let scale_req = json!({
        "type": "scale",
        "selector": {"by": "name", "value": "svc"},
        "instances": 3
    });

    // Without ai_control: refused on agent socket.
    let denied = daemon.rpc_on(&daemon.agent_socket(), "ai-1", Some("ai:bot"), scale_req.clone());
    assert_eq!(denied["response"]["type"], "error", "{denied}");
    assert_eq!(denied["response"]["code"], "E_POLICY_DENIED", "{denied}");

    // Enable both ai_control and protected: protected wins.
    assert_eq!(
        daemon.rpc(json!({
            "type": "set_policy",
            "selector": {"by": "name", "value": "svc"},
            "protected": true,
            "ai_control": true
        }))["type"],
        "policy_set"
    );
    let protected =
        daemon.rpc_on(&daemon.agent_socket(), "ai-2", Some("ai:bot"), scale_req.clone());
    assert_eq!(protected["response"]["type"], "error", "{protected}");
    assert_eq!(protected["response"]["code"], "E_PROTECTED", "{protected}");

    // Unprotect while keeping ai_control: allowed.
    assert_eq!(
        daemon.rpc(json!({
            "type": "set_policy",
            "selector": {"by": "name", "value": "svc"},
            "protected": false,
            "ai_control": true
        }))["type"],
        "policy_set"
    );
    let allowed = daemon.rpc_on(&daemon.agent_socket(), "ai-3", Some("ai:bot"), scale_req);
    assert_eq!(allowed["response"]["type"], "scaled", "{allowed}");
    assert_eq!(allowed["response"]["from"], 2, "{allowed}");
    assert_eq!(allowed["response"]["to"], 3, "{allowed}");

    // Newly created instance inherits ai_control=true, protected=false.
    let show = daemon.rpc(json!({
        "type": "show",
        "selector": {"by": "name", "value": "svc-2"}
    }));
    assert_eq!(show["app"]["spec"]["ai_control"], true, "{show}");
    assert_eq!(show["app"]["spec"]["protected"], false, "{show}");

    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
}

#[test]
fn scale_is_audited() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let daemon = DaemonProc::spawn(&home);
    let mut spec = AppSpec::new(
        "aud".into(),
        Runtime::CMD,
        "sleep".into(),
        tmp.path().into(),
    );
    spec.args = vec!["300".into()];
    spec.instances = 2;
    assert_eq!(
        daemon.rpc(json!({"type": "start", "spec": spec}))["type"],
        "started"
    );

    let reply = daemon.rpc(json!({
        "type": "scale",
        "selector": {"by": "name", "value": "aud"},
        "instances": 3
    }));
    assert_eq!(reply["type"], "scaled", "{reply}");

    let audit_file = home.join("audit/audit.jsonl");
    let deadline = Instant::now() + common::WAIT_CAP;
    let (decision, result) = loop {
        let records: Vec<Value> = std::fs::read_to_string(&audit_file)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let dec = records
            .iter()
            .find(|r| r["phase"] == "decision" && r["op"] == "scale")
            .cloned();
        let res = dec.as_ref().and_then(|d| {
            let req = d["req"].as_str()?;
            records
                .iter()
                .find(|r| r["phase"] == "result" && r["req"].as_str() == Some(req))
                .cloned()
        });
        if let (Some(d), Some(r)) = (dec, res) {
            break (d, r);
        }
        assert!(Instant::now() < deadline, "scale audit record missing");
        std::thread::sleep(Duration::from_millis(25));
    };

    assert_eq!(decision["tier"], "caution");
    assert_eq!(decision["decision"], "allow");
    assert_eq!(decision["selector"], "aud");
    let targets = decision["targets"].as_array().unwrap();
    assert!(
        targets.iter().any(|t| t["name"] == "aud"),
        "targets should include cluster: {decision}"
    );
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["changed"], 1, "{result}");

    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
}

#[test]
fn scale_with_a_hold_refuses_up_but_allows_down() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let mut spec = AppSpec::new(
        "held".into(),
        Runtime::CMD,
        "sleep".into(),
        tmp.path().into(),
    );
    spec.args = vec!["300".into()];
    spec.instances = 3;
    assert_eq!(
        daemon.rpc(json!({"type": "start", "spec": spec}))["type"],
        "started"
    );
    assert_eq!(
        daemon.rpc(json!({
            "type": "set_hold",
            "app": {"by": "name", "value": "held"},
            "reason": "maintenance"
        }))["type"],
        "ok"
    );

    let up = daemon.rpc(json!({
        "type": "scale",
        "selector": {"by": "name", "value": "held"},
        "instances": 4
    }));
    assert_eq!(up["type"], "error", "{up}");
    assert_eq!(up["code"], "E_BUSY", "{up}");
    assert!(
        up["message"].as_str().unwrap_or_default().contains("held"),
        "{up}"
    );

    let down = daemon.rpc(json!({
        "type": "scale",
        "selector": {"by": "name", "value": "held"},
        "instances": 2
    }));
    assert_eq!(down["type"], "scaled", "{down}");
    assert_eq!(down["from"], 3);
    assert_eq!(down["to"], 2);

    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_orphans_after_any_scale() {
    let h = Harness::new().await;
    let m = h.marker();
    let id = h
        .start(cluster(&h, "clean", &m, 2, json!({})))
        .await
        .expect("start");
    wait_for_sleepers(&h, &m, 2).await;

    h.sup.scale(id, 4).await.expect("scale up");
    wait_for_sleepers(&h, &m, 4).await;

    h.sup.scale(id, 1).await.expect("scale down to 1");
    wait_for_sleepers(&h, &m, 1).await;

    break_launch_of(&h, "clean-1");
    let _ = h.sup.scale(id, 3).await.expect_err("failed scale up");
    wait_for_sleepers(&h, &m, 1).await;

    h.delete("clean").await.expect("delete");
    wait_for_sleepers(&h, &m, 0).await;
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn live_sleepers(marker: &str) -> Vec<u32> {
    Harness::procs_with_cmdline(&format!("sleep {marker}"))
}

#[test]
fn concurrent_scale_and_restart_leave_one_process_per_instance() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let marker = format!("301.{:05}99", std::process::id() % 100_000);
    let mut spec = AppSpec::new(
        "stress".into(),
        Runtime::CMD,
        "sh".into(),
        tmp.path().into(),
    );
    spec.args = vec!["-c".into(), format!("exec sleep {marker}")];
    spec.instances = 2;
    assert_eq!(
        daemon.rpc(json!({"type": "start", "spec": spec}))["type"],
        "started"
    );

    let seed = 0x5CA1_E001u64;
    let mut rng = Rng(seed);
    let rounds = 20usize;
    let expected_codes = ["E_APP_NOT_FOUND", "E_APP_EXISTS", "E_CANCELLED", "E_BUSY"];

    for round in 0..rounds {
        let target = (rng.below(4) + 1) as u32;
        let restart_first = rng.below(2) == 0;
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            let d1 = &daemon;
            let d2 = &daemon;
            let b1 = &barrier;
            let b2 = &barrier;
            let t1 = scope.spawn(move || {
                b1.wait();
                if restart_first {
                    d1.rpc(json!({
                        "type": "restart",
                        "selector": {"by": "name", "value": "stress"}
                    }))
                } else {
                    d1.rpc(json!({
                        "type": "scale",
                        "selector": {"by": "name", "value": "stress"},
                        "instances": target
                    }))
                }
            });
            let t2 = scope.spawn(move || {
                b2.wait();
                if restart_first {
                    d2.rpc(json!({
                        "type": "scale",
                        "selector": {"by": "name", "value": "stress"},
                        "instances": target
                    }))
                } else {
                    d2.rpc(json!({
                        "type": "restart",
                        "selector": {"by": "name", "value": "stress"}
                    }))
                }
            });
            for reply in [t1.join().unwrap(), t2.join().unwrap()] {
                if reply["type"] == "error" {
                    let code = reply["code"].as_str().unwrap_or_default();
                    assert!(
                        expected_codes.contains(&code),
                        "seed={seed:#x} round={round}: unexpected error {reply}"
                    );
                }
            }
        });
    }

    // Settle and verify invariants: every registered instance has 1 live process and PIDs match.
    let deadline = Instant::now() + common::WAIT_CAP;
    loop {
        let status = daemon.rpc(json!({"type": "status"}));
        let apps = status["apps"].as_array().unwrap();
        let instances: Vec<&Value> = apps
            .iter()
            .filter(|a| a["spec"]["name"].as_str().unwrap_or_default().starts_with("stress-"))
            .collect();
        let pids: BTreeSet<u32> = instances
            .iter()
            .filter_map(|a| a["state"]["pid"].as_u64().map(|p| p as u32))
            .collect();
        let live: BTreeSet<u32> = live_sleepers(&marker).into_iter().collect();
        let all_running = !instances.is_empty()
            && instances.iter().all(|a| a["state"]["status"] == "running");
        if all_running && pids.len() == instances.len() && pids == live {
            let parent = apps
                .iter()
                .find(|a| a["spec"]["name"] == "stress")
                .expect("cluster parent present");
            assert_eq!(parent["spec"]["instances"].as_u64(), Some(instances.len() as u64));
            let snap = daemon.rpc(json!({"type": "status_snapshot"}));
            let snap_map: BTreeMap<String, Option<u64>> = snap["apps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| (r["name"].as_str().unwrap().to_string(), r["pid"].as_u64()))
                .collect();
            for inst in &instances {
                let name = inst["spec"]["name"].as_str().unwrap();
                assert_eq!(snap_map.get(name).copied().flatten(), inst["state"]["pid"].as_u64());
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "seed={seed:#x}: instances={instances:?}, live={live:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
    let _ = Path::new("");
}
