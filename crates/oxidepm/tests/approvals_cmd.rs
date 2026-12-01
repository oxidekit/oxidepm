//! Approval commands use the real CLI and a local daemon stand-in.

mod common;

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use common::{MockDaemon, TestHome};
use oxidepm_core::approval::{Approval, ApprovalState};
use oxidepm_ipc::approval::ApprovalDecision;
use oxidepm_ipc::{Request, Response};
use serde_json::json;

const ID: &str = "apr_0123456789abcdef0123456789abcdef";

fn row() -> Approval {
    serde_json::from_value(json!({
        "id": ID,
        "kind": "repo.\u{2066}publish",
        "subject": "release\u{1b}[31m\nnotes",
        "subject_sha256": "a".repeat(64),
        "purpose": "Publish\u{9d}title\u{7} release notes\u{202e}\u{7f}",
        "requester": "ai:publish\u{200f}er",
        "requester_via": "ag\u{061c}ent",
        "state": "pending",
        "created_at": "2026-11-29T12:00:00Z",
        "expires_at": "2026-11-29T12:10:00Z"
    }))
    .unwrap()
}

#[test]
fn list_and_show_sanitize_displayed_approval_fields() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |request| match request {
        Request::ApprovalList { offset: 0, .. } => Some(Response::Approvals {
            approvals: vec![row()],
            next_offset: Some(1),
        }),
        Request::ApprovalList { offset: 1, .. } => Some(Response::Approvals {
            approvals: vec![Approval {
                subject: "second page".into(),
                ..row()
            }],
            next_offset: None,
        }),
        Request::ApprovalShow { id } if id == ID => Some(Response::Approval { approval: row() }),
        _ => None,
    });
    let list = home.cmd().args(["approvals", "list"]).output().unwrap();
    assert!(list.status.success(), "{list:?}");
    let list = String::from_utf8(list.stdout).unwrap();
    for expected in [
        ID,
        "pending",
        "repo.publish",
        "release[31mnotes",
        "second page",
    ] {
        assert!(list.contains(expected), "{list:?}");
    }
    let show = home.cmd().args(["approvals", "show", ID]).output().unwrap();
    assert!(show.status.success(), "{show:?}");
    let show = String::from_utf8(show.stdout).unwrap();
    for expected in [
        "repo.publish",
        "release[31mnotes",
        "Publishtitle release notes",
        "ai:publisher",
        "agent",
        "2026-11-29T12:10:00Z",
        &"a".repeat(64),
    ] {
        assert!(show.contains(expected), "{show:?}");
    }
    for output in [list, show] {
        assert!(
            !output.chars().any(|c| c != '\n' && c.is_control()),
            "{output:?}"
        );
        assert!(
            !output.contains(['\u{2066}', '\u{202e}', '\u{200f}', '\u{061c}']),
            "{output:?}"
        );
    }
    assert_eq!(daemon.request_count(), 3);
}

fn terminal() -> (File, File) {
    let master = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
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
    (master, slave)
}

fn cli(home: &TestHome) -> Command {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_oxidepm"));
    cli.env("HOME", home.path())
        .env("OXIDEPM_HOME", home.oxidepm_dir())
        .env_remove("OXIDEPM_ACTOR")
        .env_remove("OXIDEPM_SOCKET")
        .env_remove("SUDO_USER");
    cli
}

fn wait(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    panic!("approval command did not exit");
}

#[test]
fn piped_input_cannot_confirm_a_decision() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |_| Some(Response::Approval { approval: row() }));
    let (_master, slave) = terminal();
    let (reader, mut writer) = std::io::pipe().unwrap();
    writeln!(writer, "approve").unwrap();
    drop(writer);
    let mut child = cli(&home)
        .args(["approvals", "approve", ID])
        .stdin(reader)
        .stdout(slave)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(!wait(&mut child).success());
    let mut error = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut error)
        .unwrap();
    assert!(error.contains("terminal"), "{error:?}");
    assert_eq!(daemon.request_count(), 0);
}

#[test]
fn terminal_decisions_display_the_request_and_require_confirmation() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |request| {
        let mut approval = row();
        if let Request::ApprovalDecide { decision, .. } = request {
            approval.state = match decision {
                ApprovalDecision::Approve => ApprovalState::Approved,
                ApprovalDecision::Deny => ApprovalState::Denied,
            };
        }
        Some(Response::Approval { approval })
    });
    for (word, input, expected, count) in [
        ("approve", "no", false, 1),
        ("approve", "approve", true, 3),
        ("deny", "deny", true, 5),
    ] {
        let (mut master, slave) = terminal();
        let mut child = cli(&home)
            .args(["approvals", word, ID, "--reason", "checked"])
            .stdin(slave.try_clone().unwrap())
            .stdout(slave)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut seen = Vec::new();
        let prompt = format!("Type '{word}' to confirm");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !String::from_utf8_lossy(&seen).contains(&prompt) {
            let mut buf = [0; 2048];
            match master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(_) => break,
            }
        }
        let before_confirm = daemon.request_count();
        let _ = writeln!(master, "{input}");
        assert_eq!(wait(&mut child).success(), expected);
        let seen = String::from_utf8(seen).unwrap();
        for detail in [
            &prompt,
            ID,
            "repo.publish",
            "release[31mnotes",
            "ai:publisher",
            "2026-11-29T12:10:00Z",
            &"a".repeat(64),
        ] {
            assert!(seen.contains(detail), "{seen:?}");
        }
        assert!(!seen.contains(['\x1b', '\u{2066}', '\u{202e}']), "{seen:?}");
        assert_eq!(before_confirm, if expected { count - 1 } else { count });
        assert_eq!(daemon.request_count(), count);
    }
    let requests = daemon.requests.lock().unwrap();
    for (index, expected) in [(2, ApprovalDecision::Approve), (4, ApprovalDecision::Deny)] {
        let Request::ApprovalDecide {
            id,
            decision,
            decision_note,
        } = &requests[index]
        else {
            panic!("expected an approval decision");
        };
        assert_eq!(id, ID);
        assert!(matches!(
            (decision, expected),
            (ApprovalDecision::Approve, ApprovalDecision::Approve)
                | (ApprovalDecision::Deny, ApprovalDecision::Deny)
        ));
        assert_eq!(decision_note.as_deref(), Some("checked"));
    }
}

fn handled_row() -> Approval {
    let mut approval = row();
    approval.handler = Some("ledg\u{202e}er".into());
    approval.payload = Some(format!(
        "{{\"row\":\"r\u{1b}[31m7\",\"note\":\"a\u{2066}b\u{9d}\",\"text\":\"{}\"}}",
        "x".repeat(150)
    ));
    approval
}

#[test]
fn human_cli_shows_handler_and_payload_and_strips_control_characters() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |request| match request {
        Request::ApprovalList { .. } => Some(Response::Approvals {
            approvals: vec![handled_row(), row()],
            next_offset: None,
        }),
        Request::ApprovalShow { id } if id == ID => Some(Response::Approval {
            approval: handled_row(),
        }),
        _ => None,
    });
    let list = home.cmd().args(["approvals", "list"]).output().unwrap();
    assert!(list.status.success(), "{list:?}");
    let list = String::from_utf8(list.stdout).unwrap();
    assert!(list.contains("repo.publish  ledger  release"), "{list:?}");
    assert!(list.contains("repo.publish  -  release"), "{list:?}");

    let show = home.cmd().args(["approvals", "show", ID]).output().unwrap();
    assert!(show.status.success(), "{show:?}");
    let show = String::from_utf8(show.stdout).unwrap();
    assert!(show.contains("Handler:     ledger\n"), "{show:?}");
    let payload = sanitized_payload();
    let digest = oxidepm_core::approval::payload_digest(&payload);
    let header = format!(
        "Payload ({} characters, sha256 {}):",
        payload.chars().count(),
        &digest[..12]
    );
    assert!(show.contains(&header), "{show:?}");
    assert!(
        show.contains("> {\"row\":\"r[31m7\",\"note\":\"ab\""),
        "{show:?}"
    );
    let block: Vec<&str> = show
        .lines()
        .skip_while(|line| !line.starts_with("Payload ("))
        .skip(1)
        .collect();
    assert_eq!(block.len(), 2, "{block:?}");
    assert!(block.iter().all(|line| line.starts_with("> ")));
    assert_eq!(
        block.iter().map(|line| &line[2..]).collect::<String>(),
        payload
    );
    assert!(
        !show.chars().any(|c| c != '\n' && c.is_control()),
        "{show:?}"
    );
    assert!(!show.contains(['\u{2066}', '\u{202e}']), "{show:?}");

    let json = home
        .cmd()
        .args(["--json", "approvals", "show", ID])
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["handler"], "ledger");
    assert_eq!(json["payload"], payload);
    assert_eq!(daemon.request_count(), 3);
}

fn sanitized_payload() -> String {
    oxidepm_core::approval::sanitize_text(&handled_row().payload.unwrap())
}

#[test]
fn the_confirmation_screen_shows_the_payload_being_approved() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |_| {
        Some(Response::Approval {
            approval: handled_row(),
        })
    });
    let (mut master, slave) = terminal();
    let mut child = cli(&home)
        .args(["approvals", "approve", ID])
        .stdin(slave.try_clone().unwrap())
        .stdout(slave)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && !String::from_utf8_lossy(&seen).contains("Type 'approve' to confirm")
    {
        let mut buf = [0; 2048];
        match master.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(_) => break,
        }
    }
    let _ = writeln!(master, "no");
    assert!(!wait(&mut child).success());
    let seen = String::from_utf8(seen).unwrap();
    for detail in ["Handler:     ledger", "Payload (", "> {\"row\":\"r[31m7\""] {
        assert!(seen.contains(detail), "{seen:?}");
    }
    assert!(!seen.contains(['\x1b', '\u{2066}', '\u{202e}']), "{seen:?}");
}
