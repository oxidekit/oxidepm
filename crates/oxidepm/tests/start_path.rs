//! Working directories and commands sent by `oxidepm start`.

mod common;

use common::{MockDaemon, TestHome};
use oxidepm_core::{AppStatus, ErrorCode};
use oxidepm_ipc::{AdapterRequest, Request, Response};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn admit_start(request: &Request) -> Option<Response> {
    let Request::Start { spec } = request else {
        return None;
    };
    Some(match spec.validate() {
        Ok(()) => Response::Started {
            id: 1,
            name: spec.name.clone(),
            status: AppStatus::Running,
            child_ids: Vec::new(),
        },
        Err(error) => Response::error(ErrorCode::InvalidSpec, error.to_string()),
    })
}

fn assert_start(
    home: &TestHome,
    daemon: &MockDaemon,
    args: &[&str],
    cwd: &Path,
    mode: &str,
    command: &str,
) {
    home.cmd().arg("start").args(args).assert().success();
    let requests = daemon.requests.lock().unwrap();
    let Some(Request::Start { spec }) = requests.last() else {
        panic!("expected a start request for {args:?}");
    };
    assert_eq!(spec.cwd, cwd, "{args:?}");
    assert_eq!(spec.mode.as_str(), mode, "{args:?}");
    assert_eq!(spec.command, command, "{args:?}");
}

#[test]
fn start_bare_python_file_uses_the_current_directory() {
    let home = TestHome::new();
    std::fs::write(home.path().join("app.py"), "print('hello')\n").unwrap();
    let daemon = MockDaemon::start(&home, admit_start);
    assert_start(
        &home,
        &daemon,
        &["app.py", "--name", "hello"],
        &home.path().canonicalize().unwrap(),
        "python",
        "app.py",
    );
}

#[test]
fn start_bare_node_file_uses_the_current_directory() {
    let home = TestHome::new();
    std::fs::write(home.path().join("app.js"), "console.log('hello');\n").unwrap();
    let daemon = MockDaemon::start(&home, admit_start);
    assert_start(
        &home,
        &daemon,
        &["app.js"],
        &home.path().canonicalize().unwrap(),
        "node",
        "app.js",
    );
}

#[test]
fn start_bare_command_distinguishes_a_local_file_from_a_path_lookup() {
    let home = TestHome::new();
    let script = home.path().join("run-app");
    std::fs::write(&script, "#!/bin/sh\necho hello\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = MockDaemon::start(&home, admit_start);
    let cwd = home.path().canonicalize().unwrap();
    assert_start(&home, &daemon, &["run-app"], &cwd, "cmd", "./run-app");
    assert_start(&home, &daemon, &["sleep"], &cwd, "cmd", "sleep");
}

#[test]
fn start_relative_paths_use_the_target_directory() {
    let home = TestHome::new();
    let cwd = home.path().canonicalize().unwrap();
    let nested = cwd.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(cwd.join("package.json"), "{}").unwrap();
    std::fs::write(nested.join("Cargo.toml"), "").unwrap();
    std::fs::write(nested.join("app.go"), "").unwrap();
    std::fs::write(cwd.join("app.py"), "").unwrap();
    let daemon = MockDaemon::start(&home, admit_start);

    for (target, dir, mode, command) in [
        ("./app.py", &cwd, "python", "app.py"),
        ("nested/app.go", &nested, "go", "app.go"),
        (".", &cwd, "npm", "start"),
        ("nested", &nested, "cargo", "."),
        ("missing/app.py", &cwd.join("missing"), "python", "app.py"),
    ] {
        assert_start(&home, &daemon, &[target], dir, mode, command);
    }
}

#[test]
fn start_check_then_start_a_bare_file() {
    let home = TestHome::new();
    std::fs::write(home.path().join("app.py"), "").unwrap();
    let daemon = MockDaemon::start(&home, |r| match r {
        Request::Adapter(request) if matches!(request.as_ref(), AdapterRequest::Invoke(_)) => {
            Some(Response::InvokeDone {
                exit_code: 0,
                result: None,
            })
        }
        _ => admit_start(r),
    });
    let cwd = home.path().canonicalize().unwrap();
    assert_start(
        &home,
        &daemon,
        &["--check", "app.py"],
        &cwd,
        "python",
        "app.py",
    );
    let requests = daemon.requests.lock().unwrap();
    let [Request::Adapter(request), Request::Start { .. }] = requests.as_slice() else {
        panic!("expected a preflight request followed by a start request");
    };
    let AdapterRequest::Invoke(invoke) = request.as_ref() else {
        panic!("expected an adapter invocation");
    };
    assert_eq!(invoke.verb, "check");
    assert_eq!(invoke.argv, ["--", "app.py"]);
    assert_eq!(Path::new(&invoke.cwd), cwd);
}

#[test]
fn start_env_file_fails_when_missing_and_uses_standard_envfile_parser() {
    let home = TestHome::new();
    let daemon = MockDaemon::start(&home, admit_start);

    // Missing --env-file must fail closed before contacting the daemon.
    let missing = home
        .cmd()
        .args(["start", "sleep", "--env-file", "does-not-exist.env"])
        .output()
        .unwrap();
    assert!(!missing.status.success(), "missing --env-file must fail");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("does-not-exist.env"),
        "stderr: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert!(daemon.requests.lock().unwrap().is_empty());

    // Valid --env-file parses export, quotes, escapes, and inline comments via envfile::parse.
    let env_file = home.path().join("app.env");
    std::fs::write(
        &env_file,
        "export GREETING=\"hello\\nworld\" # trailing comment\nLITERAL='a # b'\nPLAIN=val # note\n",
    )
    .unwrap();
    let ok = home
        .cmd()
        .args([
            "start",
            "sleep",
            "--env-file",
            env_file.to_str().unwrap(),
            "--env",
            "PLAIN=override",
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let requests = daemon.requests.lock().unwrap();
    let [Request::Start { spec }] = requests.as_slice() else {
        panic!("expected one start request: {requests:?}");
    };
    assert_eq!(
        spec.env.get("GREETING").map(String::as_str),
        Some("hello\nworld")
    );
    assert_eq!(spec.env.get("LITERAL").map(String::as_str), Some("a # b"));
    assert_eq!(spec.env.get("PLAIN").map(String::as_str), Some("override"));
}
