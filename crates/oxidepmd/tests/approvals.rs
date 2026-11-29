//! Approval inbox permissions and persistence over the daemon sockets.

mod common;

use common::daemon::DaemonProc;
use serde_json::{json, Value};
use tempfile::TempDir;

fn request(subject: &str) -> Value {
    json!({
        "type":"approval.request",
        "kind":"repo.publish",
        "subject":subject,
        "purpose":"Publish the release notes"
    })
}

fn decide(id: &Value) -> Value {
    json!({"type":"approval.decide","id":id,"decision":"approve"})
}

fn agent(daemon: &DaemonProc, claim: Option<&str>, request: Value) -> Value {
    daemon.rpc_on(&daemon.agent_socket(), "approval", claim, request)["response"].clone()
}

#[test]
fn only_the_requester_can_read_an_agent_request() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let row = agent(&daemon, Some("ai:publisher"), request("release-notes"));
    assert_eq!(row["type"], "approval", "{row}");
    let row = &row["approval"];
    assert_eq!(row["requester"], "ai:publisher");
    assert_eq!(row["requester_via"], "agent");
    let id = row["id"].as_str().unwrap();
    assert!(id.starts_with("apr_") && id.len() == 36);
    assert!(id[4..].bytes().all(|b| b.is_ascii_hexdigit()));
    let list = json!({"type":"approval.list"});
    let show = json!({"type":"approval.show","id":id});
    assert_eq!(
        agent(&daemon, Some("ai:publisher"), list.clone())["approvals"],
        json!([row])
    );
    assert_eq!(
        agent(&daemon, Some("ai:other"), list)["approvals"],
        json!([])
    );
    assert_eq!(
        agent(&daemon, Some("ai:other"), show.clone())["code"],
        "E_APPROVAL_NOT_FOUND"
    );
    assert_eq!(
        daemon.rpc_on(
            &daemon.socket(),
            "approval",
            Some("ai:publisher"),
            show.clone()
        )["response"]["code"],
        "E_APPROVAL_NOT_FOUND"
    );
    assert_eq!(daemon.rpc(show)["approval"], *row);
}

#[test]
fn decision_requires_an_interactive_main_socket_peer() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let row = daemon.rpc(request("release-notes"));
    assert_eq!(row["type"], "approval", "{row}");
    let id = &row["approval"]["id"];
    for claim in [None, Some("human:operator")] {
        assert_eq!(agent(&daemon, claim, decide(id))["code"], "E_POLICY_DENIED");
    }
    for claim in [None, Some("ai:publisher"), Some("unknown:publisher")] {
        assert_eq!(
            daemon.rpc_on(&daemon.socket(), "approval", claim, decide(id))["response"]["code"],
            "E_POLICY_DENIED"
        );
    }
    assert_eq!(
        daemon.rpc(json!({"type":"approval.show","id":id}))["approval"]["state"],
        "pending"
    );
}

#[test]
fn creation_rate_is_shared_by_agent_socket_labels() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    for n in 0..10 {
        let claim = format!("ai:publisher-{n}");
        let reply = agent(&daemon, Some(&claim), request("release-notes"));
        assert_eq!(reply["type"], "approval", "{reply}");
    }
    assert_eq!(
        agent(&daemon, Some("ai:other"), request("release-notes"))["code"],
        "E_RATE_LIMITED"
    );
}

#[test]
fn pending_requests_survive_restart_and_stale_requests_expire() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let mut daemon = DaemonProc::spawn(&home);
    let pending = daemon.rpc(request("release-notes"));
    assert_eq!(pending["type"], "approval", "{pending}");
    let pending = &pending["approval"]["id"];
    let mut short = request("preview");
    short["ttl_secs"] = json!(1);
    let stale = daemon.rpc(short);
    assert_eq!(stale["type"], "approval", "{stale}");
    let stale = &stale["approval"]["id"];
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());
    std::thread::sleep(std::time::Duration::from_secs(1));
    let daemon = DaemonProc::spawn(&home);
    for (id, state) in [(pending, "pending"), (stale, "expired")] {
        let row = daemon.rpc(json!({"type":"approval.show","id":id}));
        assert_eq!(row["approval"]["state"], state, "{row}");
    }
}
