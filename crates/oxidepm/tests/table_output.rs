//! Byte-for-byte checks of the CLI's table output.

mod common;

use common::{MockDaemon, TestHome};
use oxidepm_core::{AppInfo, AppSpec, AppStatus, RunState, Runtime};
use oxidepm_ipc::{AdapterInfo, AdapterReply, AdapterRequest, Request, Response};

/// The output of `args`, byte for byte, against `tests/tables/<snapshot>` (an escape character is
/// written `\\x1b` there). `extra` is the terminal the command believes it has: the environment
/// that decides the look is cleared first, so a snapshot never depends on where the tests run.
fn assert_stdout_in(
    home: &TestHome,
    args: &[&str],
    color: bool,
    extra: &[(&str, &str)],
    snapshot: &str,
) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/tables")
        .join(snapshot);
    let mut cmd = home.cmd();
    for key in [
        "COLORTERM",
        "COLORFGBG",
        "TERM",
        "CLICOLOR",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
    ] {
        cmd.env_remove(key);
    }
    let assert = cmd
        .args(args)
        .env("CLICOLOR_FORCE", if color { "1" } else { "0" })
        .env("NO_COLOR", "1")
        .envs(extra.iter().copied())
        .assert()
        .success();
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\\x1b", "\x1b");
    assert.stdout(expected);
}

fn assert_stdout(home: &TestHome, args: &[&str], color: bool, snapshot: &str) {
    assert_stdout_in(home, args, color, &[], snapshot);
}

fn status_apps() -> Vec<AppInfo> {
    let mut web = AppSpec::new(
        "web".into(),
        Runtime::CMD,
        "sleep".into(),
        "/srv/web".into(),
    );
    web.id = 2;
    web.port = Some(8080);
    web.protected = true;
    let mut running = RunState::running(web.id, 1234).with_port(8081);
    running.cpu_percent = 15.5;
    running.memory_bytes = 128 * 1024 * 1024;
    running.uptime_secs = 3660;

    let mut worker = AppSpec::new(
        "report-worker".into(),
        Runtime::from_static("node"),
        "worker.js".into(),
        "/srv/releases/a-very-long-prefix/研究/👩‍🔬".into(),
    );
    worker.id = 123;
    let mut errored = RunState::new(worker.id);
    errored.status = AppStatus::Errored;
    errored.restarts = 10;

    vec![AppInfo::new(web, running), AppInfo::new(worker, errored)]
}

fn status_daemon(home: &TestHome) -> MockDaemon {
    let apps = status_apps();
    MockDaemon::start(home, move |request| match request {
        Request::Status => Some(Response::Status { apps: apps.clone() }),
        _ => None,
    })
}

#[test]
fn status_table_output() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    assert_stdout(&home, &["status"], false, "status.txt");
    assert_stdout(&home, &["status"], true, "status-color.txt");
}

#[test]
fn coloured_status_table_aligns_its_columns() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |request| match request {
        Request::Status => {
            let apps = [
                (1, "web", AppStatus::Unhealthy),
                (2, "report-worker", AppStatus::Errored),
            ]
            .into_iter()
            .map(|(id, name, status)| {
                let mut spec =
                    AppSpec::new(name.into(), Runtime::CMD, "sleep".into(), "/srv".into());
                spec.id = id;
                let mut state = RunState::new(id);
                state.status = status;
                AppInfo::new(spec, state)
            })
            .collect();
            Some(Response::Status { apps })
        }
        _ => None,
    });
    assert_stdout(&home, &["status"], true, "status-color-mixed.txt");
}

#[test]
fn extended_status_table_output() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    assert_stdout(&home, &["status", "--more"], false, "status-more.txt");
    assert_stdout(&home, &["status", "--more"], true, "status-more-color.txt");
}

#[test]
fn extended_status_table_keeps_wide_paths_aligned_and_on_one_line() {
    let home = TestHome::new();
    let _daemon = MockDaemon::start(&home, |request| match request {
        Request::Status => {
            let apps = [(1, "web", "/srv/🫩"), (2, "worker", "/srv/\n🫩abc")]
                .into_iter()
                .map(|(id, name, cwd)| {
                    let mut spec =
                        AppSpec::new(name.into(), Runtime::CMD, "sleep".into(), cwd.into());
                    spec.id = id;
                    AppInfo::new(spec, RunState::new(id))
                })
                .collect();
            Some(Response::Status { apps })
        }
        _ => None,
    });
    assert_stdout(&home, &["status", "--more"], false, "status-more-paths.txt");
}

#[test]
fn adapter_list_table_output() {
    let home = TestHome::new();
    let adapter = AdapterInfo {
        name: "ui-tui".into(),
        kind: "tool".into(),
        version: "0.4.0".into(),
        summary: "Terminal dashboard".into(),
        source: "index".into(),
        trust: "signed:test-key".into(),
        enabled: false,
        state: "disabled".into(),
        note: Some("Restart to apply changes".into()),
        fingerprint: String::new(),
        exe_sha256: String::new(),
        manifest_json: String::new(),
        grant_json: None,
        enforced_json: None,
        prev_version: None,
        yanked: None,
        stderr_tail: Vec::new(),
        crashes: 0,
        strikes: 0,
        installed_at: "2026-01-01T00:00:00Z".into(),
    };
    let _daemon = MockDaemon::start(&home, move |request| match request {
        Request::Adapter(request) if matches!(**request, AdapterRequest::List) => {
            Some(Response::Adapter(Box::new(AdapterReply::List {
                adapters: vec![adapter.clone()],
            })))
        }
        _ => None,
    });
    assert_stdout(&home, &["adapter", "list"], false, "adapter-list.txt");
    assert_stdout(&home, &["adapter", "list"], true, "adapter-list-color.txt");
}

// ---- the look of a terminal: palette, glyphs, and the ways to switch them off ----

#[test]
fn a_truecolour_terminal_gets_the_brand_palette() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    assert_stdout_in(
        &home,
        &["status"],
        true,
        &[("COLORTERM", "truecolor")],
        "status-truecolor.txt",
    );
}

#[test]
fn a_locale_without_utf8_gets_colour_and_no_glyphs() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    assert_stdout_in(
        &home,
        &["status"],
        true,
        &[("LANG", "C")],
        "status-color-ascii.txt",
    );
}

#[test]
fn plain_output_is_the_same_whatever_the_terminal_claims() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    // not a terminal, NO_COLOR set: nothing the environment says may change a byte
    for extra in [
        &[("COLORTERM", "truecolor")][..],
        &[("LANG", "C")],
        &[("TERM", "dumb")],
        &[("TERM", "linux"), ("LC_ALL", "POSIX")],
        &[("COLORFGBG", "0;15"), ("CLICOLOR", "1")],
    ] {
        assert_stdout_in(&home, &["status"], false, extra, "status.txt");
        assert_stdout_in(
            &home,
            &["status", "--more"],
            false,
            extra,
            "status-more.txt",
        );
    }
}

#[test]
fn show_output() {
    let home = TestHome::new();
    let apps = status_apps();
    let _daemon = MockDaemon::start(&home, move |request| match request {
        Request::Show { .. } => Some(Response::Show {
            app: apps[0].clone(),
        }),
        _ => None,
    });
    assert_stdout(&home, &["show", "web"], false, "show.txt");
    assert_stdout(&home, &["show", "web"], true, "show-color.txt");
}

#[test]
fn show_lists_reload_settings_only_when_set() {
    let home = TestHome::new();
    let mut apps = status_apps();
    let mut cluster = serde_json::to_value(&apps[0].spec).unwrap();
    cluster["instances"] = serde_json::json!(2);
    let settings = serde_json::json!({
        "drain_cmd": "<set>", "drain_timeout_secs": 12, "ready_timeout_secs": 24
    });
    cluster["reload"] = settings.clone();
    apps[0].spec = serde_json::from_value(cluster).unwrap();
    let _daemon = MockDaemon::start(&home, move |request| match request {
        Request::Show { selector } => Some(Response::Show {
            app: apps
                .iter()
                .find(|app| selector.matches(&app.spec))
                .unwrap()
                .clone(),
        }),
        _ => None,
    });

    for name in ["web", "report-worker"] {
        let output = home.cmd().args(["show", name]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let labels: Vec<_> = stdout
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(label, _)| label.starts_with("Reload"))
            .map(|(label, value)| (label, value.trim()))
            .collect();
        let output = home.cmd().args(["--json", "show", name]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

        if name == "web" {
            assert_eq!(
                labels,
                vec![
                    ("Reload Drain Command", "<set>"),
                    ("Reload Drain Timeout", "12s"),
                    ("Reload Ready Timeout", "24s"),
                ]
            );
            assert_eq!(json["reload"], settings);
        } else {
            assert!(labels.is_empty(), "{stdout}");
            assert!(json.get("reload").is_none(), "{json}");
        }
    }
}

#[test]
fn nothing_plain_carries_an_escape_sequence() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    for args in [
        &["status"][..],
        &["status", "--more"],
        &["--help"],
        &["start", "--help"],
        &["logs", "-h"],
    ] {
        // a pipe, with and without NO_COLOR and with a terminal that says it is dumb
        for env in [&[][..], &[("NO_COLOR", "1")], &[("TERM", "dumb")]] {
            let mut cmd = home.cmd();
            cmd.env_remove("NO_COLOR").env_remove("CLICOLOR_FORCE");
            let out = cmd.args(args).envs(env.iter().copied()).output().unwrap();
            assert!(out.status.success(), "{args:?}");
            for stream in [&out.stdout, &out.stderr] {
                assert!(!stream.contains(&0x1b), "{args:?} {env:?}");
            }
        }
    }
}
