//! Concurrency stress over the daemon socket: several clients run start, stop, restart, reload,
//! delete and hold requests on the same and on different apps at once.
//!
//! Every client uses its own connection per request, so the daemon sees genuinely parallel
//! requests. The checks are made once the clients are done and the daemon is quiet: no child is
//! left behind, a registered app that is running has exactly one child and it is the one the
//! registry reports, `status` and `status_snapshot` agree, holds are neither lost nor invented,
//! the daemon did not exit or panic, and every request was answered (a request that is not
//! answered within the read cap fails the test). Nothing waits on a fixed delay: the tests wait
//! for conditions, with a cap.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant};

use common::daemon::DaemonProc;
use oxidepm_core::{AppSpec, Runtime};
use serde_json::{json, Value};
use tempfile::TempDir;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Small deterministic generator: a failing run can be repeated from the seed in the message.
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

/// One app of a test: its name, the unique duration its child sleeps for, its spec.
struct App {
    name: String,
    marker: String,
    spec: AppSpec,
}

impl App {
    fn new(dir: &Path, name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let marker = format!("300.{:05}{:03}", std::process::id() % 100_000, n % 1000);
        let mut spec = AppSpec::new(name.into(), Runtime::CMD, "sh".into(), dir.into());
        spec.args = vec![
            "-c".into(),
            format!("echo spawn >> {name}.spawns; exec sleep {marker}"),
        ];
        Self {
            name: name.into(),
            marker,
            spec,
        }
    }

    fn selector(&self) -> Value {
        json!({"by":"name","value":self.name})
    }
}

fn apps(dir: &Path, prefix: &str, count: usize) -> Vec<App> {
    (0..count)
        .map(|i| App::new(dir, &format!("{prefix}-{i}")))
        .collect()
}

/// Live (not zombie) processes whose command is `sleep <marker>`.
fn live(marker: &str) -> Vec<u32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
        if args.len() < 2 || !args[0].ends_with(b"sleep") || args[1] != marker.as_bytes() {
            continue;
        }
        let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit_once(')')
                    .map(|(_, rest)| rest.trim_start().starts_with('Z'))
            })
            .unwrap_or(true);
        if !zombie {
            found.push(pid);
        }
    }
    found
}

fn wait_until<T>(what: &str, mut probe: impl FnMut() -> Result<T, String>) -> T {
    let deadline = Instant::now() + common::WAIT_CAP;
    loop {
        match probe() {
            Ok(value) => return value,
            Err(last) => {
                assert!(Instant::now() < deadline, "{what}: {last}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn spawns(dir: &Path, name: &str) -> usize {
    std::fs::read_to_string(dir.join(format!("{name}.spawns"))).map_or(0, |s| s.lines().count())
}

// ---- requests ----------------------------------------------------------------------------

/// Errors that a race between clients legitimately produces.
const EXPECTED_CODES: [&str; 4] = ["E_APP_NOT_FOUND", "E_APP_EXISTS", "E_CANCELLED", "E_BUSY"];

/// Every reply is typed; an error carries a code, and a code that means a fault in the daemon
/// (internal, timeout, database, I/O) is never an acceptable outcome of a race.
fn checked(what: &str, reply: Value) -> Value {
    let kind = reply["type"].as_str().unwrap_or_default();
    assert!(!kind.is_empty(), "{what}: untyped reply {reply}");
    for code in error_codes(&reply) {
        assert!(
            EXPECTED_CODES.contains(&code.as_str()),
            "{what}: unexpected error {reply}"
        );
    }
    reply
}

/// The error codes in a reply: its own, and those of the per-app results a verb on a selector
/// answers with (`items[].result`).
fn error_codes(reply: &Value) -> Vec<String> {
    let mut codes = Vec::new();
    if reply["type"] == "error" {
        codes.push(reply["code"].as_str().unwrap_or_default().to_string());
    }
    for item in reply["items"].as_array().into_iter().flatten() {
        let result = &item["result"];
        if result["outcome"] == "err" {
            codes.push(result["code"].as_str().unwrap_or_default().to_string());
        }
    }
    codes
}

fn is_error(reply: &Value, code: &str) -> bool {
    error_codes(reply).iter().any(|c| c == code)
}

fn call(d: &DaemonProc, what: &str, request: Value) -> Value {
    checked(what, d.rpc(request))
}

fn by_name(d: &DaemonProc, op: &str, app: &App) -> Value {
    call(
        d,
        &format!("{op} {}", app.name),
        json!({"type":op,"selector":app.selector()}),
    )
}

fn start(d: &DaemonProc, app: &App) -> Value {
    call(
        d,
        &format!("start {}", app.name),
        json!({"type":"start","spec":app.spec}),
    )
}

fn hold(d: &DaemonProc, app: &App, reason: &str) -> Value {
    call(
        d,
        &format!("set_hold {}", app.name),
        json!({"type":"set_hold","app":app.selector(),"reason":reason}),
    )
}

fn release(d: &DaemonProc, app: &App) -> Value {
    call(
        d,
        &format!("clear_hold {}", app.name),
        json!({"type":"clear_hold","app":app.selector()}),
    )
}

fn snapshot_rows(d: &DaemonProc) -> Vec<Value> {
    let reply = d.rpc(json!({"type":"status_snapshot"}));
    assert_eq!(reply["type"], "status_snapshot", "{reply}");
    reply["apps"].as_array().expect("apps").clone()
}

fn row(d: &DaemonProc, name: &str) -> Option<Value> {
    snapshot_rows(d).into_iter().find(|row| row["name"] == name)
}

/// (name, pid, state) of every app as `status` reports it.
fn status_rows(d: &DaemonProc) -> Vec<(String, Option<u64>, String)> {
    let reply = d.rpc(json!({"type":"status"}));
    assert_eq!(reply["type"], "status", "{reply}");
    reply["apps"]
        .as_array()
        .expect("apps")
        .iter()
        .map(|a| {
            (
                a["spec"]["name"].as_str().unwrap().to_string(),
                a["state"]["pid"].as_u64(),
                a["state"]["status"].as_str().unwrap_or("?").to_string(),
            )
        })
        .collect()
}

// ---- random operations ---------------------------------------------------------------------

const OPS: [&str; 10] = [
    "start", "start", "stop", "restart", "reload", "delete", "hold", "release", "status", "show",
];

fn random_op(d: &DaemonProc, rng: &mut Rng, targets: &[App]) {
    let app = &targets[rng.below(targets.len())];
    match OPS[rng.below(OPS.len())] {
        "start" => {
            start(d, app);
        }
        "hold" => {
            hold(d, app, "Maintenance");
        }
        "release" => {
            release(d, app);
        }
        "status" => {
            snapshot_rows(d);
        }
        op => {
            by_name(d, op, app);
        }
    }
}

/// Run `clients` threads at once, each making `ops` random requests over `targets`.
fn churn(d: &DaemonProc, seed: u64, clients: usize, ops: usize, targets: &[App]) {
    let barrier = Barrier::new(clients);
    std::thread::scope(|scope| {
        for client in 0..clients {
            let barrier = &barrier;
            scope.spawn(move || {
                let mut rng = Rng(seed ^ ((client as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)));
                barrier.wait();
                for _ in 0..ops {
                    random_op(d, &mut rng, targets);
                }
            });
        }
    });
}

/// Release every hold, then wait until each app is at rest and the three views agree: a running
/// app has exactly one child and it is the registered pid, any other app has no child at all.
fn settle(d: &mut DaemonProc, targets: &[App]) {
    for app in targets {
        release(d, app);
    }
    wait_until("apps at rest", || {
        let rows = snapshot_rows(d);
        for app in targets {
            let children = live(&app.marker);
            match rows.iter().find(|r| r["name"] == app.name) {
                Some(r) if r["state"] == "running" => {
                    let pid = r["pid"].as_u64().map(|p| p as u32);
                    if children.len() != 1 || Some(children[0]) != pid {
                        return Err(format!(
                            "{} is running as {pid:?} but its children are {children:?}",
                            app.name
                        ));
                    }
                }
                Some(r) if r["state"] == "stopped" => {
                    if !children.is_empty() {
                        return Err(format!("{} is stopped but has {children:?}", app.name));
                    }
                }
                Some(r) => return Err(format!("{} is still {}", app.name, r["state"])),
                None => {
                    if !children.is_empty() {
                        return Err(format!("{} is deleted but has {children:?}", app.name));
                    }
                }
            }
        }
        Ok(())
    });
    // The two status views agree with each other.
    let from_status: BTreeMap<String, Option<u64>> = status_rows(d)
        .into_iter()
        .map(|(name, pid, _)| (name, pid))
        .collect();
    let from_snapshot: BTreeMap<String, Option<u64>> = snapshot_rows(d)
        .into_iter()
        .map(|r| (r["name"].as_str().unwrap().to_string(), r["pid"].as_u64()))
        .collect();
    assert_eq!(from_status, from_snapshot, "status and snapshot disagree");
    assert_alive(d);
}

fn assert_alive(d: &mut DaemonProc) {
    assert!(d.try_exit().is_none(), "the daemon exited: {}", d.stderr());
    let stderr = d.stderr();
    assert!(
        !stderr.contains("panicked"),
        "the daemon panicked: {stderr}"
    );
    assert_eq!(d.rpc(json!({"type":"ping"}))["type"], "pong");
}

/// Delete everything and make sure nothing is left running.
fn clean_up(d: &mut DaemonProc, targets: &[App]) {
    for app in targets {
        release(d, app);
        by_name(d, "delete", app);
    }
    wait_until("no children after delete", || {
        for app in targets {
            let children = live(&app.marker);
            if !children.is_empty() {
                return Err(format!("{} left {children:?}", app.name));
            }
        }
        Ok(())
    });
    assert!(snapshot_rows(d).is_empty(), "registry not empty");
    assert_alive(d);
}

fn daemon(tmp: &TempDir) -> DaemonProc {
    let d = DaemonProc::spawn(&tmp.path().join("home"));
    d.wait_for_boot();
    d
}

// ---- scenarios -------------------------------------------------------------------------------

#[test]
fn mixed_verbs_on_one_app_from_many_clients() {
    let tmp = TempDir::new().unwrap();
    let mut d = daemon(&tmp);
    let targets = apps(tmp.path(), "solo", 1);
    for seed in [1u64, 2, 3] {
        churn(&d, seed, 6, 30, &targets);
        settle(&mut d, &targets);
    }
    // After the storm the app still works: it can be started and stopped normally.
    start(&d, &targets[0]);
    wait_until("running", || {
        row(&d, "solo-0")
            .filter(|r| r["state"] == "running")
            .map(|_| ())
            .ok_or_else(|| "not running".to_string())
    });
    assert_eq!(by_name(&d, "stop", &targets[0])["type"], "stopped");
    settle(&mut d, &targets);
    clean_up(&mut d, &targets);
}

#[test]
fn mixed_verbs_on_many_apps_with_readers() {
    let tmp = TempDir::new().unwrap();
    let mut d = daemon(&tmp);
    let targets = apps(tmp.path(), "many", 8);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            // Readers are always answered, and never show one name twice.
            let mut reads = 0;
            while !done.load(Ordering::SeqCst) || reads < 3 {
                for names in [
                    snapshot_rows(&d)
                        .iter()
                        .map(|r| r["name"].as_str().unwrap().to_string())
                        .collect::<Vec<_>>(),
                    status_rows(&d).into_iter().map(|r| r.0).collect(),
                ] {
                    let unique: BTreeSet<_> = names.iter().collect();
                    assert_eq!(unique.len(), names.len(), "duplicate rows: {names:?}");
                }
                reads += 1;
            }
        });
        churn(&d, 11, 4, 40, &targets);
        done.store(true, Ordering::SeqCst);
        reader.join().unwrap();
    });
    settle(&mut d, &targets);
    clean_up(&mut d, &targets);
}

#[test]
fn restart_storm_on_one_app_leaves_one_child() {
    let tmp = TempDir::new().unwrap();
    let mut d = daemon(&tmp);
    let targets = apps(tmp.path(), "storm", 1);
    let app = &targets[0];
    assert_eq!(start(&d, app)["type"], "started");
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..8 {
                    let reply = by_name(&d, "restart", app);
                    assert_eq!(reply["type"], "restarted", "{reply}");
                }
            });
        }
    });
    settle(&mut d, &targets);
    let r = row(&d, "storm-0").expect("the app is still registered");
    assert_eq!(r["state"], "running", "{r}");
    assert_eq!(live(&app.marker).len(), 1);
    assert_eq!(
        r["pid"].as_u64().map(|p| p as u32),
        Some(live(&app.marker)[0])
    );
    clean_up(&mut d, &targets);
}

#[test]
fn start_and_delete_race_on_one_name() {
    let tmp = TempDir::new().unwrap();
    let mut d = daemon(&tmp);
    let targets = apps(tmp.path(), "flip", 1);
    let app = &targets[0];
    let barrier = Barrier::new(6);
    std::thread::scope(|scope| {
        for client in 0..6 {
            let barrier = &barrier;
            let d = &d;
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..15 {
                    if client % 2 == 0 {
                        start(d, app);
                    } else {
                        by_name(d, "delete", app);
                    }
                }
            });
        }
    });
    settle(&mut d, &targets);
    // A name that survived the race is registered once.
    let rows: Vec<_> = snapshot_rows(&d);
    assert!(rows.len() <= 1, "{rows:?}");
    clean_up(&mut d, &targets);
}

#[test]
fn a_hold_keeps_a_stopped_app_down_under_load_and_release_launches_once() {
    let tmp = TempDir::new().unwrap();
    let mut d = daemon(&tmp);
    let targets = apps(tmp.path(), "parked", 1);
    let app = &targets[0];
    assert_eq!(start(&d, app)["type"], "started");
    wait_until("first launch", || {
        (spawns(tmp.path(), &app.name) == 1)
            .then_some(())
            .ok_or_else(|| "not launched".into())
    });
    assert_eq!(by_name(&d, "stop", app)["type"], "stopped");
    assert_eq!(hold(&d, app, "Maintenance")["type"], "ok");
    let barrier = Barrier::new(6);
    std::thread::scope(|scope| {
        for client in 0..6 {
            let barrier = &barrier;
            let d = &d;
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..12 {
                    match client % 3 {
                        0 => {
                            start(d, app);
                        }
                        1 => {
                            by_name(d, "restart", app);
                        }
                        _ => {
                            by_name(d, "reload", app);
                        }
                    }
                }
            });
        }
    });
    let r = row(&d, "parked-0").expect("registered");
    assert_eq!(r["hold_reason"], "Maintenance", "the hold was lost: {r}");
    assert!(r["pid"].is_null(), "{r}");
    assert_eq!(spawns(tmp.path(), &app.name), 1, "a held app launched");
    assert!(live(&app.marker).is_empty());
    assert_eq!(release(&d, app)["type"], "ok");
    wait_until("launch after release", || {
        (spawns(tmp.path(), &app.name) == 2
            && row(&d, "parked-0").is_some_and(|r| r["state"] == "running"))
        .then_some(())
        .ok_or_else(|| format!("spawns {}", spawns(tmp.path(), &app.name)))
    });
    // One more round trip, then the count must still be one launch for the release.
    snapshot_rows(&d);
    assert_eq!(spawns(tmp.path(), &app.name), 2);
    settle(&mut d, &targets);
    clean_up(&mut d, &targets);
}

#[test]
fn holds_are_not_lost_while_other_apps_churn() {
    let tmp = TempDir::new().unwrap();
    let mut d = daemon(&tmp);
    let owned = apps(tmp.path(), "owned", 4);
    let busy = apps(tmp.path(), "busy", 3);
    for app in &owned {
        assert_eq!(start(&d, app)["type"], "started");
    }
    let pids: Vec<Value> = owned
        .iter()
        .map(|app| {
            wait_until("owned app running", || {
                row(&d, &app.name)
                    .filter(|r| r["state"] == "running")
                    .map(|r| r["pid"].clone())
                    .ok_or_else(|| "not running".to_string())
            })
        })
        .collect();
    let barrier = Barrier::new(owned.len() + 2);
    std::thread::scope(|scope| {
        for (i, app) in owned.iter().enumerate() {
            let (barrier, d, pid) = (&barrier, &d, &pids[i]);
            scope.spawn(move || {
                barrier.wait();
                for round in 0..10 {
                    let reason = format!("hold {i} round {round}");
                    assert_eq!(hold(d, app, &reason)["type"], "ok");
                    // The hold is visible, the child is untouched, and a restart is refused.
                    let r = row(d, &app.name).expect("registered");
                    assert_eq!(r["hold_reason"], reason.as_str(), "lost hold: {r}");
                    assert_eq!(&r["pid"], pid, "{r}");
                    let restart = by_name(d, "restart", app);
                    assert!(is_error(&restart, "E_BUSY"), "{restart}");
                    assert_eq!(release(d, app)["type"], "ok");
                    let r = row(d, &app.name).expect("registered");
                    assert!(r["hold_reason"].is_null(), "hold not cleared: {r}");
                    assert_eq!(&r["pid"], pid, "{r}");
                }
            });
        }
        for client in 0..2 {
            let (barrier, d, busy) = (&barrier, &d, &busy);
            scope.spawn(move || {
                let mut rng = Rng(0xC0FFEE + client);
                barrier.wait();
                for _ in 0..40 {
                    random_op(d, &mut rng, busy);
                }
            });
        }
    });
    let all: Vec<App> = owned.into_iter().chain(busy).collect();
    settle(&mut d, &all);
    clean_up(&mut d, &all);
}

#[test]
fn stopping_everything_wins_over_clients_that_keep_starting() {
    let tmp = TempDir::new().unwrap();
    let mut d = daemon(&tmp);
    let targets = apps(tmp.path(), "all", 6);
    for app in &targets {
        start(&d, app);
    }
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        for client in 0..3 {
            let (barrier, d, targets) = (&barrier, &d, &targets);
            scope.spawn(move || {
                let mut rng = Rng(77 + client);
                barrier.wait();
                for _ in 0..30 {
                    let app = &targets[rng.below(targets.len())];
                    if rng.below(2) == 0 {
                        start(d, app);
                    } else {
                        by_name(d, "restart", app);
                    }
                }
            });
        }
        let (barrier, d) = (&barrier, &d);
        scope.spawn(move || {
            barrier.wait();
            for _ in 0..10 {
                let reply = call(
                    d,
                    "stop all",
                    json!({"type":"stop","selector":{"by":"all"}}),
                );
                assert_eq!(reply["type"], "stopped", "{reply}");
            }
        });
    });
    // The clients are done: one last stop must leave nothing running.
    let last = call(
        &d,
        "stop all",
        json!({"type":"stop","selector":{"by":"all"}}),
    );
    assert_eq!(last["type"], "stopped", "{last}");
    assert!(error_codes(&last).is_empty(), "{last}");
    wait_until("everything stopped", || {
        for app in &targets {
            let children = live(&app.marker);
            if !children.is_empty() {
                return Err(format!("{} still has {children:?}", app.name));
            }
        }
        if let Some(r) = snapshot_rows(&d).iter().find(|r| r["state"] != "stopped") {
            return Err(format!("not stopped: {r}"));
        }
        Ok(())
    });
    settle(&mut d, &targets);
    clean_up(&mut d, &targets);
}
