use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::common::daemon::{DaemonProc, Signal};
use crate::common::Harness;

const CAP: Duration = Duration::from_secs(15);

pub const SEEDS: [u64; 5] = [13, 41, 89, 173, 257];

pub fn kill9(daemon: &mut DaemonProc) {
    assert!(daemon.try_exit().is_none(), "{}", daemon.stderr());
    daemon.sigkill();
    assert_eq!(daemon.wait_exit().signal(), Some(Signal::SIGKILL as i32));
}

pub fn restart_on(home: &Path) -> DaemonProc {
    let daemon = DaemonProc::spawn(home);
    daemon.wait_for_boot();
    daemon
}

pub struct Marker(String);

impl Marker {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(format!("3100.{:010}{index:06}", std::process::id()))
    }

    pub fn duration(&self) -> &str {
        &self.0
    }

    pub fn processes(&self) -> Vec<(u32, Option<u32>)> {
        Harness::procs_with_cmdline(self.duration())
            .into_iter()
            .map(|pid| (pid, Harness::pgid_of(pid)))
            .collect()
    }

    pub fn assert_pids(&self, pids: &[u32]) {
        let mut expected: Vec<_> = pids.iter().map(|&pid| (pid, Some(pid))).collect();
        expected.sort_unstable();
        assert_eq!(
            self.processes(),
            expected,
            "marker {} (PID, PGID)",
            self.duration()
        );
    }
}

pub fn wait_for<T>(
    description: &str,
    poll: Duration,
    mut condition: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + CAP;
    loop {
        if let Some(value) = condition() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(poll.min(deadline.saturating_duration_since(Instant::now())));
    }
}

pub struct Trigger {
    seed: u64,
}

impl Trigger {
    pub fn new(seed: u64) -> Self {
        Self { seed }
    }

    pub fn delay(&self, max_ms: u64) -> Duration {
        let sample = self
            .seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        Duration::from_millis((sample >> 32) % (max_ms + 1))
    }

    pub fn at<T>(
        &self,
        daemon: &mut DaemonProc,
        description: &str,
        mut condition: impl FnMut(&DaemonProc) -> Option<T>,
    ) -> T {
        let value = wait_for(description, Duration::from_millis(2), || condition(daemon));
        thread::sleep(self.delay(4));
        kill9(daemon);
        value
    }
}

impl Drop for Trigger {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("trigger seed: {}", self.seed);
        }
    }
}
