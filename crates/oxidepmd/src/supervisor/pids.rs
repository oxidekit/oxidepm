//! Which processes the daemon started, and the sweep of the ones a dead daemon left behind.
//!
//! Children do not survive the daemon. A daemon that is stopped by a signal stops them itself;
//! one that dies by SIGKILL or the OOM killer cannot, so every launch is recorded in
//! `pids.json` and the next daemon kills what is still there before it starts anything. Without
//! it the `resurrect` that follows would start duplicates fighting over the same ports.
//!
//! After a crash, the sweep also ends descendants that left their app's process group if the
//! old daemon recorded them. The reaper tracks up to 128 members per run. Descendants that
//! escaped tracking or were awaiting a write when the daemon crashed can survive.
//!
//! The in-memory map and the file are updated under one mutex, so concurrent actors cannot lose
//! an update. The file is rewritten as a whole through a temporary file
//! and a rename; it is not fsynced, because the one thing it must survive is the death of the
//! daemon process, and after a reboot its boot id no longer matches.
//!
//! The sweep needs a mounted `/proc`.

use super::persist;
use super::reaper::Process;
use nix::sys::signal::Signal;
use nix::unistd::{geteuid, Uid};
use oxidepm_runtime::kill_group;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

pub(super) use crate::adapters::peer::stat_fields;

/// How long a swept group or member gets between SIGTERM and SIGKILL.
const SWEEP_GRACE: Duration = Duration::from_secs(5);
const MEMBER_WRITE_INTERVAL: Duration = Duration::from_millis(250);
const MAX_FILE_MEMBERS: usize = 4096;

/// One live app process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PidRecord {
    pub app_id: u32,
    pub name: String,
    pub pid: u32,
    pub pgid: i32,
    /// Start time of the leader (`/proc/<pid>/stat`, field 22): tells the process apart from a
    /// later one that got the same pid.
    pub start_ticks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct MemberRecord {
    pub leader_pid: u32,
    pub leader_start_ticks: u64,
    pub pid: u32,
    pub start_ticks: u64,
}

impl MemberRecord {
    fn belongs_to(&self, app: &PidRecord) -> bool {
        self.leader_pid == app.pid && self.leader_start_ticks == app.start_ticks
    }

    fn live(&self) -> bool {
        read_proc(self.pid)
            .is_some_and(|process| !process.zombie && process.start_ticks == self.start_ticks)
    }

    fn signal(&self, signal: Signal, uid: Uid) -> bool {
        let Some(process) = Process::from_record(self.pid, self.start_ticks) else {
            return false;
        };
        match process.signal_for_uid(signal, uid) {
            Ok(sent) => sent,
            Err(error) => {
                warn!(
                    "Orphan sweep: cannot send {signal} to PID {}: {error}",
                    self.pid
                );
                false
            }
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct PidsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    boot_id: String,
    #[serde(default)]
    apps: Vec<PidRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    members: Vec<MemberRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    members_dropped: Option<usize>,
}

/// The kernel's id of this boot; empty where there is none.
fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// The live processes of this daemon, mirrored to `pids.json`.
pub struct PidTable {
    path: PathBuf,
    boot_id: String,
    records: Mutex<Records>,
}

#[derive(Default)]
struct Records {
    apps: BTreeMap<u32, (PidRecord, bool)>,
    /// Sorted by process start time. Only the newest entries are written to disk.
    members: Vec<MemberRecord>,
    last_member_check: Option<Instant>,
    write_pending: bool,
}

fn retained_members(members: &[MemberRecord]) -> (&[MemberRecord], usize) {
    let dropped = members.len().saturating_sub(MAX_FILE_MEMBERS);
    (&members[dropped..], dropped)
}

/// Removes its app's record when dropped: held by the actor next to its child, so the record
/// goes when the child does, whichever way the actor ends.
pub struct PidGuard {
    table: Arc<PidTable>,
    app_id: u32,
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        self.table.remove(self.app_id);
    }
}

impl PidTable {
    pub fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            boot_id: boot_id(),
            records: Mutex::default(),
        })
    }

    /// Record a process just after it was spawned. Synchronous on purpose: the actor calls it
    /// with no await between the spawn and this, so the only window in which a SIGKILL of the
    /// daemon loses a child is those microseconds (a pid cannot be recorded before the fork).
    pub fn add(self: &Arc<Self>, record: PidRecord) -> PidGuard {
        self.add_with_host_access(record, false)
    }

    pub(crate) fn add_with_host_access(
        self: &Arc<Self>,
        record: PidRecord,
        read_only: bool,
    ) -> PidGuard {
        let app_id = record.app_id;
        let mut records = self.records.lock();
        if let Some((old, _)) = records.apps.insert(app_id, (record, read_only)) {
            records.members.retain(|member| !member.belongs_to(&old));
        }
        self.write(&mut records);
        PidGuard {
            table: Arc::clone(self),
            app_id,
        }
    }

    fn remove(&self, app_id: u32) {
        let mut records = self.records.lock();
        if let Some((app, _)) = records.apps.remove(&app_id) {
            records.members.retain(|member| !member.belongs_to(&app));
            self.write(&mut records);
        }
    }

    /// Mirror the reaper's view of app runs. The leader identity ties the snapshot to the
    /// current guard, even when a scan overlaps an app stop or restart.
    pub(super) fn sync_members(&self, members: impl Iterator<Item = (u32, MemberRecord)>) {
        let mut records = self.records.lock();
        let now = Instant::now();
        if records
            .last_member_check
            .is_some_and(|last| now.duration_since(last) < MEMBER_WRITE_INTERVAL)
        {
            return;
        }
        let mut members: Vec<_> = members
            .filter_map(|(id, member)| {
                let (app, _) = records.apps.get(&id)?;
                member.belongs_to(app).then_some(member)
            })
            .collect();
        members
            .sort_unstable_by_key(|m| (m.start_ticks, m.pid, m.leader_start_ticks, m.leader_pid));
        let changed = retained_members(&records.members) != retained_members(&members);
        records.members = members;
        if changed || records.write_pending {
            self.write(&mut records);
        }
        records.last_member_check = Some(Instant::now());
    }

    /// The records now, by app id: the processes that are alive and recorded.
    pub fn snapshot(&self) -> Vec<PidRecord> {
        self.records
            .lock()
            .apps
            .values()
            .map(|(record, _)| record.clone())
            .collect()
    }

    pub(crate) fn snapshot_with_host_access(&self) -> Vec<(PidRecord, bool)> {
        self.records.lock().apps.values().cloned().collect()
    }

    /// The records, by app id.
    #[cfg(test)]
    pub fn records(&self) -> Vec<PidRecord> {
        self.snapshot()
    }

    /// Write the file from `records`; the caller holds the lock, so no writer overtakes another.
    fn write(&self, records: &mut Records) {
        let (members, dropped) = retained_members(&records.members);
        let file = PidsFile {
            version: 1,
            boot_id: self.boot_id.clone(),
            apps: records
                .apps
                .values()
                .map(|(record, _)| record.clone())
                .collect(),
            members: members.to_vec(),
            members_dropped: (dropped != 0).then_some(dropped),
        };
        let result = serde_json::to_vec_pretty(&file)
            .map_err(oxidepm_core::Error::from)
            .and_then(|bytes| persist::write_atomic(&self.path, &bytes, false));
        records.write_pending = result.is_err();
        if let Err(e) = result {
            warn!("Could not write {}: {}", self.path.display(), e);
        }
    }
}

/// What a sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Records read from the file.
    pub recorded: usize,
    /// Process groups that had members and were killed.
    pub killed: Vec<i32>,
    /// Recorded members that exited after receiving a signal.
    pub members_killed: usize,
    /// Records whose pid now belongs to another process (left alone).
    pub recycled: usize,
}

/// One process, as `/proc/<pid>/stat` describes it.
#[derive(Debug, Clone, Copy)]
struct ProcInfo {
    pid: u32,
    zombie: bool,
    pgrp: i32,
    start_ticks: u64,
}

fn parse_stat(pid: u32, stat: &[u8]) -> Option<ProcInfo> {
    let mut fields = stat_fields(stat)?;
    let state = fields.next()?; // field 3
    let pgrp = fields.nth(1)?.parse().ok()?; // field 5
    let start_ticks = fields.nth(16)?.parse().ok()?; // field 22
    Some(ProcInfo {
        pid,
        zombie: state == "Z" || state == "X",
        pgrp,
        start_ticks,
    })
}

fn read_proc(pid: u32) -> Option<ProcInfo> {
    parse_stat(pid, &std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

/// Every process there is. A process that vanishes while the directory is read is skipped.
fn all_procs() -> Vec<ProcInfo> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()))
        .filter_map(read_proc)
        .collect()
}

/// The live members of group `pgid` that started no earlier than its recorded leader.
fn group_members(pgid: i32, leader_start: u64) -> Vec<ProcInfo> {
    all_procs()
        .into_iter()
        .filter(|p| !p.zombie && p.pgrp == pgid && p.start_ticks >= leader_start)
        .collect()
}

/// Kill what a daemon that died without stopping its apps left running, then empty the file.
///
/// For each record of this boot the sweep matches by process group, not by the leader alone: a
/// wrapper that died just before the daemon leaves members behind. A record whose leader pid is
/// alive with another start time belongs to a recycled pid (the kernel does not reuse a pid
/// while it names a group with members, so nothing of the old group is left) and is skipped.
/// Matching groups get SIGTERM, up to five seconds, then SIGKILL; each step is logged.
///
/// Blocking: the daemon runs it on a blocking thread before it starts anything.
pub fn sweep(path: &Path) -> SweepReport {
    sweep_file(path, true)
}

pub(crate) fn sweep_adapter_groups(path: &Path) -> SweepReport {
    sweep_file(path, false)
}

fn sweep_file(path: &Path, sweep_app_members: bool) -> SweepReport {
    let mut report = SweepReport::default();
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return report,
        Err(e) => {
            warn!("Orphan sweep: cannot read {}: {}", path.display(), e);
            return report;
        }
    };
    let file: PidsFile = match serde_json::from_str(&content) {
        Ok(file) => file,
        Err(e) => {
            warn!(
                "Orphan sweep: {} is not usable ({}); ignoring it",
                path.display(),
                e
            );
            clear(path);
            return report;
        }
    };
    report.recorded = file.apps.len();

    if !Path::new("/proc/self/stat").exists() {
        warn!(
            "Orphan sweep is unavailable on this platform; {} apps may have been left running",
            file.apps.len()
        );
        clear(path);
        return report;
    }
    let current = boot_id();
    if file.boot_id != current {
        if !file.apps.is_empty() {
            debug!(
                "Orphan sweep: {} is from another boot, nothing can be left",
                path.display()
            );
        }
        clear(path);
        return report;
    }

    let mut groups = Vec::new();
    for record in &file.apps {
        if let Some(leader) = read_proc(record.pid) {
            if !leader.zombie && leader.start_ticks != record.start_ticks {
                info!(
                    "Orphan sweep: pid {} ({}) now belongs to another process; leaving it alone",
                    record.pid, record.name
                );
                report.recycled += 1;
                continue;
            }
        }
        let members = group_members(record.pgid, record.start_ticks);
        if members.is_empty() {
            debug!(
                "Orphan sweep: nothing left of {} (group {})",
                record.name, record.pgid
            );
            continue;
        }
        groups.push((record, members));
    }

    for (record, members) in &groups {
        warn!(
            "Orphan sweep: {} (app {}) left process(es) {:?} in group {} by a daemon that died; sending SIGTERM",
            record.name,
            record.app_id,
            members.iter().map(|m| m.pid).collect::<Vec<_>>(),
            record.pgid
        );
        let _ = kill_group(record.pgid, Signal::SIGTERM);
    }
    let deadline = Instant::now() + SWEEP_GRACE;
    while Instant::now() < deadline
        && groups
            .iter()
            .any(|(record, _)| !group_members(record.pgid, record.start_ticks).is_empty())
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    for (record, _) in &groups {
        if !group_members(record.pgid, record.start_ticks).is_empty() {
            warn!(
                "Orphan sweep: group {} of {} ignored SIGTERM; sending SIGKILL",
                record.pgid, record.name
            );
            let _ = kill_group(record.pgid, Signal::SIGKILL);
        }
        report.killed.push(record.pgid);
    }
    // give the SIGKILLed processes a moment to go before anything is started
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && groups
            .iter()
            .any(|(record, _)| !group_members(record.pgid, record.start_ticks).is_empty())
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    if sweep_app_members && !current.is_empty() && !file.members.is_empty() {
        let leaders: HashSet<_> = file
            .apps
            .iter()
            .map(|app| (app.pid, app.start_ticks))
            .collect();
        let mut seen = HashSet::new();
        let members = file.members.into_iter().take(MAX_FILE_MEMBERS).filter(|m| {
            m.pid != m.leader_pid
                && m.start_ticks >= m.leader_start_ticks
                && leaders.contains(&(m.leader_pid, m.leader_start_ticks))
                && seen.insert((m.pid, m.start_ticks))
        });
        report.members_killed = sweep_members(members, geteuid());
    }
    clear(path);
    report
}

fn sweep_members(members: impl Iterator<Item = MemberRecord>, uid: Uid) -> usize {
    let signalled: Vec<_> = members
        .filter(|member| member.signal(Signal::SIGTERM, uid))
        .collect();
    let wait = |grace: Duration| {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline && signalled.iter().any(MemberRecord::live) {
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait(SWEEP_GRACE);
    for member in signalled.iter().filter(|member| member.live()) {
        member.signal(Signal::SIGKILL, uid);
    }
    wait(Duration::from_secs(2));
    signalled.iter().filter(|member| !member.live()).count()
}

/// The file after a sweep: no records.
fn clear(path: &Path) {
    let empty = PidsFile {
        version: 1,
        boot_id: boot_id(),
        ..PidsFile::default()
    };
    let result = serde_json::to_vec_pretty(&empty)
        .map_err(oxidepm_core::Error::from)
        .and_then(|bytes| persist::write_atomic(path, &bytes, false));
    if let Err(e) = result {
        warn!("Could not empty {}: {}", path.display(), e);
    }
}

/// Start time of process `pid` in clock ticks since boot, as the sweep matches it.
pub fn start_ticks(pid: u32) -> u64 {
    read_start_ticks(pid).unwrap_or(0)
}

pub(super) fn read_start_ticks(pid: u32) -> Option<u64> {
    parse_start_ticks(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

pub(super) fn parse_start_ticks(stat: &[u8]) -> Option<u64> {
    stat_fields(stat)?.nth(19)?.parse().ok() // field 22
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_process_with_a_non_utf8_name() {
        let (pid, info) = crate::adapters::peer::with_non_utf8_child(|pid| (pid, read_proc(pid)));
        let info = info.unwrap();
        assert_eq!(info.pid, pid);
        assert!(info.start_ticks > 0);
        assert!(!info.zombie);
    }

    #[test]
    fn stat_parsing_survives_a_command_name_with_spaces_and_parentheses() {
        let stat = "1234 (my (odd) app) S 1 777 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 10000 100 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        let info = parse_stat(1234, stat.as_bytes()).unwrap();
        assert_eq!(
            (info.pgrp, info.start_ticks, info.zombie),
            (777, 987654, false)
        );
        assert!(parse_stat(1, b"garbage").is_none());
        assert!(parse_stat(1, b"1 (x) S 1").is_none());
        let zombie = stat.replace(") S ", ") Z ");
        assert!(parse_stat(1234, zombie.as_bytes()).unwrap().zombie);
    }

    /// 32 threads add and remove records at once; the file and the map agree, nothing is lost.
    #[test]
    fn pids_file_survives_concurrent_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pids.json");
        let table = PidTable::new(path.clone());
        let threads: Vec<_> = (0..32u32)
            .map(|i| {
                let table = Arc::clone(&table);
                std::thread::spawn(move || {
                    let guard = table.add(PidRecord {
                        app_id: i + 1,
                        name: format!("app-{i}"),
                        pid: 100_000 + i,
                        pgid: 100_000 + i as i32,
                        start_ticks: 5,
                    });
                    // the odd ones go again, the even ones stay
                    if i % 2 == 1 {
                        drop(guard);
                        None
                    } else {
                        Some(guard)
                    }
                })
            })
            .collect();
        let kept: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();

        let in_map: Vec<u32> = table.records().iter().map(|r| r.app_id).collect();
        let expected: Vec<u32> = (0..32u32).filter(|i| i % 2 == 0).map(|i| i + 1).collect();
        assert_eq!(in_map, expected, "no lost entry in the map");
        let file: PidsFile =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let on_disk: Vec<u32> = file.apps.iter().map(|r| r.app_id).collect();
        assert_eq!(on_disk, expected, "the file says the same");
        assert_eq!(file.boot_id, boot_id());

        drop(kept);
        let file: PidsFile =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(file.apps.is_empty(), "a guard takes its record with it");
        assert!(table.records().is_empty());
    }

    #[test]
    fn the_file_is_private_and_leaves_no_temporary_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pids.json");
        let table = PidTable::new(path.clone());
        let _guard = table.add(PidRecord {
            app_id: 1,
            name: "a".into(),
            pid: 1,
            pgid: 1,
            start_ticks: 1,
        });
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let names: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["pids.json"], "{names:?}");
    }

    #[test]
    fn a_missing_or_corrupt_file_is_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pids.json");
        assert_eq!(sweep(&path), SweepReport::default());
        assert!(!path.exists(), "nothing to empty");
        std::fs::write(&path, "{ nope").unwrap();
        assert_eq!(sweep(&path).recorded, 0);
        let after: PidsFile =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(after.apps.is_empty());
    }

    fn check_member_skip(wrong_record: impl FnOnce(MemberRecord) -> MemberRecord, uid: Uid) {
        use std::os::unix::process::CommandExt;

        let mut command = std::process::Command::new("sleep");
        command.arg("30");
        // SAFETY: the callback only calls the async-signal-safe setsid syscall.
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid()?;
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let record = MemberRecord {
            leader_pid: std::process::id(),
            leader_start_ticks: start_ticks(std::process::id()),
            pid: child.id(),
            start_ticks: start_ticks(child.id()),
        };
        let skipped = sweep_members(std::iter::once(wrong_record(record)), uid);
        let still_running = child.try_wait().unwrap().is_none();
        let ended = sweep_members(std::iter::once(record), geteuid());
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
        }
        child.wait().unwrap();

        assert_eq!(skipped, 0);
        assert!(still_running);
        assert_eq!(ended, 1, "the correct identity can be swept");
    }

    #[test]
    fn member_sweep_skips_a_recycled_pid() {
        check_member_skip(
            |mut record| {
                record.start_ticks += 1;
                record
            },
            geteuid(),
        );
    }

    #[test]
    fn member_sweep_skips_a_different_uid() {
        // Compare the child's real /proc ownership against a different sweeping UID.
        let other = Uid::from_raw(geteuid().as_raw().wrapping_add(1));
        check_member_skip(|record| record, other);
    }

    #[test]
    fn member_file_keeps_the_newest_records_and_counts_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pids.json");
        let table = PidTable::new(path.clone());
        let mut guards = Vec::new();
        let mut members = Vec::new();
        for index in 0..=4096u32 {
            let app_id = index / 128 + 1;
            let leader_pid = 100_000 + app_id;
            if index % 128 == 0 {
                guards.push(table.add(PidRecord {
                    app_id,
                    name: format!("app-{app_id}"),
                    pid: leader_pid,
                    pgid: leader_pid as i32,
                    start_ticks: 1,
                }));
            }
            members.push((
                app_id,
                MemberRecord {
                    leader_pid,
                    leader_start_ticks: 1,
                    pid: 200_000 + index,
                    start_ticks: u64::from(index) + 2,
                },
            ));
        }
        let oldest = members[0].1;
        let newest = members.last().unwrap().1;
        table.sync_members(members.into_iter().rev());
        let file: PidsFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(file.members.len(), 4096);
        assert_eq!(file.members_dropped, Some(1));
        assert!(!file.members.contains(&oldest));
        assert!(file.members.contains(&newest));
    }
}
