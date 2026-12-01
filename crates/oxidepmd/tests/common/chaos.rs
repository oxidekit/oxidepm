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
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;

/// Watch for creations before sending the request, so a quick rename cannot hide the event.
pub struct DirectoryCreates(File);

impl DirectoryCreates {
    pub fn watch(dir: &Path) -> Self {
        let path = CString::new(dir.as_os_str().as_bytes()).expect("directory path");
        // SAFETY: inotify_init1 takes flags and returns a newly owned descriptor on success.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        assert!(fd >= 0, "inotify_init1: {}", io::Error::last_os_error());
        // SAFETY: fd is valid and ownership transfers to this File.
        let file = unsafe { File::from_raw_fd(fd) };
        // SAFETY: the live descriptor and NUL-terminated path remain valid for the call.
        let watch = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_CREATE) };
        assert!(
            watch >= 0,
            "inotify_add_watch: {}",
            io::Error::last_os_error()
        );
        Self(file)
    }

    pub fn wait_for(&mut self, prefix: &str) -> String {
        let deadline = Instant::now() + CAP;
        let mut buffer = [0_u8; 4096];
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as i32;
            assert!(ms > 0, "timed out waiting for creation of {prefix}*");
            // SAFETY: poll points to an initialized pollfd and the array length is one.
            let ready = unsafe { libc::poll(&mut poll, 1, ms) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                assert_eq!(error.kind(), io::ErrorKind::Interrupted, "poll: {error}");
                continue;
            }
            if ready == 0 {
                continue;
            }
            let read = match self.0.read(&mut buffer) {
                Ok(read) => read,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(error) => panic!("read inotify events: {error}"),
            };
            let mut events = &buffer[..read];
            let header = std::mem::size_of::<libc::inotify_event>();
            while !events.is_empty() {
                assert!(events.len() >= header, "incomplete inotify header");
                // SAFETY: the full C header is readable. The byte buffer need not be aligned.
                let event = unsafe {
                    std::ptr::read_unaligned(events.as_ptr().cast::<libc::inotify_event>())
                };
                let (name, rest) = events[header..].split_at(event.len as usize);
                if event.mask & libc::IN_CREATE != 0 {
                    let name = CStr::from_bytes_until_nul(name).expect("inotify file name");
                    if name.to_bytes().starts_with(prefix.as_bytes()) {
                        return name.to_string_lossy().into_owned();
                    }
                }
                events = rest;
            }
        }
    }
}
