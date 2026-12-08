//! Spawn-time secret reference resolution, policy enforcement, and provider routing.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::daemon::{DaemonProc, Signal};
use common::fixture::{install, wait_adapter_state, wait_until, InstallSpec, Installed};
use oxidepm_adapter_proto::{HostLevel, HostScope};
use oxidepm_core::actor::Via;
use oxidepm_core::{
    AppSpec, AppStatus, Error, HealthCheck, Hooks, Paths, RestartMode, Runtime, Selector,
};
use oxidepm_db::Database;
use oxidepm_ipc::{Envelope, Request, Response};
use oxidepmd::handlers::RequestHandler;
use oxidepmd::policy::{AdapterGrant, PeerCred, ReqCtx};
use oxidepmd::supervisor::secrets::{SecretSource, SecretValue};
use oxidepmd::supervisor::Supervisor;
use serde_json::{json, Value};
use tempfile::TempDir;

async fn install_secret_provider(
    home: &Path,
    name: &'static str,
    enabled: bool,
    script: Value,
) -> Installed {
    install(
        home,
        InstallSpec {
            enabled,
            provides: json!({ "serves": ["provider.secret"] }),
            ..InstallSpec::service(name, script)
        },
    )
    .await
}

fn boot_with(home: &Path, env: &[(&str, &str)]) -> DaemonProc {
    let daemon = DaemonProc::spawn_with_env(home, env);
    daemon.wait_for_boot();
    daemon
}

fn boot(home: &Path, fixture: &Installed) -> DaemonProc {
    let pairs = fixture.env();
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    boot_with(home, &refs)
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

fn secret_calls(fixture: &Installed) -> Vec<Value> {
    fixture
        .report()
        .into_iter()
        .filter(|row| {
            row["what"] == "frame"
                && row["dir"] == "in"
                && row["frame"]["method"] == "provider.secret"
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_with_a_secret_reference_gets_the_value_in_its_environment_only() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let marker = "S3CR3T-LAUNCH-ONLY-7192";
    let child_out = work.join("child.txt");
    let hook_out = work.join("hook.txt");
    let probe_out = work.join("probe.txt");

    let provider = install_secret_provider(
        &home,
        "vault",
        true,
        json!([
            {
                "on": "provider.secret",
                "when": { "ref": "api.token" },
                "do": { "reply": { "result": { "value": marker } } }
            }
        ]),
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    let mut spec = app_spec(
        &work,
        "secret-worker",
        &format!(
            "printf '%s' \"${{API_TOKEN:-MISSING}}\" > '{}'; exec sleep 60",
            child_out.display()
        ),
    );
    spec.secret_env
        .insert("API_TOKEN".into(), "api.token".into());
    spec.hooks = Hooks {
        on_start: Some(format!(
            "printf '%s' \"${{API_TOKEN:-ABSENT}}\" > '{}'",
            hook_out.display()
        )),
        ..Hooks::default()
    };
    let mut probe = HealthCheck::script(format!(
        "printf '%s' \"${{API_TOKEN:-ABSENT}}\" > '{}'; exit 0",
        probe_out.display()
    ));
    probe.interval_secs = 1;
    probe.timeout_secs = 1;
    probe.start_period_secs = 0;
    spec.health_check = Some(probe);

    let reply = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "started", "{reply}");

    assert!(
        wait_until(10, || std::fs::read_to_string(&child_out)
            .is_ok_and(|s| s == marker))
        .await
    );
    assert!(
        wait_until(10, || std::fs::read_to_string(&hook_out)
            .is_ok_and(|s| s == "ABSENT"))
        .await
    );
    assert!(
        wait_until(10, || std::fs::read_to_string(&probe_out)
            .is_ok_and(|s| s == "ABSENT"))
        .await
    );

    // Provider saw exact ref, app_id and app_name.
    let calls = secret_calls(&provider);
    assert_eq!(calls.len(), 1, "{calls:?}");
    let params = &calls[0]["frame"]["params"];
    assert_eq!(params["ref"], "api.token");
    assert_eq!(params["app_name"], "secret-worker");
    assert_eq!(params["app_id"], reply["id"]);

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_adapter_branch_receives_secret_env_and_prepare_step_does_not() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let marker = "RUNTIME-BRANCH-SECRET-8821";
    let prep_out = work.join("prep.txt");
    let child_out = work.join("runtime-child.txt");

    // Shared script dispatches by executable path using `only_in`.
    let shared_script = json!([
        {
            "on": "provider.secret",
            "only_in": "vault",
            "when": { "ref": "rt.key" },
            "do": { "reply": { "result": { "value": marker } } }
        },
        {
            "on": "runtime.prepare",
            "only_in": "fakelang",
            "do": {
                "reply": {
                    "result": {
                        "steps": [{
                            "id": "prep",
                            "argv": ["sh", "-c", format!("printf '%s' \"${{RT_KEY:-ABSENT}}\" > '{}'", prep_out.display())],
                            "cwd": work.display().to_string(),
                            "timeout_secs": 10
                        }],
                        "notes": []
                    }
                }
            }
        },
        {
            "on": "runtime.plan",
            "only_in": "fakelang",
            "do": {
                "reply": {
                    "result": {
                        "program": "sh",
                        "args": ["-c", format!("printf '%s' \"${{RT_KEY:-MISSING}}\" > '{}'; exec sleep 60", child_out.display())],
                        "cwd": work.display().to_string(),
                        "extra_env": { "RUNTIME_MARKER": "yes" }
                    }
                }
            }
        }
    ]);

    let vault = install_secret_provider(&home, "vault", true, shared_script.clone()).await;
    let _rt = install(
        &home,
        InstallSpec {
            provides: json!({
                "runtimes": ["fakelang"],
                "programs": ["sh"],
                "env_set": ["RUNTIME_MARKER"]
            }),
            ..InstallSpec::tool("fakelang", shared_script)
        },
    )
    .await;

    let daemon = boot(&home, &vault);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    let mut spec = AppSpec::new(
        "rt-secret-app".into(),
        "fakelang".parse().unwrap(),
        "app.fake".into(),
        work.clone(),
    );
    spec.restart_mode = RestartMode::Never;
    spec.secret_env.insert("RT_KEY".into(), "rt.key".into());

    let reply = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "started", "{reply}");

    assert!(
        wait_until(10, || std::fs::read_to_string(&prep_out)
            .is_ok_and(|s| s == "ABSENT"))
        .await
    );
    assert!(
        wait_until(10, || std::fs::read_to_string(&child_out)
            .is_ok_and(|s| s == marker))
        .await
    );

    // Runtime extra_env key clashing with secret_env is refused closed.
    let mut clash_spec = AppSpec::new(
        "rt-clash-app".into(),
        "fakelang".parse().unwrap(),
        "app.fake".into(),
        work.clone(),
    );
    clash_spec.restart_mode = RestartMode::Never;
    clash_spec
        .secret_env
        .insert("RUNTIME_MARKER".into(), "rt.key".into());
    let clash_reply = daemon.rpc(json!({ "type": "start", "spec": clash_spec }));
    assert_eq!(clash_reply["type"], "error", "{clash_reply}");
    assert_eq!(clash_reply["code"], "E_INVALID_SPEC", "{clash_reply}");

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_provider_refuses_the_start_and_names_the_reference() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    // Case 1: no provider installed at all.
    let daemon = boot_with(&home, &[]);
    let mut spec = app_spec(&work, "needs-secret", "exec sleep 60");
    spec.secret_env
        .insert("DB_PASS".into(), "prod.db.pass".into());

    let reply = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "error", "{reply}");
    assert_eq!(reply["code"], "E_ADAPTER_MISSING", "{reply}");
    let msg = reply["message"].as_str().unwrap_or("");
    assert!(msg.contains("needs-secret"), "{msg}");
    assert!(msg.contains("prod.db.pass"), "{msg}");

    // Failed first start left no app registered.
    let status = daemon.rpc(json!({ "type": "status" }));
    assert_eq!(status["apps"].as_array().unwrap().len(), 0, "{status}");
    shutdown(daemon);

    // Case 2: provider installed but disabled.
    let home2 = dir.path().join("home2");
    let disabled = install_secret_provider(&home2, "vault", false, json!([])).await;
    let daemon2 = boot(&home2, &disabled);
    let reply2 = daemon2.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply2["type"], "error", "{reply2}");
    assert_eq!(reply2["code"], "E_ADAPTER_MISSING", "{reply2}");
    assert!(reply2["message"]
        .as_str()
        .unwrap_or("")
        .contains("prod.db.pass"));
    shutdown(daemon2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_error_or_timeout_fails_closed() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let marker_file = work.join("should-not-exist.txt");
    let remote_leak = "REMOTE-DIAGNOSTIC-SECRET-LEAK";

    let provider = install_secret_provider(
        &home,
        "vault",
        true,
        json!([
            {
                "on": "provider.secret",
                "when": { "ref": "good.ref" },
                "do": { "reply": { "result": { "value": "GOOD-FIRST-SECRET-123" } } }
            },
            {
                "on": "provider.secret",
                "when": { "ref": "denied.ref" },
                "do": {
                    "error": {
                        "code": -32030,
                        "message": remote_leak,
                        "data": { "code": "E_SECRET_DENIED" }
                    }
                }
            },
            {
                "on": "provider.secret",
                "when": { "ref": "unknown.ref" },
                "do": {
                    "error": {
                        "code": -32031,
                        "message": remote_leak,
                        "data": { "code": "E_SECRET_UNKNOWN" }
                    }
                }
            },
            {
                "on": "provider.secret",
                "when": { "ref": "short.ref" },
                "do": { "reply": { "result": { "value": "tiny" } } }
            },
            {
                "on": "provider.secret",
                "when": { "ref": "slow.ref" },
                "do": [
                    { "sleep": { "ms": 1500 } },
                    { "reply": { "result": { "value": "TOO-LATE-SECRET-VALUE" } } }
                ]
            }
        ]),
    )
    .await;

    let mut env = provider.env();
    env.push(("OXIDEPM_TEST_SECRET_TIMEOUT_MS".into(), "400".into()));
    let refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let daemon = boot_with(&home, &refs);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    // 1. Multi-ref where first succeeds and second is denied: fails closed, no child, no remote text.
    let mut s1 = app_spec(
        &work,
        "denied-app",
        &format!("touch '{}'; exec sleep 60", marker_file.display()),
    );
    s1.secret_env.insert("A_GOOD".into(), "good.ref".into());
    s1.secret_env.insert("B_DENIED".into(), "denied.ref".into());
    let r1 = daemon.rpc(json!({ "type": "start", "spec": s1 }));
    assert_eq!(r1["type"], "error", "{r1}");
    assert_eq!(r1["code"], "E_SECRET_DENIED", "{r1}");
    let m1 = r1["message"].as_str().unwrap_or("");
    assert!(m1.contains("denied.ref"), "{m1}");
    assert!(!m1.contains(remote_leak), "remote text leaked: {m1}");
    assert!(!m1.contains("GOOD-FIRST-SECRET-123"), "{m1}");
    assert!(!marker_file.exists());

    // 2. Unknown ref -> E_SECRET_UNKNOWN without remote text.
    let mut s2 = app_spec(&work, "unknown-app", "exec sleep 60");
    s2.secret_env.insert("K".into(), "unknown.ref".into());
    let r2 = daemon.rpc(json!({ "type": "start", "spec": s2 }));
    assert_eq!(r2["type"], "error", "{r2}");
    assert_eq!(r2["code"], "E_SECRET_UNKNOWN", "{r2}");
    assert!(!r2["message"].as_str().unwrap_or("").contains(remote_leak));

    // 3. Too-short value (< 6 bytes) -> E_ADAPTER_PROTOCOL.
    let mut s3 = app_spec(&work, "short-app", "exec sleep 60");
    s3.secret_env.insert("K".into(), "short.ref".into());
    let r3 = daemon.rpc(json!({ "type": "start", "spec": s3 }));
    assert_eq!(r3["type"], "error", "{r3}");
    assert_eq!(r3["code"], "E_ADAPTER_PROTOCOL", "{r3}");

    // 4. Timeout -> E_ADAPTER_TIMEOUT, no child spawned.
    let mut s4 = app_spec(
        &work,
        "timeout-app",
        &format!("touch '{}'; exec sleep 60", marker_file.display()),
    );
    s4.secret_env.insert("K".into(), "slow.ref".into());
    let r4 = daemon.rpc(json!({ "type": "start", "spec": s4 }));
    assert_eq!(r4["type"], "error", "{r4}");
    assert_eq!(r4["code"], "E_ADAPTER_TIMEOUT", "{r4}");
    assert!(!marker_file.exists());

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_app_never_asks_the_provider() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let provider = install_secret_provider(
        &home,
        "vault",
        true,
        json!([
            {
                "on": "provider.secret",
                "do": { "reply": { "result": { "value": "HELD-SECRET-SHOULD-NOT-FETCH" } } }
            }
        ]),
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    // Start without secrets first, stop, place a hold, then start with secret_env while held.
    let base = app_spec(&work, "held-app", "exec sleep 60");
    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": base }))["type"],
        "started"
    );
    assert_eq!(
        daemon.rpc(json!({ "type": "stop", "selector": { "by": "name", "value": "held-app" } }))
            ["type"],
        "stopped"
    );
    let held = daemon.rpc(json!({
        "type": "set_hold",
        "app": { "by": "name", "value": "held-app" },
        "reason": "maintenance"
    }));
    assert_eq!(held["type"], "ok", "{held}");

    let mut with_secret = app_spec(&work, "held-app", "exec sleep 60");
    with_secret
        .secret_env
        .insert("TOKEN".into(), "held.token".into());
    let start_held = daemon.rpc(json!({ "type": "start", "spec": with_secret }));
    assert_eq!(start_held["type"], "started", "{start_held}");
    assert_eq!(start_held["status"], "waiting", "{start_held}");

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        secret_calls(&provider).len(),
        0,
        "held app must never ask the provider"
    );

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_provider_is_refused() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");

    let first = install_secret_provider(&home, "vault-one", true, json!([])).await;
    let _second = install_secret_provider(&home, "vault-two", false, json!([])).await;

    let daemon = boot(&home, &first);
    assert!(wait_adapter_state(&daemon, "vault-one", "ready", 10).await);

    let info = daemon.rpc(json!({
        "type": "adapter",
        "op": "info",
        "name": "vault-two"
    }));
    let manifest_json = info["adapter"]["manifest_json"].as_str().expect("manifest");
    let exe_sha256 = info["adapter"]["exe_sha256"].as_str().expect("sha256");
    let fp = oxidepm_adapter_proto::Manifest::parse(manifest_json.as_bytes())
        .unwrap()
        .fingerprint(exe_sha256);

    let enable = daemon.rpc(json!({
        "type": "adapter",
        "op": "enable",
        "name": "vault-two",
        "accept": fp,
        "allow_unenforced": true
    }));
    assert_eq!(enable["type"], "error", "{enable}");
    assert_eq!(enable["code"], "E_ADAPTER_INVALID", "{enable}");
    let msg = enable["message"].as_str().unwrap_or("");
    assert!(msg.contains("vault-one"), "{msg}");
    assert!(msg.contains("provider.secret"), "{msg}");

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ai_or_adapter_cannot_set_secret_env_or_restart_secret_apps() {
    struct StaticSecrets;
    #[async_trait]
    impl SecretSource for StaticSecrets {
        async fn resolve(
            &self,
            _app_id: u32,
            _app_name: &str,
            _reference: &str,
        ) -> oxidepm_core::Result<SecretValue> {
            Ok(SecretValue::from_provider_reply("POLICY-TEST-SECRET-44".into()).unwrap())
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
    let handler = RequestHandler::new(Arc::clone(&sup));

    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let mut secret_app = app_spec(&work, "guarded-secret", "exec sleep 60");
    secret_app.ai_control = true;
    secret_app.adapters.insert("ops".into(), json!({}));
    secret_app
        .secret_env
        .insert("API_KEY".into(), "api.key".into());

    // 1. AI actor cannot start an app with secret_env.
    let ai_start_req = Request::Start {
        spec: secret_app.clone(),
    };
    let mut ai_env = Envelope::new("req-ai-start", ai_start_req.clone());
    ai_env.actor = Some("ai:agent".into());
    let ai_ctx = ReqCtx::new(PeerCred::default(), Via::Agent, &ai_env);
    let err = handler.guarded(&ai_ctx, ai_start_req).await.unwrap_err();
    assert!(matches!(err, Error::PolicyDenied(_)), "{err:?}");

    // 2. Admin adapter cannot start an app with secret_env.
    let admin_grant = AdapterGrant {
        level: HostLevel::Admin,
        scope: HostScope::All,
        admission: false,
    };
    let adapter_ctx = ReqCtx::for_adapter(
        "ops",
        admin_grant,
        Via::AdapterChannel,
        "ops#1".into(),
        false,
        None,
    );
    let err = handler
        .guarded(
            &adapter_ctx,
            Request::Start {
                spec: secret_app.clone(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::PolicyDenied(_)), "{err:?}");

    // 3. Admin adapter cannot start_batch with secret_env either.
    let err = handler
        .guarded(
            &adapter_ctx,
            Request::StartBatch {
                specs: vec![secret_app.clone()],
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::PolicyDenied(_)), "{err:?}");

    // 4. Human starts the app successfully; live PID is recorded.
    let human_env = Envelope::new(
        "req-human-start",
        Request::Start {
            spec: secret_app.clone(),
        },
    );
    let human_ctx = ReqCtx::new(PeerCred::default(), Via::Main, &human_env);
    let started = handler
        .guarded(
            &human_ctx,
            Request::Start {
                spec: secret_app.clone(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(started, Response::Started { .. }), "{started:?}");
    let info_before = sup
        .show(&Selector::ByName("guarded-secret".into()))
        .await
        .unwrap()
        .unwrap();
    let pid_before = info_before.state.pid.expect("running pid");

    // 5. AI actor attempting restart or reload is refused BEFORE stopping the live app.
    for req in [
        Request::Restart {
            selector: Selector::ByName("guarded-secret".into()),
        },
        Request::Reload {
            selector: Selector::ByName("guarded-secret".into()),
        },
    ] {
        let mut env = Envelope::new("req-ai-op", req.clone());
        env.actor = Some("ai:agent".into());
        let ctx = ReqCtx::new(PeerCred::default(), Via::Agent, &env);
        let err = handler.guarded(&ctx, req).await.unwrap_err();
        assert!(matches!(err, Error::PolicyDenied(_)), "{err:?}");
    }

    // 6. Admin adapter attempting restart or reload is also refused BEFORE stopping the live app.
    for req in [
        Request::Restart {
            selector: Selector::ByName("guarded-secret".into()),
        },
        Request::Reload {
            selector: Selector::ByName("guarded-secret".into()),
        },
    ] {
        let err = handler.guarded(&adapter_ctx, req).await.unwrap_err();
        assert!(matches!(err, Error::PolicyDenied(_)), "{err:?}");
    }

    // The live child was never stopped or replaced.
    let info_after = sup
        .show(&Selector::ByName("guarded-secret".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info_after.state.status, AppStatus::Running);
    assert_eq!(info_after.state.pid, Some(pid_before));

    sup.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_and_secret_env_name_clash_is_refused() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let daemon = boot_with(&home, &[]);

    let mut spec = app_spec(&work, "clash-app", "exec sleep 60");
    spec.env.insert("SHARED_KEY".into(), "plain".into());
    spec.secret_env
        .insert("SHARED_KEY".into(), "shared.key".into());
    let reply = daemon.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "error", "{reply}");
    assert_eq!(reply["code"], "E_INVALID_SPEC", "{reply}");

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_resolves_again_with_rotated_value() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let out = work.join("rotated.txt");
    let v1 = "ROTATED-SECRET-V1-AAA";
    let v2 = "ROTATED-SECRET-V2-BBB";

    let provider = install_secret_provider(
        &home,
        "vault",
        true,
        json!([
            {
                "on": "provider.secret",
                "times": 1,
                "do": { "reply": { "result": { "value": v1 } } }
            },
            {
                "on": "provider.secret",
                "do": { "reply": { "result": { "value": v2 } } }
            }
        ]),
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    let mut spec = app_spec(
        &work,
        "rotator",
        &format!("printf '%s' \"$TOK\" > '{}'; exec sleep 60", out.display()),
    );
    spec.secret_env.insert("TOK".into(), "rot.tok".into());

    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": spec }))["type"],
        "started"
    );
    assert!(wait_until(10, || std::fs::read_to_string(&out).is_ok_and(|s| s == v1)).await);

    let restarted = daemon.rpc(json!({
        "type": "restart",
        "selector": { "by": "name", "value": "rotator" }
    }));
    assert_eq!(restarted["type"], "restarted", "{restarted}");
    assert!(wait_until(10, || std::fs::read_to_string(&out).is_ok_and(|s| s == v2)).await);
    assert_eq!(secret_calls(&provider).len(), 2);

    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_resurrect_resolves_once_per_app_and_boot_or_auto_retry_fails_closed() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let marker = "RESURRECT-SECRET-5511";
    let out0 = work.join("inst-0.txt");
    let out1 = work.join("inst-1.txt");

    let provider = install_secret_provider(
        &home,
        "vault",
        true,
        json!([
            {
                "on": "provider.secret",
                "do": { "reply": { "result": { "value": marker } } }
            }
        ]),
    )
    .await;
    let daemon = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon, "vault", "ready", 10).await);

    // 1. Cluster app (2 instances) started by human -> group fan-out preserves human actor.
    let mut cluster = app_spec(
        &work,
        "sec-cluster",
        &format!(
            "printf '%s' \"$CLUSTER_TOK\" > '{}/inst-'\"$OPM_INSTANCE_ID\"'.txt'; exec sleep 60",
            work.display()
        ),
    );
    cluster.instances = 2;
    cluster
        .secret_env
        .insert("CLUSTER_TOK".into(), "cluster.tok".into());
    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": cluster }))["type"],
        "started"
    );
    assert!(
        wait_until(10, || std::fs::read_to_string(&out0)
            .is_ok_and(|s| s == marker))
        .await
    );
    assert!(
        wait_until(10, || std::fs::read_to_string(&out1)
            .is_ok_and(|s| s == marker))
        .await
    );
    assert_eq!(secret_calls(&provider).len(), 2);

    // 2. Crash retry on a secret app must stop BEFORE calling the provider again.
    let mut crasher = app_spec(&work, "sec-crash", "exit 1");
    crasher.restart_mode = RestartMode::OnCrash;
    crasher.restart_policy.restart_delay_ms = 50;
    crasher.restart_policy.max_restarts = 2;
    crasher
        .secret_env
        .insert("CRASH_TOK".into(), "crash.tok".into());
    assert_eq!(
        daemon.rpc(json!({ "type": "start", "spec": crasher }))["type"],
        "started"
    );
    assert!(
        wait_until(10, || {
            let show = daemon.rpc(json!({
                "type": "show",
                "selector": { "by": "name", "value": "sec-crash" }
            }));
            show["app"]["state"]["status"] == "errored"
        })
        .await
    );
    // Initial start called provider once; automatic crash retries called provider ZERO extra times.
    assert_eq!(secret_calls(&provider).len(), 3);

    // Delete crasher so saved.json only contains sec-cluster.
    assert_eq!(
        daemon.rpc(json!({
            "type": "delete",
            "selector": { "by": "name", "value": "sec-crash" }
        }))["type"],
        "deleted"
    );
    assert_eq!(
        daemon.rpc(json!({ "type": "save", "force": false }))["type"],
        "saved"
    );

    // 3. Reboot daemon: boot resurrect (system:resurrect) must NOT call the provider!
    shutdown(daemon);
    let calls_before_reboot = secret_calls(&provider).len();
    let _ = std::fs::remove_file(&out0);
    let _ = std::fs::remove_file(&out1);

    let daemon2 = boot(&home, &provider);
    assert!(wait_adapter_state(&daemon2, "vault", "ready", 10).await);
    assert_eq!(
        secret_calls(&provider).len(),
        calls_before_reboot,
        "boot resurrect must stop before provider lookup"
    );

    // 4. Explicit human `resurrect` preserves human actor and resolves once per instance.
    let res = daemon2.rpc(json!({ "type": "resurrect" }));
    assert_eq!(res["type"], "resurrected", "{res}");
    assert_eq!(res["started"], 1, "{res}");
    assert!(
        wait_until(10, || std::fs::read_to_string(&out0)
            .is_ok_and(|s| s == marker))
        .await
    );
    assert!(
        wait_until(10, || std::fs::read_to_string(&out1)
            .is_ok_and(|s| s == marker))
        .await
    );
    assert_eq!(secret_calls(&provider).len(), calls_before_reboot + 2);

    shutdown(daemon2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn show_and_status_json_list_reference_names_only_and_dry_run_skips_provider() {
    struct CountingSecrets(Arc<AtomicUsize>);
    #[async_trait]
    impl SecretSource for CountingSecrets {
        async fn resolve(
            &self,
            _app_id: u32,
            _app_name: &str,
            _reference: &str,
        ) -> oxidepm_core::Result<SecretValue> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(SecretValue::from_provider_reply("NEVER-SHOWN-IN-STATUS-99".into()).unwrap())
        }
    }

    let dir = TempDir::new().unwrap();
    let paths = Arc::new(Paths::new(dir.path().join("home")));
    paths.ensure_dirs().unwrap();
    let db = Database::new(&paths.db()).await.unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let sup = Arc::new(
        Supervisor::with_secrets(
            db,
            Arc::clone(&paths),
            Arc::new(CountingSecrets(Arc::clone(&count))),
        )
        .await
        .unwrap(),
    );
    let handler = RequestHandler::new(Arc::clone(&sup));

    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut spec = app_spec(&work, "visible-refs", "exec sleep 60");
    spec.env.insert("PLAIN_VAR".into(), "plain-value".into());
    spec.secret_env
        .insert("DB_PASS".into(), "prod.db.password".into());

    // Dry-run start must NOT call the provider.
    let mut dry_env = Envelope::new("req-dry", Request::Start { spec: spec.clone() });
    dry_env.dry_run = true;
    let dry_ctx = ReqCtx::new(PeerCred::default(), Via::Main, &dry_env);
    let dry_resp = handler
        .guarded(&dry_ctx, Request::Start { spec: spec.clone() })
        .await
        .unwrap();
    assert!(matches!(dry_resp, Response::DryRun { .. }), "{dry_resp:?}");
    assert_eq!(count.load(Ordering::SeqCst), 0);

    // Real start resolves once.
    let start_env = Envelope::new("req-start", Request::Start { spec: spec.clone() });
    let start_ctx = ReqCtx::new(PeerCred::default(), Via::Main, &start_env);
    handler
        .guarded(&start_ctx, Request::Start { spec })
        .await
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // Dry-run restart must NOT call the provider.
    let mut dry_restart = Envelope::new(
        "req-dry-restart",
        Request::Restart {
            selector: Selector::ByName("visible-refs".into()),
        },
    );
    dry_restart.dry_run = true;
    let dry_restart_ctx = ReqCtx::new(PeerCred::default(), Via::Main, &dry_restart);
    handler
        .guarded(
            &dry_restart_ctx,
            Request::Restart {
                selector: Selector::ByName("visible-refs".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // Check show, show --reveal, describe, status, and status_snapshot JSON.
    for (req, reveal) in [
        (
            Request::Show {
                selector: Selector::ByName("visible-refs".into()),
            },
            false,
        ),
        (
            Request::Show {
                selector: Selector::ByName("visible-refs".into()),
            },
            true,
        ),
        (
            Request::Describe {
                selector: Selector::ByName("visible-refs".into()),
            },
            true,
        ),
        (Request::Status, false),
        (Request::StatusSnapshot, false),
    ] {
        let mut env = Envelope::new("req-read", req.clone());
        env.reveal = reveal;
        let ctx = ReqCtx::new(PeerCred::default(), Via::Main, &env);
        let resp = handler.guarded(&ctx, req.clone()).await.unwrap();
        let text = serde_json::to_string(&resp).unwrap();
        assert!(
            !text.contains("NEVER-SHOWN-IN-STATUS-99"),
            "secret leaked in {req:?}: {text}"
        );
        if matches!(req, Request::Show { .. } | Request::Status) {
            assert!(
                text.contains("prod.db.password"),
                "reference name missing from {req:?}: {text}"
            );
        }
        if matches!(req, Request::StatusSnapshot) {
            assert!(
                !text.contains("secret_env"),
                "status_snapshot must remain configuration-free: {text}"
            );
        }
    }

    sup.shutdown(Duration::from_secs(5)).await;
}
