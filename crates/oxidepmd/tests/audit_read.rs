//! Real-daemon integration tests for `audit.tail` and `audit.verify`.

mod common;

use common::adapter_kit::{IndexOpts, Kit, Pkg};
use common::daemon::DaemonProc;
use common::fixture::wait_until;
use oxidepm_core::audit_chain::{link, GENESIS};
use oxidepm_core::{AppSpec, Runtime};
use oxidepmd::audit::ALLOWED_KEYS;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

fn allowed_key_set() -> HashSet<&'static str> {
    ALLOWED_KEYS.iter().copied().collect()
}

fn assert_only_allowed_keys(value: &Value) {
    let allowed = allowed_key_set();
    fn walk(val: &Value, allowed: &HashSet<&str>) {
        match val {
            Value::Object(map) => {
                for (k, v) in map {
                    assert!(
                        allowed.contains(k.as_str()),
                        "unexpected audit key '{k}' in {val}"
                    );
                    walk(v, allowed);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, allowed);
                }
            }
            _ => {}
        }
    }
    walk(value, &allowed);
}

fn wait_for_tail(daemon: &DaemonProc, request: Value, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = daemon.rpc(request.clone());
        if reply["type"] == "audit_lines" && predicate(&reply) {
            return reply;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for audit.tail condition; last reply: {reply}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn write_chained_lines(path: &Path, lines: &[Value]) -> String {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut prev = GENESIS.to_string();
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let mut obj = line.clone();
        obj["v"] = json!(1);
        obj["seq"] = json!((idx + 1) as u64);
        obj["prev"] = json!(prev);
        let text = serde_json::to_string(&obj).unwrap();
        prev = link(text.as_bytes());
        out.push_str(&text);
        out.push('\n');
    }
    std::fs::write(path, out).unwrap();
    prev
}

#[test]
fn hello_advertises_audit_read_feature() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = DaemonProc::spawn(&dir.path().join("home"));
    daemon.wait_for_boot();

    let hello = daemon.rpc(json!({"type": "hello", "client": "audit-test"}));
    assert_eq!(hello["type"], "hello", "{hello}");
    let features = hello["features"].as_array().expect("features array");
    assert!(
        features.iter().any(|f| f == "audit-read"),
        "expected audit-read in {features:?}"
    );
}

#[test]
fn audit_tail_works_for_human_ai_and_agent_socket_with_filters_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();

    // Start an app with a secret canary env var (dangerous human request -> recorded in both files).
    let mut spec = AppSpec::new(
        "secret-app".into(),
        Runtime::CMD,
        "sleep".into(),
        project.clone(),
    );
    spec.args.push("300".into());
    spec.env
        .insert("SECRET_TOKEN".into(), "canary-987654321".into());
    let started = daemon.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(started["type"], "started", "{started}");

    // Trigger an AI denial on daemon.sock so both main and security files have AI records.
    let denied = daemon.rpc_on(
        &daemon.socket(),
        "ai-deny-1",
        Some("ai:demo"),
        json!({"type": "delete", "selector": {"by": "name", "value": "secret-app"}}),
    );
    assert_eq!(denied["response"]["code"], "E_POLICY_DENIED", "{denied}");

    // Wait until both records are flushed on disk.
    let all = wait_for_tail(&daemon, json!({"type": "audit.tail"}), |reply| {
        let lines = reply["lines"].as_array().unwrap();
        lines.iter().any(|l| l["op"] == "start") && lines.iter().any(|l| l["op"] == "delete")
    });
    assert_eq!(all["file"], "audit.jsonl");
    assert!(!all["truncated"].as_bool().unwrap());
    let raw_text = serde_json::to_string(&all).unwrap();
    assert!(
        !raw_text.contains("canary-987654321"),
        "secret env value leaked into audit.tail: {raw_text}"
    );
    for line in all["lines"].as_array().unwrap() {
        assert_only_allowed_keys(line);
    }

    // Filter by actor, app, op, since, and security series.
    let by_actor = daemon.rpc(json!({"type": "audit.tail", "actor": "ai:demo"}));
    assert_eq!(by_actor["type"], "audit_lines", "{by_actor}");
    assert!(by_actor["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["actor"]["label"] == "demo" && l["op"] == "delete"));
    assert!(by_actor["lines"]
        .as_array()
        .unwrap()
        .iter()
        .all(|l| l["actor"]["label"] == "demo" || l["phase"] == "result"));

    let by_app = daemon.rpc(json!({"type": "audit.tail", "app": "secret-app"}));
    assert_eq!(by_app["type"], "audit_lines", "{by_app}");
    assert!(!by_app["lines"].as_array().unwrap().is_empty());

    let by_op = daemon.rpc(json!({"type": "audit.tail", "op": "start"}));
    assert_eq!(by_op["type"], "audit_lines", "{by_op}");
    assert!(by_op["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["op"] == "start"));

    let future_since = daemon.rpc(json!({
        "type": "audit.tail",
        "since": "2099-01-01T00:00:00Z"
    }));
    assert_eq!(future_since["type"], "audit_lines", "{future_since}");
    assert_eq!(future_since["lines"].as_array().unwrap().len(), 0);

    let sec = wait_for_tail(
        &daemon,
        json!({"type": "audit.tail", "security": true}),
        |reply| !reply["lines"].as_array().unwrap().is_empty(),
    );
    assert_eq!(sec["file"], "audit-security.jsonl");
    assert!(sec["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["op"] == "delete" && l["decision"] == "deny"));
    assert!(!serde_json::to_string(&sec)
        .unwrap()
        .contains("canary-987654321"));

    // ai:demo on daemon.sock and arbitrary claim on agent.sock can both call audit.tail.
    let ai_reply = daemon.rpc_on(
        &daemon.socket(),
        "ai-tail-1",
        Some("ai:demo"),
        json!({"type": "audit.tail", "limit": 10}),
    );
    assert_eq!(ai_reply["response"]["type"], "audit_lines", "{ai_reply}");

    let agent_reply = daemon.rpc_on(
        &daemon.agent_socket(),
        "agent-tail-1",
        Some("human:spoof"),
        json!({"type": "audit.tail", "limit": 10}),
    );
    assert_eq!(
        agent_reply["response"]["type"], "audit_lines",
        "{agent_reply}"
    );

    // dry_run: true is ignored for reads (returns audit_lines, not dry_run).
    let dry = daemon.rpc_dry_on(
        &daemon.socket(),
        "dry-tail",
        Some("ai:demo"),
        json!({"type": "audit.tail", "limit": 5}),
    );
    assert_eq!(dry["response"]["type"], "audit_lines", "{dry}");

    // Invalid inputs return E_INVALID_SPEC.
    let invalid_cases = [
        json!({"type": "audit.tail", "limit": 0}),
        json!({"type": "audit.tail", "limit": 501}),
        json!({"type": "audit.tail", "app": ""}),
        json!({"type": "audit.tail", "app": "a".repeat(65)}),
        json!({"type": "audit.tail", "app": "bad\napp"}),
        json!({"type": "audit.tail", "actor": ""}),
        json!({"type": "audit.tail", "actor": "a".repeat(65)}),
        json!({"type": "audit.tail", "actor": "ai:\x1b[31m"}),
        json!({"type": "audit.tail", "op": ""}),
        json!({"type": "audit.tail", "op": "a".repeat(65)}),
        json!({"type": "audit.tail", "op": "stop\r"}),
        json!({"type": "audit.tail", "since": "30m"}),
        json!({"type": "audit.tail", "since": "not-a-timestamp"}),
        json!({"type": "audit.verify", "expect_head": "short"}),
        json!({"type": "audit.verify", "expect_head": "0".repeat(33)}),
        json!({"type": "audit.verify", "expect_head": "zzzzzzzzzzzz"}),
    ];
    for req in invalid_cases {
        let reply = daemon.rpc(req.clone());
        assert_eq!(reply["type"], "error", "expected error for {req}: {reply}");
        assert_eq!(
            reply["code"], "E_INVALID_SPEC",
            "expected E_INVALID_SPEC for {req}: {reply}"
        );
    }

    // Limit default (50) and upper bound (500).
    let _ =
        daemon.rpc(json!({"type": "delete", "selector": {"by": "name", "value": "secret-app"}}));
}

#[test]
fn audit_tail_default_limit_and_max_limit_and_decision_recording() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    // Pre-populate 60 valid chained records in audit.jsonl before booting daemon.
    let mut records = Vec::new();
    for i in 1..=60u64 {
        records.push(json!({
            "ts": "2026-11-02T10:00:00.000Z",
            "phase": "note",
            "text": format!("seed-{i}"),
        }));
    }
    write_chained_lines(&home.join("audit/audit.jsonl"), &records);

    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();

    // Person's audit.tail writes NO decision line, defaults to 50 records, sets truncated=true.
    let default_tail = daemon.rpc(json!({"type": "audit.tail"}));
    assert_eq!(default_tail["type"], "audit_lines", "{default_tail}");
    assert_eq!(default_tail["lines"].as_array().unwrap().len(), 50);
    assert_eq!(default_tail["matched"], 60);
    assert_eq!(default_tail["truncated"], true);

    // Explicitly asking for limit 500 returns all 60 records, not truncated.
    let max_tail = daemon.rpc(json!({"type": "audit.tail", "limit": 500}));
    assert_eq!(max_tail["type"], "audit_lines", "{max_tail}");
    assert_eq!(max_tail["lines"].as_array().unwrap().len(), 60);
    assert_eq!(max_tail["matched"], 60);
    assert_eq!(max_tail["truncated"], false);

    // Confirm a person's audit.tail wrote zero audit.tail decision lines.
    std::thread::sleep(Duration::from_millis(150));
    let human_check = daemon.rpc(json!({"type": "audit.tail", "op": "audit.tail"}));
    assert_eq!(human_check["lines"].as_array().unwrap().len(), 0);

    // A non-human actor's audit.tail writes exactly one decision line per request.
    for n in 1..=2 {
        let reply = daemon.rpc_on(
            &daemon.socket(),
            &format!("ai-audit-{n}"),
            Some("ai:observer"),
            json!({"type": "audit.tail", "limit": 5}),
        );
        assert_eq!(reply["response"]["type"], "audit_lines", "{reply}");
    }

    let recorded = wait_for_tail(
        &daemon,
        json!({"type": "audit.tail", "actor": "ai:observer", "op": "audit.tail"}),
        |reply| {
            reply["lines"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|l| l["phase"] == "decision" && l["op"] == "audit.tail")
                .count()
                == 2
        },
    );
    let decision_count = recorded["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["phase"] == "decision" && l["op"] == "audit.tail")
        .count();
    assert_eq!(decision_count, 2, "{recorded}");
}

#[test]
fn audit_verify_covers_clean_rotated_tampered_checkpoints_and_security() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let audit_dir = home.join("audit");

    let first = json!({"v": 1, "seq": 1, "prev": GENESIS, "ts": "2026-11-02T09:00:00.000Z", "phase": "note", "text": "one"}).to_string();
    let second = json!({"v": 1, "seq": 2, "prev": link(first.as_bytes()), "ts": "2026-11-02T09:01:00.000Z", "phase": "note", "text": "two"}).to_string();
    let third = json!({"v": 1, "seq": 3, "prev": link(second.as_bytes()), "ts": "2026-11-02T09:02:00.000Z", "phase": "note", "text": "three"}).to_string();

    std::fs::create_dir_all(&audit_dir).unwrap();
    std::fs::write(
        audit_dir.join("audit.jsonl"),
        format!("{first}\n{second}\n{third}\n"),
    )
    .unwrap();
    std::fs::write(audit_dir.join("audit-security.jsonl"), format!("{first}\n")).unwrap();

    let daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();

    // Fresh clean log.
    let ok = daemon.rpc(json!({"type": "audit.verify"}));
    assert_eq!(ok["type"], "audit_verified", "{ok}");
    assert_eq!(ok["file"], "audit.jsonl");
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["files_checked"], 1);
    assert_eq!(ok["lines"], 3);
    assert_eq!(ok["head"], link(third.as_bytes()));
    assert!(ok["break"].is_null());
    assert_eq!(ok["window_starts_after_rotation"], false);

    // expect_head found.
    let cp_hash = link(second.as_bytes());
    let cp_found = daemon.rpc(json!({"type": "audit.verify", "expect_head": &cp_hash[..12]}));
    assert_eq!(cp_found["ok"], true, "{cp_found}");
    assert_eq!(cp_found["checkpoint"]["file"], "audit.jsonl");
    assert_eq!(cp_found["checkpoint"]["line"], 2);
    assert_eq!(cp_found["checkpoint"]["following"], 1);
    assert_eq!(cp_found["checkpoint_outside_window"], false);

    // expect_head missing at genesis -> broken.
    let cp_missing = daemon.rpc(json!({"type": "audit.verify", "expect_head": GENESIS}));
    assert_eq!(cp_missing["ok"], false, "{cp_missing}");
    assert_eq!(
        cp_missing["break"]["reason"],
        "expected head does not match"
    );
    assert_eq!(cp_missing["checkpoint_outside_window"], false);

    // Security series.
    let sec = daemon.rpc(json!({"type": "audit.verify", "security": true}));
    assert_eq!(sec["type"], "audit_verified", "{sec}");
    assert_eq!(sec["file"], "audit-security.jsonl");
    assert_eq!(sec["ok"], true);
    assert_eq!(sec["files_checked"], 1);
    assert_eq!(sec["lines"], 1);

    // dry_run: true is ignored on audit.verify too.
    let dry = daemon.rpc_dry_on(
        &daemon.socket(),
        "dry-verify",
        Some("ai:demo"),
        json!({"type": "audit.verify", "security": true}),
    );
    assert_eq!(dry["response"]["type"], "audit_verified", "{dry}");

    // Wait for the asynchronous audit writer to flush both records of the `ai:demo` read
    // before replacing `audit.jsonl` with synthetic rotated fixtures below.
    let deadline = Instant::now() + common::WAIT_CAP;
    loop {
        let records: Vec<Value> = std::fs::read_to_string(audit_dir.join("audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let req_id = records
            .iter()
            .find(|r| r["phase"] == "decision" && r["client_req"] == "dry-verify")
            .and_then(|r| r["req"].as_str())
            .map(str::to_string);
        if let Some(req_id) = req_id {
            if records
                .iter()
                .any(|r| r["phase"] == "result" && r["req"].as_str() == Some(req_id.as_str()))
            {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ai:demo dry-verify audit records to flush"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Rotated series (window starts after rotation -> checkpoint_outside_window).
    std::fs::write(audit_dir.join("audit.1.jsonl"), format!("{second}\n")).unwrap();
    std::fs::write(audit_dir.join("audit.jsonl"), format!("{third}\n")).unwrap();
    let rotated = daemon.rpc(json!({
        "type": "audit.verify",
        "expect_head": link(first.as_bytes())
    }));
    assert_eq!(rotated["ok"], true, "{rotated}");
    assert_eq!(rotated["files_checked"], 2);
    assert_eq!(rotated["lines"], 2);
    assert_eq!(rotated["window_starts_after_rotation"], true);
    assert!(rotated["checkpoint"].is_null());
    assert_eq!(rotated["checkpoint_outside_window"], true);

    // Tampered line -> ok: false with break.reason.
    let tampered = second.replace("two", "tampered");
    std::fs::write(audit_dir.join("audit.1.jsonl"), format!("{tampered}\n")).unwrap();
    let broken = daemon.rpc(json!({"type": "audit.verify"}));
    assert_eq!(broken["type"], "audit_verified", "{broken}");
    assert_eq!(broken["ok"], false);
    assert_eq!(broken["break"]["file"], "audit.jsonl");
    assert_eq!(broken["break"]["line"], 1);
    assert_eq!(broken["break"]["reason"], "previous hash does not match");

    // More than 64 recovered torn writes are capped at 64 with torn_writes_more reporting the rest.
    std::fs::remove_file(audit_dir.join("audit.1.jsonl")).unwrap();
    let mut prev = GENESIS.to_string();
    let mut bytes = Vec::new();
    for seq in 1..=67u64 {
        let line = json!({
            "v": 1,
            "seq": seq,
            "prev": prev,
            "ts": "2026-11-02T09:00:00.000Z",
            "phase": "note",
            "text": format!("n-{seq}")
        })
        .to_string();
        prev = link(line.as_bytes());
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        if seq < 67 {
            bytes.extend_from_slice(b"{\"partial\":");
            bytes.extend_from_slice(oxidepm_core::audit_chain::TORN_WRITE_SUFFIX);
        }
    }
    std::fs::write(audit_dir.join("audit.jsonl"), &bytes).unwrap();
    let capped = daemon.rpc(json!({"type": "audit.verify"}));
    assert_eq!(capped["ok"], true, "{capped}");
    assert_eq!(capped["torn_writes"].as_array().unwrap().len(), 64);
    assert_eq!(capped["torn_writes_more"], 2);

    // Non-regular audit file returns E_INTERNAL mentioning only the series name, never the home path.
    std::fs::remove_file(audit_dir.join("audit-security.jsonl")).unwrap();
    std::fs::create_dir(audit_dir.join("audit-security.jsonl")).unwrap();
    let err = daemon.rpc(json!({"type": "audit.verify", "security": true}));
    assert_eq!(err["type"], "error", "{err}");
    assert_eq!(err["code"], "E_INTERNAL");
    let msg = err["message"].as_str().unwrap();
    assert!(msg.contains("audit-security.jsonl"), "{msg}");
    assert!(!msg.contains(home.to_str().unwrap()), "path leaked: {msg}");
}

#[tokio::test]
async fn adapter_read_grant_can_tail_and_verify_with_byte_cap_and_dry_run() {
    let kit = Kit::new();
    let fixture = Pkg::tool("audit-reader", "0.1.0")
        .with("ai_driven", json!(true))
        .with(
            "provides",
            json!({"verbs":[
                {"name":"inspect-audit","summary":"Inspect audit log","tier":"safe"},
                {"name":"preview-audit","summary":"Preview audit read","tier":"safe","dry_run":true}
            ]}),
        )
        .perms(json!({
            "host":{"level":"read","scope":"opted-in"},
            "env_pass":["FIXTURE_SCRIPT","FIXTURE_REPORT"],
            "fs":{"read":["$STATE",kit.io_dir()],"write":["$STATE",kit.io_dir()]}
        }))
        .package();
    kit.publish(&[&fixture], &IndexOpts::default());

    // Pre-populate 650 valid chained records (~3.5 KiB each -> >2 MiB total, well over 256 KiB).
    let targets: Vec<Value> = (0..40)
        .map(|i| json!({"id": i + 1, "name": format!("app-{i:02}-{}", "x".repeat(60))}))
        .collect();
    let mut big_records = Vec::with_capacity(650);
    for i in 1..=650u64 {
        big_records.push(json!({
            "ts": "2026-11-02T10:00:00.000Z",
            "phase": "decision",
            "req": format!("r{i}"),
            "actor": {"class": "human", "label": "cli", "via": "main"},
            "op": "restart",
            "tier": "caution",
            "decision": "allow",
            "targets": targets,
        }));
    }
    write_chained_lines(&kit.home.join("audit/audit.jsonl"), &big_records);

    kit.write_script(
        "audit-reader",
        json!([{"on":"command.invoke","do":[
            {"host_request":{"request":{"type":"audit.tail","limit":500}}},
            {"host_request":{"request":{"type":"audit.verify"}}}
        ]}]),
    );
    let env = kit.script_env("audit-reader");
    let state = kit.home.join("adapters/state/audit-reader");
    let report = state.join("report.jsonl");
    let daemon = kit.daemon_with(&[
        ("FIXTURE_SCRIPT", &env[0].1),
        ("FIXTURE_REPORT", report.to_str().unwrap()),
    ]);

    let imported = kit.run(&["adapter", "import", "audit-reader"]);
    assert_eq!(imported.code, 0, "{}", imported.all());
    let enabled = kit.run(&[
        "adapter",
        "enable",
        "audit-reader",
        "--accept",
        &fixture.fingerprint(),
    ]);
    assert_eq!(enabled.code, 0, "{}", enabled.all());

    let project = kit.dir.path().join("project");
    std::fs::create_dir(&project).unwrap();

    // 1. Normal channel invocation.
    let mut normal_stream = UnixStream::connect(daemon.socket()).unwrap();
    writeln!(
        normal_stream,
        "{}",
        json!({
            "protocol": 2,
            "request_id": "audit-normal",
            "request": {
                "type": "adapter",
                "op": "invoke",
                "verb": "inspect-audit",
                "argv": [],
                "cwd": project
            }
        })
    )
    .unwrap();

    let answers = || {
        oxidepm_adapter_fixture::report::read_report(&report)
            .into_iter()
            .filter(|r| r["what"] == "host_answer")
            .collect::<Vec<_>>()
    };
    assert!(
        wait_until(10, || answers().len() >= 2).await,
        "expected 2 host answers: {:?}",
        answers()
    );
    drop(normal_stream);
    let got = answers();
    let tail_entry = got
        .iter()
        .find(|r| r["frame"]["result"]["response"]["type"] == "audit_lines")
        .unwrap_or_else(|| panic!("audit.tail answer missing in {got:#?}"));
    let tail_resp = &tail_entry["frame"]["result"]["response"];
    assert_eq!(tail_resp["type"], "audit_lines", "{tail_resp}");
    assert_eq!(tail_resp["file"], "audit.jsonl");
    assert_eq!(tail_resp["truncated"], true, "{tail_resp}");
    assert!(
        tail_resp["matched"].as_u64().unwrap() >= 650,
        "expected matched >= 650: {tail_resp}"
    );
    let returned_lines = tail_resp["lines"].as_array().unwrap();
    assert!(!returned_lines.is_empty() && returned_lines.len() < 500);
    // Entire serialized response fits comfortably inside the 256 KiB adapter frame limit.
    let frame_bytes = serde_json::to_string(&tail_entry["frame"]).unwrap().len();
    assert!(
        frame_bytes < 256 * 1024,
        "adapter frame exceeded 256 KiB: {frame_bytes}"
    );
    for line in returned_lines {
        assert_only_allowed_keys(line);
    }

    let verify_entry = got
        .iter()
        .find(|r| r["frame"]["result"]["response"]["type"] == "audit_verified")
        .unwrap_or_else(|| panic!("audit.verify answer missing in {got:#?}"));
    let verify_resp = &verify_entry["frame"]["result"]["response"];
    assert_eq!(verify_resp["type"], "audit_verified", "{verify_resp}");
    assert_eq!(verify_resp["file"], "audit.jsonl");
    assert_eq!(verify_resp["ok"], true, "{verify_resp}");
    assert!(verify_resp["lines"].as_u64().unwrap() >= 650);
    assert!(verify_resp["files_checked"].as_u64().unwrap() >= 1);

    // 2. Read-only dry-run channel invocation.
    let before = answers().len();
    let mut stream = UnixStream::connect(daemon.socket()).unwrap();
    writeln!(
        stream,
        "{}",
        json!({
            "protocol": 2,
            "request_id": "audit-dry-preview",
            "dry_run": true,
            "request": {
                "type": "adapter",
                "op": "invoke",
                "verb": "preview-audit",
                "argv": [],
                "cwd": project
            }
        })
    )
    .unwrap();
    assert!(
        wait_until(10, || answers().len() >= before + 2).await,
        "expected dry-run host answers: {:?}",
        answers()
    );
    drop(stream);
    let after = answers();
    let dry_tail = after[before..]
        .iter()
        .find(|r| r["frame"]["result"]["response"]["type"] == "audit_lines")
        .unwrap_or_else(|| {
            panic!(
                "dry-run audit.tail answer missing in {:#?}",
                &after[before..]
            )
        });
    let dry_verify = after[before..]
        .iter()
        .find(|r| r["frame"]["result"]["response"]["type"] == "audit_verified")
        .unwrap_or_else(|| {
            panic!(
                "dry-run audit.verify answer missing in {:#?}",
                &after[before..]
            )
        });
    assert_eq!(
        dry_tail["frame"]["result"]["response"]["type"], "audit_lines",
        "{dry_tail}"
    );
    assert_eq!(
        dry_verify["frame"]["result"]["response"]["type"], "audit_verified",
        "{dry_verify}"
    );
}
