//! Exercise daemon recovery on private homes with real processes and SQLite files.

#[allow(dead_code)]
#[path = "common/chaos.rs"]
mod chaos;
mod common;
#[path = "chaos_recovery/database.rs"]
mod database;
#[path = "chaos_recovery/reboot.rs"]
mod reboot;
#[path = "chaos_recovery/storm.rs"]
mod storm;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::daemon::{DaemonProc, Signal};
use oxidepm_core::{AppInfo, AppSpec, Runtime};
use serde_json::{json, Value};
use tempfile::TempDir;

const POLL: Duration = Duration::from_millis(20);

struct Case {
    root: TempDir,
    home: PathBuf,
}

impl Case {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("private test directory");
        let home = root.path().join("home");
        Self { root, home }
    }

    fn dir(&self) -> &Path {
        self.root.path()
    }

    fn shell(&self, name: &str, script: String) -> AppSpec {
        AppSpec::new(name.into(), Runtime::CMD, "sh".into(), self.dir().into())
            .with_args(vec!["-c".into(), script])
    }
}

fn start(daemon: &DaemonProc, spec: &AppSpec) -> Value {
    let reply = daemon.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(reply["type"], "started", "{reply}");
    reply
}

fn selector(name: &str) -> Value {
    json!({"by": "name", "value": name})
}

fn stop(daemon: &DaemonProc, name: &str) {
    let reply = daemon.rpc(json!({"type": "stop", "selector": selector(name)}));
    assert_eq!(reply["type"], "stopped", "{reply}");
}

fn status(daemon: &DaemonProc) -> Vec<AppInfo> {
    let reply = daemon.rpc(json!({"type": "status"}));
    assert_eq!(reply["type"], "status", "{reply}");
    serde_json::from_value(reply["apps"].clone()).expect("parse status apps")
}

fn shutdown(daemon: &mut DaemonProc) {
    daemon.signal(Signal::SIGTERM);
    assert!(daemon.wait_exit().success(), "{}", daemon.stderr());
}
