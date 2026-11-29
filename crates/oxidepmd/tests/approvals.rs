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

#[tokio::test]
async fn pending_requests_survive_restart_and_stale_requests_expire() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let mut daemon = DaemonProc::spawn(&home);
    let pending = daemon.rpc(request("release-notes"));
    assert_eq!(pending["type"], "approval", "{pending}");
    let pending = &pending["approval"]["id"];
    let stale = daemon.rpc(request("preview"));
    assert_eq!(stale["type"], "approval", "{stale}");
    let stale = &stale["approval"]["id"];
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());

    let path = home.join("state.db");
    let db = oxidepm_db::Database::new(&path).await.unwrap();
    sqlx::query("UPDATE approvals SET expires_at = ? WHERE id = ?")
        .bind("2020-01-01T00:00:00Z")
        .bind(stale.as_str().unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    db.close().await;

    let daemon = DaemonProc::spawn(&home);
    // Wait for the daemon to serve requests without invoking the inbox.
    assert_eq!(daemon.rpc(json!({"type":"ping"}))["type"], "pong");
    let db = oxidepm_db::Database::new(&path).await.unwrap();
    let row = db
        .approvals()
        .get(stale.as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, oxidepm_core::approval::ApprovalState::Expired);
    db.close().await;
    for (id, state) in [(pending, "pending"), (stale, "expired")] {
        let row = daemon.rpc(json!({"type":"approval.show","id":id}));
        assert_eq!(row["approval"]["state"], state, "{row}");
    }
}

#[test]
fn approval_text_is_cleaned_and_only_descriptive_fields_are_audited() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let mut daemon = DaemonProc::spawn(&home);
    let mut create = request("re\u{1b}lease\u{9b}-notes\u{202e}");
    create["purpose"] = json!("Publish\n the release notes\u{7f}\u{2066}");
    create["subject_sha256"] = json!("B".repeat(64));
    let row = agent(&daemon, Some("ai:publisher"), create);
    let approval = &row["approval"];
    assert_eq!(approval["subject"], "release-notes");
    assert_eq!(approval["purpose"], "Publish the release notes");
    assert_eq!(approval["subject_sha256"], "b".repeat(64));
    let id = &approval["id"];
    assert_eq!(agent(&daemon, None, decide(id))["code"], "E_POLICY_DENIED");

    let cancel = json!({"type":"approval.cancel","id":id});
    assert_eq!(
        agent(&daemon, Some("ai:other"), cancel.clone())["code"],
        "E_APPROVAL_NOT_FOUND"
    );
    assert_eq!(daemon.rpc(cancel)["approval"]["state"], "cancelled");
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());

    for file in ["audit.jsonl", "audit-security.jsonl"] {
        let text = std::fs::read_to_string(home.join("audit").join(file)).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let states: Vec<_> = rows
            .iter()
            .filter(|row| row["phase"] == "approval" && &row["approval"]["id"] == id)
            .map(|row| row["approval"]["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["pending", "cancelled"]);
        assert!(!text.contains("Publish the release notes"));
        assert!(rows.iter().any(|row| row["op"] == "approval.decide"
            && row["decision"] == "deny"
            && row["deny"]["code"] == "E_POLICY_DENIED"
            && &row["approval_id"] == id));
    }
}

#[test]
fn request_expiry_respects_the_default_and_configured_limit() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let mut daemon = DaemonProc::spawn(&home);
    let lifetime = |row: Value| {
        let date = |field: &str| {
            row["approval"][field]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        };
        (date("expires_at") - date("created_at")).num_seconds()
    };
    assert_eq!(lifetime(daemon.rpc(request("default"))), 600);
    let mut create = request("long");
    create["ttl_secs"] = json!(3601);
    assert_eq!(daemon.rpc(create)["code"], "E_INVALID_SPEC");
    assert_eq!(daemon.rpc(request("*"))["code"], "E_INVALID_SPEC");
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());

    std::fs::write(home.join("daemon.toml"), "approval_max_ttl_secs = 120\n").unwrap();
    let daemon = DaemonProc::spawn(&home);
    assert_eq!(lifetime(daemon.rpc(request("shorter"))), 120);
    let mut create = request("too-long");
    create["ttl_secs"] = json!(121);
    assert_eq!(daemon.rpc(create)["code"], "E_INVALID_SPEC");
}

#[tokio::test]
async fn enabled_adapter_can_request_and_receive_its_own_approval_event() {
    use common::fixture::{install, wait_adapter_state, wait_until, InstallSpec};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let service = install(&home, InstallSpec {
        perms: Some(json!({"events":["approval"]})),
        ..InstallSpec::service("publisher", json!([
            {"on": "initialize", "do": ["reply", {"host_request": {"request": request("release-notes")}}]},
            {"on": "event", "times": 1, "do": [
                {"host_request": {"request": decide(&json!("apr_0123456789abcdef0123456789abcdef"))}}
            ]}
        ]))
    }).await;
    let vars = service.env();
    let vars: Vec<_> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let daemon = DaemonProc::spawn_with_env(&home, &vars);
    let answer = service
        .wait_report("host_answer")
        .await
        .expect("host request answered");
    assert!(wait_adapter_state(&daemon, "publisher", "ready", 20).await);
    let row = &answer["frame"]["result"]["response"]["approval"];
    assert_eq!(row["requester"], "adapter:publisher", "{answer}");
    assert_eq!(row["requester_via"], "adapter");
    let id = &row["id"];
    assert_eq!(daemon.rpc(decide(id))["code"], "E_POLICY_DENIED");
    assert_eq!(
        daemon.rpc(json!({"type":"approval.cancel","id":id}))["approval"]["state"],
        "cancelled"
    );
    let mut event = None;
    assert!(
        wait_until(20, || {
            event = service.report().into_iter().find_map(|entry| {
                let frame = &entry["frame"];
                (entry["dir"] == "in"
                    && frame["method"] == "event"
                    && frame["params"]["kind"] == "cancelled")
                    .then(|| frame.clone())
            });
            event.is_some()
        })
        .await
    );
    let event = event.unwrap();
    let params = &event["params"];
    assert_eq!(params["family"], "approval", "{event}");
    let data = params["data"].as_object().unwrap();
    assert_eq!(
        data.keys().map(String::as_str).collect::<Vec<_>>(),
        ["expires_at", "id", "kind", "requester", "state"]
    );
    assert_eq!(&data["id"], id);
    assert!(
        wait_until(20, || service
            .report()
            .iter()
            .any(|entry| entry["what"] == "host_answer"
                && entry["frame"]["result"]["response"]["code"]
                    == "E_POLICY_DENIED"))
        .await
    );
}
