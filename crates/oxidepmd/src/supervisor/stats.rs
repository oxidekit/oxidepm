//! Live app measurements and counters of the tasks the supervisor owns.
//!
//! Task counters are compiled only with `test-stats`. A [`Counted`] guard is otherwise a zero-sized
//! type and costs nothing, so production builds carry no counters.

use oxidepm_core::{AppStats, OutputStats, ProcessTreeStats};
use oxidepm_ipc::protocol::{AppStatusSnapshot, StatusExit, StatusHealth};
use oxidepm_logs::LogCapture;

/// The kinds of task that are counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Actor,
    Health,
    Cron,
    Capture,
    Pipeline,
}

/// What `Supervisor::stats` reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SupervisorStats {
    pub actors: usize,
    pub health_tasks: usize,
    pub cron_tasks: usize,
    pub pipelines: usize,
    pub capture_tasks: usize,
}

#[cfg(feature = "test-stats")]
mod imp {
    use super::{Kind, SupervisorStats};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    pub struct Stats {
        actors: AtomicUsize,
        health: AtomicUsize,
        cron: AtomicUsize,
        capture: AtomicUsize,
        pipeline: AtomicUsize,
    }

    impl Stats {
        fn counter(&self, kind: Kind) -> &AtomicUsize {
            match kind {
                Kind::Actor => &self.actors,
                Kind::Health => &self.health,
                Kind::Cron => &self.cron,
                Kind::Capture => &self.capture,
                Kind::Pipeline => &self.pipeline,
            }
        }

        pub fn snapshot(&self) -> SupervisorStats {
            let get = |c: &AtomicUsize| c.load(Ordering::SeqCst);
            SupervisorStats {
                actors: get(&self.actors),
                health_tasks: get(&self.health),
                cron_tasks: get(&self.cron),
                pipelines: get(&self.pipeline),
                capture_tasks: get(&self.capture),
            }
        }
    }

    /// Counts one task of `kind` for as long as it lives.
    pub struct Counted {
        stats: Arc<Stats>,
        kind: Kind,
    }

    impl Counted {
        pub fn new(stats: &Arc<Stats>, kind: Kind) -> Self {
            stats.counter(kind).fetch_add(1, Ordering::SeqCst);
            Self {
                stats: Arc::clone(stats),
                kind,
            }
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.stats.counter(self.kind).fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[cfg(not(feature = "test-stats"))]
mod imp {
    use super::Kind;
    use std::sync::Arc;

    #[derive(Default)]
    pub struct Stats;

    impl Stats {}

    pub struct Counted;

    impl Counted {
        pub fn new(_stats: &Arc<Stats>, _kind: Kind) -> Self {
            Counted
        }
    }
}

pub use imp::{Counted, Stats};

/// A single sample, including the leader figures used by the existing memory limit.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Reading {
    pub cpu_percent: f32,
    pub mem_bytes: u64,
    pub tree: ProcessTreeStats,
    pub open_fds: Option<u64>,
}

impl super::Supervisor {
    /// Live measurements for a registered application.
    pub fn app_stats(&self, id: super::AppId) -> Option<AppStats> {
        let handle = self.registry.get(id)?;
        let live = handle.live();
        let output = if live.proc().is_some() {
            self.output_stats(&handle.snapshot().spec.name)
        } else {
            Default::default()
        };
        let metrics = live.metrics();
        Some(AppStats {
            tree: metrics.tree,
            open_fds: metrics.open_fds,
            output,
        })
    }

    /// Operational fields from the published snapshots and live measurements, in app ID order.
    pub fn status_snapshot(&self) -> Vec<AppStatusSnapshot> {
        self.registry
            .list()
            .into_iter()
            .map(|handle| {
                let snap = handle.snapshot();
                let state = &snap.state;
                let live = handle.live();
                let (mut tree, mut open_fds, mut seconds_since_output) =
                    (ProcessTreeStats::default(), None, None);
                let mut health = StatusHealth {
                    healthy: state.healthy,
                    last_check_at: state.last_health_check,
                    failures: state.health_check_failures,
                };
                if let Some(proc) = live
                    .proc()
                    .filter(|proc| state.pid == Some(proc.pid) && snap.generation == proc.gen)
                {
                    let metrics = live.metrics();
                    let output = self.output_stats(&snap.spec.name);
                    let last_check_at = live.last_health();
                    let failures = live.health_failures();
                    // A restart can replace the measurements while the snapshot is being read.
                    if live.proc() == Some(proc) {
                        tree = metrics.tree;
                        open_fds = metrics.open_fds;
                        seconds_since_output = output.seconds_since_output;
                        health.last_check_at = last_check_at;
                        health.failures = failures;
                    }
                }

                let (code, signal) = (state.last_exit_code, state.last_exit_signal);
                let hold = self.effective_hold(&handle, super::Cause::User);
                AppStatusSnapshot {
                    id: handle.id,
                    name: snap.spec.name.clone(),
                    state: state.status,
                    desired: snap.desired,
                    pid: state.pid,
                    tree,
                    open_fds,
                    seconds_since_output,
                    restarts: state.restarts,
                    hold_reason: hold.as_ref().map(|hold| hold.value.reason.clone()),
                    hold_until: hold.as_ref().and_then(|hold| hold.value.expires),
                    wait_reason: snap.wait_reason.clone(),
                    health,
                    last_exit: (code.is_some() || signal.is_some())
                        .then_some(StatusExit { code, signal }),
                }
            })
            .collect()
    }

    fn output_stats(&self, app_name: &str) -> OutputStats {
        LogCapture::output_stats(&self.paths.log_path(app_name, "out"))
    }
}
