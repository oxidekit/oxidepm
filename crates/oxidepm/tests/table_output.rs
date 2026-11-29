//! Byte-for-byte checks of the CLI's table output.

mod common;

use common::{MockDaemon, TestHome};
use oxidepm_core::{AppInfo, AppSpec, AppStatus, RunState, Runtime};
use oxidepm_ipc::{AdapterInfo, AdapterReply, AdapterRequest, Request, Response};

fn assert_stdout(home: &TestHome, args: &[&str], color: bool, snapshot: &str) {
    let expected = snapshot.replace("\\x1b", "\x1b");
    home.cmd()
        .args(args)
        .env("CLICOLOR_FORCE", if color { "1" } else { "0" })
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(expected);
}

fn status_daemon(home: &TestHome) -> MockDaemon {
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

    let apps = vec![AppInfo::new(web, running), AppInfo::new(worker, errored)];
    MockDaemon::start(home, move |request| match request {
        Request::Status => Some(Response::Status { apps: apps.clone() }),
        _ => None,
    })
}

#[test]
fn status_table_output() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    assert_stdout(&home, &["status"], false, include_str!("tables/status.txt"));
    assert_stdout(
        &home,
        &["status"],
        true,
        include_str!("tables/status-color.txt"),
    );
}

#[test]
fn coloured_status_table_aligns_rows_and_borders() {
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
    assert_stdout(
        &home,
        &["status"],
        true,
        include_str!("tables/status-color-mixed.txt"),
    );
}

#[test]
fn extended_status_table_output() {
    let home = TestHome::new();
    let _daemon = status_daemon(&home);
    assert_stdout(
        &home,
        &["status", "--more"],
        false,
        include_str!("tables/status-more.txt"),
    );
    assert_stdout(
        &home,
        &["status", "--more"],
        true,
        include_str!("tables/status-more-color.txt"),
    );
}

#[test]
fn extended_status_table_preserves_path_widths() {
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
    assert_stdout(
        &home,
        &["status", "--more"],
        false,
        include_str!("tables/status-more-paths.txt"),
    );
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
    for color in [false, true] {
        assert_stdout(
            &home,
            &["adapter", "list"],
            color,
            include_str!("tables/adapter-list.txt"),
        );
    }
}
