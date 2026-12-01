//! Check whether damaged SQLite files recover the registry or prevent startup.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use oxidepm_core::AppStatus;
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Connection, SqliteConnection};

use super::*;
use crate::chaos::{restart_on, wait_for, Marker, Trigger, SEEDS};

const DB: &str = "state.db";
const WAL: &str = "state.db-wal";
const SHM: &str = "state.db-shm";
const SAVED: &str = "saved.json";
const WAL_HEADER: u64 = 32;
const FRAME_HEADER: u64 = 24;
const FIRST_COMMIT: &str = "2001-01-01T00:00:00+00:00";
const SECOND_COMMIT: &str = "2002-01-01T00:00:00+00:00";
const LOCK_HOME_ENV: &str = "OXIDEPM_TEST_SQLITE_LOCK_HOME";

fn clean_shutdown_fixture(keep_running: bool, keep_stopped: bool) -> Case {
    let case = Case::new();
    let original = case.dir().join("original");
    let mut daemon = restart_on(&original);
    if keep_running {
        let spec = case.shell(
            "running",
            format!("exec sleep {}", Marker::new().duration()),
        );
        start(&daemon, &spec);
    }
    if keep_stopped {
        start(&daemon, &case.shell("stopped", "exec sleep 3100".into()));
        stop(&daemon, "stopped");
    }
    shutdown(&mut daemon);
    assert!(!original.join("daemon.sock").exists());
    copy_state(&original, &case.home);
    assert_eq!(saved_apps(&case.home).len(), usize::from(keep_running));
    // A clean shutdown checkpoints the registry. Add a controlled WAL separately when needed.
    assert!(!case.home.join(WAL).exists() || case.home.join(WAL).metadata().unwrap().len() == 0);
    case
}

fn copy_state(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap();
    fs::set_permissions(to, fs::Permissions::from_mode(0o700)).unwrap();
    for file in [DB, WAL, SHM, SAVED] {
        let source = from.join(file);
        if matches!(file, WAL | SHM) && !source.try_exists().unwrap() {
            continue;
        }
        fs::copy(source, to.join(file)).unwrap();
    }
}

fn saved_apps(home: &Path) -> Vec<Value> {
    let file: Value = serde_json::from_slice(&fs::read(home.join(SAVED)).unwrap()).unwrap();
    file["apps"].as_array().unwrap().clone()
}

fn page_size(home: &Path) -> u64 {
    let mut header = [0; 18];
    fs::File::open(home.join(DB))
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    assert_eq!(&header[..16], b"SQLite format 3\0");
    match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        size => u64::from(size),
    }
}

async fn connect(home: &Path) -> SqliteConnection {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(home.join(DB))
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5)),
    )
    .await
    .unwrap()
}

fn with_wal_copies(use_copies: impl FnOnce(&Case, u64, DateTime<Utc>)) {
    let case = clean_shutdown_fixture(true, true);
    let frame = FRAME_HEADER + page_size(&case.home);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Take each copy while the writer is still connected so SQLite cannot checkpoint on close.
    let (writer, checkpointed) = runtime.block_on(async {
        let mut writer = connect(&case.home).await;
        let stamp: String =
            sqlx::query_scalar("SELECT created_at FROM apps WHERE name = 'running'")
                .fetch_one(&mut writer)
                .await
                .unwrap();
        sqlx::query("PRAGMA wal_autocheckpoint = 0")
            .execute(&mut writer)
            .await
            .unwrap();
        for (index, stamp) in [FIRST_COMMIT, SECOND_COMMIT].into_iter().enumerate() {
            let changed = sqlx::query("UPDATE apps SET created_at = ? WHERE name = 'running'")
                .bind(stamp)
                .execute(&mut writer)
                .await
                .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            assert_eq!(
                case.home.join(WAL).metadata().unwrap().len(),
                WAL_HEADER + (index as u64 + 1) * frame
            );
        }
        assert!(case.home.join(SHM).is_file());
        (writer, stamp.parse().unwrap())
    });
    use_copies(&case, frame, checkpointed);
    runtime.block_on(writer.close()).unwrap();
}

fn assert_running_and_stopped_apps(home: &Path) -> DateTime<Utc> {
    let mut daemon = restart_on(home);
    let apps = status(&daemon);
    assert_eq!(apps.len(), 2, "registry changed during recovery: {apps:?}");
    let running = apps.iter().find(|app| app.spec.name == "running").unwrap();
    assert_eq!(running.state.status, AppStatus::Running, "{running:?}");
    let stopped = apps.iter().find(|app| app.spec.name == "stopped").unwrap();
    assert_eq!(stopped.state.status, AppStatus::Stopped, "{stopped:?}");
    assert_eq!(stopped.state.pid, None, "{stopped:?}");
    shutdown(&mut daemon);
    running.spec.created_at
}

fn assert_refuses_boot(home: &Path, diagnostic: &str) -> String {
    let saved = fs::read(home.join(SAVED)).unwrap();
    let mut daemon = DaemonProc::spawn_unready(home);
    let outcome = wait_for("a database startup refusal", POLL, || {
        if UnixStream::connect(daemon.socket()).is_ok() {
            daemon.wait_for_boot();
            panic!(
                "database damage allowed startup; registry: {:?}",
                status(&daemon)
            );
        }
        daemon.try_exit()
    });
    let stderr = daemon.stderr();
    assert_eq!(outcome.code(), Some(1), "{stderr}");
    assert!(stderr.contains(diagnostic), "{stderr}");
    assert_eq!(fs::read(home.join(SAVED)).unwrap(), saved);
    stderr
}

fn assert_damaged_database_refuses_boot(home: &Path, diagnostic: &str) {
    let path = home.join(DB);
    let before = fs::read(&path).unwrap();
    let stderr = assert_refuses_boot(home, diagnostic);
    for detail in [
        path.to_str().unwrap(),
        "mv state.db state.db.broken",
        "Move aside state.db-wal and state.db-shm too if they exist",
        "empty database",
        "resurrect restores the apps in saved.json",
        "Stopped apps stored only in the database are lost",
    ] {
        assert!(stderr.contains(detail), "missing {detail:?}: {stderr}");
    }
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn missing_wal_keeps_the_checkpointed_registry() {
    with_wal_copies(|case, _, checkpointed| {
        let copy = case.dir().join("missing-wal");
        copy_state(&case.home, &copy);
        fs::remove_file(copy.join(WAL)).unwrap();
        assert_eq!(assert_running_and_stopped_apps(&copy), checkpointed);
    });
}

#[test]
fn truncated_wal_keeps_the_registry_and_replays_only_complete_commits() {
    with_wal_copies(|case, frame, checkpointed| {
        let intact = case.dir().join("intact");
        copy_state(&case.home, &intact);
        assert_eq!(
            assert_running_and_stopped_apps(&intact),
            SECOND_COMMIT.parse::<DateTime<Utc>>().unwrap()
        );

        let payload = frame - FRAME_HEADER;
        let offsets = [
            (
                1 + Trigger::new(SEEDS[0]).delay(WAL_HEADER - 2).as_millis() as u64,
                checkpointed,
            ),
            (
                WAL_HEADER
                    + FRAME_HEADER
                    + Trigger::new(SEEDS[1]).delay(payload - 2).as_millis() as u64,
                checkpointed,
            ),
            (
                WAL_HEADER
                    + frame
                    + FRAME_HEADER
                    + Trigger::new(SEEDS[2]).delay(payload - 2).as_millis() as u64,
                FIRST_COMMIT.parse().unwrap(),
            ),
        ];
        for (offset, expected) in offsets {
            let copy = case.dir().join(format!("wal-{offset}"));
            copy_state(&case.home, &copy);
            let wal = OpenOptions::new().write(true).open(copy.join(WAL)).unwrap();
            wal.set_len(offset).unwrap();
            assert_eq!(
                assert_running_and_stopped_apps(&copy),
                expected,
                "WAL truncated at byte {offset}"
            );
        }
    });
}

#[test]
fn database_missing_its_last_page_refuses_boot() {
    let case = clean_shutdown_fixture(true, true);
    let page = page_size(&case.home);
    let db = OpenOptions::new()
        .write(true)
        .open(case.home.join(DB))
        .unwrap();
    let len = db.metadata().unwrap().len();
    assert!(len >= 2 * page && len.is_multiple_of(page));
    db.set_len(len - page).unwrap();
    assert_refuses_boot(&case.home, "database disk image is malformed");
}

#[test]
fn invalid_database_header_refuses_boot() {
    let case = clean_shutdown_fixture(true, true);
    OpenOptions::new()
        .write(true)
        .open(case.home.join(DB))
        .unwrap()
        .write_all(&[0; 16])
        .unwrap();
    assert_damaged_database_refuses_boot(&case.home, "file is not a database");
}

#[test]
fn moving_an_empty_database_aside_restores_the_saved_apps() {
    let case = clean_shutdown_fixture(true, true);
    assert_eq!(saved_apps(&case.home)[0]["name"], "running");
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(case.home.join(DB))
        .unwrap();
    assert_damaged_database_refuses_boot(&case.home, "empty or missing SQLite header");
    let broken = case.home.join("state.db.broken");
    fs::rename(case.home.join(DB), &broken).unwrap();
    let mut daemon = restart_on(&case.home);
    let apps = status(&daemon);
    assert_eq!(apps.len(), 1, "registry did not recover: {apps:?}");
    assert_eq!(apps[0].spec.name, "running");
    assert_eq!(apps[0].state.status, AppStatus::Running);
    shutdown(&mut daemon);
    assert_eq!(fs::metadata(broken).unwrap().len(), 0);
}

#[test]
fn zero_length_database_does_not_silently_drop_a_stopped_registry() {
    let case = clean_shutdown_fixture(false, true);
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(case.home.join(DB))
        .unwrap();
    assert_damaged_database_refuses_boot(&case.home, "empty or missing SQLite header");
}

struct LockHolder(Child);

impl Drop for LockHolder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn exclusive_database_lock_refuses_boot_until_released() {
    // Run the same test as a helper process to hold a real SQLite lock from another PID.
    if let Some(home) = std::env::var_os(LOCK_HOME_ENV) {
        let home = Path::new(&home);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut connection = connect(home).await;
                sqlx::query("PRAGMA locking_mode = EXCLUSIVE")
                    .execute(&mut connection)
                    .await
                    .unwrap();
                sqlx::query("BEGIN EXCLUSIVE")
                    .execute(&mut connection)
                    .await
                    .unwrap();
                fs::write(home.join("lock-ready"), []).unwrap();
                io::copy(&mut io::stdin().lock(), &mut io::sink()).unwrap();
                sqlx::query("ROLLBACK")
                    .execute(&mut connection)
                    .await
                    .unwrap();
                connection.close().await.unwrap();
            });
        return;
    }

    let case = clean_shutdown_fixture(true, true);
    let mut holder = LockHolder(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "database::exclusive_database_lock_refuses_boot_until_released",
                "--nocapture",
            ])
            .env(LOCK_HOME_ENV, &case.home)
            .env("OXIDEPM_HOME", &case.home)
            .env("HOME", &case.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("the SQLite lock", POLL, || {
        assert!(
            holder.0.try_wait().unwrap().is_none(),
            "SQLite lock holder exited early"
        );
        case.home.join("lock-ready").exists().then_some(())
    });
    assert_refuses_boot(&case.home, "database is locked");
    drop(holder.0.stdin.take());
    assert!(holder.0.wait().unwrap().success());
    assert_running_and_stopped_apps(&case.home);
}
