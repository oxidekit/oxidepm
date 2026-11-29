mod common;

use common::Harness;
use oxidepm_core::actor::Via;
use oxidepm_core::{AppStatus, Error, Selector};
use oxidepm_ipc::{Envelope, Request, Response};
use oxidepmd::handlers::RequestHandler;
use oxidepmd::policy::{PeerCred, ReqCtx};
use serde_json::{json, Value};
use std::time::Duration;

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
