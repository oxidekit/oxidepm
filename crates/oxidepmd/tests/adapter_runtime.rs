//! Test runtime adapters, missing-adapter errors and persisted launch plans in private homes.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::daemon::DaemonProc;
use common::fixture::{install, pid_alive, InstallSpec, Installed};
use common::*;
use oxidepm_core::{AppSpec, AppStatus, Runtime};
use serde_json::{json, Value};
use sqlx::Row;
use tempfile::TempDir;

/// `(name, mode column, spec_json)` of every row of `state.db`, read while no daemon writes.
async fn rows(h: &Harness) -> Vec<(String, String, String)> {
    let db = oxidepm_db::Database::new(&h.paths.db())
        .await
        .expect("open the database");
    let rows = sqlx::query("SELECT name, mode, spec_json FROM apps ORDER BY id")
        .fetch_all(db.pool())
        .await
        .expect("read the rows");
    db.close().await;
    rows.iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

/// The stored bytes of a spec still use the key `mode` and the old runtime strings: a database
/// written before the `Runtime` type is read by it, and one written by it is read by an older
/// build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spec_json_still_uses_the_mode_key() {
    let mut h = Harness::new().await;
    let m = h.marker();
    h.start(h.cmd("sj-app", &format!("exec sleep {m}")))
        .await
        .expect("start");
    h.shutdown().await;

    let stored = rows(&h).await;
    assert_eq!(stored.len(), 1);
    let (name, column, json) = &stored[0];
    assert_eq!(name, "sj-app");
    assert_eq!(column, "cmd", "the column keeps the old string");
    let value: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(value["mode"], "cmd");
    assert!(value.get("runtime").is_none(), "no second key: {json}");
    assert!(
        json.contains("\"mode\":\"cmd\""),
        "the bytes are the old ones: {json}"
    );

    // a row written by the build before the type change (same bytes) loads, and the app is back
    h.start_daemon().await;
    let info = h
        .status()
        .await
        .into_iter()
        .find(|i| i.spec.name == "sj-app")
        .expect("loaded");
    assert_eq!(info.spec.mode.as_str(), "cmd");
    assert_eq!(
        h.sup.resurrect_report().await.expect("resurrect").started,
        1
    );
    h.pid_of("sj-app").await;
    h.stop("sj-app").await.expect("stop");
}

/// A stored spec that is not JSON stays exactly as it is: no migration touches it, the daemon
/// boots, and the other apps come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migration_leaves_unparsable_spec_rows_alone() {
    let mut h = Harness::new().await;
    let m = h.marker();
    h.start(h.cmd("mg-good", &format!("exec sleep {m}")))
        .await
        .expect("start good");
    h.start(h.cmd("mg-bad", "exec sleep 306.2"))
        .await
        .expect("start bad");
    h.shutdown().await;

    let db = oxidepm_db::Database::new(&h.paths.db())
        .await
        .expect("open the database");
    sqlx::query("UPDATE apps SET spec_json = '{ not json' WHERE name = 'mg-bad'")
        .execute(db.pool())
        .await
        .expect("corrupt the row");
    db.close().await;
    std::fs::remove_file(h.paths.saved()).expect("remove saved.json");

    h.start_daemon().await;
    assert_eq!(h.state("mg-bad").await.status, AppStatus::Errored);
    assert_eq!(
        h.sup
            .resurrect_report()
            .await
            .expect("the boot goes on")
            .started,
        1
    );
    h.pid_of("mg-good").await;
    h.shutdown().await;

    let bad = rows(&h)
        .await
        .into_iter()
        .find(|r| r.0 == "mg-bad")
        .expect("the row is still there");
    assert_eq!(bad.2, "{ not json", "the bytes were not rewritten");
    assert_eq!(bad.1, "cmd");
}

// ---- the runtime adapter -------------------------------------------------------------

/// The runtime the fixture adapter provides. No built-in runner has this name.
const RT: &str = "fixrt";
const ADAPTER: &str = "runtime-fixture";

static MARKERS: AtomicU32 = AtomicU32::new(0);

/// A `sleep` duration that nothing else on the machine uses.
fn marker() -> String {
    format!(
        "312.{:05}{:02}",
        std::process::id() % 100_000,
        MARKERS.fetch_add(1, Ordering::SeqCst) % 100
    )
}

/// A daemon with the fixture installed as the provider of `fixrt`, its script, and a work
/// directory. Apps still running are stopped when it is dropped.
struct Rt {
    /// `None` only while a reboot replaces it.
    daemon_slot: Option<DaemonProc>,
    /// Keep the directory available while the daemon handle cleans up.
    _tmp: TempDir,
    inst: Installed,
    home: PathBuf,
    work: PathBuf,
    env: Vec<(String, String)>,
}

fn runtime_rig(
    script: impl FnOnce(&Path) -> Value,
    programs: &[&str],
    env_set: &[&str],
    env: &[(&str, &str)],
) -> Rt {
    runtime_rig_with(script, programs, env_set, env, "", &[])
}

/// [`runtime_rig`] with the text of the daemon's `daemon.toml`.
fn runtime_rig_with(
    script: impl FnOnce(&Path) -> Value,
    programs: &[&str],
    env_set: &[&str],
    env: &[(&str, &str)],
    daemon_toml: &str,
    capture_programs: &[&str],
) -> Rt {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(work).unwrap();
    let provides = json!({ "runtimes": [RT], "programs": programs, "env_set": env_set, "capture_programs": capture_programs });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let inst = rt.block_on(install(
        &home,
        InstallSpec {
            provides,
            ..InstallSpec::tool(ADAPTER, script(&work))
        },
    ));
    let mut all: Vec<(String, String)> = inst.env();
    all.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let all: Vec<(&str, &str)> = all.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    if !daemon_toml.is_empty() {
        std::fs::write(home.join("daemon.toml"), daemon_toml).unwrap();
    }
    let daemon = DaemonProc::spawn_with_env(&home, &all);
    let env = all
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Rt {
        daemon_slot: Some(daemon),
        _tmp: tmp,
        inst,
        home,
        work,
        env,
    }
}

impl Drop for Rt {
    fn drop(&mut self) {
        if let Some(daemon) = &self.daemon_slot {
            let _ = daemon.try_rpc(json!({ "type": "stop", "selector": { "by": "all" } }));
        }
    }
}

impl Rt {
    fn spec(&self, name: &str, extra: Value) -> Value {
        let spec = AppSpec::new(
            name.into(),
            RT.parse::<Runtime>().unwrap(),
            "app.fx".into(),
            self.work.clone(),
        );
        let mut value = serde_json::to_value(spec).unwrap();
        for (k, v) in extra.as_object().unwrap() {
            value[k.as_str()] = v.clone();
        }
        value
    }

    fn start(&self, name: &str, extra: Value) -> Value {
        self.daemon()
            .rpc(json!({ "type": "start", "spec": self.spec(name, extra) }))
    }

    fn start_hung(&self, name: &str) -> Value {
        // The client should wait for the daemon's call timeout and its cleanup.
        self.start_with_timeout(name, Duration::from_secs(30))
    }

    fn start_with_timeout(&self, name: &str, timeout: Duration) -> Value {
        self.daemon().rpc_with_timeout(
            json!({ "type": "start", "spec": self.spec(name, json!({})) }),
            timeout,
        )
    }

    fn apps(&self) -> Vec<Value> {
        self.daemon().rpc(json!({ "type": "status" }))["apps"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn app(&self, name: &str) -> Option<Value> {
        self.apps().into_iter().find(|a| a["spec"]["name"] == name)
    }

    fn status_of(&self, name: &str) -> Option<String> {
        self.app(name)
            .and_then(|a| a["state"]["status"].as_str().map(str::to_string))
    }

    fn pid_of(&self, name: &str) -> Option<u32> {
        self.app(name)
            .and_then(|a| a["state"]["pid"].as_u64())
            .map(|p| p as u32)
    }

    /// Requests of the daemon the fixture received, by method.
    fn calls(&self, method: &str) -> Vec<Value> {
        self.inst
            .report()
            .into_iter()
            .filter(|r| r["what"] == "frame" && r["dir"] == "in" && r["frame"]["method"] == method)
            .collect()
    }

    /// Stop the daemon the way a reboot does (SIGTERM: the apps are stopped, the desired state
    /// stays) and start it again on the same home. The boot brings the apps back.
    fn reboot(&mut self) {
        self.shutdown_daemon();
        self.boot_daemon();
    }

    fn daemon(&self) -> &DaemonProc {
        self.daemon_slot.as_ref().expect("the daemon is up")
    }

    /// SIGTERM, and wait for the exit. The old handle is dropped here, before a new daemon
    /// exists: dropping a `DaemonProc` kills every process whose directory is under the test's
    /// temporary directory, and that must not reach the next daemon's apps.
    fn shutdown_daemon(&mut self) {
        let mut old = self.daemon_slot.take().expect("the daemon is up");
        old.signal(common::daemon::Signal::SIGTERM);
        let status = old.wait_exit_for(Duration::from_secs(30));
        assert!(
            status.success(),
            "daemon shutdown failed ({status}): {}",
            old.stderr()
        );
    }

    fn boot_daemon(&mut self) {
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        self.daemon_slot = Some(DaemonProc::spawn_with_env(&self.home, &env));
    }

    /// Run `sql` on the app database while the daemon is down.
    fn sql(&self, db: &str, sql: &str) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let url = format!("sqlite://{}", self.home.join(db).display());
            let pool = sqlx::SqlitePool::connect(&url)
                .await
                .expect("open the database");
            // Test-only: `sql` comes from fixed fixture statements in this file.
            sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
                .execute(&pool)
                .await
                .expect("run the statement");
            pool.close().await;
        });
    }

    /// `(app, adapter)` of every stored launch plan, read from `adapters.db` (the daemon may be up).
    fn plan_rows(&self) -> Vec<(String, String)> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(self.home.join("adapters.db"))
                .read_only(true);
            let pool = sqlx::SqlitePool::connect_with(options)
                .await
                .expect("open adapters.db");
            let rows = sqlx::query("SELECT app_name, adapter FROM plans ORDER BY app_name")
                .fetch_all(&pool)
                .await
                .expect("read the plans");
            pool.close().await;
            rows.iter().map(|r| (r.get(0), r.get(1))).collect()
        })
    }

    /// `created_at` of every stored launch plan, read from `adapters.db` (the daemon may be up).
    fn plan_times(&self) -> Vec<String> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(self.home.join("adapters.db"))
                .read_only(true);
            let pool = sqlx::SqlitePool::connect_with(options)
                .await
                .expect("open adapters.db");
            let rows = sqlx::query("SELECT created_at FROM plans ORDER BY app_name")
                .fetch_all(&pool)
                .await
                .expect("read the plans");
            pool.close().await;
            rows.iter().map(|r| r.get(0)).collect()
        })
    }

    /// All the text of the audit log files.
    fn audit_text(&self) -> String {
        let mut text = String::new();
        if let Ok(dir) = std::fs::read_dir(self.home.join("audit")) {
            for entry in dir.flatten() {
                text.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
        text
    }

    fn wait_for_stored_plan_audit(&self) {
        assert!(
            wait_for(10, || self.audit_text().contains("stored_plan_used")),
            "the audit log did not record reuse: {}",
            self.audit_text()
        );
    }

    /// Give the fixture a new script (a tool process that is already running keeps its own).
    fn set_script(&self, script: Value) {
        std::fs::write(&self.inst.script_path, script.to_string()).unwrap();
    }

    fn stop(&self, name: &str) -> Value {
        self.daemon()
            .rpc(json!({ "type": "stop", "selector": { "by": "name", "value": name } }))
    }
}

fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn code_of(reply: &Value) -> String {
    assert_eq!(reply["type"], "error", "expected an error, got {reply}");
    reply["code"].as_str().unwrap_or("").to_string()
}

/// A script whose `runtime.plan` answers with the given plans, one per call, in order (the last
/// one for every call after that). `runtime.prepare` returns no steps.
fn script_plans(plans: Vec<Value>) -> Value {
    let mut rules = vec![
        json!({ "on": "runtime.prepare", "do": { "reply": { "result": { "steps": [], "notes": [] } } } }),
    ];
    let last = plans.len() - 1;
    for (i, plan) in plans.into_iter().enumerate() {
        let mut rule = json!({ "on": "runtime.plan", "do": { "reply": { "result": plan } } });
        if i < last {
            rule["times"] = json!(1);
        }
        rules.push(rule);
    }
    Value::Array(rules)
}

/// A script: `runtime.prepare` returns `steps`, `runtime.plan` returns `plan`.
fn script(steps: Value, plan: Value) -> Value {
    json!([
        { "on": "runtime.prepare", "do": { "reply": { "result": { "steps": steps, "notes": [] } } } },
        { "on": "runtime.plan", "do": { "reply": { "result": plan } } }
    ])
}

fn step(id: &str, argv: Value, timeout: u64) -> Value {
    json!({ "id": id, "argv": argv, "timeout_secs": timeout, "capture": "none", "description": format!("step {id}") })
}

fn sleep_plan(work: &Path, marker: &str) -> Value {
    json!({ "program": "sleep", "args": [marker], "cwd": work.display().to_string() })
}

fn cmdline_of(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
        .unwrap_or_default()
}

fn assert_sleep_command(pid: u32, marker: &str) {
    let command = format!("sleep {marker}");
    assert!(
        wait_for(10, || cmdline_of(pid).trim_end().ends_with(&command)),
        "process {pid} did not run {command}: {}",
        cmdline_of(pid)
    );
}

#[test]
fn reap_lists_survivors_of_a_finished_build() {
    let marker = marker();
    let rig = runtime_rig(
        |work| {
            let body = "set -m; sleep 15 </dev/null >/dev/null 2>&1 & echo $! > build.pid";
            script(
                json!([step("build", json!(["bash", "-c", body]), 5)]),
                sleep_plan(work, &marker),
            )
        },
        &["bash", "sleep"],
        &[],
        &[],
    );
    let started = rig.start("build-worker", json!({}));
    assert_eq!(started["type"], "started", "{started}");
    let app_pid = rig.pid_of("build-worker").unwrap();
    let pid: u32 = std::fs::read_to_string(rig.work.join("build.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let reap = |list| {
        rig.daemon().rpc(json!({
            "type": "reap", "selector": {"by": "name", "value": "build-worker"}, "list": list,
        }))
    };
    let listed = reap(true);
    assert_eq!(listed["jobs"][0]["pids"], json!([pid]), "{listed}");
    assert_ne!(listed["jobs"][0]["pgid"], pid);
    assert_eq!(listed["jobs"][0]["session"], listed["jobs"][0]["pgid"]);
    let file: Value =
        serde_json::from_slice(&std::fs::read(rig.daemon().home().join("pids.json")).unwrap())
            .unwrap();
    assert!(file["members"]
        .as_array()
        .is_none_or(|members| members.iter().all(|member| member["pid"] != pid)));
    let ended = reap(false);
    assert_eq!(ended["jobs"][0]["remaining"], json!([]), "{ended}");
    assert_eq!(rig.pid_of("build-worker"), Some(app_pid));
}

#[test]
fn automatic_cleanup_reaps_survivors_of_a_cancelled_build() {
    let rig = runtime_rig(
        |work| {
            let body = "set -m; sleep 15 </dev/null >/dev/null 2>&1 & echo $! > build.pid; wait";
            script(
                json!([step("build", json!(["bash", "-c", body]), 10)]),
                sleep_plan(work, "15"),
            )
        },
        &["bash", "sleep"],
        &[],
        &[],
    );
    let pid_file = rig.work.join("build.pid");
    std::thread::scope(|scope| {
        let start = scope.spawn(|| {
            rig.start(
                "build-worker",
                json!({"reap_on_exit": true, "kill_timeout_ms": 100}),
            )
        });
        let mut pid = None::<u32>;
        assert!(wait_for(6, || {
            pid = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            pid.is_some_and(|pid| cmdline_of(pid).starts_with("sleep 15"))
        }));
        assert_eq!(rig.stop("build-worker")["type"], "stopped");
        let cancelled = start.join().unwrap();
        assert_eq!(code_of(&cancelled), "E_CANCELLED", "{cancelled}");
        assert!(wait_for(4, || {
            cmdline_of(pid.unwrap()).is_empty()
                && rig.audit_text().contains("\"op\":\"reap_on_exit\"")
        }));
    });
}

#[test]
fn node_app_runs_through_the_runtime_adapter() {
    let m = marker();
    let rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[],
    );
    let reply = rig.start(
        "fx-app",
        json!({ "env": { "SECRET_TOKEN": "hunter2", "PATH": "bin:/usr/bin:/bin" } }),
    );
    assert_eq!(reply["type"], "started", "{reply}");
    let pid = rig.pid_of("fx-app").expect("the app runs");
    assert!(
        wait_for(10, || cmdline_of(pid)
            .trim_end()
            .ends_with(&format!("sleep {m}"))),
        "{}",
        cmdline_of(pid)
    );
    // the child is the core's: it has no connection to the adapter's process
    let adapter_pids = rig.inst.start_pids();
    assert_eq!(adapter_pids.len(), 1);
    assert_ne!(pid, adapter_pids[0]);

    let prepare = rig.calls("runtime.prepare");
    let plan = rig.calls("runtime.plan");
    assert_eq!((prepare.len(), plan.len()), (1, 1));
    let view = &prepare[0]["frame"]["params"]["spec"];
    assert_eq!(view["runtime"], RT);
    assert_eq!(
        view["env"]["SECRET_TOKEN"], "<redacted>",
        "the adapter sees the key, not the value"
    );
    assert!(
        !prepare[0].to_string().contains("hunter2"),
        "the value never reaches the adapter"
    );
    assert_eq!(prepare[0]["frame"]["params"]["phase"], "start");
    let hint = prepare[0]["frame"]["params"]["path_hint"].as_str().unwrap();
    assert_eq!(
        std::env::split_paths(hint).next(),
        Some(rig.work.join("bin"))
    );
    assert_eq!(rig.stop("fx-app")["type"], "stopped");
}

#[test]
fn adapter_steps_run_in_the_core_in_their_own_group_and_stop_kills_them() {
    let m = marker();
    let rig = runtime_rig(
        |work| {
            let pidfile = work.join("build-child.pid");
            let build = format!("sleep {m} & echo $! > '{}'; wait", pidfile.display());
            script(
                json!([step("build", json!(["sh", "-c", build]), 120)]),
                sleep_plan(work, &m),
            )
        },
        &["sleep", "sh"],
        &[],
        &[],
    );
    let pidfile = rig.work.join("build-child.pid");
    std::thread::scope(|scope| {
        let starter = scope.spawn(|| rig.start("fx-build", json!({})));
        assert!(
            wait_for(20, || pidfile.exists()
                && rig.status_of("fx-build").as_deref() == Some("building")),
            "the build runs"
        );
        let child: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid_alive(child));
        // the core runs the step: the child is not a descendant of the adapter
        assert!(!rig.inst.start_pids().contains(&child));
        let began = Instant::now();
        let stopped = rig.stop("fx-build");
        assert_eq!(stopped["type"], "stopped", "{stopped}");
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(
            wait_for(10, || !pid_alive(child)),
            "the build's child is dead after stop"
        );
        // the start that was waiting for the build is answered, as cancelled
        let cancelled = starter.join().expect("the starting thread");
        assert_eq!(code_of(&cancelled), "E_CANCELLED", "{cancelled}");
        assert_eq!(
            rig.status_of("fx-build").as_deref(),
            Some("stopped"),
            "the cancelled start leaves the app stopped"
        );
    });
    assert_eq!(
        rig.calls("runtime.plan").len(),
        0,
        "a stopped build never reaches the plan"
    );

    // a start after that runs one build, not two
    std::thread::scope(|scope| {
        let _ = std::fs::remove_file(&pidfile);
        let starter = scope.spawn(|| rig.start("fx-build", json!({})));
        assert!(
            wait_for(20, || pidfile.exists()
                && rig.status_of("fx-build").as_deref() == Some("building")),
            "the build runs again"
        );
        let child: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let command = format!("sleep {m}");
        assert!(
            wait_for(10, || cmdline_of(child).trim() == command),
            "the build child started sleep"
        );
        let sleeping = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some_and(|pid| cmdline_of(pid).trim() == command)
            })
            .count();
        assert_eq!(sleeping, 1, "one build at a time");
        assert_eq!(rig.stop("fx-build")["type"], "stopped");
        let _ = starter.join();
    });
}

#[test]
fn step_env_includes_spec_env_but_not_ld_preload() {
    let m = marker();
    let rig = runtime_rig(
        |work| {
            let seen = work.join("seen.txt");
            let body = format!(
                "printf '%s|%s' \"$APP_VAR\" \"$LD_PRELOAD\" > '{}'",
                seen.display()
            );
            let mut rules = script(
                json!([step("env", json!(["sh", "-c", body]), 30)]),
                sleep_plan(work, &m),
            );
            // the second launch gets a plan that sets LD_PRELOAD
            let evil = json!({ "program": "sleep", "args": [m.clone()], "cwd": work.display().to_string(), "extra_env": { "LD_PRELOAD": "/tmp/evil.so" } });
            rules[1]["times"] = json!(1);
            rules
                .as_array_mut()
                .unwrap()
                .push(json!({ "on": "runtime.plan", "do": { "reply": { "result": evil } } }));
            rules
        },
        &["sleep", "sh"],
        &["EXTRA_FLAG"],
        &[("LD_PRELOAD", "/nonexistent/daemon-preload.so")],
    );
    let reply = rig.start("fx-env", json!({ "env": { "APP_VAR": "from-spec" } }));
    assert_eq!(reply["type"], "started", "{reply}");
    // the app's own env reaches the step; the daemon's LD_PRELOAD does not (the base set only)
    assert_eq!(
        std::fs::read_to_string(rig.work.join("seen.txt")).unwrap(),
        "from-spec|"
    );
    assert_eq!(rig.stop("fx-env")["type"], "stopped");

    // a plan that sets LD_PRELOAD is refused, and nothing starts
    let reply = rig.start("fx-env2", json!({}));
    assert_eq!(code_of(&reply), "E_ADAPTER_INVALID", "{reply}");
    assert!(
        reply["message"].as_str().unwrap().contains("LD_PRELOAD"),
        "{reply}"
    );
    assert!(
        rig.app("fx-env2").is_none(),
        "no row for an app that never started"
    );
}

#[test]
fn build_output_is_capped_and_tail_kept_for_the_error() {
    let m = marker();
    let rig = runtime_rig(
        |work| {
            // about 30 MB of output, then a marker and a failure
            let body = "i=0; while [ $i -lt 300 ]; do head -c 100000 /dev/zero | tr '\\\\0' x; i=$((i+1)); done; echo END-OF-BUILD-MARKER; exit 3";
            script(
                json!([step("noisy", json!(["sh", "-c", body]), 120)]),
                sleep_plan(work, &m),
            )
        },
        &["sleep", "sh"],
        &[],
        &[],
    );
    let reply = rig.start("fx-noisy", json!({}));
    assert_eq!(code_of(&reply), "E_BUILD_FAILED", "{reply}");
    let message = reply["message"].as_str().unwrap();
    assert!(
        message.contains("END-OF-BUILD-MARKER"),
        "the tail is kept for the error"
    );
    assert!(
        message.len() < 70 * 1024,
        "the error text is bounded: {} bytes",
        message.len()
    );
    let log = rig.home.join("logs").join("fx-noisy-build.log");
    let size = std::fs::metadata(&log).expect("the build log").len();
    assert!(
        (10 * 1024 * 1024..=10 * 1024 * 1024 + 256).contains(&size),
        "the log is capped at 10 MiB: {size}"
    );
    assert!(rig.app("fx-noisy").is_none());
}

#[test]
fn limited_responses_scrub_failed_build_output() {
    let m = marker();
    let rig = runtime_rig(
        |work| {
            let body = "if [ -f fail-build ]; then printf 'Build labels: %s\\n' \"$BUILD_LABELS\"; exit 3; fi";
            script(
                json!([step("build", json!(["sh", "-c", body]), 30)]),
                sleep_plan(work, &m),
            )
        },
        &["sleep", "sh"],
        &[],
        &[],
    );
    let app = "fx-build-labels";
    let started = rig.start(
        app,
        json!({"ai_control": true, "env": {"BUILD_LABELS": "first-label\nsecond-label"}}),
    );
    assert_eq!(started["type"], "started", "{started}");
    std::fs::write(rig.work.join("fail-build"), "").unwrap();

    let daemon = rig.daemon();
    let read = |request| {
        daemon.rpc_on(&daemon.socket(), "build-labels", Some("ai:client"), request)["response"]
            .clone()
    };
    let selector = json!({ "by": "name", "value": app });
    let restarted = read(json!({ "type": "restart", "selector": selector }));
    assert_eq!(restarted["type"], "restarted", "{restarted}");
    assert_eq!(restarted["items"][0]["result"]["code"], "E_BUILD_FAILED");
    let status = read(json!({ "type": "status" }));
    let shown = read(json!({ "type": "show", "selector": selector }));
    for field in [
        &restarted["items"][0]["result"]["message"],
        &status["apps"][0]["state"]["last_error"],
        &shown["app"]["state"]["last_error"],
    ] {
        let message = field.as_str().expect("build failure message");
        assert!(message.contains("exited with 3"), "{message}");
        assert!(message.contains("Build labels: <redacted>"), "{message}");
        assert!(!message.contains("first-label") && !message.contains("second-label"));
    }
    let log = std::fs::read_to_string(rig.home.join("logs").join(format!("{app}-build.log")))
        .expect("build log");
    assert!(log.contains("Build labels: first-label\nsecond-label"));
}

#[test]
fn build_timeout_kills_the_step() {
    let m = marker();
    let rig = runtime_rig(
        |work| {
            script(
                json!([step("slow", json!(["sleep", m]), 1)]),
                sleep_plan(work, &m),
            )
        },
        &["sleep"],
        &[],
        &[],
    );
    let began = Instant::now();
    let reply = rig.start("fx-slow", json!({}));
    assert_eq!(code_of(&reply), "E_BUILD_FAILED", "{reply}");
    assert!(
        reply["message"]
            .as_str()
            .unwrap()
            .contains("killed after 1 s"),
        "{reply}"
    );
    assert!(began.elapsed() < Duration::from_secs(15));
    let sleeping = |m: &str| {
        std::fs::read_dir("/proc").unwrap().flatten().any(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|pid| cmdline_of(pid).trim() == format!("sleep {m}"))
        })
    };
    assert!(wait_for(10, || !sleeping(&m)), "the step's process is gone");
}

#[test]
fn plan_with_relative_program_or_nul_or_huge_args_is_invalid() {
    let m = marker();
    let rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[],
    );
    let work = rig.work.display().to_string();
    let cases = [
        (
            "relative",
            json!({ "program": "./sleep", "args": [m], "cwd": work }),
        ),
        (
            "nul",
            json!({ "program": "sleep", "args": ["a\u{0}b"], "cwd": work }),
        ),
        (
            "huge",
            json!({ "program": "sleep", "args": vec!["x"; 5000], "cwd": work }),
        ),
        (
            "unlisted",
            json!({ "program": "env", "args": [], "cwd": work }),
        ),
    ];
    let names: Vec<&str> = cases.iter().map(|c| c.0).collect();
    rig.set_script(script_plans(cases.iter().map(|c| c.1.clone()).collect()));
    // the tool is not running yet: the first call starts it with this script
    for (n, what) in names.iter().enumerate() {
        let reply = rig.start(&format!("fx-bad-{n}"), json!({}));
        assert_eq!(code_of(&reply), "E_ADAPTER_INVALID", "{what}: {reply}");
        assert!(rig.app(&format!("fx-bad-{n}")).is_none(), "{what}: no row");
    }
}

#[test]
fn a_built_executable_requires_a_successful_build_step() {
    let mut failed_build = step("build", json!(["false"]), 30);
    failed_build["optional"] = json!(true);
    for steps in [json!([]), json!([failed_build])] {
        let rig = runtime_rig(
            |work| {
                let artifact = work.join("app");
                std::fs::write(&artifact, "#!/bin/sh\nexit 0\n").unwrap();
                std::fs::set_permissions(&artifact, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                script(
                    steps,
                    json!({ "program": artifact, "cwd": work, "binary_path": artifact }),
                )
            },
            &["false"],
            &[],
            &[],
        );
        let reply = rig.start("built-app", json!({}));
        assert_eq!(code_of(&reply), "E_ADAPTER_INVALID", "{reply}");
        assert!(
            reply["message"]
                .as_str()
                .unwrap()
                .contains("a built executable requires a successful build step"),
            "{reply}"
        );
        assert!(rig.app("built-app").is_none());
    }
}

#[test]
fn crash_restart_does_not_call_the_adapter() {
    let rig = runtime_rig(
        |work| {
            let plan = json!({ "program": "sh", "args": ["-c", "sleep 0.3; exit 1"], "cwd": work.display().to_string() });
            script(json!([]), plan)
        },
        &["sh"],
        &[],
        &[],
    );
    let reply = rig.start("fx-crash", json!({ "restart_policy": { "auto_restart": true, "max_restarts": 20, "restart_delay_ms": 100, "crash_window_secs": 600, "max_restart_delay_ms": 200, "stable_uptime_secs": 60 } }));
    assert_eq!(reply["type"], "started", "{reply}");
    let restarts = |rig: &Rt| {
        rig.app("fx-crash")
            .and_then(|a| a["state"]["restarts"].as_u64())
            .unwrap_or(0)
    };
    assert!(
        wait_for(30, || restarts(&rig) >= 3),
        "the app was relaunched by the daemon three times"
    );
    // two calls in all: one prepare and one plan, for the one operator launch
    assert_eq!(rig.calls("runtime.prepare").len(), 1);
    assert_eq!(rig.calls("runtime.plan").len(), 1);
    assert_eq!(rig.stop("fx-crash")["type"], "stopped");
}

/// A script whose `runtime.prepare` hangs from the second call on.
fn hang_after_first(work: &Path, m: &str) -> Value {
    json!([
        { "on": "runtime.prepare", "times": 1, "do": { "reply": { "result": { "steps": [], "notes": [] } } } },
        { "on": "runtime.prepare", "do": "hang" },
        { "on": "runtime.plan", "do": { "reply": { "result": sleep_plan(work, m) } } }
    ])
}

/// Runtime calls end after 1.5 s in these tests (the real deadline is 10 s).
const FAST: (&str, &str) = ("OXIDEPM_TEST_RUNTIME_CALL_MS", "1500");
const HUNG_CALL: (&str, &str) = ("OXIDEPM_TEST_RUNTIME_CALL_MS", "8000");
const STORED_PLAN_CALL: (&str, &str) = ("OXIDEPM_TEST_RUNTIME_CALL_MS", "5000");

#[test]
fn hung_runtime_call_does_not_block_the_actor() {
    let rig = runtime_rig(
        |work| json!([{ "on": "runtime.prepare", "do": "hang" }, { "on": "runtime.plan", "do": { "reply": { "result": sleep_plan(work, "312.0") } } }]),
        &["sleep"],
        &[],
        &[("OXIDEPM_TEST_RUNTIME_CALL_MS", "8000")],
    );
    std::thread::scope(|scope| {
        let starter = scope.spawn(|| rig.start("fx-hung", json!({})));
        assert!(
            wait_for(10, || rig.status_of("fx-hung").as_deref()
                == Some("building")),
            "the app is building"
        );
        let began = Instant::now();
        assert!(rig.status_of("fx-hung").is_some(), "status answers");
        let stopped = rig.stop("fx-hung");
        assert_eq!(stopped["type"], "stopped", "{stopped}");
        assert!(
            began.elapsed() < Duration::from_secs(1),
            "stop took {:?}",
            began.elapsed()
        );
        assert_eq!(rig.status_of("fx-hung").as_deref(), Some("stopped"));
        let _ = starter.join();
    });
}

#[test]
fn hung_runtime_adapter_does_not_delay_cmd_launches() {
    let rig = runtime_rig_with(
        |work| json!([{ "on": "runtime.prepare", "do": "hang" }, { "on": "runtime.plan", "do": { "reply": { "result": sleep_plan(work, "312.1") } } }]),
        &["sleep"],
        &[],
        &[HUNG_CALL],
        "launch_concurrency = 2\n",
        &[],
    );
    let codes = std::thread::scope(|scope| {
        let began = Instant::now();
        let starters: Vec<_> = (0..20)
            .map(|i| {
                scope.spawn({
                    let rig = &rig;
                    move || rig.start_hung(&format!("fx-h{i}"))
                })
            })
            .collect();
        // Two pending adapter calls would occupy every launch slot if they took slots.
        assert!(
            wait_for(6, || rig.calls("runtime.prepare").len() >= 2),
            "two runtime calls reached the hanging adapter"
        );
        let spec = AppSpec::new(
            "plain-cmd".into(),
            Runtime::CMD,
            "sleep".into(),
            rig.work.clone(),
        )
        .with_args(vec![marker()]);
        let reply = rig.daemon().rpc(json!({ "type": "start", "spec": spec }));
        assert_eq!(reply["type"], "started", "{reply}");
        // The budget includes setup of the pending calls and ends before an 8 s call can expire.
        let elapsed = began.elapsed();
        assert!(
            elapsed < Duration::from_secs(6),
            "cmd launch took {elapsed:?} with runtime calls pending"
        );
        starters
            .into_iter()
            .map(|s| code_of(&s.join().unwrap()))
            .collect::<Vec<_>>()
    });
    for code in &codes {
        assert!(
            code == "E_ADAPTER_TIMEOUT" || code == "E_ADAPTER_UNAVAILABLE",
            "{codes:?}"
        );
    }
    // The open circuit rejects the next launch before it calls the adapter.
    let calls = rig.calls("runtime.prepare").len();
    let reply = rig.start("fx-after", json!({}));
    assert_eq!(code_of(&reply), "E_ADAPTER_UNAVAILABLE", "{reply}");
    assert_eq!(rig.calls("runtime.prepare").len(), calls);
    assert_eq!(rig.stop("plain-cmd")["type"], "stopped");
}

#[test]
fn cmd_apps_are_not_failed_by_a_runtime_outage() {
    let rig = runtime_rig(
        |work| json!([{ "on": "runtime.prepare", "do": "hang" }, { "on": "runtime.plan", "do": { "reply": { "result": sleep_plan(work, "312.2") } } }]),
        &["sleep"],
        &[],
        &[HUNG_CALL],
    );
    std::thread::scope(|scope| {
        let began = Instant::now();
        let hung = scope.spawn(|| rig.start_hung("fx-down"));
        assert!(
            wait_for(6, || !rig.calls("runtime.prepare").is_empty()),
            "the runtime call reached the hanging adapter"
        );
        let sleeper = |name: &str, depends: Vec<&str>| {
            let mut spec =
                AppSpec::new(name.into(), Runtime::CMD, "sleep".into(), rig.work.clone())
                    .with_args(vec![marker()]);
            spec.depends_on = depends.into_iter().map(String::from).collect();
            spec
        };
        let reply = rig
            .daemon()
            .rpc(json!({ "type": "start", "spec": sleeper("plain-db", vec![]) }));
        assert_eq!(reply["type"], "started", "{reply}");
        let reply = rig
            .daemon()
            .rpc(json!({ "type": "start", "spec": sleeper("plain-web", vec!["plain-db"]) }));
        assert_eq!(reply["type"], "started", "{reply}");
        assert!(wait_for(10, || rig.status_of("plain-web").as_deref()
            == Some("running")));
        assert_eq!(rig.status_of("plain-db").as_deref(), Some("running"));
        assert!(
            began.elapsed() < Duration::from_secs(8),
            "both cmd apps ran before the runtime call could time out"
        );
        assert_eq!(code_of(&hung.join().unwrap()), "E_ADAPTER_TIMEOUT");
    });
    rig.stop("plain-web");
    rig.stop("plain-db");
}

#[test]
fn restart_with_dead_runtime_adapter_leaves_the_running_app_up() {
    let m = marker();
    let rig = runtime_rig(|work| hang_after_first(work, &m), &["sleep"], &[], &[FAST]);
    let reply = rig.start("fx-up", json!({}));
    assert_eq!(reply["type"], "started", "{reply}");
    let pid = rig.pid_of("fx-up").unwrap();

    // two apps whose launch hangs open the circuit
    std::thread::scope(|scope| {
        let a = scope.spawn(|| rig.start("fx-b1", json!({})));
        let b = scope.spawn(|| rig.start("fx-b2", json!({})));
        let _ = (a.join(), b.join());
    });
    let restart = rig
        .daemon()
        .rpc(json!({ "type": "restart", "selector": { "by": "name", "value": "fx-up" } }));
    assert_eq!(
        restart["items"][0]["result"]["code"], "E_ADAPTER_UNAVAILABLE",
        "{restart}"
    );
    assert_eq!(
        rig.pid_of("fx-up"),
        Some(pid),
        "the same process is still running"
    );
    assert!(pid_alive(pid));
    assert_eq!(rig.status_of("fx-up").as_deref(), Some("running"));
    assert_eq!(rig.stop("fx-up")["type"], "stopped");
}

// ---- missing adapters (30b) ------------------------------------------------------------------

/// A daemon with no adapter installed: it serves `cmd` and nothing else.
fn bare_daemon() -> (TempDir, DaemonProc, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(work).unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    (tmp, daemon, work)
}

fn app_of(runtime: &str, name: &str, command: &str, work: &Path) -> Value {
    let spec = AppSpec::new(
        name.into(),
        runtime.parse::<Runtime>().unwrap(),
        command.into(),
        work.to_path_buf(),
    );
    serde_json::to_value(spec).unwrap()
}

fn status_apps(daemon: &DaemonProc) -> Vec<Value> {
    daemon.rpc(json!({ "type": "status" }))["apps"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn missing_runtime_adapter_start_fails_with_the_named_adapter() {
    let (_tmp, daemon, work) = bare_daemon();
    let reply =
        daemon.rpc(json!({ "type": "start", "spec": app_of("node", "mr-web", "app.js", &work) }));
    assert_eq!(code_of(&reply), "E_ADAPTER_MISSING", "{reply}");
    assert_eq!(
        reply["message"],
        "runtime 'node' is provided by the adapter 'runtime-node', which is not enabled. Run: oxidepm adapter import runtime-node --enable"
    );
    assert!(status_apps(&daemon).is_empty(), "nothing was created");

    // a name nobody knows
    let reply = daemon.rpc(json!({ "type": "start", "spec": app_of("zzz", "mr-odd", "x", &work) }));
    assert_eq!(code_of(&reply), "E_ADAPTER_MISSING", "{reply}");
    let message = reply["message"].as_str().unwrap();
    assert!(
        message.starts_with("no adapter provides runtime 'zzz'; installed runtimes: cmd"),
        "{message}"
    );
    assert!(status_apps(&daemon).is_empty());

    // a dry run stops at the same place
    let dry = daemon.rpc_dry_on(
        &daemon.socket(),
        "dry",
        None,
        json!({ "type": "start", "spec": app_of("node", "mr-dry", "app.js", &work) }),
    );
    assert!(dry.to_string().contains("E_ADAPTER_MISSING"), "{dry}");
}

#[test]
fn runtimes_that_come_from_adapters_need_them_in_an_ordinary_daemon() {
    // no test hook: the daemon as it is shipped has no runner for these
    let tmp = TempDir::new().unwrap();
    let work = std::fs::canonicalize({
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        tmp.path().join("work")
    })
    .unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    for (runtime, adapter) in [
        ("node", "runtime-node"),
        ("npm", "runtime-node"),
        ("pnpm", "runtime-node"),
        ("yarn", "runtime-node"),
        ("python", "runtime-python"),
        ("py", "runtime-python"),
        ("go", "runtime-go"),
        ("golang", "runtime-go"),
    ] {
        let reply = daemon
            .rpc(json!({ "type": "start", "spec": app_of(runtime, "nd-app", "app.js", &work) }));
        assert_eq!(code_of(&reply), "E_ADAPTER_MISSING", "{runtime}: {reply}");
        assert!(
            reply["message"]
                .as_str()
                .unwrap()
                .ends_with(&format!("Run: oxidepm adapter import {adapter} --enable")),
            "{runtime}: {reply}"
        );
    }
    assert!(status_apps(&daemon).is_empty(), "nothing was created");
}

#[test]
fn hints_table_names_the_adapter() {
    let (_tmp, daemon, work) = bare_daemon();
    for (runtime, adapter) in oxidepm_core::runtime_hints::RUNTIME_ADAPTER {
        let reply =
            daemon.rpc(json!({ "type": "start", "spec": app_of(runtime, "hint-app", "x", &work) }));
        assert_eq!(code_of(&reply), "E_ADAPTER_MISSING", "{runtime}: {reply}");
        let message = reply["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("the adapter '{adapter}'")),
            "{runtime}: {message}"
        );
        assert!(
            message.ends_with(&format!("Run: oxidepm adapter import {adapter} --enable")),
            "{runtime}: {message}"
        );
    }
}

#[test]
fn missing_runtime_in_a_config_file_fails_that_app_only() {
    let (_tmp, daemon, work) = bare_daemon();
    let marker = marker();
    let plain = |name: &str| {
        let spec = AppSpec::new(name.into(), Runtime::CMD, "sleep".into(), work.clone())
            .with_args(vec![marker.clone()]);
        serde_json::to_value(spec).unwrap()
    };
    let reply = daemon.rpc(json!({
        "type": "start_batch",
        "specs": [plain("cf-one"), app_of("node", "cf-node", "app.js", &work), plain("cf-two")]
    }));
    assert_eq!(reply["type"], "started_batch", "{reply}");
    let items = reply["items"].as_array().unwrap();
    assert_eq!(items[0]["result"]["outcome"], "ok", "{reply}");
    assert_eq!(items[1]["result"]["code"], "E_ADAPTER_MISSING", "{reply}");
    assert_eq!(items[2]["result"]["outcome"], "ok", "{reply}");
    let names: Vec<String> = status_apps(&daemon)
        .iter()
        .map(|a| a["spec"]["name"].as_str().unwrap().to_string())
        .collect();
    assert!(
        names.contains(&"cf-one".to_string())
            && names.contains(&"cf-two".to_string())
            && !names.contains(&"cf-node".to_string()),
        "{names:?}"
    );
    daemon.rpc(json!({ "type": "stop", "selector": { "by": "all" } }));
}

#[test]
fn cmd_runtime_never_needs_an_adapter() {
    let (_tmp, daemon, work) = bare_daemon();
    let spec =
        AppSpec::new("plain".into(), Runtime::CMD, "sleep".into(), work).with_args(vec![marker()]);
    let reply = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "started", "{reply}");
    daemon.rpc(json!({ "type": "stop", "selector": { "by": "all" } }));
}

#[test]
fn status_warns_about_apps_whose_runtime_adapter_is_not_enabled() {
    let m = marker();
    let rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[],
    );
    let reply = rig.start("warn-app", json!({}));
    assert_eq!(reply["type"], "started", "{reply}");
    let warnings = |rig: &Rt| -> Vec<String> {
        let reply = rig.daemon().rpc(json!({ "type": "daemon_status" }));
        reply["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap().to_string())
            .collect()
    };
    assert!(
        warnings(&rig).iter().all(|w| !w.contains("warn-app")),
        "{:?}",
        warnings(&rig)
    );

    let disabled = rig
        .daemon()
        .rpc(json!({ "type": "adapter", "op": "disable", "name": ADAPTER }));
    assert_eq!(disabled["type"], "adapter", "{disabled}");
    let pid = rig
        .pid_of("warn-app")
        .expect("the running app keeps running");
    assert!(pid_alive(pid));
    assert!(
        warnings(&rig).contains(
            &"app 'warn-app' uses runtime 'fixrt' whose adapter is not enabled".to_string()
        ),
        "{:?}",
        warnings(&rig)
    );
    // the next start says what to run
    let reply = rig.start("warn-two", json!({}));
    assert_eq!(code_of(&reply), "E_ADAPTER_MISSING", "{reply}");
    assert!(
        reply["message"]
            .as_str()
            .unwrap()
            .ends_with(&format!("Run: oxidepm adapter enable {ADAPTER}")),
        "{reply}"
    );
    assert_eq!(rig.stop("warn-app")["type"], "stopped");
}

// ---- the persisted plan (30c) ----------------------------------------------------------------

/// A script whose one step appends a line to `built.txt` in the work directory, and whose plan
/// is a sleep.
fn building_script(work: &Path, m: &str) -> Value {
    let built = work.join("built.txt");
    let body = format!("echo built >> '{}'", built.display());
    script(
        json!([step("build", json!(["sh", "-c", body]), 30)]),
        sleep_plan(work, m),
    )
}

fn builds(rig: &Rt) -> usize {
    std::fs::read_to_string(rig.work.join("built.txt"))
        .map(|t| t.lines().count())
        .unwrap_or(0)
}

/// The adapter does not answer `runtime.prepare` (the call ends at the test deadline).
fn hanging() -> Value {
    json!([{ "on": "runtime.prepare", "do": "hang" }])
}

fn wait_running(rig: &Rt, name: &str) -> bool {
    wait_for(30, || rig.status_of(name).as_deref() == Some("running"))
}

fn last_error(rig: &Rt, name: &str) -> String {
    rig.app(name)
        .and_then(|a| a["state"]["last_error"].as_str().map(str::to_string))
        .unwrap_or_default()
}

#[test]
fn stepless_stored_plan_is_used_first_and_the_adapter_is_not_called() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("sp-app", json!({}))["type"], "started");
    assert_eq!(
        (
            rig.calls("runtime.prepare").len(),
            rig.calls("runtime.plan").len()
        ),
        (1, 1)
    );
    rig.reboot();
    assert!(
        wait_running(&rig, "sp-app"),
        "the boot brought the app back"
    );
    let pid = rig.pid_of("sp-app").unwrap_or_else(|| {
        panic!(
            "no pid: {:?} stderr {}",
            rig.app("sp-app"),
            rig.daemon().stderr()
        )
    });
    assert!(
        wait_for(10, || cmdline_of(pid)
            .trim_end()
            .ends_with(&format!("sleep {m}"))),
        "{}",
        cmdline_of(pid)
    );
    assert_eq!(
        (
            rig.calls("runtime.prepare").len(),
            rig.calls("runtime.plan").len()
        ),
        (1, 1),
        "the adapter was not called at the boot"
    );
    assert!(
        !rig.audit_text().contains("stored_plan_used"),
        "a healthy boot has nothing to warn about"
    );
    rig.stop("sp-app");
}

#[test]
fn reboot_with_adapter_down_uses_the_persisted_plan_for_an_unchanged_spec() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| building_script(work, &m),
        &["sleep", "sh"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("rb-app", json!({}))["type"], "started");
    assert_eq!(builds(&rig), 1);
    rig.set_script(hanging());
    rig.reboot();
    assert!(
        wait_running(&rig, "rb-app"),
        "the app runs on the plan stored by the earlier launch"
    );
    assert_eq!(builds(&rig), 1, "the build steps were skipped");
    assert_eq!(
        rig.calls("runtime.prepare").len(),
        2,
        "the adapter was asked first"
    );
    let audit = rig.audit_text();
    assert!(
        audit.contains("stored_plan_used"),
        "the audit log says so: {audit}"
    );
    let stderr = rig.daemon().stderr();
    assert!(
        stderr.contains("started from the launch plan it made earlier"),
        "the warning is logged"
    );
    rig.stop("rb-app");
}

#[test]
fn a_python_venv_works_with_only_a_shim_on_the_search_path() {
    check_python_venv("--symlinks");
}

#[test]
fn a_python_venv_works_with_a_copied_interpreter() {
    check_python_venv("--copies");
}

fn check_python_venv(mode: &str) {
    let python = std::process::Command::new("python3")
        .args(["-I", "-c", "import sys; print(sys.executable)"])
        .output()
        .expect("python3 is required to test virtual environments");
    assert!(python.status.success(), "{python:?}");
    let python = PathBuf::from(String::from_utf8(python.stdout).unwrap().trim());

    let mut rig = runtime_rig_with(
        |work| {
            let venv = work.join(".venv");
            let made = std::process::Command::new(&python)
                .args(["-m", "venv", "--without-pip", mode])
                .arg(&venv)
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            let shims = work.join("shims");
            std::fs::create_dir(&shims).unwrap();
            let shim = shims.join("python3");
            std::fs::write(
                &shim,
                format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", python.display()),
            )
            .unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            script(
                json!([]),
                json!({
                    "program": venv.join("bin/python"),
                    "args": ["-c", "import sys, time; open('prefix', 'w').write(sys.prefix); time.sleep(120)"],
                    "cwd": work,
                }),
            )
        },
        &["python", "python3"],
        &[],
        &[FAST],
        "",
        &["python", "python3"],
    );
    let name = "venv-app";
    let extra = json!({ "env": { "PATH": rig.work.join("shims") } });
    let reply = rig.start(name, extra);
    assert_eq!(reply["type"], "started", "{mode}: {reply}");
    let prefix = rig.work.join("prefix");
    let expected = rig.work.join(".venv");
    let in_venv = |path: &Path| std::fs::read_to_string(path).ok().as_deref() == expected.to_str();
    assert!(
        wait_for(10, || in_venv(&prefix)),
        "{mode}: {}",
        last_error(&rig, name)
    );

    std::fs::remove_file(&prefix).unwrap();
    rig.set_script(hanging());
    rig.reboot();
    assert!(
        wait_for(10, || in_venv(&prefix)),
        "{mode}: {}",
        last_error(&rig, name)
    );
    assert_eq!(rig.calls("runtime.plan").len(), 1);
    rig.stop(name);
}

#[test]
fn a_built_binary_finds_its_origin_relative_library() {
    let rig = runtime_rig(
        |work| {
            std::fs::create_dir(work.join("lib")).unwrap();
            std::fs::write(work.join("answer.c"), "int answer(void) { return 42; }").unwrap();
            std::fs::write(
                work.join("main.c"),
                r#"#include <stdio.h>
#include <unistd.h>
int answer(void);
int main(void) {
    FILE *ready = fopen("answer", "w");
    if (!ready) return 1;
    fprintf(ready, "%d", answer());
    fclose(ready);
    sleep(120);
    return 0;
}"#,
            )
            .unwrap();
            script(
                json!([
                    step(
                        "library",
                        json!([
                            "cc",
                            "-shared",
                            "-fPIC",
                            "-o",
                            "lib/libanswer.so",
                            "answer.c"
                        ]),
                        30
                    ),
                    step(
                        "build",
                        json!([
                            "cc",
                            "main.c",
                            "-Llib",
                            "-lanswer",
                            "-Wl,-rpath,$ORIGIN/lib",
                            "-o",
                            "app"
                        ]),
                        30
                    ),
                ]),
                native_app_plan(work),
            )
        },
        &["cc"],
        &[],
        &[FAST],
    );
    let reply = rig.start("origin-app", json!({}));
    assert_eq!(reply["type"], "started", "{reply}");
    assert!(
        wait_for(5, || {
            std::fs::read_to_string(rig.work.join("answer"))
                .as_deref()
                .ok()
                == Some("42")
        }),
        "{}",
        rig.daemon().stderr()
    );
    rig.stop("origin-app");
}

#[test]
fn a_built_binary_sees_its_on_disk_executable_path() {
    let rig = runtime_rig(
        |work| {
            std::fs::write(
                work.join("main.c"),
                r#"#include <stdio.h>
#include <unistd.h>
int main(void) {
    char path[4096];
    ssize_t length = readlink("/proc/self/exe", path, sizeof(path));
    if (length < 0 || length == sizeof(path)) return 1;
    FILE *ready = fopen("exe-path", "w");
    if (!ready) return 2;
    fwrite(path, 1, length, ready);
    fclose(ready);
    sleep(120);
    return 0;
}"#,
            )
            .unwrap();
            script(
                json!([step("build", json!(["cc", "main.c", "-o", "app"]), 30)]),
                native_app_plan(work),
            )
        },
        &["cc"],
        &[],
        &[FAST],
    );
    let reply = rig.start("exe-app", json!({}));
    assert_eq!(reply["type"], "started", "{reply}");
    let path = rig.work.join("exe-path");
    let expected = rig.work.join("app");
    assert!(
        wait_for(5, || {
            std::fs::read_to_string(&path).as_deref().ok() == expected.to_str()
        }),
        "executable path was {:?}",
        std::fs::read_to_string(&path)
    );
    rig.stop("exe-app");
}

fn native_app_plan(work: &Path) -> Value {
    let program = work.join("app");
    json!({ "program": program, "args": [], "cwd": work, "binary_path": program })
}

#[test]
fn a_stored_built_program_must_match_its_saved_digest() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| {
            let artifact = work.join("app");
            let build = format!(
                "printf '#!/bin/sh\\nexec sleep \"$@\"\\n' > '{0}' && chmod 700 '{0}'",
                artifact.display()
            );
            let plan = json!({
                "program": artifact,
                "args": [m],
                "cwd": work,
                "binary_path": artifact,
            });
            script(json!([step("build", json!(["sh", "-c", build]), 30)]), plan)
        },
        &["sh"],
        &[],
        &[STORED_PLAN_CALL],
    );
    let name = "pinned-app";
    let reply = rig.start_with_timeout(name, Duration::from_secs(60));
    assert_eq!(reply["type"], "started", "{reply}");
    assert_sleep_command(rig.pid_of(name).expect("a pid"), &m);
    rig.shutdown_daemon();
    rig.set_script(hanging());
    rig.boot_daemon();

    assert!(wait_running(&rig, name), "{}", last_error(&rig, name));
    assert_sleep_command(rig.pid_of(name).expect("a pid after reboot"), &m);
    rig.wait_for_stored_plan_audit();
    rig.daemon().wait_for_boot();
    // Count both audit files after shutdown's drain.
    rig.shutdown_daemon();
    let before = rig.audit_text().matches("stored_plan_used").count();
    assert!(before > 0, "the audit record survived shutdown");
    let artifact = rig.work.join("app");
    let script = std::fs::read_to_string(&artifact).unwrap();
    std::fs::write(artifact, format!("{script}# changed build\n")).unwrap();
    rig.boot_daemon();
    assert!(
        wait_for(30, || rig.status_of(name).as_deref() == Some("errored")),
        "the changed program was not rejected: {:?}\n{}",
        rig.app(name),
        rig.daemon().stderr()
    );
    assert!(
        wait_for(10, || rig.calls("runtime.prepare").len() == 3),
        "the adapter was asked on both reboots"
    );
    rig.daemon().wait_for_boot();
    rig.shutdown_daemon();
    assert_eq!(rig.audit_text().matches("stored_plan_used").count(), before);
}

#[test]
fn changed_spec_never_uses_the_persisted_plan() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| building_script(work, &m),
        &["sleep", "sh"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("cs-app", json!({}))["type"], "started");
    rig.set_script(hanging());
    rig.shutdown_daemon();
    rig.sql("state.db", "UPDATE apps SET spec_json = json_set(spec_json, '$.command', 'changed.fx') WHERE name = 'cs-app'");
    rig.boot_daemon();
    assert!(
        wait_for(30, || rig.status_of("cs-app").as_deref() == Some("errored")),
        "fails closed: {:?}",
        rig.status_of("cs-app")
    );
    assert!(
        last_error(&rig, "cs-app").contains("E_ADAPTER")
            || last_error(&rig, "cs-app")
                .to_lowercase()
                .contains("adapter"),
        "{}",
        last_error(&rig, "cs-app")
    );
    assert!(!rig.audit_text().contains("stored_plan_used"));
}

/// The plan was made by one adapter, that adapter is gone, and another adapter (here: the same
/// files under another name, so the executable hash is the same) provides the runtime. The plan
/// row is still in `adapters.db`, as it would be after a restored backup. The new provider is
/// asked and the old plan is not used, whatever it says.
#[test]
fn removed_adapter_never_uses_the_persisted_plan() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("rm-app", json!({}))["type"], "started");
    assert_eq!(
        rig.plan_rows(),
        [("rm-app".to_string(), ADAPTER.to_string())]
    );
    rig.shutdown_daemon();
    let installed = rig.home.join("adapters").join("installed");
    std::fs::rename(installed.join(ADAPTER), installed.join("other-provider")).unwrap();
    rig.sql("adapters.db", &format!("UPDATE adapters SET name = 'other-provider', manifest_json = json_set(manifest_json, '$.name', 'other-provider') WHERE name = '{ADAPTER}'"));
    // the adapter that is there now does not answer: a stored plan would start the app
    rig.set_script(hanging());
    rig.boot_daemon();
    assert!(
        wait_for(30, || rig.status_of("rm-app").as_deref() == Some("errored")),
        "{:?}: {}",
        rig.status_of("rm-app"),
        last_error(&rig, "rm-app")
    );
    assert_eq!(
        rig.calls("runtime.prepare").len(),
        2,
        "the new provider was asked: {}",
        last_error(&rig, "rm-app")
    );
    assert!(
        last_error(&rig, "rm-app").contains("E_ADAPTER_TIMEOUT")
            || last_error(&rig, "rm-app")
                .to_lowercase()
                .contains("adapter"),
        "{}",
        last_error(&rig, "rm-app")
    );
    assert!(!rig.audit_text().contains("stored_plan_used"));
    assert_eq!(
        rig.plan_rows().first().map(|r| r.1.clone()).as_deref(),
        Some(ADAPTER),
        "the old row is still the old adapter's"
    );
}

#[test]
fn stored_plan_is_refused_when_the_exe_hash_changed() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| building_script(work, &m),
        &["sleep", "sh"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("eh-app", json!({}))["type"], "started");
    rig.set_script(hanging());
    rig.shutdown_daemon();
    rig.sql(
        "adapters.db",
        &format!("UPDATE plans SET exe_sha256 = '{}'", "0".repeat(64)),
    );
    rig.boot_daemon();
    assert!(
        wait_for(30, || rig.status_of("eh-app").as_deref() == Some("errored")),
        "{:?}",
        rig.status_of("eh-app")
    );
    assert_eq!(
        rig.calls("runtime.prepare").len(),
        2,
        "the adapter was asked"
    );
    assert!(!rig.audit_text().contains("stored_plan_used"));
    assert_eq!(builds(&rig), 1);
}

#[test]
fn stored_plan_is_refused_when_the_adapter_version_changed() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[FAST],
    );
    let name = "versioned-plan";
    assert_eq!(rig.start(name, json!({}))["type"], "started");
    rig.set_script(hanging());
    rig.shutdown_daemon();
    rig.sql(
        "adapters.db",
        "UPDATE plans SET plan_json = json_set(plan_json, '$.adapter_version', '0.0.0')",
    );
    rig.boot_daemon();

    assert!(wait_for(30, || rig.status_of(name).as_deref() == Some("errored")));
    assert_eq!(rig.calls("runtime.prepare").len(), 2);
    assert!(!rig.audit_text().contains("stored_plan_used"));
}

#[test]
fn operator_restart_never_uses_the_stored_plan() {
    let m = marker();
    let rig = runtime_rig(
        |work| building_script(work, &m),
        &["sleep", "sh"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("or-app", json!({}))["type"], "started");
    assert_eq!(builds(&rig), 1);
    let restart = rig
        .daemon()
        .rpc(json!({ "type": "restart", "selector": { "by": "name", "value": "or-app" } }));
    assert_eq!(restart["type"], "restarted", "{restart}");
    assert_eq!(
        builds(&rig),
        2,
        "a restart is how the user asks for a rebuild"
    );
    assert_eq!(rig.calls("runtime.prepare").len(), 2);
    assert_eq!(
        rig.calls("runtime.prepare")[1]["frame"]["params"]["phase"],
        "restart"
    );
    assert_eq!(rig.stop("or-app")["type"], "stopped");
}

#[test]
fn reuse_plan_false_turns_the_stored_plan_off() {
    let m = marker();
    let mut rig = runtime_rig_with(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[FAST],
        "reuse_plan = false\n",
        &[],
    );
    assert_eq!(rig.start("rp-app", json!({}))["type"], "started");
    rig.reboot();
    assert!(wait_running(&rig, "rp-app"));
    assert_eq!(
        rig.calls("runtime.prepare").len(),
        2,
        "with reuse_plan = false the adapter is asked at the boot"
    );
    rig.stop("rp-app");
}

#[test]
fn automatic_relaunch_asks_the_adapter_when_reuse_is_off() {
    let m = marker();
    let rig = runtime_rig_with(
        |work| {
            let failing =
                json!({ "program": "sh", "args": ["-c", "sleep 0.3; exit 1"], "cwd": work });
            script_plans(vec![failing, sleep_plan(work, &m)])
        },
        &["sh", "sleep"],
        &[],
        &[FAST],
        "reuse_plan = false\n",
        &[],
    );
    let name = "fresh-relaunch";
    let reply = rig.start(name, json!({}));
    assert_eq!(reply["type"], "started", "{reply}");
    assert!(wait_for(10, || rig
        .pid_of(name)
        .is_some_and(|pid| cmdline_of(pid).contains(&m))));
    assert_eq!(rig.calls("runtime.prepare").len(), 2);
    assert_eq!(rig.calls("runtime.plan").len(), 2);
    assert_eq!(rig.stop(name)["type"], "stopped");
}

#[test]
fn automatic_relaunch_requires_an_enabled_runtime_adapter() {
    let rig = runtime_rig(
        |work| {
            let exit = format!(
                "while [ ! -f '{}' ]; do sleep 0.1; done; exit 1",
                work.join("exit").display(),
            );
            let plan = json!({ "program": "sh", "args": ["-c", exit], "cwd": work });
            script(json!([]), plan)
        },
        &["sh"],
        &[],
        &[],
    );
    let name = "disabled-relaunch";
    assert_eq!(rig.start(name, json!({}))["type"], "started");
    let reply = rig
        .daemon()
        .rpc(json!({ "type": "adapter", "op": "disable", "name": ADAPTER }));
    assert_eq!(reply["type"], "adapter", "{reply}");
    std::fs::write(rig.work.join("exit"), "").unwrap();

    assert!(wait_for(10, || last_error(&rig, name).contains("not enabled")));
    assert!(rig.pid_of(name).is_none());
    assert_eq!(rig.calls("runtime.prepare").len(), 1);
    assert!(!rig.audit_text().contains("stored_plan_used"));
}

#[test]
fn a_persons_start_or_restart_never_falls_back_on_the_stored_plan() {
    let m = marker();
    // the first `runtime.prepare` is answered (one build step), every later one hangs
    let rig = runtime_rig(
        |work| {
            let built = work.join("built.txt");
            let body = format!("echo built >> '{}'", built.display());
            json!([
                { "on": "runtime.prepare", "times": 1, "do": { "reply": { "result": { "steps": [step("build", json!(["sh", "-c", body]), 30)], "notes": [] } } } },
                { "on": "runtime.prepare", "do": "hang" },
                { "on": "runtime.plan", "do": { "reply": { "result": sleep_plan(work, &m) } } }
            ])
        },
        &["sleep", "sh"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("pf-app", json!({}))["type"], "started");
    // a restart: the adapter is asked, does not answer, and the app is not started from the
    // plan stored by the first launch
    let restart = rig
        .daemon()
        .rpc(json!({ "type": "restart", "selector": { "by": "name", "value": "pf-app" } }));
    let code = restart["items"][0]["result"]["code"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        code == "E_ADAPTER_TIMEOUT" || code == "E_ADAPTER_UNAVAILABLE",
        "{restart}"
    );
    assert!(
        wait_for(10, || rig.status_of("pf-app").as_deref() == Some("errored")),
        "{:?}",
        rig.status_of("pf-app")
    );
    // and so does a start of the stopped app
    let reply = rig.start("pf-app", json!({}));
    let code = code_of(&reply);
    assert!(
        code == "E_ADAPTER_TIMEOUT" || code == "E_ADAPTER_UNAVAILABLE",
        "{reply}"
    );
    assert_eq!(builds(&rig), 1);
    assert!(!rig.audit_text().contains("stored_plan_used"));
}

#[test]
fn deleting_an_app_drops_its_stored_plan() {
    let m = marker();
    let rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("dp-gone", json!({}))["type"], "started");
    assert_eq!(rig.start("dp-kept", json!({}))["type"], "started");
    let names = |rig: &Rt| {
        rig.plan_rows()
            .into_iter()
            .map(|(app, _)| app)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&rig),
        ["dp-gone", "dp-kept"],
        "a launch stores its plan"
    );
    let deleted = rig
        .daemon()
        .rpc(json!({ "type": "delete", "selector": { "by": "name", "value": "dp-gone" } }));
    assert_eq!(deleted["type"], "deleted", "{deleted}");
    assert_eq!(
        names(&rig),
        ["dp-kept"],
        "the plan of a deleted app goes with it, the others stay"
    );
    assert_eq!(rig.stop("dp-kept")["type"], "stopped");
}

#[test]
fn removing_an_adapter_drops_the_plans_it_made() {
    let m = marker();
    let rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[FAST],
    );
    assert_eq!(rig.start("ra-app", json!({}))["type"], "started");
    assert_eq!(
        rig.plan_rows(),
        [("ra-app".to_string(), ADAPTER.to_string())]
    );
    assert_eq!(rig.stop("ra-app")["type"], "stopped");
    let removed = rig
        .daemon()
        .rpc(json!({ "type": "adapter", "op": "remove", "name": ADAPTER, "purge": false }));
    assert_eq!(
        (removed["type"].as_str(), removed["kind"].as_str()),
        (Some("adapter"), Some("done")),
        "{removed}"
    );
    assert_eq!(
        rig.plan_rows(),
        [],
        "a plan outlives neither its app nor its adapter"
    );
}

/// The adapter answers `runtime.prepare` with one build step and then does not answer
/// `runtime.plan`: the steps ran, and the plan cannot be asked for.
fn plan_hangs_after_building(work: &Path) -> Value {
    let built = work.join("built.txt");
    let body = format!("echo built >> '{}'", built.display());
    json!([
        { "on": "runtime.prepare", "do": { "reply": { "result": { "steps": [step("build", json!(["sh", "-c", body]), 30)], "notes": [] } } } },
        { "on": "runtime.plan", "do": "hang" }
    ])
}

#[test]
fn reboot_after_the_build_steps_ran_and_the_plan_cannot_be_asked_uses_the_stored_plan() {
    let m = marker();
    let mut rig = runtime_rig(
        |work| building_script(work, &m),
        &["sleep", "sh"],
        &[],
        &[STORED_PLAN_CALL, ("RUST_LOG", "oxidepmd=warn")],
    );
    let reply = rig.start_with_timeout("bp-app", Duration::from_secs(60));
    assert_eq!(reply["type"], "started", "{reply}");
    assert_eq!(builds(&rig), 1);
    // the plan of the first launch had a build step, so the boot asks the adapter; the adapter
    // answers `runtime.prepare`, the step runs again, and `runtime.plan` hangs
    rig.shutdown_daemon();
    rig.set_script(plan_hangs_after_building(&rig.work));
    rig.boot_daemon();
    assert!(
        wait_running(&rig, "bp-app"),
        "the app runs on the plan stored by the first launch: {}",
        last_error(&rig, "bp-app")
    );
    assert_eq!(builds(&rig), 2, "the build steps of this boot did run");
    assert!(
        wait_for(10, || rig.calls("runtime.plan").len() >= 2),
        "the boot plan request reached the adapter"
    );
    assert_eq!(
        (
            rig.calls("runtime.prepare").len(),
            rig.calls("runtime.plan").len()
        ),
        (2, 2),
        "the adapter was asked for both"
    );
    assert_sleep_command(rig.pid_of("bp-app").expect("a pid"), &m);
    rig.wait_for_stored_plan_audit();
    rig.daemon()
        .wait_stderr_line(&["bp-app", "started from the launch plan it made earlier"]);
    rig.stop("bp-app");
}

/// A saved plan is discarded if its program is no longer on the app’s search path.
#[test]
fn stored_plan_whose_program_is_gone_is_not_used() {
    use std::os::unix::fs::PermissionsExt;
    let (m1, m2) = (marker(), marker());
    let mut rig = runtime_rig(
        |work| {
            let tool = work.join("mysleep");
            std::fs::write(&tool, "#!/bin/sh\nexec sleep \"$@\"\n").unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
            let plan = json!({ "program": tool.display().to_string(), "args": [m1], "cwd": work.display().to_string() });
            script(json!([]), plan)
        },
        &["mysleep", "sleep"],
        &[],
        &[FAST],
    );
    assert_eq!(
        rig.start("pg-app", json!({ "env": { "PATH": ".:/usr/bin:/bin" } }))["type"],
        "started"
    );
    let pid = rig.pid_of("pg-app").expect("a pid");
    assert!(
        wait_for(10, || cmdline_of(pid).contains(&m1)),
        "{}",
        cmdline_of(pid)
    );
    // the daemon goes down (the app is to come back at the boot); the program goes, and the
    // adapter now plans with a program that is there
    rig.shutdown_daemon();
    std::fs::remove_file(rig.work.join("mysleep")).unwrap();
    rig.set_script(script(json!([]), sleep_plan(&rig.work, &m2)));
    rig.boot_daemon();
    assert!(
        wait_running(&rig, "pg-app"),
        "{}",
        last_error(&rig, "pg-app")
    );
    assert_eq!(
        rig.calls("runtime.prepare").len(),
        2,
        "the stored plan was not used: the adapter was asked"
    );
    let pid = rig.pid_of("pg-app").expect("a pid");
    assert!(
        wait_for(10, || cmdline_of(pid)
            .trim_end()
            .ends_with(&format!("sleep {m2}"))),
        "{}",
        cmdline_of(pid)
    );
    assert!(!rig.audit_text().contains("stored_plan_used"));
    rig.stop("pg-app");
}

#[test]
fn an_app_whose_first_start_failed_leaves_no_stored_plan() {
    // The plan is stored after validation. Its missing interpreter then prevents spawn.
    let rig = runtime_rig(
        |work| {
            use std::os::unix::fs::PermissionsExt;
            let tool = work.join("missing-interpreter");
            let interpreter = work.join("interpreter");
            std::fs::write(&tool, format!("#!{}\n", interpreter.display())).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
            let plan = json!({ "program": tool.display().to_string(), "args": [], "cwd": work.display().to_string() });
            script(json!([]), plan)
        },
        &["missing-interpreter"],
        &[],
        &[FAST],
    );
    let reply = rig.start("ff-app", json!({ "env": { "PATH": ".:/usr/bin:/bin" } }));
    assert_eq!(reply["type"], "error", "{reply}");
    assert!(rig.app("ff-app").is_none(), "no row is left");
    assert_eq!(rig.plan_rows(), [], "and no plan");
}

/// `YYYY-MM-DDTHH:MM:SS`, then no fraction or 3, 6 or 9 digits, then `+00:00`.
fn is_plus_zero_text(text: &str) -> bool {
    let b = text.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if b.len() < 25 || !text.is_ascii() || !text.ends_with("+00:00") {
        return false;
    }
    let fraction = &b[19..b.len() - 6];
    digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && b[10] == b'T'
        && digits(11..13)
        && b[13] == b':'
        && digits(14..16)
        && b[16] == b':'
        && digits(17..19)
        && (fraction.is_empty()
            || (matches!(fraction.len(), 4 | 7 | 10)
                && fraction[0] == b'.'
                && fraction[1..].iter().all(u8::is_ascii_digit)))
}

#[test]
fn a_stored_plan_names_when_it_was_made_with_a_plus_zero_offset() {
    let m = marker();
    let rig = runtime_rig(
        |work| script(json!([]), sleep_plan(work, &m)),
        &["sleep"],
        &[],
        &[],
    );
    assert_eq!(rig.start("dated-plan", json!({}))["type"], "started");
    assert!(wait_for(10, || !rig.plan_times().is_empty()));
    let times = rig.plan_times();
    assert_eq!(times.len(), 1);
    assert!(is_plus_zero_text(&times[0]), "{}", times[0]);
    assert!(is_plus_zero_text("2026-12-10T12:34:56.123400+00:00"));
    assert!(!is_plus_zero_text("2026-12-10T12:34:56.1234+00:00"));
    assert!(!is_plus_zero_text("2026-12-10T12:34:56.123400Z"));
    assert_eq!(rig.stop("dated-plan")["type"], "stopped");
}
