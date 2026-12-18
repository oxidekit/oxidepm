//! Daemon-facing CLI behaviour: auto-start rules, log routing, env commands, top.

mod common;

use common::{MockDaemon, TestHome};
use oxidepm_core::{AppInfo, AppSpec, RunState, Runtime};
use oxidepm_ipc::{Request, Response};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::time::Duration;

fn app_info(name: &str, env: &[(&str, &str)]) -> AppInfo {
    let mut spec = AppSpec::new(
        name.to_string(),
        Runtime::CMD,
        "sleep".to_string(),
        PathBuf::from("/tmp"),
    );
    for (k, v) in env {
        spec.env.insert(k.to_string(), v.to_string());
    }
    AppInfo::new(spec, RunState::new(1))
}

// ---- ping / kill / status must not start a daemon ----

#[test]
fn rejects_non_utf8_arguments_before_contacting_the_daemon() {
    let home = TestHome::new();
    let adapters = home.oxidepm_dir().join("adapters");
    let daemon = UnixListener::bind(home.socket()).unwrap();
    daemon.set_nonblocking(true).unwrap();
    std::fs::create_dir(&adapters).unwrap();
    std::fs::write(
        adapters.join("verbs.json"),
        r#"{"verbs":[{"verb":"check","adapter":"check","mode":"relayed"}]}"#,
    )
    .unwrap();

    for (args, position) in [
        (&["check", "--"][..], 3),
        (&["show"][..], 2),
        (&["start", "app", "--env"][..], 4),
        (&[][..], 1),
    ] {
        let out = home
            .cmd()
            .env("OXIDEPM_SOCKET", home.socket())
            .args(args)
            .arg(OsString::from_vec(vec![0xff]))
            .output()
            .unwrap();
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert_eq!(
            out.stderr,
            format!("error: argument {position} is not valid UTF-8\n").as_bytes()
        );
        assert_eq!(daemon.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}

#[test]
fn ping_without_daemon_fails_and_starts_nothing() {
    let home = TestHome::new();
    let out = home.cmd().arg("ping").output().unwrap();
    assert!(!out.status.success(), "ping must fail when no daemon runs");
    let text = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(text.contains("not running"), "stderr: {text}");
    assert!(!home.socket().exists(), "ping must not spawn a daemon");
}

#[test]
fn status_without_daemon_fails_and_starts_nothing() {
    let home = TestHome::new();
    let out = home.cmd().arg("status").output().unwrap();
    assert!(!out.status.success());
    assert!(!home.socket().exists(), "status must not spawn a daemon");
}

#[test]
fn kill_without_daemon_says_not_running_and_starts_nothing() {
    let home = TestHome::new();
    let out = home.cmd().arg("kill").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_lowercase();
    assert!(out.status.success(), "nothing to kill is not an error");
    assert!(stdout.contains("not running"), "stdout: {stdout}");
    assert!(!home.socket().exists(), "kill must not spawn a daemon");
}

#[test]
fn kill_fails_when_daemon_stays_up_without_answering() {
    let home = TestHome::new();
    // Accepts the connection, never answers and keeps listening.
    let daemon = MockDaemon::start(&home, |_| None);
    let out = home.cmd().arg("kill").output().unwrap();
    assert!(
        !out.status.success(),
        "kill must not claim success while the daemon is still up; stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(matches!(
        daemon.requests.lock().unwrap().as_slice(),
        [Request::Kill]
    ));
}

#[test]
fn kill_reports_daemon_answer() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |r| match r {
        Request::Kill => Some(Response::ok("Daemon stopped")),
        _ => None,
    });
    let out = home.cmd().arg("kill").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Daemon stopped"));
    assert_eq!(daemon.request_count(), 1);
}

#[test]
fn the_cli_reload_sends_a_reload_request_and_prints_the_kind() {
    const WARNING: &str = "Graceful reload is unavailable for 'web' because it is not a cluster. Restarting instead. Service may be interrupted.";
    const ABORT: &str = "reload aborted for 'web': instance 0 did not become ready";
    for kind in ["rolling", "restart", "aborted"] {
        let home = TestHome::new();
        let daemon = MockDaemon::start(&home, move |request| {
            let Request::Reload { .. } = request else {
                return Some(Response::Restarted {
                    count: 1,
                    items: vec![],
                });
            };
            let result = match kind {
                "restart" => oxidepm_ipc::ItemOutcome::Ok {
                    changed: true,
                    detail: Some(WARNING.into()),
                },
                "aborted" => oxidepm_ipc::ItemOutcome::Err {
                    code: oxidepm_core::ErrorCode::Timeout,
                    message: ABORT.into(),
                },
                _ => oxidepm_ipc::ItemOutcome::Ok {
                    changed: true,
                    detail: None,
                },
            };
            Some(Response::Reloaded {
                count: usize::from(kind != "aborted"),
                items: vec![oxidepm_ipc::ItemResult {
                    id: 1,
                    name: "web".into(),
                    result,
                }],
                kind: if kind == "aborted" { "restart" } else { kind }.into(),
            })
        });
        let out = home.cmd().args(["reload", "web"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(matches!(
            daemon.requests.lock().unwrap().as_slice(),
            [Request::Reload { selector: oxidepm_core::Selector::ByName(name) }] if name == "web"
        ));
        match kind {
            "aborted" => {
                assert_eq!(out.status.code(), Some(1));
                assert!(stderr.contains(ABORT), "{stderr}");
                assert!(stdout.is_empty(), "{stdout}");
            }
            _ => {
                assert!(out.status.success(), "{stderr}");
                let success = format!("Reloaded 1 process(es) ({kind})");
                let position = stdout.find(&success).unwrap_or_else(|| panic!("{stdout}"));
                if kind == "restart" {
                    assert!(stdout[..position].contains(WARNING), "{stdout}");
                }
            }
        }
    }
}

#[test]
fn the_cli_scale_prints_the_documented_lines() {
    // Scale up prints "Scaled <app> from 2 to 4 instances".
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |request| match request {
        Request::Scale { .. } => Some(Response::Scaled {
            count: 1,
            items: vec![oxidepm_ipc::ItemResult {
                id: 1,
                name: "web".into(),
                result: oxidepm_ipc::ItemOutcome::Ok {
                    changed: true,
                    detail: Some("added: web-2, web-3".into()),
                },
            }],
            from: 2,
            to: 4,
        }),
        _ => None,
    });
    let out = home.cmd().args(["scale", "web", "4"]).output().unwrap();
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Scaled web from 2 to 4 instances"),
        "{stdout}"
    );
    assert!(matches!(
        daemon.requests.lock().unwrap().as_slice(),
        [Request::Scale { selector: oxidepm_core::Selector::ByName(name), instances: 4 }] if name == "web"
    ));

    // Scale down prints the removed instance names in order.
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |request| match request {
        Request::Scale { .. } => Some(Response::Scaled {
            count: 1,
            items: vec![oxidepm_ipc::ItemResult {
                id: 1,
                name: "web".into(),
                result: oxidepm_ipc::ItemOutcome::Ok {
                    changed: true,
                    detail: Some("removed: web-3, web-2".into()),
                },
            }],
            from: 4,
            to: 2,
        }),
        _ => None,
    });
    let out = home.cmd().args(["scale", "web", "2"]).output().unwrap();
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Scaled web from 4 to 2 instances (removed: web-3, web-2)"),
        "{stdout}"
    );

    // Failure prints the daemon's failure text and exits non-zero.
    let home = TestHome::new();
    const FAILURE: &str = "scale of 'web' did not reach running: web-3 (unhealthy); the cluster now has 4 instances of which 1 is not running (run `oxidepm scale web 2` to return to the previous count)";
    let _daemon = MockDaemon::start(&home, |request| match request {
        Request::Scale { .. } => Some(Response::error(
            oxidepm_core::ErrorCode::SpawnFailed,
            FAILURE,
        )),
        _ => None,
    });
    let out = home.cmd().args(["scale", "web", "4"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(FAILURE), "{stderr}");
}

// ---- tracing output goes to stderr ----

#[test]
fn verbose_logs_do_not_pollute_json_stdout() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::StatusSnapshot => Some(Response::StatusSnapshot { apps: vec![] }),
        _ => None,
    });
    let out = home
        .cmd()
        .args(["-vv", "--json", "status"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let output = serde_json::from_str::<Value>(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout is not a single JSON document ({e}): {stdout}"));
    assert_eq!(output, json!({"schema": 1, "apps": []}));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Sent request"),
        "debug logs should be on stderr: {stderr}"
    );
}

fn status_json_fixture(home: &TestHome) -> (MockDaemon, Value) {
    let expected: Value = serde_json::from_str(include_str!("status-json.json")).unwrap();
    let apps: Vec<_> = serde_json::from_value(expected["apps"].clone()).unwrap();
    let daemon = MockDaemon::start(home, move |request| match request {
        Request::StatusSnapshot => Some(Response::StatusSnapshot { apps: apps.clone() }),
        _ => None,
    });
    (daemon, expected)
}

#[test]
fn status_json_uses_one_snapshot_request() {
    let home = TestHome::new();
    let (daemon, expected) = status_json_fixture(&home);
    let output = home.cmd().args(["status", "--json"]).assert().success();
    let actual: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(actual, expected);
    assert!(matches!(
        daemon.requests.lock().unwrap().as_slice(),
        [Request::StatusSnapshot]
    ));
}

#[test]
fn status_lanes_adds_an_empty_object_to_each_snapshot_row() {
    for args in [&["status", "--lanes", "--json"][..], &["status", "--lanes"]] {
        let home = TestHome::new();
        let (daemon, mut expected) = status_json_fixture(&home);
        for app in expected["apps"].as_array_mut().unwrap() {
            app["lane"] = json!({});
        }
        let output = home.cmd().args(args).assert().success();
        let actual: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert_eq!(actual, expected);
        assert!(matches!(
            daemon.requests.lock().unwrap().as_slice(),
            [Request::StatusSnapshot]
        ));
    }
}

// ---- env set/unset must not pretend, secrets stay masked ----

#[test]
fn env_set_is_not_supported_and_never_prints_the_value() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::Show { .. } => Some(Response::Show {
            app: app_info("web", &[]),
        }),
        _ => None,
    });
    let out = home
        .cmd()
        .args(["env", "set", "web", "API_TOKEN=s3cretvalue"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "env set must fail until supported");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(all.contains("not supported"), "output: {all}");
    assert!(!all.contains("s3cretvalue"), "secret leaked: {all}");
    assert!(!all.contains('✓'), "must not print a success mark: {all}");
}

#[test]
fn env_unset_is_not_supported() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::Show { .. } => Some(Response::Show {
            app: app_info("web", &[("FOO", "bar")]),
        }),
        _ => None,
    });
    let out = home
        .cmd()
        .args(["env", "unset", "web", "FOO"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not supported"), "stderr: {stderr}");
}

// Redaction is the daemon's job (it sends markers instead of values); the CLI prints what it
// is given and does not second-guess key names.

#[test]
fn env_list_prints_what_the_daemon_returns() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::Show { .. } => Some(Response::Show {
            app: app_info(
                "web",
                &[("MY_TOKEN", "<redacted>"), ("PLAIN", "<redacted>")],
            ),
        }),
        _ => None,
    });
    let out = home.cmd().args(["env", "list", "web"]).output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("MY_TOKEN=<redacted>"), "stdout: {stdout}");
    assert!(stdout.contains("PLAIN=<redacted>"), "stdout: {stdout}");
}

#[test]
fn describe_prints_what_the_daemon_returns() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::Describe { .. } => Some(Response::Described {
            name: "web".into(),
            command: "sleep".into(),
            args: vec![],
            cwd: "/tmp".into(),
            env: [("DB_PASSWORD".to_string(), "<redacted>".to_string())]
                .into_iter()
                .collect(),
            runtime: "cmd".into(),
            reload: None,
        }),
        _ => None,
    });
    let out = home.cmd().args(["describe", "web"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("DB_PASSWORD=<redacted>"),
        "stdout: {stdout}"
    );
}

// `show --reveal` is the only way to ask the daemon for real env values: it sets the flag in
// the request envelope and nothing else changes.

#[test]
fn show_sends_reveal_only_when_asked() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |r| match r {
        Request::Show { .. } => Some(Response::Show {
            app: app_info("web", &[("FOO", "bar")]),
        }),
        _ => None,
    });

    let plain = home.cmd().args(["show", "web"]).output().unwrap();
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(!String::from_utf8_lossy(&plain.stdout).contains("FOO=bar"));
    let revealed = home
        .cmd()
        .args(["show", "--reveal", "web"])
        .output()
        .unwrap();
    assert!(
        revealed.status.success(),
        "{}",
        String::from_utf8_lossy(&revealed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&revealed.stdout).contains("FOO=bar"),
        "show --reveal prints what the daemon revealed: {}",
        String::from_utf8_lossy(&revealed.stdout)
    );

    let envelopes = daemon.envelopes.lock().unwrap();
    assert_eq!(envelopes.len(), 2);
    assert!(!envelopes[0].reveal, "a plain show must not ask for values");
    assert!(envelopes[1].reveal, "show --reveal must set the flag");
}

// ---- top honours --json ----

#[test]
fn top_rejects_json_mode() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::Status => Some(Response::Status {
            apps: vec![app_info("web", &[])],
        }),
        _ => None,
    });
    let out = home
        .cmd()
        .timeout(Duration::from_secs(5))
        .args(["--json", "top"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--json"), "stderr: {stderr}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("oxidepm top"),
        "top must not print its table in json mode"
    );
}

// ---- the startup generator must match the real CLI surface ----

#[test]
fn cli_has_no_daemon_subcommand() {
    let home = TestHome::new();
    let out = home.cmd().arg("daemon").output().unwrap();
    assert!(!out.status.success(), "`oxidepm daemon` must not exist");
}

// ---- who is asking: OXIDEPM_SOCKET and OXIDEPM_ACTOR ----

/// `OXIDEPM_SOCKET` names the socket the CLI talks to (instead of `{home}/daemon.sock`) and
/// `OXIDEPM_ACTOR` is sent as the actor claim of every request; with neither set the claim is
/// absent.
#[test]
fn cli_uses_oxidepm_socket_and_oxidepm_actor() {
    let home = TestHome::new();
    let elsewhere = home
        .path()
        .join(OsString::from_vec(b"elsewhere-\xff.sock".to_vec()));
    let daemon = MockDaemon::start_at(&elsewhere, |r| match r {
        Request::Ping => Some(Response::Pong),
        _ => None,
    });

    let out = home
        .cmd()
        .env("OXIDEPM_SOCKET", &elsewhere)
        .env("OXIDEPM_ACTOR", "ai:example-agent")
        .arg("ping")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !home.socket().exists(),
        "nothing was started or created at the default socket"
    );
    {
        let envelopes = daemon.envelopes.lock().unwrap();
        assert_eq!(envelopes.len(), 1, "the request went to OXIDEPM_SOCKET");
        assert_eq!(envelopes[0].actor.as_deref(), Some("ai:example-agent"));
    }

    // an empty OXIDEPM_ACTOR is no claim
    let out = home
        .cmd()
        .env("OXIDEPM_SOCKET", &elsewhere)
        .env("OXIDEPM_ACTOR", "")
        .arg("ping")
        .output()
        .unwrap();
    assert!(out.status.success());
    // and neither variable set: no claim, the default socket
    let default = MockDaemon::start(&home, |_| Some(Response::Pong));
    let out = home
        .cmd()
        .env_remove("OXIDEPM_SOCKET")
        .env_remove("OXIDEPM_ACTOR")
        .arg("ping")
        .output()
        .unwrap();
    assert!(out.status.success());
    let envelopes = daemon.envelopes.lock().unwrap();
    assert_eq!(envelopes.len(), 2);
    assert_eq!(
        envelopes[1].actor, None,
        "an empty OXIDEPM_ACTOR is no claim"
    );
    assert_eq!(default.envelopes.lock().unwrap()[0].actor, None);
}

// ---- policy markers: `policy set` and what `status --more` shows ----

fn marked(name: &str, protected: bool, ai_control: bool) -> AppInfo {
    let mut info = app_info(name, &[]);
    info.spec.protected = protected;
    info.spec.ai_control = ai_control;
    info
}

#[test]
fn status_shows_markers() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::Status => Some(Response::Status {
            apps: vec![
                marked("plain", false, false),
                marked("vault", true, false),
                marked("open", false, true),
                marked("both", true, true),
            ],
        }),
        _ => None,
    });
    let out = home.cmd().args(["status", "--more"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("POLICY"), "a policy column: {stdout}");
    let row = |name: &str| {
        stdout
            .lines()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("{name}: {stdout}"))
            .to_string()
    };
    assert!(
        !row("plain").contains("protected") && !row("plain").contains("ai-control"),
        "{}",
        row("plain")
    );
    assert!(
        row("vault").contains("protected") && !row("vault").contains("ai-control"),
        "{}",
        row("vault")
    );
    assert!(
        row("open").contains("ai-control") && !row("open").contains("protected"),
        "{}",
        row("open")
    );
    assert!(
        row("both").contains("protected") && row("both").contains("ai-control"),
        "{}",
        row("both")
    );

    // the JSON form of the extended status carries both booleans
    let out = home
        .cmd()
        .args(["--json", "status", "--more"])
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let find = |name: &str| {
        json.as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        (
            find("vault")["protected"].as_bool(),
            find("vault")["ai_control"].as_bool()
        ),
        (Some(true), Some(false))
    );
    assert_eq!(
        (
            find("open")["protected"].as_bool(),
            find("open")["ai_control"].as_bool()
        ),
        (Some(false), Some(true))
    );
}

#[test]
fn status_daemon_reports_the_daemon_state() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |r| match r {
        Request::DaemonStatus => Some(Response::DaemonStatus {
            audit: "degraded".into(),
            audit_lost: 4,
            agent_socket: false,
            adapters: vec![oxidepm_ipc::AdapterStatus {
                name: "check".into(),
                state: "failed".into(),
                note: Some("tampered: the executable changed".into()),
            }],
            warnings: vec!["the audit directory /x/audit is in the way".into()],
            sandbox: Some(oxidepm_ipc::SandboxStatus {
                landlock_abi: Some(10),
                landlock_unix_connect: true,
                seccomp: true,
                no_new_privs: true,
                ptrace_scope: Some(0),
                cgroup_delegated: false,
                launcher: false,
                summary: "landlock abi 10 (restricts unix connect), seccomp, ptrace_scope 0".into(),
            }),
        }),
        _ => None,
    });
    let out = home.cmd().args(["status", "--daemon"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout.contains("audit log:") && stdout.contains("degraded"),
        "{stdout}"
    );
    assert!(stdout.contains("lost: 4"), "{stdout}");
    assert!(stdout.contains("not bound"), "{stdout}");
    assert!(
        stdout.contains("adapter check: failed (tampered: the executable changed)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning: the audit directory /x/audit is in the way"),
        "{stdout}"
    );
    assert!(
        stdout.contains("sandbox:")
            && stdout.contains("landlock abi 10")
            && stdout.contains("launcher NOT installed"),
        "{stdout}"
    );

    let out = home
        .cmd()
        .args(["--json", "status", "--daemon"])
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (
            json["audit"].as_str(),
            json["audit_lost"].as_u64(),
            json["agent_socket"].as_bool()
        ),
        (Some("degraded"), Some(4), Some(false))
    );
    assert_eq!(
        json["warnings"][0],
        "the audit directory /x/audit is in the way"
    );
    assert_eq!(
        (
            json["sandbox"]["landlock_abi"].as_u64(),
            json["sandbox"]["launcher"].as_bool()
        ),
        (Some(10), Some(false))
    );

    // the two kinds of status do not mix
    let out = home
        .cmd()
        .args(["status", "--daemon", "--more"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn policy_set_sends_the_request_and_reports_the_markers() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |r| match r {
        Request::SetPolicy { .. } => Some(Response::PolicySet {
            count: 1,
            items: vec![oxidepm_ipc::ItemResult {
                id: 3,
                name: "web".into(),
                result: oxidepm_ipc::ItemOutcome::Ok {
                    changed: true,
                    detail: Some("protected=true ai_control=false".into()),
                },
            }],
        }),
        _ => None,
    });
    let cases: [(&[&str], Option<bool>, Option<bool>); 5] = [
        (&["--protected"], Some(true), None),
        (&["--protected=true"], Some(true), None),
        (&["--ai-control=false"], None, Some(false)),
        (
            &["--protected=false", "--ai-control"],
            Some(false),
            Some(true),
        ),
        (
            &["--ai-control=true", "--protected=true"],
            Some(true),
            Some(true),
        ),
    ];
    for (flags, protected, ai_control) in cases {
        let out = home
            .cmd()
            .args(["policy", "set", "web"])
            .args(flags)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{flags:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("web: protected=true ai_control=false"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let requests = daemon.requests.lock().unwrap();
        match requests.last().unwrap() {
            Request::SetPolicy {
                selector,
                protected: p,
                ai_control: a,
            } => {
                assert_eq!(selector.to_string(), "web");
                assert_eq!((*p, *a), (protected, ai_control), "{flags:?}");
            }
            other => panic!("{other:?}"),
        }
    }
    // `all` and a tag are selectors for a person
    let out = home
        .cmd()
        .args(["policy", "set", "@prod", "--protected"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let requests = daemon.requests.lock().unwrap();
    assert!(
        matches!(requests.last().unwrap(), Request::SetPolicy { selector, .. } if selector.to_string() == "@prod")
    );
}

#[test]
fn policy_set_needs_a_marker_and_reports_a_refusal() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |r| match r {
        Request::SetPolicy { .. } => Some(Response::error(
            oxidepm_core::ErrorCode::PolicyDenied,
            "ai:test may not make the request 'set_policy'",
        )),
        _ => None,
    });
    // neither marker: refused by the argument parser, nothing is sent
    let out = home.cmd().args(["policy", "set", "web"]).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(daemon.requests.lock().unwrap().is_empty());
    // a refusal from the daemon is an error with its message
    let out = home
        .cmd()
        .env("OXIDEPM_ACTOR", "ai:test")
        .args(["policy", "set", "web", "--protected=false"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("may not make the request"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn status_reports_hold_and_dependency_fields_additively() {
    let home = TestHome::new();
    let mut prior: Value = serde_json::from_str(include_str!("status-json.json")).unwrap();
    let rows = prior["apps"].as_array_mut().unwrap();
    for row in rows.iter_mut() {
        let fields = row.as_object_mut().unwrap();
        fields.remove("hold_until");
        fields.remove("wait_reason");
    }
    let mut apps: Vec<oxidepm_ipc::protocol::AppStatusSnapshot> =
        serde_json::from_value(prior["apps"].clone()).unwrap();
    assert!(apps
        .iter()
        .all(|row| row.hold_until.is_none() && row.wait_reason.is_none()));
    apps[0].hold_reason = Some("Maintenance".into());
    apps[0].hold_until = Some("2030-01-01T12:00:00Z".parse().unwrap());
    apps[1].wait_reason = Some("Waiting for dependency 'web'".into());
    let _daemon = MockDaemon::start(&home, move |request| match request {
        Request::StatusSnapshot => Some(Response::StatusSnapshot { apps: apps.clone() }),
        _ => None,
    });
    let output = home.cmd().args(["status", "--json"]).assert().success();
    let actual: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(actual["schema"], 1);
    assert_eq!(actual["apps"][0]["hold_reason"], "Maintenance");
    assert_eq!(actual["apps"][0]["hold_until"], "2030-01-01T12:00:00Z");
    assert!(actual["apps"][0]["wait_reason"].is_null());
    assert!(actual["apps"][1]["hold_reason"].is_null());
    assert_eq!(
        actual["apps"][1]["wait_reason"],
        "Waiting for dependency 'web'"
    );
}

#[test]
fn status_json_defaults_open_fds_when_omitted_by_older_daemon() {
    let home = TestHome::new();
    let mut prior: Value = serde_json::from_str(include_str!("status-json.json")).unwrap();
    for row in prior["apps"].as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("open_fds");
    }
    let apps: Vec<oxidepm_ipc::protocol::AppStatusSnapshot> =
        serde_json::from_value(prior["apps"].clone()).unwrap();
    assert!(apps.iter().all(|row| row.open_fds.is_none()));
    let _daemon = MockDaemon::start(&home, move |request| match request {
        Request::StatusSnapshot => Some(Response::StatusSnapshot { apps: apps.clone() }),
        _ => None,
    });
    let output = home.cmd().args(["status", "--json"]).assert().success();
    let actual: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert!(actual["apps"][0]["open_fds"].is_null());
    assert!(actual["apps"][1]["open_fds"].is_null());
}

#[test]
fn status_table_lists_held_and_waiting_apps_under_it() {
    let home = TestHome::new();
    let prior: Value = serde_json::from_str(include_str!("status-json.json")).unwrap();
    let mut apps: Vec<oxidepm_ipc::protocol::AppStatusSnapshot> =
        serde_json::from_value(prior["apps"].clone()).unwrap();
    let held = apps[0].name.clone();
    let waiting = apps[1].name.clone();
    apps[0].hold_reason = Some("Maintenance".into());
    apps[0].hold_until = Some("2030-01-01T12:00:00Z".parse().unwrap());
    apps[1].wait_reason = Some("Waiting for dependency 'web'".into());
    let table_apps = vec![app_info(&held, &[]), app_info(&waiting, &[])];
    let _daemon = MockDaemon::start(&home, move |request| match request {
        Request::Status => Some(Response::Status {
            apps: table_apps.clone(),
        }),
        Request::StatusSnapshot => Some(Response::StatusSnapshot { apps: apps.clone() }),
        _ => None,
    });
    let output = home.cmd().arg("status").assert().success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout).to_string();
    assert!(
        stdout.contains(&format!(
            "held     {held}: Maintenance (until 2030-01-01 12:00 UTC)"
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("waiting  {waiting}: Waiting for dependency 'web'")),
        "{stdout}"
    );
}

#[test]
fn status_table_still_prints_when_the_daemon_has_no_snapshot() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |request| match request {
        Request::Status => Some(Response::Status {
            apps: vec![app_info("web", &[])],
        }),
        _ => None,
    });
    let output = home.cmd().arg("status").assert().success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout).to_string();
    assert!(stdout.contains("web"), "{stdout}");
    assert!(
        !stdout.contains("held") && !stdout.contains("waiting"),
        "{stdout}"
    );
}

#[test]
fn hold_and_release_send_one_named_request_each() {
    use oxidepm_core::Selector;
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, |request| match request {
        Request::SetHold { .. } | Request::ClearHold { .. } => Some(Response::ok("Done")),
        _ => None,
    });
    let before = oxidepm_time::Timestamp::now();
    home.cmd()
        .args([
            "hold",
            "web",
            "--reason",
            "Maintenance",
            "--for",
            "30m",
            "--allow-crash-restarts",
        ])
        .assert()
        .success();
    home.cmd().args(["release", "42"]).assert().success();
    let requested = daemon.requests.lock().unwrap();
    let [Request::SetHold {
        app,
        reason,
        expires,
        gate_crash_restarts,
    }, Request::ClearHold { app: released }] = requested.as_slice()
    else {
        panic!("unexpected requests: {requested:?}");
    };
    assert_eq!(app, &Selector::ByName("web".into()));
    assert_eq!(reason, "Maintenance");
    assert!(!gate_crash_restarts);
    let at: oxidepm_time::Timestamp = expires.as_deref().unwrap().parse().unwrap();
    assert!((before + oxidepm_time::SignedDuration::from_mins(30)
        ..=oxidepm_time::Timestamp::now() + oxidepm_time::SignedDuration::from_mins(30))
        .contains(&at));
    assert_eq!(released, &Selector::ById(42));
}

#[test]
fn batch_commands_report_all_item_errors_sanitized_and_exit_nonzero() {
    use oxidepm_core::ErrorCode;
    use oxidepm_ipc::{ItemOutcome, ItemResult};

    let home = TestHome::new();
    let failed_items = || {
        vec![
            ItemResult::changed(1, "good"),
            ItemResult {
                id: 2,
                name: "bad\x1b[31m-1".into(),
                result: ItemOutcome::Err {
                    code: ErrorCode::InvalidSelector,
                    message: "cannot act\x1b[2J on instance".into(),
                },
            },
            ItemResult {
                id: 3,
                name: "bad-2".into(),
                result: ItemOutcome::Err {
                    code: ErrorCode::Busy,
                    message: "held by maintenance".into(),
                },
            },
        ]
    };
    let _daemon = MockDaemon::start(&home, move |r| match r {
        Request::Restart { .. } => Some(Response::Restarted {
            count: 1,
            items: failed_items(),
        }),
        Request::Stop { .. } => Some(Response::Stopped {
            count: 1,
            items: failed_items(),
        }),
        Request::Delete { .. } => Some(Response::Deleted {
            count: 1,
            items: failed_items(),
        }),
        Request::Flush { .. } => Some(Response::Flushed {
            count: 1,
            items: failed_items(),
        }),
        Request::SetPolicy { .. } => Some(Response::PolicySet {
            count: 1,
            items: failed_items(),
        }),
        _ => None,
    });

    for args in [
        &["restart", "all"][..],
        &["stop", "all"][..],
        &["delete", "all"][..],
        &["flush", "all"][..],
        &["policy", "set", "all", "--protected"][..],
    ] {
        let out = home.cmd().args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} must exit non-zero");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("E_INVALID_SELECTOR") && stderr.contains("E_BUSY"),
            "{args:?} stderr missing item errors: {stderr}"
        );
        assert!(
            stderr.contains("bad\u{FFFD}[31m-1") && !stderr.contains('\x1b'),
            "{args:?} stderr did not sanitize control bytes: {stderr:?}"
        );
    }

    // JSON policy set still emits valid JSON on stdout AND exits non-zero when an item failed.
    let out = home
        .cmd()
        .args(["--json", "policy", "set", "all", "--protected"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let rows: Value = serde_json::from_slice(&out.stdout)
        .expect("policy set --json stdout must stay valid JSON on item errors");
    assert_eq!(rows.as_array().unwrap().len(), 3);
}

#[test]
fn status_more_json_does_not_append_plain_text_hold_notes() {
    let home = TestHome::new();
    let expected: Value = serde_json::from_str(include_str!("status-json.json")).unwrap();
    let snapshot_apps: Vec<oxidepm_ipc::protocol::AppStatusSnapshot> =
        serde_json::from_value(expected["apps"].clone()).unwrap();
    let _daemon = MockDaemon::start(&home, move |r| match r {
        Request::Status => Some(Response::Status {
            apps: vec![app_info("web", &[])],
        }),
        Request::StatusSnapshot => Some(Response::StatusSnapshot {
            apps: snapshot_apps.clone(),
        }),
        _ => None,
    });

    let out = home
        .cmd()
        .args(["status", "--more", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "status --more --json emitted invalid JSON ({e}):\n{}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert!(parsed.is_array(), "{parsed}");
}
