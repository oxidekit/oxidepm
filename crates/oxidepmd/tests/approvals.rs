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
