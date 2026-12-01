//! Approval inbox permissions and persistence over the daemon sockets.

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;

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

fn claim(id: &Value, subject: &str) -> Value {
    json!({"type":"approval.consume","id":id,"kind":"repo.publish","subject":subject})
}

fn spawn_with_noninteractive_decisions(home: &Path) -> DaemonProc {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("daemon.toml"),
        "approval_allow_noninteractive = true\n",
    )
    .unwrap();
    DaemonProc::spawn(home)
}

fn restart_after_crash(mut daemon: DaemonProc) -> DaemonProc {
    let home = daemon.home().to_path_buf();
    daemon.sigkill();
    assert_eq!(daemon.wait_exit().signal(), Some(libc::SIGKILL));
    drop(daemon);
    DaemonProc::spawn(&home)
}

fn show(daemon: &DaemonProc, id: &Value) -> Value {
    daemon.rpc(json!({"type":"approval.show","id":id}))["approval"].clone()
}

async fn set_past_expiry(home: &Path, id: &Value) {
    let db = oxidepm_db::Database::new(&home.join("state.db"))
        .await
        .unwrap();
    let changed = sqlx::query("UPDATE approvals SET expires_at = ? WHERE id = ?")
        .bind("2020-01-01T00:00:00Z")
        .bind(id.as_str().unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    db.close().await;
}

/// Send a decision from a fresh session, varying stdin and the controlling terminal independently.
fn decide_from_session(
    daemon: &DaemonProc,
    id: &Value,
    stdin_is_terminal: bool,
    controlling_terminal: bool,
) -> Value {
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let master = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/ptmx")
        .unwrap();
    // SAFETY: the ioctl unlocks the slave of this PTY master and returns a new slave fd.
    let slave = unsafe {
        assert_eq!(libc::ioctl(master.as_raw_fd(), libc::TIOCSPTLCK, &0), 0);
        let fd = libc::ioctl(
            master.as_raw_fd(),
            libc::TIOCGPTPEER,
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        File::from_raw_fd(fd)
    };
    let report = tempfile::NamedTempFile::new().unwrap();
    let envelope = json!({"protocol": 2, "request_id": "terminal", "request": decide(id)});
    let mut client = Command::new(common::fixture::fixture_bin());
    client
        .args(["--child", "dial"])
        .arg(daemon.socket())
        .arg(envelope.to_string())
        .env("FIXTURE_REPORT", report.path())
        .stdout(Stdio::null())
        .stderr(slave.try_clone().unwrap())
        .stdin(if stdin_is_terminal {
            Stdio::from(slave)
        } else {
            Stdio::piped()
        });
    // SAFETY: the child only calls async-signal-safe syscalls before exec.
    unsafe {
        client.pre_exec(move || {
            if libc::setsid() == -1
                || (controlling_terminal
                    && libc::ioctl(libc::STDERR_FILENO, libc::TIOCSCTTY, 0) == -1)
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert!(client.output().unwrap().status.success());
    let records = oxidepm_adapter_fixture::report::read_report(report.path());
    let exchange = &records[0];
    assert_eq!(exchange["ok"], true, "{exchange}");
    serde_json::from_str::<Value>(exchange["answer"].as_str().unwrap()).unwrap()["response"].clone()
}

#[test]
fn decisions_require_terminal_stdin_and_a_controlling_terminal() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let row = daemon.rpc(request("release-notes"));
    let id = &row["approval"]["id"];
    let refused = decide_from_session(&daemon, id, false, true);
    assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    let refused = decide_from_session(&daemon, id, true, false);
    assert_eq!(refused["code"], "E_POLICY_DENIED", "{refused}");
    let accepted = decide_from_session(&daemon, id, true, true);
    assert_eq!(accepted["approval"]["state"], "approved", "{accepted}");
}

#[test]
fn noninteractive_decisions_require_an_explicit_daemon_setting() {
    let tmp = TempDir::new().unwrap();
    let daemon = spawn_with_noninteractive_decisions(&tmp.path().join("home"));
    let row = daemon.rpc(request("release-notes"));
    let id = &row["approval"]["id"];
    assert_eq!(
        agent(&daemon, Some("human:operator"), decide(id))["code"],
        "E_POLICY_DENIED"
    );
    let accepted = decide_from_session(&daemon, id, false, false);
    assert_eq!(accepted["approval"]["state"], "approved", "{accepted}");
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
    assert_eq!(
        decide_from_session(&daemon, id, false, true)["code"],
        "E_POLICY_DENIED"
    );
    for claim in [Some("ai:publisher"), Some("unknown:publisher")] {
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
fn malformed_approval_frames_leave_the_inbox_unchanged() {
    let tmp = TempDir::new().unwrap();
    let daemon = spawn_with_noninteractive_decisions(&tmp.path().join("home"));
    let row = daemon.rpc(request("release-notes"))["approval"].clone();
    let id = &row["id"];
    let mut oversized = request("notes");
    oversized["purpose"] = json!("文".repeat(513));
    let mut multi_use = request("notes");
    multi_use["uses"] = json!(2);
    let mut wrong_kind = claim(id, "release-notes");
    wrong_kind["kind"] = json!("repo/PUBLISH");

    for (body, code) in [
        (oversized, "E_BAD_REQUEST"),
        (multi_use, "E_BAD_REQUEST"),
        (wrong_kind, "E_BAD_REQUEST"),
        (request(" \u{202e}*\u{2069} "), "E_INVALID_SPEC"),
        (
            json!({"type":"approval.list","offset":u64::MAX}),
            "E_BAD_REQUEST",
        ),
        (json!({"type":"approval.show","id":57}), "E_BAD_REQUEST"),
        (
            json!({"type":"approval.show","id":"apr_🦀"}),
            "E_APPROVAL_NOT_FOUND",
        ),
        (
            json!({"type":"approval.cancel","id":"x".repeat(2048)}),
            "E_APPROVAL_NOT_FOUND",
        ),
        (
            json!({"type":"approval.decide","id":id,"decision":"later"}),
            "E_BAD_REQUEST",
        ),
        (
            json!({"type":"approval.decide","id":id,"decision":"approve",
            "decision_note":"é".repeat(257)}),
            "E_INVALID_SPEC",
        ),
    ] {
        let reply =
            daemon.rpc_envelope(json!({"protocol":2,"request_id":"invalid","request":body}));
        assert_eq!(reply["response"]["code"], code, "{reply}");
    }
    assert_eq!(
        daemon.rpc(json!({"type":"approval.list"}))["approvals"],
        json!([row])
    );
}

#[test]
fn approval_claims_are_bound_and_single_use_over_the_socket() {
    let tmp = TempDir::new().unwrap();
    let daemon = spawn_with_noninteractive_decisions(&tmp.path().join("home"));
    let owner = Some("ai:publisher");
    let other = Some("ai:other");
    let mut create = request("release-notes");
    let digest = "a".repeat(64);
    create["subject_sha256"] = json!(digest);
    let pending = agent(&daemon, owner, create);
    let id = &pending["approval"]["id"];
    let approved = daemon.rpc(decide(id));
    assert_eq!(approved["approval"]["state"], "approved", "{approved}");
    assert_eq!(daemon.rpc(decide(id))["code"], "E_APPROVAL_CONFLICT");

    let mut matching = claim(id, "release-notes");
    matching["subject_sha256"] = json!(digest);
    assert_eq!(
        agent(&daemon, other, matching.clone())["code"],
        "E_APPROVAL_NOT_FOUND"
    );

    for (field, different) in [
        ("kind", json!("repo.preview")),
        ("subject", json!("other-notes")),
        ("subject_sha256", json!("b".repeat(64))),
        ("subject_sha256", Value::Null),
    ] {
        let mut mismatch = matching.clone();
        mismatch[field] = different;
        let reply = agent(&daemon, owner, mismatch);
        assert_eq!(reply["code"], "E_APPROVAL_CONFLICT", "{field}: {reply}");
    }
    let reply = agent(&daemon, owner, matching.clone());
    assert_eq!(reply["approval"]["state"], "consumed", "{reply}");
    assert_eq!(
        agent(&daemon, owner, matching)["code"],
        "E_APPROVAL_CONFLICT"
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

    set_past_expiry(&home, stale).await;

    let daemon = DaemonProc::spawn(&home);
    // Wait for the daemon to serve requests without invoking the inbox.
    assert_eq!(daemon.rpc(json!({"type":"ping"}))["type"], "pong");
    let db = oxidepm_db::Database::new(&home.join("state.db"))
        .await
        .unwrap();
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
fn pending_approval_can_be_decided_after_restart() {
    let tmp = TempDir::new().unwrap();
    let daemon = spawn_with_noninteractive_decisions(&tmp.path().join("home"));
    let pending = daemon.rpc(request("release-notes"))["approval"].clone();
    assert_eq!(pending["state"], "pending", "{pending}");
    let id = &pending["id"];

    let daemon = restart_after_crash(daemon);
    assert_eq!(show(&daemon, id), pending);
    let approved = daemon.rpc(decide(id));
    assert_eq!(approved["approval"]["state"], "approved", "{approved}");
}

#[test]
fn approved_request_can_be_claimed_after_restart() {
    let tmp = TempDir::new().unwrap();
    let daemon = spawn_with_noninteractive_decisions(&tmp.path().join("home"));
    let owner = Some("ai:publisher");
    let mut create = request("release-notes");
    create["subject_sha256"] = json!("a".repeat(64));
    let pending = agent(&daemon, owner, create);
    let id = &pending["approval"]["id"];
    let mut decision = decide(id);
    decision["decision_note"] = json!("Checked the release notes");
    let approved = daemon.rpc(decision)["approval"].clone();
    assert_eq!(approved["state"], "approved", "{approved}");
    assert_eq!(approved["decision_note"], "Checked the release notes");

    let daemon = restart_after_crash(daemon);
    assert_eq!(show(&daemon, id), approved);
    assert_eq!(daemon.rpc(decide(id))["code"], "E_APPROVAL_CONFLICT");
    let mut matching = claim(id, "release-notes");
    matching["subject_sha256"] = approved["subject_sha256"].clone();
    let consumed = agent(&daemon, owner, matching)["approval"].clone();
    assert_eq!(consumed["state"], "consumed", "{consumed}");
    assert_eq!(consumed["decision_note"], approved["decision_note"]);
}

#[test]
fn consumed_approval_cannot_be_claimed_after_restart() {
    let tmp = TempDir::new().unwrap();
    let daemon = spawn_with_noninteractive_decisions(&tmp.path().join("home"));
    let pending = daemon.rpc(request("release-notes"));
    let id = &pending["approval"]["id"];
    assert_eq!(daemon.rpc(decide(id))["approval"]["state"], "approved");
    let matching = claim(id, "release-notes");
    let consumed = daemon.rpc(matching.clone())["approval"].clone();
    assert_eq!(consumed["state"], "consumed", "{consumed}");
    assert!(consumed["consumed_at"].is_string(), "{consumed}");

    let daemon = restart_after_crash(daemon);
    assert_eq!(show(&daemon, id), consumed);
    assert_eq!(daemon.rpc(matching)["code"], "E_APPROVAL_CONFLICT");
    assert_eq!(daemon.rpc(decide(id))["code"], "E_APPROVAL_CONFLICT");
    assert_eq!(show(&daemon, id), consumed);
}

#[tokio::test]
async fn expired_approval_cannot_be_used_after_restart() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let mut daemon = spawn_with_noninteractive_decisions(&home);
    let pending = daemon.rpc(request("release-notes"));
    let id = &pending["approval"]["id"];
    let approved = daemon.rpc(decide(id))["approval"].clone();
    assert_eq!(approved["state"], "approved", "{approved}");
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());
    drop(daemon);
    set_past_expiry(&home, id).await;

    let mut daemon = DaemonProc::spawn(&home);
    let expired = show(&daemon, id);
    assert_eq!(expired["state"], "expired", "{expired}");
    assert_eq!(expired["decided_at"], approved["decided_at"]);
    assert_eq!(expired["decider"], approved["decider"]);
    assert!(expired["consumed_at"].is_null(), "{expired}");
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());
    drop(daemon);

    let mut daemon = DaemonProc::spawn(&home);
    assert_eq!(show(&daemon, id), expired);
    assert_eq!(daemon.rpc(decide(id))["code"], "E_APPROVAL_EXPIRED");
    assert_eq!(
        daemon.rpc(claim(id, "release-notes"))["code"],
        "E_APPROVAL_EXPIRED"
    );
    assert_eq!(show(&daemon, id), expired);
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());
    for file in ["audit.jsonl", "audit-security.jsonl"] {
        let log = std::fs::read_to_string(home.join("audit").join(file)).unwrap();
        let entries = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        assert_eq!(
            entries
                .filter(|entry| entry["op"] == "approval.expire" && entry["approval"]["id"] == *id)
                .count(),
            1,
            "{file}"
        );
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
    // The approval event can trigger the second request (decide) before the first answer is
    // recorded, so pick the answer to request 1 explicitly.
    let mut answer = Value::Null;
    assert!(
        wait_until(20, || {
            if let Some(found) = service
                .report()
                .into_iter()
                .find(|r| r["what"] == "host_answer" && r["frame"]["id"] == 1)
            {
                answer = found;
            }
            !answer.is_null()
        })
        .await,
        "host request answered"
    );
    assert!(wait_adapter_state(&daemon, "publisher", "ready", 20).await);
    let row = &answer["frame"]["result"]["response"]["approval"];
    assert_eq!(row["requester"], "adapter:publisher", "{answer}");
    assert_eq!(row["requester_via"], "adapter");
    let id = &row["id"];
    assert_eq!(
        decide_from_session(&daemon, id, false, true)["code"],
        "E_POLICY_DENIED"
    );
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

// ---- requests addressed to an adapter ------------------------------------------------------

const PAYLOAD: &str = r#"{"move":"row-7","to":"done","mark":"payload-text-marker"}"#;

fn digest_of(text: &str) -> String {
    oxidepm_core::approval::payload_digest(text)
}

fn handled(handler: &str, subject: &str) -> Value {
    json!({
        "type":"approval.request",
        "kind":"ledger.move",
        "subject":subject,
        "purpose":"Move one row",
        "handler":handler,
        "payload":PAYLOAD
    })
}

fn consume_handled(id: &Value, subject: &str, digest: &str) -> Value {
    json!({"type":"approval.consume","id":id,"kind":"ledger.move","subject":subject,
           "subject_sha256":digest})
}

fn main_ai(daemon: &DaemonProc, claim: &str, request: Value) -> Value {
    daemon.rpc_on(&daemon.socket(), "approval", Some(claim), request)["response"].clone()
}

#[test]
fn an_agent_can_address_a_request_to_an_adapter_with_a_payload() {
    let tmp = TempDir::new().unwrap();
    let daemon = spawn_with_noninteractive_decisions(&tmp.path().join("home"));
    let reply = agent(&daemon, Some("ai:planner"), handled("ledger", "move row 7"));
    assert_eq!(reply["type"], "approval", "{reply}");
    let row = &reply["approval"];
    assert_eq!(row["handler"], "ledger");
    assert_eq!(row["payload"], PAYLOAD);
    assert_eq!(row["subject_sha256"], digest_of(PAYLOAD));
    assert_eq!(row["state"], "pending");
    let id = &row["id"];

    // The requester and the person see handler and payload; another label sees nothing.
    assert_eq!(show(&daemon, id), *row);
    assert_eq!(
        agent(
            &daemon,
            Some("ai:planner"),
            json!({"type":"approval.show","id":id})
        )["approval"],
        *row
    );
    assert_eq!(
        agent(
            &daemon,
            Some("ai:other"),
            json!({"type":"approval.show","id":id})
        )["code"],
        "E_APPROVAL_NOT_FOUND"
    );
    let listed = daemon.rpc(json!({"type":"approval.list"}));
    assert_eq!(listed["approvals"][0]["payload"], PAYLOAD, "{listed}");
    assert_eq!(listed["approvals"][0]["handler"], "ledger", "{listed}");

    // A request that names no handler is stored without the new fields.
    let plain = agent(&daemon, Some("ai:planner"), request("release-notes"));
    assert!(plain["approval"].get("handler").is_none(), "{plain}");
    assert!(plain["approval"].get("payload").is_none(), "{plain}");
}

#[test]
fn the_payload_digest_is_set_and_must_match_when_given_over_the_socket() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let mut given = handled("ledger", "move row 7");
    given["subject_sha256"] = json!(digest_of(PAYLOAD).to_uppercase());
    let ok = agent(&daemon, Some("ai:planner"), given);
    assert_eq!(ok["approval"]["subject_sha256"], digest_of(PAYLOAD), "{ok}");
    let mut wrong = handled("ledger", "move row 7");
    wrong["subject_sha256"] = json!("a".repeat(64));
    let refused = agent(&daemon, Some("ai:planner"), wrong);
    assert_eq!(refused["code"], "E_INVALID_SPEC", "{refused}");
    assert!(refused["message"]
        .as_str()
        .unwrap()
        .contains("does not match the payload"));
}

#[test]
fn handler_and_payload_frames_are_checked_at_the_socket() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let mut orphan = request("release-notes");
    orphan["payload"] = json!("text");
    let mut bad_name = handled("Ledger", "x");
    bad_name["handler"] = json!("-ledger");
    let mut long = handled("ledger", "x");
    long["payload"] = json!("x".repeat(1025));
    let mut unknown = handled("ledger", "x");
    unknown["owner"] = json!("ledger");
    for frame in [orphan, bad_name, long, unknown] {
        assert_eq!(
            agent(&daemon, Some("ai:planner"), frame)["code"],
            "E_BAD_REQUEST"
        );
    }
    for caller in [
        agent(
            &daemon,
            Some("ai:planner"),
            json!({"type":"approval.list","handled_by_me":true}),
        ),
        daemon.rpc(json!({"type":"approval.list","handled_by_me":true})),
    ] {
        assert_eq!(caller["code"], "E_INVALID_SPEC", "{caller}");
    }
    assert_eq!(
        daemon.rpc(json!({"type":"approval.list"}))["approvals"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn handler_pending_cap_is_enforced_over_the_sockets() {
    let tmp = TempDir::new().unwrap();
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    for n in 0..16 {
        let frame = handled("ledger", &format!("move row {n}"));
        let reply = if n % 2 == 0 {
            agent(&daemon, Some("ai:planner"), frame)
        } else {
            main_ai(&daemon, "ai:planner", frame)
        };
        assert_eq!(reply["type"], "approval", "{n}: {reply}");
    }
    let late = daemon.rpc(handled("ledger", "move row 99"));
    assert_eq!(late["code"], "E_RATE_LIMITED", "{late}");
    assert!(late["message"]
        .as_str()
        .unwrap()
        .contains("the handler has too many pending approvals"));
    assert_eq!(
        daemon.rpc(handled("notes", "move row 1"))["type"],
        "approval"
    );
}

/// File and approve two requests for `handler` with a daemon that has no adapters, then stop it.
/// Returns the ids: the first is claimed by the adapter later, the second is left approved.
fn seed_approved_requests(home: &Path, handler: &str) -> (Value, Value) {
    let mut daemon = spawn_with_noninteractive_decisions(home);
    let mut ids = Vec::new();
    for subject in ["move row 7", "move row 8"] {
        let row = agent(&daemon, Some("ai:planner"), handled(handler, subject));
        let id = row["approval"]["id"].clone();
        assert_eq!(
            daemon.rpc(decide(&id))["approval"]["state"],
            "approved",
            "{row}"
        );
        ids.push(id);
    }
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());
    (ids[0].clone(), ids[1].clone())
}

fn host(request: Value) -> Value {
    json!({"host_request": {"request": request}})
}

fn pause() -> Value {
    json!({"sleep": {"ms": 300}})
}

/// The answers of the daemon to the adapter's host requests, in the order they were sent.
fn host_answers(service: &common::fixture::Installed) -> Vec<Value> {
    let mut answers: Vec<(u64, Value)> = service
        .report()
        .into_iter()
        .filter(|entry| entry["what"] == "host_answer")
        .map(|entry| {
            (
                entry["frame"]["id"].as_u64().unwrap(),
                entry["frame"]["result"]["response"].clone(),
            )
        })
        .collect();
    answers.sort_by_key(|(id, _)| *id);
    answers.into_iter().map(|(_, answer)| answer).collect()
}

async fn wait_for_answers(service: &common::fixture::Installed, count: usize) -> Vec<Value> {
    use common::fixture::wait_until;
    assert!(
        wait_until(30, || host_answers(service).len() >= count).await,
        "the adapter got {} of {count} answers",
        host_answers(service).len()
    );
    host_answers(service)
}

#[tokio::test]
async fn only_the_named_adapter_can_list_show_and_consume_a_handled_request() {
    use common::fixture::{install, wait_adapter_state, wait_until, InstallSpec};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let (first, second) = seed_approved_requests(&home, "ledger");
    let digest = digest_of(PAYLOAD);
    let service = install(
        &home,
        InstallSpec {
            perms: Some(json!({"events": ["approval"]})),
            ..InstallSpec::service(
                "ledger",
                json!([{"on": "initialize", "do": [
                    "reply",
                    host(json!({"type":"approval.list","handled_by_me":true})), pause(),
                    host(json!({"type":"approval.show","id":first})), pause(),
                    host(consume_handled(&first, "move row 7", &"b".repeat(64))), pause(),
                    host(consume_handled(&first, "move row 7", &digest)), pause(),
                    host(consume_handled(&first, "move row 7", &digest)), pause(),
                    host(json!({"type":"approval.cancel","id":second})), pause(),
                    host(json!({"type":"approval.list"}))
                ]}]),
            )
        },
    )
    .await;
    let vars = service.env();
    let vars: Vec<_> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut daemon = DaemonProc::spawn_with_env(&home, &vars);
    let answers = wait_for_answers(&service, 7).await;

    let listed = answers[0]["approvals"].as_array().unwrap();
    assert_eq!(listed.len(), 2, "{}", answers[0]);
    assert!(listed
        .iter()
        .all(|row| row["handler"] == "ledger" && row["payload"] == PAYLOAD));
    assert_eq!(answers[1]["approval"]["id"], first, "{}", answers[1]);
    assert_eq!(answers[1]["approval"]["payload"], PAYLOAD);
    assert_eq!(answers[2]["code"], "E_APPROVAL_CONFLICT", "{}", answers[2]);
    assert_eq!(
        answers[3]["approval"]["state"], "consumed",
        "{}",
        answers[3]
    );
    assert_eq!(answers[4]["code"], "E_APPROVAL_CONFLICT", "{}", answers[4]);
    // an adapter handler cannot cancel, and the plain list is still its own requests only
    assert_eq!(answers[5]["code"], "E_APPROVAL_NOT_FOUND", "{}", answers[5]);
    assert_eq!(
        answers[6]["approvals"].as_array().unwrap().len(),
        0,
        "{}",
        answers[6]
    );
    assert!(wait_adapter_state(&daemon, "ledger", "ready", 20).await);

    // The requester cannot consume the one still approved; it can still read it.
    let refused = agent(
        &daemon,
        Some("ai:planner"),
        consume_handled(&second, "move row 8", &digest),
    );
    assert_eq!(refused["code"], "E_APPROVAL_NOT_FOUND", "{refused}");
    assert_eq!(show(&daemon, &second)["state"], "approved");
    assert_eq!(
        agent(
            &daemon,
            Some("ai:planner"),
            json!({"type":"approval.show","id":second})
        )["approval"]["handler"],
        "ledger"
    );
    // Once approved, a request can no longer be cancelled.
    assert_eq!(
        daemon.rpc(json!({"type":"approval.cancel","id":second}))["code"],
        "E_APPROVAL_CONFLICT",
        "an approved request can no longer be cancelled"
    );

    // A new request reaches the handler as an event that does not carry the payload.
    let created = agent(&daemon, Some("ai:planner"), handled("ledger", "move row 9"));
    let created = created["approval"].clone();
    let mut event = None;
    assert!(
        wait_until(20, || {
            event = service.report().into_iter().find_map(|entry| {
                let frame = &entry["frame"];
                (entry["dir"] == "in"
                    && frame["method"] == "event"
                    && frame["params"]["family"] == "approval"
                    && frame["params"]["kind"] == "created"
                    && frame["params"]["data"]["id"] == created["id"])
                    .then(|| frame.clone())
            });
            event.is_some()
        })
        .await,
        "the handler got the created event"
    );
    let event = event.unwrap();
    let data = event["params"]["data"].as_object().unwrap();
    assert_eq!(
        data.keys().map(String::as_str).collect::<Vec<_>>(),
        ["expires_at", "handler", "id", "kind", "requester", "state"]
    );
    assert_eq!(data["handler"], "ledger");
    assert_eq!(data["requester"], "ai:planner");
    let events: String = service
        .report()
        .iter()
        .filter(|entry| entry["dir"] == "in" && entry["frame"]["method"] == "event")
        .map(|entry| entry["frame"].to_string())
        .collect();
    assert!(!events.contains("payload-text-marker"), "{events}");

    // The audit log names the handler and the digest and never the text.
    daemon.rpc(json!({"type":"kill"}));
    assert!(daemon.wait_exit().success());
    for file in ["audit.jsonl", "audit-security.jsonl"] {
        let text = std::fs::read_to_string(home.join("audit").join(file)).unwrap();
        assert!(!text.contains("payload-text-marker"), "{file}");
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let entry = rows
            .iter()
            .find(|row| row["phase"] == "approval" && row["approval"]["id"] == created["id"])
            .unwrap_or_else(|| panic!("no audit entry in {file}"));
        assert_eq!(entry["approval"]["handler"], "ledger");
        assert_eq!(entry["approval"]["payload_sha256"], digest);
    }
}

#[tokio::test]
async fn another_adapter_sees_nothing_of_it_and_cannot_address_or_decide() {
    use common::fixture::{install, wait_adapter_state, InstallSpec};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let (first, _second) = seed_approved_requests(&home, "ledger");
    let digest = digest_of(PAYLOAD);
    let service = install(
        &home,
        InstallSpec {
            perms: Some(json!({"events": ["approval"]})),
            ..InstallSpec::service(
                "notes",
                json!([{"on": "initialize", "do": [
                    "reply",
                    host(json!({"type":"approval.list","handled_by_me":true})), pause(),
                    host(json!({"type":"approval.list"})), pause(),
                    host(json!({"type":"approval.show","id":first})), pause(),
                    host(consume_handled(&first, "move row 7", &digest)), pause(),
                    host(json!({"type":"approval.cancel","id":first})), pause(),
                    host(handled("ledger", "move row 1")), pause(),
                    host(decide(&first))
                ]}]),
            )
        },
    )
    .await;
    let vars = service.env();
    let vars: Vec<_> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let daemon = DaemonProc::spawn_with_env(&home, &vars);
    let answers = wait_for_answers(&service, 7).await;
    assert_eq!(
        answers[0]["approvals"].as_array().unwrap().len(),
        0,
        "{}",
        answers[0]
    );
    assert_eq!(
        answers[1]["approvals"].as_array().unwrap().len(),
        0,
        "{}",
        answers[1]
    );
    for index in [2, 3, 4] {
        assert_eq!(
            answers[index]["code"], "E_APPROVAL_NOT_FOUND",
            "{}",
            answers[index]
        );
    }
    assert_eq!(answers[5]["code"], "E_POLICY_DENIED", "{}", answers[5]);
    assert!(answers[5]["message"]
        .as_str()
        .unwrap()
        .contains("cannot address"));
    // a handled request still needs a person on the main socket: not an adapter
    assert_eq!(answers[6]["code"], "E_POLICY_DENIED", "{}", answers[6]);
    assert!(wait_adapter_state(&daemon, "notes", "ready", 20).await);

    // The agent socket cannot decide it either, and it is still waiting to be claimed.
    assert_eq!(
        agent(&daemon, Some("ai:planner"), decide(&first))["code"],
        "E_POLICY_DENIED"
    );
    assert_eq!(show(&daemon, &first)["state"], "approved");
}

#[test]
fn a_handled_request_still_needs_a_human_decision_on_the_main_socket() {
    let tmp = TempDir::new().unwrap();
    // Without the explicit setting nothing decides without a terminal.
    let daemon = DaemonProc::spawn(&tmp.path().join("home"));
    let row = agent(&daemon, Some("ai:planner"), handled("ledger", "move row 7"));
    let id = &row["approval"]["id"];
    for reply in [
        agent(&daemon, Some("ai:planner"), decide(id)),
        agent(&daemon, None, decide(id)),
        main_ai(&daemon, "ai:planner", decide(id)),
        daemon.rpc(decide(id)),
    ] {
        assert_eq!(reply["code"], "E_POLICY_DENIED", "{reply}");
    }
    assert_eq!(show(&daemon, id)["state"], "pending");
}

#[test]
fn golden_frames_for_handled_requests_match_the_daemon_types() {
    use oxidepm_ipc::{Request, Response};

    let requests = [
        include_str!(
            "../../oxidepm-adapter-proto/tests/golden/host.request.approval_list.request.json"
        ),
        include_str!(
            "../../oxidepm-adapter-proto/tests/golden/host.request.approval_request.request.json"
        ),
    ];
    for line in requests {
        let frame: Value = serde_json::from_str(line).unwrap();
        let wire = frame["params"]["request"].clone();
        let request: Request = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
    }
    let responses = [
        include_str!(
            "../../oxidepm-adapter-proto/tests/golden/host.request.approval_list.response.json"
        ),
        include_str!(
            "../../oxidepm-adapter-proto/tests/golden/host.request.approval_request.response.json"
        ),
    ];
    for line in responses {
        let frame: Value = serde_json::from_str(line).unwrap();
        let wire = frame["result"]["response"].clone();
        let response: Response = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&response).unwrap(), wire);
    }
}
