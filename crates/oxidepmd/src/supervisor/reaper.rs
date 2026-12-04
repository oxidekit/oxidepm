//! Track a job's session and discover descendants through /proc and optional cgroups.

use super::cgroup::{self, CgroupHandle, JobCgroup};
use super::pids::{stat_fields, MemberRecord, PidTable};
use crate::audit::{ActorView, Audit};
use nix::libc;
use nix::sys::signal::Signal;
use nix::unistd::{geteuid, getpgrp, getsid, Uid};
use oxidepm_core::actor::{ActorClass, ActorId};
use oxidepm_core::daemon_config::CgroupMode;
use oxidepm_core::{AppSpec, Error, Result, Selector};
use oxidepm_ipc::protocol::{ReapJob, ReapProcess, ReapVia};
use oxidepm_runtime::spawn::{JobCgroupSupplier, JobObserver, JobWatch, JOB_CGROUP, JOB_OBSERVER};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::warn;

const SCAN_INTERVAL: Duration = Duration::from_millis(50);
// Full /proc reads: quick after a change, then every half second, then every two seconds
// once a live job has produced no new member for a long time.
const QUIET_INTERVAL: Duration = Duration::from_millis(500);
const SLOW_INTERVAL: Duration = Duration::from_secs(2);
const CHANGE_WINDOW: Duration = Duration::from_secs(2);
const SLOW_AFTER: Duration = Duration::from_secs(30);
const MAX_MEMBERS: usize = 128;
const MAX_GRACE: Duration = Duration::from_secs(5);
const KILL_WAIT: Duration = Duration::from_secs(1);

pub(crate) fn reap_method(jobs: &[ReapJob]) -> &'static str {
    if jobs
        .iter()
        .flat_map(|job| &job.processes)
        .any(|p| p.via == ReapVia::Cgroup)
    {
        "pgid/session scan + cgroup"
    } else {
        "pgid/session scan"
    }
}

#[derive(Clone, Copy)]
struct Stat {
    parent: u32,
    group: i32,
    session: i32,
    start: u64,
    zombie: bool,
}

impl Stat {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut fields = stat_fields(bytes)?;
        Some(Self {
            zombie: matches!(fields.next()?, "Z" | "X" | "x"),
            parent: fields.next()?.parse().ok()?,
            group: fields.next()?.parse().ok()?,
            session: fields.next()?.parse().ok()?,
            start: fields.nth(15)?.parse().ok()?, // field 22
        })
    }
}

pub(super) struct Process {
    pid: u32,
    start: u64,
    fd: OwnedFd,
}

impl Process {
    pub(super) fn from_record(pid: u32, start: u64) -> Option<Self> {
        if pid <= 1 || pid == std::process::id() || start == 0 {
            return None;
        }
        let (process, _) = Self::open(pid)?;
        (process.start == start).then_some(process)
    }

    fn open(pid: u32) -> Option<(Self, Stat)> {
        let raw_pid = i32::try_from(pid).ok()?;
        // SAFETY: pidfd_open takes a PID and flags, and returns a new close-on-exec fd.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0u32) };
        if fd < 0 {
            return None;
        }
        // SAFETY: the successful syscall returned ownership of this descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
        let stat = Self::read_stat(pid)?;
        if !Self::fd_matches(&fd, pid) {
            return None;
        }
        Some((
            Self {
                pid,
                start: stat.start,
                fd,
            },
            stat,
        ))
    }

    fn read_stat(pid: u32) -> Option<Stat> {
        let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        Stat::parse(&bytes)
    }

    // fdinfo reports -1 after the pinned process is reaped. Checking it after the numeric
    // /proc read proves that the PID could not have been recycled before that read.
    fn fd_matches(fd: &OwnedFd, pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
            .ok()
            .and_then(|info| {
                info.lines()
                    .find_map(|line| line.strip_prefix("Pid:"))?
                    .trim()
                    .parse()
                    .ok()
            })
            == Some(pid)
    }

    fn stat(&self) -> Option<Stat> {
        let stat = Self::read_stat(self.pid)?;
        (stat.start == self.start && Self::fd_matches(&self.fd, self.pid)).then_some(stat)
    }

    fn live(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll can write to the one initialized pollfd and the timeout is zero.
        // Keep the process under observation if poll is interrupted.
        (unsafe { libc::poll(&mut poll, 1, 0) }) <= 0
    }

    fn owned(&self, uid: Uid) -> Option<()> {
        let status = std::fs::read(format!("/proc/{}/status", self.pid)).ok()?;
        let uids = status
            .split(|&byte| byte == b'\n')
            .find_map(|line| line.strip_prefix(b"Uid:"))?;
        let mut fields = std::str::from_utf8(uids).ok()?.split_whitespace();
        for _ in 0..4 {
            if fields.next()?.parse::<u32>().ok()? != uid.as_raw() {
                return None;
            }
        }
        fields.next().is_none().then_some(())
    }

    fn eligible(&self) -> Option<Stat> {
        self.eligible_for_uid(geteuid())
    }

    fn eligible_for_uid(&self, uid: Uid) -> Option<Stat> {
        self.owned(uid)?;
        let stat = self.stat()?;
        let daemon_session = getsid(None).ok()?.as_raw();
        (self.pid > 1
            && self.pid != std::process::id()
            && !stat.zombie
            && stat.group > 1
            && stat.group != getpgrp().as_raw()
            && stat.session > 1
            && stat.session != daemon_session)
            .then_some(stat)
    }

    fn signal(&self, signal: Signal) -> io::Result<bool> {
        self.signal_for_uid(signal, geteuid())
    }

    pub(super) fn signal_for_uid(&self, signal: Signal, uid: Uid) -> io::Result<bool> {
        if self.eligible_for_uid(uid).is_none() {
            return Ok(false);
        }
        // SAFETY: the owned pidfd still refers to the original task if it exits between
        // the checks and the syscall. Linux will not deliver the signal to a recycled PID.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal as libc::c_int,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if result == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        Err(error)
    }
}

#[derive(Default)]
struct ProcIndex {
    sessions: HashMap<i32, Vec<u32>>,
    children: HashMap<u32, Vec<u32>>,
}

impl ProcIndex {
    fn read() -> Option<Self> {
        use std::io::Read;
        let mut index = Self::default();
        let mut path = String::with_capacity(32);
        let mut bytes = vec![0u8; 4096];
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            path.clear();
            path.push_str("/proc/");
            path.push_str(name);
            path.push_str("/stat");
            let Ok(mut file) = std::fs::File::open(&path) else {
                continue;
            };
            // The kernel fills a stat file in one read; a line longer than the buffer is
            // skipped like any other unparsable entry.
            let Ok(len) = file.read(&mut bytes) else {
                continue;
            };
            let Some(stat) = Stat::parse(&bytes[..len]) else {
                continue;
            };
            index.sessions.entry(stat.session).or_default().push(pid);
            index.children.entry(stat.parent).or_default().push(pid);
        }
        Some(index)
    }
}

/// Direct children of a process, read from the kernel's per-thread child lists. The cost
/// depends on the process's thread count, not on how many processes the machine runs.
fn task_children(pid: u32) -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return found;
    };
    for task in tasks.flatten() {
        let Ok(list) = std::fs::read_to_string(task.path().join("children")) else {
            continue;
        };
        found.extend(
            list.split_whitespace()
                .filter_map(|child| child.parse::<u32>().ok()),
        );
    }
    found
}

/// Whether this kernel exposes child lists. Without them the full read keeps its short
/// interval, because it is then the only way to see a child before its parent exits.
fn child_lists_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let me = std::process::id();
        std::fs::read_to_string(format!("/proc/{me}/task/{me}/children")).is_ok()
    })
}

#[derive(Clone)]
struct App {
    id: u32,
    name: String,
    auto: bool,
    grace: Duration,
    record_members: bool,
}

struct Member {
    process: Arc<Process>,
    via: ReapVia,
}

struct Job {
    app: App,
    leader: Arc<Process>,
    group: i32,
    session: i32,
    members: BTreeMap<u32, Member>,
    cgroup: Option<JobCgroup>,
    finished: bool,
    /// Set once a full read has covered this job.
    scanned: bool,
    /// When the job last gained a member (or was first tracked).
    newest: Instant,
}

impl Job {
    /// Run a full read for this job. Returns whether the member set changed.
    fn observe_all(&mut self, index: &ProcIndex, now: Instant) -> bool {
        let before: Vec<u32> = self.members.keys().copied().collect();
        self.observe(index);
        self.scanned = true;
        if self
            .members
            .keys()
            .any(|pid| before.binary_search(pid).is_err())
        {
            self.newest = now;
        }
        self.members.len() != before.len()
            || !before.iter().all(|pid| self.members.contains_key(pid))
    }

    /// Add direct children of known processes without reading every process on the machine.
    /// Returns whether a member was added.
    fn poll_children(&mut self, now: Instant) -> bool {
        let before = self.members.len();
        self.discover(&task_children);
        let added = self.members.len() > before;
        if added {
            self.newest = now;
        }
        added
    }

    fn observe(&mut self, index: &ProcIndex) {
        self.members.retain(|_, member| member.process.live());
        let still_in_session = |process: &Process| {
            process
                .stat()
                .is_some_and(|stat| stat.session == self.session)
        };
        let anchor = std::iter::once(&self.leader)
            .chain(self.members.values().map(|member| &member.process))
            .find(|p| still_in_session(p))
            .cloned();
        if let Some(anchor) = anchor {
            for &pid in index.sessions.get(&self.session).into_iter().flatten() {
                if self.members.len() == MAX_MEMBERS {
                    break;
                }
                let Some((member, stat)) = self.open_candidate(pid) else {
                    continue;
                };
                // Validate the anchor after reading the candidate. A live session cannot
                // admit an outside process or be reused while the anchor still belongs to it.
                if stat.session == self.session && still_in_session(&anchor) {
                    self.members.insert(
                        pid,
                        Member {
                            process: Arc::new(member),
                            via: ReapVia::Scan,
                        },
                    );
                }
            }
        }

        self.discover(&|pid| index.children.get(&pid).cloned().unwrap_or_default());
        self.discover_cgroup();
    }

    fn discover(&mut self, children_of: &dyn Fn(u32) -> Vec<u32>) {
        let mut parents: VecDeque<_> = std::iter::once(&self.leader)
            .chain(self.members.values().map(|member| &member.process))
            .cloned()
            .collect();
        while let Some(parent) = parents.pop_front() {
            for pid in children_of(parent.pid) {
                if self.members.len() == MAX_MEMBERS {
                    return;
                }
                let Some((member, stat)) = self.open_candidate(pid) else {
                    continue;
                };
                // The index is only a search hint. Re-read the link and verify the parent
                // through its original descriptor after reading the candidate's parent.
                if stat.parent == parent.pid
                    && stat.start >= parent.start
                    && parent.stat().is_some()
                {
                    let member = Arc::new(member);
                    parents.push_back(Arc::clone(&member));
                    self.members.insert(
                        pid,
                        Member {
                            process: member,
                            via: ReapVia::Scan,
                        },
                    );
                }
            }
        }
    }

    fn discover_cgroup(&mut self) {
        let remaining = MAX_MEMBERS - self.members.len();
        let Some(cgroup) = self.cgroup.as_ref().filter(|_| remaining > 0) else {
            return;
        };
        let Ok(pids) = cgroup.pids() else { return };
        let mut seen = HashSet::new();
        let candidates: Vec<_> = pids
            .into_iter()
            .filter(|&pid| seen.insert(pid))
            .filter_map(|pid| self.open_candidate(pid).map(|(process, _)| process))
            .take(remaining)
            .collect();
        if candidates.is_empty() {
            return;
        }
        // A PID from the first read could have been reused before pidfd_open. Read membership
        // again, then verify that each pidfd still pins the process we just saw.
        let Ok(pids) = cgroup.pids() else { return };
        let confirmed: HashSet<_> = pids.into_iter().collect();
        for process in candidates {
            if confirmed.contains(&process.pid) && process.stat().is_some() {
                self.members.insert(
                    process.pid,
                    Member {
                        process: Arc::new(process),
                        via: ReapVia::Cgroup,
                    },
                );
            }
        }
    }

    fn open_candidate(&self, pid: u32) -> Option<(Process, Stat)> {
        if pid <= 1 || pid == self.leader.pid || self.members.contains_key(&pid) {
            return None;
        }
        let (process, _) = Process::open(pid)?;
        let stat = process.eligible()?;
        (stat.start >= self.leader.start).then_some((process, stat))
    }

    fn targets(&self) -> Option<Targets> {
        if !self.finished || self.leader.live() {
            return None;
        }
        let (processes, discovery): (Vec<_>, Vec<_>) = self
            .members
            .values()
            .filter(|member| member.process.eligible().is_some())
            .map(|member| {
                (
                    Arc::clone(&member.process),
                    ReapProcess {
                        pid: member.process.pid,
                        via: member.via,
                    },
                )
            })
            .unzip();
        (!processes.is_empty()).then(|| Targets {
            entry: ReapJob {
                id: self.app.id,
                name: self.app.name.clone(),
                pgid: self.group,
                session: self.session,
                pids: processes.iter().map(|p| p.pid).collect(),
                remaining: Vec::new(),
                processes: discovery,
            },
            processes,
            grace: self.app.grace,
        })
    }
}

struct Targets {
    entry: ReapJob,
    processes: Vec<Arc<Process>>,
    grace: Duration,
}

impl Targets {
    async fn end(mut self) -> ReapJob {
        self.send(Signal::SIGTERM);
        wait_for_exit(self.grace, || self.any_live()).await;
        if self.any_live() {
            self.send(Signal::SIGKILL);
            wait_for_exit(KILL_WAIT, || self.any_live()).await;
        }
        self.entry.remaining = self
            .processes
            .iter()
            .filter(|process| process.live())
            .map(|process| process.pid)
            .collect();
        self.entry
    }

    fn send(&self, signal: Signal) {
        for process in &self.processes {
            if let Err(error) = process.signal(signal) {
                warn!(
                    "Cannot send {signal} to surviving PID {}: {error}",
                    process.pid
                );
            }
        }
    }

    fn any_live(&self) -> bool {
        self.processes.iter().any(|process| process.live())
    }
}

async fn wait_for_exit(grace: Duration, live: impl Fn() -> bool) {
    let until = tokio::time::Instant::now() + grace;
    while live() {
        let now = tokio::time::Instant::now();
        if now >= until {
            break;
        }
        tokio::time::sleep_until(until.min(now + SCAN_INTERVAL)).await;
    }
}

pub(super) struct Reaper {
    jobs: Mutex<BTreeMap<u64, Job>>,
    pids: Arc<PidTable>,
    cgroup: Option<CgroupHandle>,
    retiring: Mutex<Vec<JobCgroup>>,
    next: AtomicU64,
    actions: tokio::sync::Mutex<()>,
    audit: OnceLock<Arc<Audit>>,
    cadence: Mutex<Cadence>,
    wake: Arc<Notify>,
    index_reads: AtomicU64,
}

/// When the last full read ran and when any tracked job last changed.
struct Cadence {
    last_read: Instant,
    last_change: Instant,
}

impl Default for Cadence {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            last_read: now,
            last_change: now - CHANGE_WINDOW,
        }
    }
}

impl Cadence {
    /// How long to wait between full reads. A job that is not yet covered, a finished job that
    /// still has members and a recent change all keep the short interval.
    fn read_interval(&self, jobs: &BTreeMap<u64, Job>, now: Instant, lists: bool) -> Duration {
        let recent = now.saturating_duration_since(self.last_change) < CHANGE_WINDOW;
        let busy = jobs
            .values()
            .any(|job| !job.scanned || (job.finished && !job.members.is_empty()));
        if !lists || recent || busy {
            return SCAN_INTERVAL;
        }
        let quiet = jobs.values().all(|job| {
            !job.finished
                && job.leader.live()
                && now.saturating_duration_since(job.newest) >= SLOW_AFTER
        });
        if quiet {
            SLOW_INTERVAL
        } else {
            QUIET_INTERVAL
        }
    }
}

impl Reaper {
    pub(super) fn new(mode: CgroupMode, pids: Arc<PidTable>) -> Arc<Self> {
        let cgroup = match mode {
            CgroupMode::Off => None,
            CgroupMode::Auto => match cgroup::probe() {
                Ok(handle) => {
                    handle.sweep_empty_jobs();
                    Some(handle)
                }
                Err(error) => {
                    warn!("Reaper cgroup discovery unavailable ({error}); using the pgid/session scan");
                    None
                }
            },
        };
        let reaper = Arc::new(Self {
            jobs: Mutex::default(),
            pids,
            cgroup,
            retiring: Mutex::default(),
            next: AtomicU64::new(u64::from(std::process::id()) << 32),
            actions: tokio::sync::Mutex::default(),
            audit: OnceLock::new(),
            cadence: Mutex::default(),
            wake: Arc::new(Notify::new()),
            index_reads: AtomicU64::new(0),
        });
        tokio::spawn(scan_jobs(Arc::downgrade(&reaper), Arc::clone(&reaper.wake)));
        reaper
    }

    /// How many times the whole process table has been read.
    #[cfg(feature = "test-hooks")]
    pub(super) fn index_reads(&self) -> u64 {
        self.index_reads.load(Ordering::Relaxed)
    }

    #[cfg(feature = "test-hooks")]
    pub(super) fn tracks_member(&self, id: u32, pid: u32) -> bool {
        self.jobs
            .lock()
            .values()
            .any(|job| job.app.id == id && job.members.contains_key(&pid))
    }

    fn read_index(&self) -> Option<ProcIndex> {
        self.index_reads.fetch_add(1, Ordering::Relaxed);
        ProcIndex::read()
    }

    pub(super) fn bind_audit(&self, audit: Arc<Audit>) {
        let _ = self.audit.set(audit);
    }

    pub(super) fn observer(
        self: &Arc<Self>,
        id: u32,
        spec: &AppSpec,
        record_members: bool,
    ) -> JobScope {
        let reaper = Arc::clone(self);
        let app = App {
            id,
            name: spec.name.clone(),
            auto: spec.reap_on_exit,
            grace: Duration::from_millis(spec.kill_timeout_ms).min(MAX_GRACE),
            record_members,
        };
        let pending = self.cgroup.as_ref().map(|_| {
            Arc::new(PendingCgroup {
                reaper: Arc::clone(self),
                group: Mutex::new(None),
            })
        });
        let supply = pending.as_ref().map(|pending| {
            let pending = Arc::clone(pending);
            Arc::new(move || pending.supply()) as JobCgroupSupplier
        });
        JobScope {
            observe: Arc::new(move |pid| reaper.track(app.clone(), pid, pending.as_deref())),
            supply,
        }
    }

    fn track(
        self: &Arc<Self>,
        app: App,
        pid: u32,
        pending: Option<&PendingCgroup>,
    ) -> Option<Box<dyn JobWatch>> {
        let (leader, stat) = Process::open(pid)?;
        let group = i32::try_from(pid).ok()?;
        if pid <= 1 || stat.group != group || stat.session != group {
            return None;
        }
        let (key, cgroup) = pending
            .and_then(|pending| pending.group.lock().take())
            .map_or_else(
                || (self.next.fetch_add(1, Ordering::Relaxed), None),
                |(key, group)| (key, Some(group)),
            );
        self.jobs.lock().insert(
            key,
            Job {
                app,
                leader: Arc::new(leader),
                group: stat.group,
                session: stat.session,
                members: BTreeMap::new(),
                cgroup,
                finished: false,
                scanned: false,
                newest: Instant::now(),
            },
        );
        self.wake.notify_one();
        Some(Box::new(TrackedJob {
            reaper: Arc::clone(self),
            key,
        }))
    }

    fn checkpoint(&self, key: u64) {
        if let Some(index) = self.read_index() {
            let now = Instant::now();
            if let Some(job) = self.jobs.lock().get_mut(&key) {
                if job.observe_all(&index, now) {
                    self.cadence.lock().last_change = now;
                }
            }
        }
    }

    /// Read the whole process table now and update every job.
    pub(super) fn scan(&self) {
        self.retiring.lock().retain(JobCgroup::retry_removal);
        if self.jobs.lock().is_empty() {
            return;
        }
        if let Some(index) = self.read_index() {
            let now = Instant::now();
            let mut changed = false;
            let mut jobs = self.jobs.lock();
            jobs.retain(|_, job| {
                changed |= job.observe_all(&index, now);
                !job.finished
                    || !job.members.is_empty()
                    || job.cgroup.as_ref().is_some_and(JobCgroup::retry_removal)
            });
            let mut cadence = self.cadence.lock();
            cadence.last_read = now;
            if changed {
                cadence.last_change = now;
            }
        }
    }

    /// One wake-up of the tracking loop: look at the children of known processes, and read
    /// the whole process table when the cadence says it is due.
    fn tick(&self) {
        self.tick_at(Instant::now(), child_lists_available());
    }

    fn tick_at(&self, now: Instant, lists: bool) {
        let due = {
            let mut jobs = self.jobs.lock();
            if jobs.is_empty() {
                self.retiring.lock().retain(JobCgroup::retry_removal);
                return;
            }
            if lists {
                let mut added = false;
                for job in jobs.values_mut() {
                    added |= job.poll_children(now);
                }
                if added {
                    self.cadence.lock().last_change = now;
                }
            }
            let cadence = self.cadence.lock();
            now.saturating_duration_since(cadence.last_read)
                >= cadence.read_interval(&jobs, now, lists)
        };
        if due {
            self.scan();
        }
        let jobs = self.jobs.lock();
        self.pids
            .sync_members(
                jobs.values()
                    .filter(|job| job.app.record_members)
                    .flat_map(|job| {
                        job.members.values().map(|member| {
                            (
                                job.app.id,
                                MemberRecord {
                                    leader_pid: job.leader.pid,
                                    leader_start_ticks: job.leader.start,
                                    pid: member.process.pid,
                                    start_ticks: member.process.start,
                                },
                            )
                        })
                    }),
            );
    }

    /// How long the loop sleeps before the next tick, or none while nothing is tracked.
    fn next_tick(&self) -> Option<Duration> {
        if !self.jobs.lock().is_empty() {
            Some(SCAN_INTERVAL)
        } else {
            (!self.retiring.lock().is_empty()).then_some(QUIET_INTERVAL)
        }
    }

    fn retire(&self, group: JobCgroup) {
        if group.retry_removal() {
            self.retiring.lock().push(group);
            self.wake.notify_one();
        }
    }

    pub(super) fn recorded_apps(&self, selector: &Selector) -> Vec<(u32, String)> {
        self.jobs
            .lock()
            .values()
            .filter(|job| job.finished && !job.members.is_empty())
            .filter(|job| match selector {
                Selector::All => true,
                Selector::ById(id) => job.app.id == *id,
                Selector::ByName(name) => job.app.name == *name,
                Selector::ByTag(_) => false,
            })
            .map(|job| (job.app.id, job.app.name.clone()))
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .collect()
    }

    fn collect(&self, selected: impl Fn(u64, u32) -> bool) -> Vec<Targets> {
        self.jobs
            .lock()
            .iter()
            .filter(|&(&key, job)| selected(key, job.app.id))
            .filter_map(|(_, job)| job.targets())
            .collect()
    }

    pub(super) fn list(&self, ids: &[u32]) -> Vec<ReapJob> {
        self.collect(|_, id| ids.contains(&id))
            .into_iter()
            .map(|targets| targets.entry)
            .collect()
    }

    pub(super) async fn run(&self, ids: &[u32], caller: ReapCaller) -> Result<Vec<ReapJob>> {
        if caller.list {
            let entries = self.list(ids);
            self.record(&caller, &entries).await?;
            return Ok(entries);
        }
        let _actions = self.actions.lock().await;
        let targets = self.collect(|_, id| ids.contains(&id));
        self.act(caller, targets).await
    }

    async fn act(&self, caller: ReapCaller, targets: Vec<Targets>) -> Result<Vec<ReapJob>> {
        let entries: Vec<_> = targets.iter().map(|target| target.entry.clone()).collect();
        self.record(&caller, &entries).await?;
        Ok(futures::future::join_all(targets.into_iter().map(Targets::end)).await)
    }

    async fn record(&self, caller: &ReapCaller, entries: &[ReapJob]) -> Result<()> {
        let audit = self
            .audit
            .get()
            .ok_or_else(|| Error::AuditUnavailable("The reaper audit log is unavailable".into()))?;
        audit.reap_targets(caller, entries).await
    }

    async fn automatic(&self, key: u64) {
        let leader = self
            .jobs
            .lock()
            .get(&key)
            .map(|job| Arc::clone(&job.leader));
        let Some(leader) = leader else { return };
        // A cancelled build's child handle can drop before the killed leader leaves /proc.
        wait_for_exit(KILL_WAIT, || leader.live()).await;
        let _actions = self.actions.lock().await;
        let targets = self.collect(|job, _| job == key);
        if targets.is_empty() {
            return;
        }
        let actor = ActorId::system("reaper");
        let caller = ReapCaller {
            actor: ActorView::of(
                &actor,
                Some(std::process::id() as i32),
                Some(geteuid().as_raw()),
            ),
            class: actor.class,
            req: None,
            list: false,
            automatic: true,
        };
        if let Err(error) = self.act(caller, targets).await {
            warn!("Automatic reap did not run: {error}");
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        for group in self
            .jobs
            .get_mut()
            .values()
            .filter_map(|job| job.cgroup.as_ref())
        {
            let _ = group.remove();
        }
        for group in self.retiring.get_mut() {
            let _ = group.remove();
        }
    }
}

pub(super) struct JobScope {
    observe: JobObserver,
    supply: Option<JobCgroupSupplier>,
}

impl JobScope {
    pub(super) fn sync_scope<T>(self, launch: impl FnOnce() -> T) -> T {
        JOB_OBSERVER.sync_scope(self.observe, || match self.supply {
            Some(supply) => JOB_CGROUP.sync_scope(supply, launch),
            None => launch(),
        })
    }

    pub(super) async fn scope<T>(self, prepare: impl Future<Output = T>) -> T {
        JOB_OBSERVER
            .scope(self.observe, async {
                match self.supply {
                    Some(supply) => JOB_CGROUP.scope(supply, prepare).await,
                    None => prepare.await,
                }
            })
            .await
    }
}

/// A spawn hands the cgroup to its observer synchronously. If the spawn or observation fails,
/// the scope still owns the directory and will retire it on exit or before the next spawn.
struct PendingCgroup {
    reaper: Arc<Reaper>,
    group: Mutex<Option<(u64, JobCgroup)>>,
}

impl PendingCgroup {
    fn supply(&self) -> Option<OwnedFd> {
        if let Some((_, previous)) = self.group.lock().take() {
            self.reaper.retire(previous);
        }
        let key = self.reaper.next.fetch_add(1, Ordering::Relaxed);
        let group = self.reaper.cgroup.as_ref()?.create(key).ok()?;
        let fd = group.spawn_fd().ok();
        if fd.is_some() {
            *self.group.lock() = Some((key, group));
        } else {
            self.reaper.retire(group);
        }
        fd
    }
}

impl Drop for PendingCgroup {
    fn drop(&mut self) {
        if let Some((_, group)) = self.group.get_mut().take() {
            self.reaper.retire(group);
        }
    }
}

pub(crate) struct ReapCaller {
    pub actor: ActorView,
    pub class: ActorClass,
    pub req: Option<String>,
    pub list: bool,
    pub automatic: bool,
}

struct TrackedJob {
    reaper: Arc<Reaper>,
    key: u64,
}

impl JobWatch for TrackedJob {
    fn checkpoint(&self) {
        self.reaper.checkpoint(self.key);
    }

    fn finish(&self) -> Option<tokio::task::JoinHandle<()>> {
        let mut jobs = self.reaper.jobs.lock();
        let job = jobs.get_mut(&self.key).filter(|job| !job.finished)?;
        job.finished = true;
        if !job.app.auto || job.members.is_empty() {
            return None;
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let reaper = Arc::clone(&self.reaper);
        let key = self.key;
        Some(runtime.spawn(async move { reaper.automatic(key).await }))
    }
}

impl Drop for TrackedJob {
    fn drop(&mut self) {
        self.finish();
    }
}

async fn scan_jobs(reaper: Weak<Reaper>, wake: Arc<Notify>) {
    while let Some(delay) = reaper.upgrade().map(|reaper| reaper.next_tick()) {
        tokio::select! {
            () = tokio::time::sleep(delay.unwrap_or(SLOW_INTERVAL)) => {}
            () = wake.notified() => {}
        }
        let Some(reaper) = reaper.upgrade() else {
            break;
        };
        if let Err(error) = tokio::task::spawn_blocking(move || reaper.tick()).await {
            warn!("Job scan failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_different_start_time_refuses_a_signal() {
        // A plain same-uid child in a separate session would otherwise be eligible.
        let mut command = std::process::Command::new("sleep");
        command.arg("30");
        // SAFETY: this only calls the async-signal-safe setsid syscall.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                nix::unistd::setsid()?;
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let (mut target, _) = Process::open(child.id()).unwrap();
        assert!(target.eligible().is_some());
        target.start = target.start.wrapping_add(1);
        let sent = target.signal(Signal::SIGTERM).unwrap();
        let exited = child.try_wait().unwrap().is_some();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!sent);
        assert!(!exited);
    }

    fn idle_job(child: &std::process::Child, scanned: bool, newest: Instant) -> Job {
        let (leader, stat) = Process::open(child.id()).unwrap();
        Job {
            app: App {
                id: 1,
                name: "idle".into(),
                auto: false,
                grace: Duration::from_millis(100),
                record_members: false,
            },
            leader: Arc::new(leader),
            group: stat.group,
            session: stat.session,
            members: BTreeMap::new(),
            cgroup: None,
            finished: false,
            scanned,
            newest,
        }
    }

    #[test]
    fn the_full_read_interval_follows_how_long_a_job_has_been_quiet() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let cadence = Cadence::default();
        let now = Instant::now() + Duration::from_millis(10);
        let jobs = |scanned: bool, newest: Instant| {
            BTreeMap::from([(1, idle_job(&child, scanned, newest))])
        };
        let interval = |cadence: &Cadence, jobs: &BTreeMap<u64, Job>, lists: bool| {
            cadence.read_interval(jobs, now, lists)
        };
        assert_eq!(interval(&cadence, &jobs(false, now), true), SCAN_INTERVAL);
        assert_eq!(interval(&cadence, &jobs(true, now), true), QUIET_INTERVAL);
        let old = now - SLOW_AFTER;
        assert_eq!(interval(&cadence, &jobs(true, old), true), SLOW_INTERVAL);
        assert_eq!(interval(&cadence, &jobs(true, old), false), SCAN_INTERVAL);
        let changed = Cadence {
            last_change: now,
            ..Cadence::default()
        };
        assert_eq!(interval(&changed, &jobs(true, old), true), SCAN_INTERVAL);
        let mut finished = jobs(true, old);
        child.kill().unwrap();
        child.wait().unwrap();
        finished.get_mut(&1).unwrap().finished = true;
        assert_ne!(interval(&cadence, &finished, true), SLOW_INTERVAL);
    }

    #[tokio::test]
    async fn a_quiet_job_discovers_a_new_member_without_child_lists() {
        use oxidepm_runtime::spawn::job_command;
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, Stdio};

        struct FixtureJob(Child);

        impl Drop for FixtureJob {
            fn drop(&mut self) {
                // Closing stdin lets both shells exit, including after a failed assertion.
                let _ = self.0.wait();
            }
        }

        let mut fixture = FixtureJob(
            job_command("/bin/sh")
                .into_std()
                .args([
                    "-eu",
                    "-c",
                    r#"
printf 'ready\n'
IFS= read -r unused
/bin/sh -c 'printf "%s\n" "$$"; IFS= read -r unused || :'
:
"#,
                ])
                .stdin(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let leader_pid = fixture.0.id();
        let mut stdout = BufReader::new(fixture.0.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");

        // This test drives the ticks synchronously on the current-thread runtime.
        let home = tempfile::tempdir().unwrap();
        let reaper = Reaper::new(
            CgroupMode::Off,
            PidTable::new(home.path().join("pids.json")),
        );
        let app = App {
            id: 1,
            name: "quiet".into(),
            auto: false,
            grace: Duration::ZERO,
            record_members: false,
        };
        let _watch = reaper.track(app, leader_pid, None).unwrap();
        reaper.scan();
        let index_reads = || reaper.index_reads.load(Ordering::Relaxed);
        assert_eq!(index_reads(), 1);
        let last_read = reaper.cadence.lock().last_read;
        let quiet_since = last_read - SLOW_AFTER;
        reaper.cadence.lock().last_change = quiet_since;
        {
            let mut jobs = reaper.jobs.lock();
            let job = jobs.values_mut().next().unwrap();
            assert!(job.scanned);
            assert!(job.members.is_empty());
            job.newest = quiet_since;
        }

        fixture
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"start\n")
            .unwrap();
        line.clear();
        stdout.read_line(&mut line).unwrap();
        let member_pid = line.trim().parse().unwrap();
        let member_stat = Process::read_stat(member_pid).unwrap();
        assert_eq!(member_stat.parent, leader_pid);
        assert_eq!(member_stat.session, i32::try_from(leader_pid).unwrap());
        eprintln!(
            "fixture leader {leader_pid}, child {member_pid}, parent {}, session {}",
            member_stat.parent, member_stat.session
        );

        let due = last_read + SCAN_INTERVAL;
        reaper.tick_at(due - Duration::from_millis(1), false);
        assert_eq!(index_reads(), 1);
        assert!(reaper
            .jobs
            .lock()
            .values()
            .next()
            .unwrap()
            .members
            .is_empty());

        reaper.tick_at(due, false);
        assert_eq!(index_reads(), 2);
        {
            let jobs = reaper.jobs.lock();
            let member = &jobs.values().next().unwrap().members[&member_pid];
            assert_eq!(member.process.start, member_stat.start);
            assert_eq!(member.via, ReapVia::Scan);
        }
        assert!(fixture.0.wait().unwrap().success());
    }
}
