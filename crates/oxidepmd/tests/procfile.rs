//! Start and manage an imported Procfile with the real CLI and daemon.

mod common;

use common::adapter_kit::{cli_bin, Run};
use common::daemon::DaemonProc;
use serde_json::{json, Value};
use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn imported_apps_receive_ports_and_restart_independently() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("shop");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("Procfile.dev"),
        "web: /bin/sh ./web.sh \"$PORT\"\nworker: /bin/sh ./worker.sh \"$PORT\"\n",
    )
    .unwrap();
    fs::write(
        project.join("web.sh"),
        "printf '%s\\n' \"$1\" >> web-ports\nexec /bin/sleep 60\n",
    )
    .unwrap();
    fs::write(
        project.join("worker.sh"),
        "printf '%s\\n' \"$1\" >> worker-ports\n\
         if [ ! -f worker-started ]; then\n\
             : > worker-started\n\
             until [ -f crash-worker ]; do /bin/sleep 0.05; done\n\
             exit 7\n\
         fi\n\
         exec /bin/sleep 60\n",
    )
    .unwrap();

    let cli = |args: &[&str]| {
        let output = Command::new(cli_bin())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("OXIDEPM_HOME", &home)
            .current_dir(&project)
            .args(args)
            .output()
            .unwrap();
        let run = Run::of(output);
        assert_eq!(run.code, 0, "{}", run.all());
    };

    cli(&["import", "procfile"]);
    let mut daemon = DaemonProc::spawn(&home);
    daemon.wait_for_boot();
    cli(&["start", "oxidepm.config.toml"]);

    let snapshot = || daemon.rpc(json!({"type": "status_snapshot"}));
    let before = snapshot();
    let web_pid = app(&before, "shop-web")["pid"].as_u64().unwrap();
    let worker_pid = app(&before, "shop-worker")["pid"].as_u64().unwrap();
    fs::write(project.join("crash-worker"), "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = snapshot();
        assert_eq!(app(&state, "shop-web")["pid"], web_pid, "{state}");
        let worker = app(&state, "shop-worker");
        let ports = fs::read_to_string(project.join("worker-ports")).unwrap_or_default();
        if worker["pid"].as_u64().is_some_and(|pid| pid != worker_pid) && ports == "3100\n3100\n" {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not restart: {state}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(project.join("web-ports")).unwrap(),
        "3000\n"
    );

    cli(&["stop", "@shop"]);
    let stopped = snapshot();
    for name in ["shop-web", "shop-worker"] {
        assert_eq!(app(&stopped, name)["state"], "stopped");
    }
    cli(&["kill"]);
    assert!(daemon.wait_exit().success());
}

fn app<'a>(snapshot: &'a Value, name: &str) -> &'a Value {
    snapshot["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|app| app["name"] == name)
        .unwrap_or_else(|| panic!("missing {name} in {snapshot}"))
}
