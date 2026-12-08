//! Leak-surface and negative security tests for spawn-time secret references.

mod common;

use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::daemon::{DaemonProc, Signal};
use common::fixture::{install, wait_adapter_state, wait_until, InstallSpec, Installed};
use flate2::read::GzDecoder;
use oxidepm_core::{AppSpec, Paths, RestartMode, Runtime, Selector};
use oxidepm_db::Database;
use oxidepmd::supervisor::secrets::{SecretSource, SecretValue, SecretValues};
use oxidepmd::supervisor::Supervisor;
use serde_json::json;
use sqlx::Row;
use tempfile::TempDir;

fn base64_encode(input: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(alphabet[(b0 >> 2) as usize] as char);
        out.push(alphabet[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(alphabet[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[(b2 & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

fn assert_no_marker_forms(label: &str, haystack: &str, marker: &str) {
    const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let b64 = base64_encode(marker.as_bytes(), STD, true);
    let b64_url = base64_encode(marker.as_bytes(), URL, false);
    let lo = hex_lower(marker.as_bytes());
    let hi = hex_upper(marker.as_bytes());
    for (kind, needle) in [
        ("plain", marker),
        ("base64", b64.as_str()),
        ("base64url", b64_url.as_str()),
        ("hex-lower", lo.as_str()),
        ("hex-upper", hi.as_str()),
    ] {
        assert!(
            !haystack.contains(needle),
            "{label} leaked secret in {kind} form"
        );
    }
}

fn enable_agent_socket(home: &Path) {
    fs::create_dir_all(home).unwrap();
    fs::write(home.join("daemon.toml"), "agent_socket = true\n").unwrap();
}

fn boot(home: &Path, fixture: &Installed) -> DaemonProc {
    let pairs = fixture.env();
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let daemon = DaemonProc::spawn_with_env(home, &refs);
    daemon.wait_for_boot();
    daemon
}

fn shutdown(mut daemon: DaemonProc) {
    daemon.signal(Signal::SIGTERM);
    assert!(daemon.wait_exit().success());
}

fn app_spec(dir: &Path, name: &str, script: &str) -> AppSpec {
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "sh".into(), dir.into());
    spec.args = vec!["-c".into(), script.into()];
    spec.restart_mode = RestartMode::Never;
    spec
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_value_is_not_in_any_response_an_ai_actor_can_get() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    enable_agent_socket(&home);

    let marker = "AI-READ-ZERO-LEAK-MARKER-9012";
    let provider = install(
        &home,
        InstallSpec {
            provides: json!({ "serves": ["provider.secret"] }),
            ..InstallSpec::service(
                "vault",
                json!([
                    {
                        "on": "provider.secret",
                        "do": { "reply": { "result": { "value": marker } } }
                    }
                ]),
            )
        },
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    let mut spec = app_spec(
        &work,
        "ai-scan-app",
        "printf 'boot %s done\\n' \"$APP_SECRET\"; exec sleep 60",
    );
    spec.secret_env
        .insert("APP_SECRET".into(), "scan.secret".into());
    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": spec }))["type"],
        "started"
    );

    let log_path = Paths::new(&home).log_path("ai-scan-app", "out");
    assert!(
        wait_until(10, || fs::read_to_string(&log_path)
            .is_ok_and(|s| s.contains("done")))
        .await
    );

    let agent_sock = daemon.agent_socket();
    let read_requests = [
        ("status", json!({ "type": "status" })),
        ("status_snapshot", json!({ "type": "status_snapshot" })),
        (
            "show",
            json!({ "type": "show", "selector": { "by": "name", "value": "ai-scan-app" } }),
        ),
        (
            "describe",
            json!({ "type": "describe", "selector": { "by": "name", "value": "ai-scan-app" } }),
        ),
        (
            "logs",
            json!({
                "type": "logs",
                "selector": { "by": "name", "value": "ai-scan-app" },
                "lines": 100,
                "follow": false,
                "stdout": true,
                "stderr": true
            }),
        ),
        ("adapter.list", json!({ "type": "adapter", "op": "list" })),
        (
            "adapter.info",
            json!({ "type": "adapter", "op": "info", "name": "vault" }),
        ),
        ("approval.list", json!({ "type": "approval.list" })),
        ("daemon_status", json!({ "type": "daemon_status" })),
        ("audit.tail", json!({ "type": "audit.tail", "limit": 50 })),
    ];

    for (label, req) in read_requests {
        let reply = daemon.rpc_on(&agent_sock, label, Some("ai:reader"), req);
        assert_ne!(
            reply["response"]["type"], "error",
            "read {label} failed unexpectedly: {reply}"
        );
        let wire = reply.to_string();
        assert_no_marker_forms(label, &wire, marker);
        if label == "logs" {
            assert!(wire.contains("<redacted>"), "{wire}");
        }
    }

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_secret_cannot_be_sent_by_a_client_or_an_adapter_as_a_request() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");

    // Adapter sends an inbound `provider.secret` request to the daemon on start.
    let probe = install(
        &home,
        InstallSpec {
            ..InstallSpec::service(
                "probe",
                json!([
                    {
                        "on": "initialized",
                        "do": {
                            "garbage": {
                                "text": "{\"jsonrpc\":\"2.0\",\"id\":77,\"method\":\"provider.secret\",\"params\":{\"ref\":\"db.pass\",\"app_id\":1,\"app_name\":\"api\"}}"
                            }
                        }
                    }
                ]),
            )
        },
    )
    .await;

    let daemon = boot(&home, &probe);
    assert!(wait_adapter_state(&daemon, "probe", "ready", 10).await);

    // 1. Public IPC client trying to send provider.secret is rejected as E_BAD_REQUEST.
    let client_reply = daemon.rpc(json!({
        "type": "provider.secret",
        "ref": "db.pass",
        "app_id": 1,
        "app_name": "api"
    }));
    assert_eq!(client_reply["type"], "error", "{client_reply}");
    assert_eq!(client_reply["code"], "E_BAD_REQUEST", "{client_reply}");

    // 2. Adapter sending provider.secret inbound over its channel gets JSON-RPC METHOD_NOT_FOUND (-32601).
    assert!(
        wait_until(10, || probe.report().iter().any(|row| {
            row["what"] == "frame"
                && row["dir"] == "in"
                && row["frame"]["id"] == 77
                && row["frame"]["error"]["code"] == -32601
        }))
        .await,
        "expected -32601 reply to inbound provider.secret: {:?}",
        probe.report()
    );

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_value_is_not_in_audit_files_events_or_adapter_event_queues() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let marker = "AUDIT-EVENT-ZERO-LEAK-4488";
    let shared_script = json!([
        {
            "on": "provider.secret",
            "only_in": "vault",
            "do": { "reply": { "result": { "value": marker } } }
        }
    ]);

    let vault = install(
        &home,
        InstallSpec {
            provides: json!({ "serves": ["provider.secret"] }),
            ..InstallSpec::service("vault", shared_script.clone())
        },
    )
    .await;
    let _observer = install(
        &home,
        InstallSpec {
            perms: Some(json!({ "events": ["lifecycle", "approval"] })),
            ..InstallSpec::service("observer", shared_script)
        },
    )
    .await;

    let daemon = boot(&home, &vault);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);
    assert!(wait_adapter_state(&daemon, "observer", "ready", 10).await);

    let mut spec = app_spec(&work, "event-app", "exec sleep 60");
    spec.secret_env.insert("TOK".into(), "event.tok".into());
    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": spec }))["type"],
        "started"
    );
    assert_eq!(
        daemon.rpc(json!({
            "type": "restart",
            "selector": { "by": "name", "value": "event-app" }
        }))["type"],
        "restarted"
    );
    assert_eq!(
        daemon.rpc(json!({
            "type": "stop",
            "selector": { "by": "name", "value": "event-app" }
        }))["type"],
        "stopped"
    );

    // Wait until observer received lifecycle events.
    assert!(
        wait_until(10, || vault.report().iter().any(|row| {
            row["what"] == "frame"
                && row["dir"] == "in"
                && row["frame"]["method"] == "event"
                && row["frame"]["params"]["family"] == "lifecycle"
        }))
        .await
    );

    let stderr_text = daemon.stderr();
    shutdown(daemon);

    let paths = Paths::new(&home);
    for audit_path in [paths.audit_log(), paths.audit_security_log()] {
        if audit_path.exists() {
            let body = fs::read_to_string(&audit_path).unwrap();
            assert_no_marker_forms(&audit_path.display().to_string(), &body, marker);
        }
    }
    assert_no_marker_forms("daemon.stderr", &stderr_text, marker);

    // Scan every event frame delivered to adapters.
    for row in vault.report() {
        if row["what"] == "frame" && row["frame"]["method"] == "event" {
            assert_no_marker_forms("adapter event", &row.to_string(), marker);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_value_is_scrubbed_from_disk_logs_rotations_live_logs_and_non_human_tails() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    enable_agent_socket(&home);

    let marker = "LOG-SCRUB-LITERAL-MARKER-7741";
    let multi_a = "MULTILINE-PART-ONE-6611";
    let multi_b = "MULTILINE-PART-TWO-6622";
    let multiline = format!("{multi_a}\n{multi_b}");

    // Single service serves provider.secret and receives live log events for opted-in apps.
    let provider = install(
        &home,
        InstallSpec {
            perms: Some(json!({ "events": ["lifecycle", "log"] })),
            provides: json!({ "serves": ["provider.secret"] }),
            ..InstallSpec::service(
                "vault",
                json!([
                    {
                        "on": "provider.secret",
                        "when": { "ref": "lit.tok" },
                        "do": { "reply": { "result": { "value": marker } } }
                    },
                    {
                        "on": "provider.secret",
                        "when": { "ref": "multi.tok" },
                        "do": { "reply": { "result": { "value": multiline } } }
                    }
                ]),
            )
        },
    )
    .await;

    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    // Emit literal secret, multiline lines, invalid UTF-8 with secret, and enough lines to rotate + gzip.
    let script = r#"
printf 'stdout literal=%s\n' "$LIT_SECRET"
printf 'stderr literal=%s\n' "$LIT_SECRET" >&2
printf 'multi=%s\n' "$MULTI_SECRET"
printf 'bad \377 utf8 %s\n' "$LIT_SECRET"
i=0
while [ "$i" -lt 40 ]; do
  printf 'pad-%02d xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx %s\n' "$i" "$LIT_SECRET"
  i=$((i + 1))
done
printf 'ALL_WRITTEN_DONE\n'
exec sleep 60
"#;
    let mut spec = app_spec(&work, "echo-secret", script);
    spec.log_max_size = Some(1024);
    spec.log_max_files = Some(5);
    spec.log_compress = true;
    spec.secret_env
        .insert("LIT_SECRET".into(), "lit.tok".into());
    spec.secret_env
        .insert("MULTI_SECRET".into(), "multi.tok".into());
    spec.adapters
        .insert("vault".into(), json!({ "log_stream": true }));

    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": spec }))["type"],
        "started"
    );

    let logs_dir = Paths::new(&home).logs_dir();
    let out_log = Paths::new(&home).log_path("echo-secret", "out");
    assert!(
        wait_until(10, || fs::read_to_string(&out_log)
            .is_ok_and(|s| s.contains("ALL_WRITTEN_DONE")))
        .await
    );

    // Wait for live log events to reach the fixture.
    assert!(
        wait_until(10, || provider.report().iter().any(|row| {
            row["what"] == "frame"
                && row["dir"] == "in"
                && row["frame"]["params"]["family"] == "log"
                && row["frame"]["params"]["data"]["lines"]
                    .as_array()
                    .is_some_and(|ls| ls.iter().any(|l| l["line"] == "ALL_WRITTEN_DONE"))
        }))
        .await
    );

    // Check human and AI log tails over IPC.
    let human_logs = daemon.rpc(json!({
        "type": "logs",
        "selector": { "by": "name", "value": "echo-secret" },
        "lines": 100,
        "follow": false,
        "stdout": true,
        "stderr": true
    }));
    let human_text = human_logs.to_string();
    assert!(human_text.contains("<redacted>"), "{human_text}");
    assert!(!human_text.contains(marker), "{human_text}");
    assert!(!human_text.contains(multi_a), "{human_text}");
    assert!(!human_text.contains(multi_b), "{human_text}");

    let ai_logs = daemon.rpc_on(
        &daemon.agent_socket(),
        "ai-logs",
        Some("ai:reader"),
        json!({
            "type": "logs",
            "selector": { "by": "name", "value": "echo-secret" },
            "lines": 100,
            "follow": false,
            "stdout": true,
            "stderr": true
        }),
    );
    let ai_text = ai_logs.to_string();
    assert!(ai_text.contains("<redacted>"), "{ai_text}");
    assert!(!ai_text.contains(marker), "{ai_text}");
    assert!(!ai_text.contains(multi_a), "{ai_text}");
    assert!(!ai_text.contains(multi_b), "{ai_text}");

    // Check live log events delivered to the adapter.
    let mut live_saw_redacted = false;
    for row in provider.report() {
        if row["what"] == "frame" && row["dir"] == "in" && row["frame"]["params"]["family"] == "log"
        {
            let txt = row.to_string();
            if txt.contains("<redacted>") {
                live_saw_redacted = true;
            }
            assert!(!txt.contains(marker), "live log leaked literal: {txt}");
            assert!(!txt.contains(multi_a), "live log leaked multi_a: {txt}");
            assert!(!txt.contains(multi_b), "live log leaked multi_b: {txt}");
        }
    }
    assert!(live_saw_redacted, "expected redacted live log lines");

    // Stop app so gzip rotations finish, then inspect EVERY active & decompressed rotated log file on disk.
    assert_eq!(
        daemon.rpc(json!({
            "type": "stop",
            "selector": { "by": "name", "value": "echo-secret" }
        }))["type"],
        "stopped"
    );
    shutdown(daemon);

    let mut saw_rotated_gz = false;
    let mut combined_disk = String::new();
    for entry in fs::read_dir(&logs_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("echo-secret") {
            continue;
        }
        if name.ends_with(".gz") {
            saw_rotated_gz = true;
            let mut dec = GzDecoder::new(File::open(&path).unwrap());
            let mut s = String::new();
            dec.read_to_string(&mut s).unwrap();
            combined_disk.push_str(&s);
        } else {
            combined_disk.push_str(&fs::read_to_string(&path).unwrap());
        }
    }
    assert!(saw_rotated_gz, "expected at least one rotated .gz log file");
    assert!(combined_disk.contains("<redacted>"));
    assert!(!combined_disk.contains(marker), "marker leaked to disk log");
    assert!(
        !combined_disk.contains(multi_a),
        "multi_a leaked to disk log"
    );
    assert!(
        !combined_disk.contains(multi_b),
        "multi_b leaked to disk log"
    );
    assert!(
        !combined_disk.contains("bad \u{fffd} utf8"),
        "invalid UTF-8 line should have been dropped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_shorter_than_the_free_text_minimum_are_scrubbed_as_whole_tokens() {
    let dir = TempDir::new().unwrap();
    let paths = Arc::new(Paths::new(dir.path().join("home")));
    paths.ensure_dirs().unwrap();
    let db = Database::new(&paths.db()).await.unwrap();
    let sup = Arc::new(Supervisor::new(db, Arc::clone(&paths)).await.unwrap());

    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let id = sup
        .start(app_spec(&work, "short-scrub", "exec sleep 60"))
        .await
        .unwrap();

    // Register a short 2-byte value directly in the registry as a backstop test.
    let short = SecretValue::from_raw_for_test("ab");
    sup.secret_registry()
        .register(id, 99, SecretValues::new(vec![short]));

    let log_path = paths.log_path("short-scrub", "out");
    fs::write(&log_path, "[2026-01-01 00:00:00.000] cab ab token=ab abc\n").unwrap();

    let lines = sup
        .read_logs(
            &Selector::ByName("short-scrub".into()),
            10,
            true,
            false,
            Some(6),
        )
        .unwrap();
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("cab <redacted> token=<redacted> abc"),
        "{lines:?}"
    );

    sup.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_launch_leaves_no_value_in_error_messages() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let marker = "FAILED-SPAWN-SECRET-MARKER-3391";
    let provider = install(
        &home,
        InstallSpec {
            provides: json!({ "serves": ["provider.secret"] }),
            ..InstallSpec::service(
                "vault",
                json!([
                    {
                        "on": "provider.secret",
                        "do": { "reply": { "result": { "value": marker } } }
                    }
                ]),
            )
        },
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    // Command does not exist -> provider resolves secret, then spawn fails.
    let mut spec = AppSpec::new(
        "bad-spawn".into(),
        Runtime::CMD,
        work.join("definitely-missing-binary").display().to_string(),
        work.clone(),
    );
    spec.restart_mode = RestartMode::Never;
    spec.secret_env.insert("TOK".into(), "bad.tok".into());

    let reply = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "error", "{reply}");
    assert_no_marker_forms("failed launch reply", &reply.to_string(), marker);

    let stderr_text = daemon.stderr();
    shutdown(daemon);
    assert_no_marker_forms("failed launch daemon stderr", &stderr_text, marker);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_value_is_not_in_the_daemon_environment_or_any_command_line() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let marker = "PROC-SCAN-SECRET-MARKER-5520";
    let provider = install(
        &home,
        InstallSpec {
            provides: json!({ "serves": ["provider.secret"] }),
            ..InstallSpec::service(
                "vault",
                json!([
                    {
                        "on": "provider.secret",
                        "do": { "reply": { "result": { "value": marker } } }
                    }
                ]),
            )
        },
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    let mut spec = app_spec(&work, "proc-check", "exec sleep 60");
    spec.secret_env.insert("PROC_TOK".into(), "proc.tok".into());
    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": spec }))["type"],
        "started"
    );
    let show = daemon.rpc(json!({
        "type": "show",
        "selector": { "by": "name", "value": "proc-check" }
    }));
    let child_pid = show["app"]["state"]["pid"].as_u64().expect("child pid");
    let daemon_pid = daemon.pid();

    let daemon_env = fs::read(format!("/proc/{daemon_pid}/environ")).unwrap();
    let daemon_env_text = String::from_utf8_lossy(&daemon_env);
    assert_no_marker_forms("/proc/daemon/environ", &daemon_env_text, marker);

    let child_cmdline = fs::read(format!("/proc/{child_pid}/cmdline")).unwrap();
    let child_cmdline_text = String::from_utf8_lossy(&child_cmdline);
    assert_no_marker_forms("/proc/child/cmdline", &child_cmdline_text, marker);

    // Positive control: the child process itself DOES receive the secret in its environ.
    let child_env = fs::read(format!("/proc/{child_pid}/environ")).unwrap();
    let child_env_text = String::from_utf8_lossy(&child_env);
    assert!(
        child_env_text.contains(&format!("PROC_TOK={marker}")),
        "positive control failed: child environ missing secret"
    );

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_registry_entry_is_gone_after_stop_delete_and_daemon_shutdown() {
    struct StaticSecrets;
    #[async_trait]
    impl SecretSource for StaticSecrets {
        async fn resolve(
            &self,
            _app_id: u32,
            _app_name: &str,
            _reference: &str,
        ) -> oxidepm_core::Result<SecretValue> {
            Ok(SecretValue::from_provider_reply("REGISTRY-CLEANUP-MARKER-88".into()).unwrap())
        }
    }

    let dir = TempDir::new().unwrap();
    let paths = Arc::new(Paths::new(dir.path().join("home")));
    paths.ensure_dirs().unwrap();
    let db = Database::new(&paths.db()).await.unwrap();
    let sup = Arc::new(
        Supervisor::with_secrets(db, Arc::clone(&paths), Arc::new(StaticSecrets))
            .await
            .unwrap(),
    );
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();

    // 1. Stop clears registry entry immediately.
    let mut s1 = app_spec(&work, "reg-stop", "exec sleep 60");
    s1.secret_env.insert("K".into(), "r.one".into());
    let id1 = sup.start(s1).await.unwrap();
    assert!(sup.secret_registry().has_entries(id1));
    sup.stop(id1).await.unwrap();
    assert!(!sup.secret_registry().has_entries(id1));

    // 2. Delete clears registry entry immediately.
    let mut s2 = app_spec(&work, "reg-del", "exec sleep 60");
    s2.secret_env.insert("K".into(), "r.two".into());
    let id2 = sup.start(s2).await.unwrap();
    assert!(sup.secret_registry().has_entries(id2));
    sup.delete(id2).await.unwrap();
    assert!(!sup.secret_registry().has_entries(id2));

    // 3. Shutdown clears all remaining registry entries.
    let mut s3 = app_spec(&work, "reg-shut", "exec sleep 60");
    s3.secret_env.insert("K".into(), "r.three".into());
    let id3 = sup.start(s3).await.unwrap();
    assert!(sup.secret_registry().has_entries(id3));
    sup.shutdown(Duration::from_secs(5)).await;
    assert!(sup.secret_registry().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_value_is_not_in_state_db_or_saved_file_or_backups() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let marker = "STORAGE-ZERO-LEAK-MARKER-6104";
    let provider = install(
        &home,
        InstallSpec {
            provides: json!({ "serves": ["provider.secret"] }),
            ..InstallSpec::service(
                "vault",
                json!([
                    {
                        "on": "provider.secret",
                        "do": { "reply": { "result": { "value": marker } } }
                    }
                ]),
            )
        },
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    let mut spec = app_spec(&work, "persist-check", "exec sleep 60");
    spec.secret_env
        .insert("DB_PASS".into(), "persist.db.pass".into());
    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": spec }))["type"],
        "started"
    );
    assert_eq!(
        daemon.rpc(json!({ "type": "save", "force": false }))["type"],
        "saved"
    );

    // Take a CLI backup while the app is running, if the CLI binary is present in target/debug.
    let backup_path = dir.path().join("backup.tar.gz");
    let cli_bin = Path::new(env!("CARGO_BIN_EXE_oxidepmd"))
        .parent()
        .map(|p| p.join("oxidepm"));
    let backup_status = cli_bin.filter(|p| p.is_file()).map(|bin| {
        std::process::Command::new(bin)
            .env("OXIDEPM_HOME", &home)
            .env("HOME", &home)
            .args(["backup", "-o"])
            .arg(&backup_path)
            .output()
    });

    shutdown(daemon);

    let paths = Paths::new(&home);
    // 1. Check saved.json (has reference name, never marker value).
    let saved = fs::read_to_string(paths.saved()).unwrap();
    assert!(saved.contains("persist.db.pass"), "{saved}");
    assert_no_marker_forms("saved.json", &saved, marker);

    // 2. Check raw state.db and any WAL/SHM files.
    for suffix in ["", "-wal", "-shm"] {
        let p = Path::new(&format!("{}{suffix}", paths.db().display())).to_path_buf();
        if p.exists() {
            let raw = fs::read(&p).unwrap();
            let text = String::from_utf8_lossy(&raw);
            assert_no_marker_forms(&p.display().to_string(), &text, marker);
        }
    }

    // 3. Query every table in state.db logically.
    let db = Database::new(&paths.db()).await.unwrap();
    let tables: Vec<String> = sqlx::query("SELECT name FROM sqlite_master WHERE type='table'")
        .fetch_all(db.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get::<String, _>(0))
        .collect();
    for table in tables {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT * FROM \"{table}\"")))
            .fetch_all(db.pool())
            .await
            .unwrap();
        for row in rows {
            for col in 0..row.len() {
                if let Ok(Some(val)) = row.try_get::<Option<String>, _>(col) {
                    assert_no_marker_forms(&format!("state.db:{table}"), &val, marker);
                }
            }
        }
    }
    db.close().await;

    // 4. Inspect backup archive entries if backup ran.
    if let Some(Ok(out)) = backup_status {
        if out.status.success() && backup_path.exists() {
            let dec = GzDecoder::new(File::open(&backup_path).unwrap());
            let mut archive = tar::Archive::new(dec);
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                assert_no_marker_forms("backup archive", &text, marker);
            }
        }
    }
}
