//! Track a job's session and the descendants we can still tie to it through /proc.

use super::pids::stat_fields;
use crate::audit::{ActorView, Audit};
use nix::libc;
use nix::sys::signal::Signal;
use nix::unistd::{geteuid, getpgrp, getsid};
use oxidepm_core::actor::{ActorClass, ActorId};
use oxidepm_core::{AppSpec, Error, Result, Selector};
use oxidepm_ipc::protocol::ReapJob;
use oxidepm_runtime::spawn::JobWatch;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tracing::warn;

pub(crate) const METHOD: &str = "pgid/session scan";
const SCAN_INTERVAL: Duration = Duration::from_millis(50);
const MAX_MEMBERS: usize = 128;
const MAX_GRACE: Duration = Duration::from_secs(5);
const KILL_WAIT: Duration = Duration::from_secs(1);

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

struct Process {
    pid: u32,
    start: u64,
    dir: File,
}

impl Process {
    fn open(pid: u32) -> Option<(Self, Stat)> {
        let dir = File::open(format!("/proc/{pid}")).ok()?;
        let stat = Self::read_stat(&dir)?;
        Some((
            Self {
                pid,
                start: stat.start,
                dir,
            },
            stat,
        ))
    }

    fn read_stat(dir: &File) -> Option<Stat> {
        let bytes = std::fs::read(format!("/proc/self/fd/{}/stat", dir.as_raw_fd())).ok()?;
        Stat::parse(&bytes)
    }

    fn stat(&self) -> Option<Stat> {
        Self::read_stat(&self.dir).filter(|stat| stat.start == self.start)
    }

    fn live(&self) -> bool {
        self.stat().is_some_and(|stat| !stat.zombie)
    }

    fn owned(&self) -> Option<()> {
        let uid = geteuid().as_raw();
        let status =
            std::fs::read(format!("/proc/self/fd/{}/status", self.dir.as_raw_fd())).ok()?;
        let uids = status
            .split(|&byte| byte == b'\n')
            .find_map(|line| line.strip_prefix(b"Uid:"))?;
        let mut fields = std::str::from_utf8(uids).ok()?.split_whitespace();
        for _ in 0..4 {
            if fields.next()?.parse::<u32>().ok()? != uid {
                return None;
            }
        }
        fields.next().is_none().then_some(())
    }

    fn eligible(&self) -> Option<Stat> {
        self.owned()?;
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
        if self.eligible().is_none() {
            return Ok(false);
        }
        // SAFETY: Linux accepts the open /proc/PID directory as a process descriptor. It
        // refers to the original task even if it exits between this check and the syscall.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.dir.as_raw_fd(),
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
        let mut index = Self::default();
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(bytes) = std::fs::read(entry.path().join("stat")) else {
                continue;
            };
            let Some(stat) = Stat::parse(&bytes) else {
                continue;
            };
            index.sessions.entry(stat.session).or_default().push(pid);
            index.children.entry(stat.parent).or_default().push(pid);
        }
        Some(index)
    }
}

#[derive(Clone)]
struct App {
    id: u32,
    name: String,
    auto: bool,
    grace: Duration,
}

struct Job {
    app: App,
    leader: Arc<Process>,
    group: i32,
    session: i32,
    members: BTreeMap<u32, Arc<Process>>,
    finished: bool,
}

impl Job {
    fn observe(&mut self, index: &ProcIndex) {
        self.members.retain(|_, member| member.live());
        let still_in_session = |process: &Process| {
            process
                .stat()
                .is_some_and(|stat| stat.session == self.session)
        };
        let anchor = std::iter::once(&self.leader)
            .chain(self.members.values())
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
                    self.members.insert(pid, Arc::new(member));
                }
            }
        }

        let mut parents: VecDeque<_> = std::iter::once(&self.leader)
            .chain(self.members.values())
            .cloned()
            .collect();
        while let Some(parent) = parents.pop_front() {
            for &pid in index.children.get(&parent.pid).into_iter().flatten() {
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
                    self.members.insert(pid, member);
                }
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
        let processes: Vec<_> = self
            .members
            .values()
            .filter(|process| process.eligible().is_some())
            .cloned()
            .collect();
        (!processes.is_empty()).then(|| Targets {
            entry: ReapJob {
                id: self.app.id,
                name: self.app.name.clone(),
                pgid: self.group,
                session: self.session,
                pids: processes.iter().map(|p| p.pid).collect(),
                remaining: Vec::new(),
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
        self.wait(self.grace).await;
        if self.processes.iter().any(|process| process.live()) {
            self.send(Signal::SIGKILL);
            self.wait(KILL_WAIT).await;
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
                    "Cannot send {signal} to leftover PID {}: {error}",
                    process.pid
                );
            }
        }
    }

    async fn wait(&self, grace: Duration) {
        let until = tokio::time::Instant::now() + grace;
        while self.processes.iter().any(|process| process.live()) {
            let now = tokio::time::Instant::now();
            if now >= until {
                break;
            }
            tokio::time::sleep_until(until.min(now + SCAN_INTERVAL)).await;
        }
    }
}

#[derive(Default)]
pub(super) struct Reaper {
    jobs: Mutex<BTreeMap<u64, Job>>,
    next: AtomicU64,
    actions: tokio::sync::Mutex<()>,
    audit: OnceLock<Arc<Audit>>,
}

impl Reaper {
    pub(super) fn new() -> Arc<Self> {
        let reaper = Arc::new(Self::default());
        tokio::spawn(scan_jobs(Arc::downgrade(&reaper)));
        reaper
    }

    pub(super) fn bind_audit(&self, audit: Arc<Audit>) {
        let _ = self.audit.set(audit);
    }

    pub(super) fn observer(
        self: &Arc<Self>,
        id: u32,
        spec: &AppSpec,
    ) -> impl Fn(u32) -> Option<Box<dyn JobWatch>> + Send + Sync + 'static {
        let reaper = Arc::clone(self);
        let app = App {
            id,
            name: spec.name.clone(),
            auto: spec.reap_on_exit,
            grace: Duration::from_millis(spec.kill_timeout_ms).min(MAX_GRACE),
        };
        move |pid| reaper.track(app.clone(), pid)
    }

    fn track(self: &Arc<Self>, app: App, pid: u32) -> Option<Box<dyn JobWatch>> {
        let (leader, stat) = Process::open(pid)?;
        let group = i32::try_from(pid).ok()?;
        if pid <= 1 || stat.group != group || stat.session != group {
            return None;
        }
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        self.jobs.lock().insert(
            key,
            Job {
                app,
                leader: Arc::new(leader),
                group: stat.group,
                session: stat.session,
                members: BTreeMap::new(),
                finished: false,
            },
        );
        Some(Box::new(TrackedJob {
            reaper: Arc::clone(self),
            key,
        }))
    }

    fn checkpoint(&self, key: u64) {
        if let Some(index) = ProcIndex::read() {
            if let Some(job) = self.jobs.lock().get_mut(&key) {
                job.observe(&index);
            }
        }
    }

    pub(super) fn scan(&self) {
        if self.jobs.lock().is_empty() {
            return;
        }
        if let Some(index) = ProcIndex::read() {
            let mut jobs = self.jobs.lock();
            jobs.retain(|_, job| {
                job.observe(&index);
                !job.finished || !job.members.is_empty()
            });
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
        audit.reap_targets(caller, entries, METHOD).await
    }

    async fn automatic(&self, key: u64) {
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

async fn scan_jobs(reaper: Weak<Reaper>) {
    loop {
        tokio::time::sleep(SCAN_INTERVAL).await;
        let Some(reaper) = reaper.upgrade() else {
            break;
        };
        if reaper.jobs.lock().is_empty() {
            continue;
        }
        if let Err(error) = tokio::task::spawn_blocking(move || reaper.scan()).await {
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
}
