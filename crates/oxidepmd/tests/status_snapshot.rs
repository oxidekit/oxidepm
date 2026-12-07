//! The combined status reply over the daemon sockets.

mod common;

use std::time::{Duration, Instant};

use common::daemon::DaemonProc;
use oxidepm_core::{AppInfo, AppSpec, AppStatus, HealthCheck, RestartMode, Runtime};
use serde::Deserialize;
use serde_json::{json, Value};
use tempfile::TempDir;

#[test]
fn status_snapshot_reports_live_and_exited_apps() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn_with_env(
        &tmp.path().join("home"),
        &[("OXIDEPM_SAMPLE_INTERVAL_MS", "100")],
    );
    let spec = |name: &str, script: &str| {
        let mut spec = AppSpec::new(name.into(), Runtime::CMD, "sh".into(), tmp.path().into());
        spec.args = vec!["-c".into(), script.into()];
        spec.restart_mode = RestartMode::Never;
        spec
    };
    let started = daemon.rpc(json!({
        "type": "start", "spec": spec("worker", "printf 'working\\n'; sleep 300 & wait")
    }));
    assert_eq!(started["type"], "started", "{started}");
    let exited = daemon.rpc(json!({"type": "start", "spec": spec("job", "exit 7")}));
    assert_eq!(exited["type"], "started", "{exited}");

    let deadline = Instant::now() + common::WAIT_CAP;
    let apps = loop {
        let reply = daemon.rpc(json!({"type": "status_snapshot"}));
        assert_eq!(reply["type"], "status_snapshot", "{reply}");
        let apps = reply["apps"].as_array().unwrap();
        assert_eq!(apps.len(), 2, "{apps:?}");
        if apps[0]["tree"]["process_count"] == 2
            && apps[0]["seconds_since_output"].as_u64().is_some()
            && apps[1]["last_exit"]["code"] == 7
        {
            break apps.clone();
        }
        assert!(Instant::now() < deadline, "{reply}");
        std::thread::sleep(Duration::from_millis(50));
    };

    let worker = &apps[0];
    assert_eq!(worker["id"], started["id"]);
    assert_eq!(worker["name"], "worker");
    assert_eq!(worker["state"], "running");
    assert_eq!(worker["desired"], "running");
    assert!(worker["pid"].as_u64().unwrap() > 0);
    assert!(worker["tree"]["memory_bytes"].as_u64().unwrap() > 0);
    assert!(worker["tree"]["cpu_percent"].as_f64().unwrap() >= 0.0);
    assert_eq!(worker["restarts"], 0);
    assert_eq!(worker.get("hold_reason"), Some(&Value::Null));
    assert_eq!(worker["health"]["healthy"], true);
    assert_eq!(worker.get("last_exit"), Some(&Value::Null));

    let job = &apps[1];
    assert_eq!(job["id"], exited["id"]);
    assert_eq!(job["name"], "job");
    assert_eq!(job["state"], "errored");
    assert_eq!(job.get("pid"), Some(&Value::Null));
    assert_eq!(job["tree"]["process_count"], 0);
    assert_eq!(job.get("seconds_since_output"), Some(&Value::Null));
    assert_eq!(job["health"]["healthy"], false);
    assert_eq!(job["last_exit"], json!({"code": 7, "signal": null}));

    let stopped =
        daemon.rpc(json!({"type": "stop", "selector": {"by": "name", "value": "worker"}}));
    assert_eq!(stopped["type"], "stopped", "{stopped}");
    let reply = daemon.rpc(json!({"type": "status_snapshot"}));
    assert_eq!(reply["apps"][0]["desired"], "stopped", "{reply}");
    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
}

#[test]
fn status_snapshot_omits_private_configuration_on_both_sockets() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    std::fs::write(tmp.path().join("private.txt"), "private-file-contents\n").unwrap();
    let mut spec = AppSpec::new(
        "worker".into(),
        Runtime::CMD,
        "sh".into(),
        tmp.path().into(),
    );
    spec.protected = true;
    spec.env
        .insert("SERVICE_TOKEN".into(), "secret-env-value".into());
    spec.args = vec![
        "-c".into(),
        "cat private.txt; exec sleep 300 # secret-arg-value".into(),
    ];
    spec.hooks.on_start = Some("true # secret-hook-value".into());
    spec.health_check = Some(HealthCheck::script("true # secret-check-value"));
    let started = daemon.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(started["type"], "started", "{started}");

    let deadline = Instant::now() + common::WAIT_CAP;
    loop {
        let logs = daemon.rpc(json!({
            "type": "logs", "selector": {"by": "name", "value": "worker"},
            "lines": 10, "follow": false, "stdout": true, "stderr": false
        }));
        assert_eq!(logs["type"], "log_lines", "{logs}");
        if logs["lines"].to_string().contains("private-file-contents") {
            break;
        }
        assert!(Instant::now() < deadline, "fixture output was not captured");
        std::thread::sleep(Duration::from_millis(50));
    }

    let request = json!({"type": "status_snapshot"});
    let human = daemon.rpc_with(request.clone(), true);
    let agent = daemon.rpc_on(&daemon.agent_socket(), "status", None, request);
    for reply in [&human, &agent["response"]] {
        assert_eq!(reply["type"], "status_snapshot", "{reply}");
        assert_eq!(reply["apps"][0]["name"], "worker", "{reply}");
        let raw = reply.to_string();
        for secret in [
            "SERVICE_TOKEN",
            "secret-env-value",
            "secret-arg-value",
            "secret-hook-value",
            "secret-check-value",
            "private.txt",
            "private-file-contents",
        ] {
            assert!(!raw.contains(secret), "{raw}");
        }
        assert!(reply["apps"][0].get("spec").is_none(), "{reply}");
    }
    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
}

#[test]
fn protocol_two_clients_keep_the_existing_status_reply() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StatusEnvelope {
        protocol: u32,
        request_id: String,
        response: StatusResponse,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    enum StatusResponse {
        Status { apps: Vec<AppInfo> },
    }

    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let mut spec = AppSpec::new(
        "worker".into(),
        Runtime::CMD,
        "sleep".into(),
        tmp.path().into(),
    );
    spec.args.push("300".into());
    let started = daemon.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(started["type"], "started", "{started}");
    let reply = daemon.rpc_envelope(json!({
        "protocol": 2, "request_id": "old-status", "request": {"type": "status"}
    }));
    let StatusEnvelope {
        protocol,
        request_id,
        response,
    } = serde_json::from_value(reply).unwrap();
    let StatusResponse::Status { apps } = response;
    assert_eq!(protocol, 2);
    assert_eq!(request_id, "old-status");
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].spec.name, "worker");
    assert_eq!(apps[0].state.status, AppStatus::Running);
    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
}

#[test]
fn status_reports_hold_and_dependency_fields_additively() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let spec = |name: &str| {
        AppSpec::new(name.into(), Runtime::CMD, "sleep".into(), tmp.path().into())
            .with_args(vec!["300".into()])
    };
    let base = spec("base");
    let mut worker = spec("worker");
    worker.depends_on = vec!["base".into()];
    let by_name = |app: &str| json!({"by":"name","value":app});
    assert_eq!(
        daemon.rpc(json!({"type":"start","spec":base}))["type"],
        "started"
    );
    let before = daemon.rpc(json!({"type":"status_snapshot"}));
    for key in ["hold_reason", "hold_until", "wait_reason"] {
        assert_eq!(before["apps"][0].get(key), Some(&Value::Null));
    }
    assert_eq!(
        daemon.rpc(json!({"type":"stop","selector":by_name("base")}))["type"],
        "stopped"
    );
    assert_eq!(
        daemon.rpc(json!({"type":"set_hold","app":by_name("base"),"reason":"Maintenance"}))["type"],
        "ok"
    );
    assert_eq!(
        daemon.rpc(json!({"type":"start","spec":base}))["status"],
        "waiting"
    );
    assert_eq!(
        daemon.rpc(json!({"type":"start","spec":worker}))["status"],
        "waiting"
    );

    #[derive(Deserialize)]
    struct ExistingStatusRow {
        name: String,
        state: AppStatus,
        hold_reason: Option<String>,
    }
    let rows = daemon.rpc(json!({"type":"status_snapshot"}))["apps"].clone();
    let existing: Vec<ExistingStatusRow> = serde_json::from_value(rows.clone()).unwrap();
    assert_eq!(existing[0].name, "base");
    assert_eq!(existing[0].state, AppStatus::Waiting);
    assert_eq!(existing[0].hold_reason.as_deref(), Some("Maintenance"));
    assert!(rows[0]["hold_until"].is_null());
    assert!(rows[0]["wait_reason"].is_null());
    assert!(rows[1]["hold_reason"].is_null());
    assert!(rows[1]["wait_reason"].as_str().unwrap().contains("base"));
}

#[test]
fn status_snapshot_counts_open_file_descriptors_across_the_process_tree() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn_with_env(
        &tmp.path().join("home"),
        &[("OXIDEPM_SAMPLE_INTERVAL_MS", "50")],
    );
    let spec = |name: &str, script: &str| {
        let mut spec = AppSpec::new(name.into(), Runtime::CMD, "sh".into(), tmp.path().into());
        spec.args = vec!["-c".into(), script.into()];
        spec.restart_mode = RestartMode::Never;
        spec
    };
    let lean = daemon.rpc(json!({
        "type": "start",
        "spec": spec("lean", "exec sleep 300")
    }));
    assert_eq!(lean["type"], "started", "{lean}");
    let busy = daemon.rpc(json!({
        "type": "start",
        "spec": spec(
            "busy",
            "exec 3</dev/null 4</dev/null 5</dev/null 6</dev/null 7</dev/null 8</dev/null 9</dev/null; sleep 300 & wait"
        )
    }));
    assert_eq!(busy["type"], "started", "{busy}");
    let exited = daemon.rpc(json!({"type": "start", "spec": spec("done", "exit 0")}));
    assert_eq!(exited["type"], "started", "{exited}");

    let deadline = Instant::now() + common::WAIT_CAP;
    let apps = loop {
        let reply = daemon.rpc(json!({"type": "status_snapshot"}));
        assert_eq!(reply["type"], "status_snapshot", "{reply}");
        let apps = reply["apps"].as_array().unwrap();
        assert_eq!(apps.len(), 3, "{apps:?}");
        if apps[0]["tree"]["process_count"] == 1
            && apps[0]["open_fds"].as_u64().is_some()
            && apps[1]["tree"]["process_count"] == 2
            && apps[1]["open_fds"].as_u64().is_some()
            && apps[2]["pid"].is_null()
            && apps[2]["state"] == "errored"
        {
            break apps.clone();
        }
        assert!(Instant::now() < deadline, "{reply}");
        std::thread::sleep(Duration::from_millis(50));
    };

    let lean_fds = apps[0]["open_fds"].as_u64().unwrap();
    let busy_fds = apps[1]["open_fds"].as_u64().unwrap();
    assert!(lean_fds >= 3, "expected at least stdio fds: {lean_fds}");
    assert!(
        busy_fds >= lean_fds + 14,
        "expected extra descriptors across parent and child: lean={lean_fds}, busy={busy_fds}"
    );
    assert_eq!(apps[2].get("open_fds"), Some(&Value::Null));

    assert_eq!(
        daemon.rpc(json!({"type": "stop", "selector": {"by": "name", "value": "lean"}}))["type"],
        "stopped"
    );
    let after_stop = daemon.rpc(json!({"type": "status_snapshot"}));
    assert_eq!(after_stop["apps"][0].get("open_fds"), Some(&Value::Null));
    assert_eq!(daemon.rpc(json!({"type": "kill"}))["type"], "ok");
}
