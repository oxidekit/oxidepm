//! Optional cgroup v2 membership for job discovery.

use nix::errno::Errno;
use nix::libc;
use nix::sys::statfs::{statfs, CGROUP2_SUPER_MAGIC};
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::{fork, ForkResult};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const MOUNT: &str = "/sys/fs/cgroup";
const PROCS: &str = "cgroup.procs";
const MAX_PIDS: usize = 4096;
const MAX_PROCS_BYTES: u64 = MAX_PIDS as u64 * 11;

pub(super) struct CgroupHandle {
    jobs_dir: PathBuf,
}

pub(super) fn probe() -> io::Result<CgroupHandle> {
    #[cfg(any(test, feature = "test-hooks"))]
    if std::env::var_os("OXIDEPM_TEST_REAPER_CGROUP_UNAVAILABLE").is_some() {
        return Err(io::Error::other("delegation disabled for this test"));
    }

    if statfs(MOUNT)?.filesystem_type() != CGROUP2_SUPER_MAGIC {
        return Err(io::Error::other("/sys/fs/cgroup is not a cgroup v2 mount"));
    }
    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let path = unified_path(&membership)
        .ok_or_else(|| io::Error::other("no usable cgroup v2 path in /proc/self/cgroup"))?;
    let jobs_dir = Path::new(MOUNT).join(path).join("oxidepm-jobs");
    let created = match fs::create_dir(&jobs_dir) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error),
    };
    let probe_dir = jobs_dir.join(format!(".probe-{}", std::process::id()));
    let result = JobCgroup::open(probe_dir).and_then(|group| {
        let joined = group.pids().and_then(|_| probe_migration(&group.procs_fd));
        joined.and(group.remove())
    });
    if result.is_err() && created {
        let _ = fs::remove_dir(&jobs_dir);
    }
    result.map(|()| CgroupHandle { jobs_dir })
}

#[cfg(feature = "test-hooks")]
pub fn probe_for_tests() -> io::Result<PathBuf> {
    probe().map(|handle| handle.jobs_dir)
}

// Directory access alone does not establish delegation. The kernel also checks migration
// permissions at the common ancestor. Try the same write a job will make, in a short-lived
// child so the daemon stays in its original cgroup.
fn probe_migration(procs: &File) -> io::Result<()> {
    let fd = procs.as_raw_fd();
    // SAFETY: the child uses only async-signal-safe libc calls and exits without running Rust
    // destructors. The parent waits for this specific child.
    match unsafe { fork()? } {
        ForkResult::Child => unsafe {
            let written = libc::write(fd, b"0".as_ptr().cast(), 1);
            libc::_exit(if written == 1 { 0 } else { 1 });
        },
        ForkResult::Parent { child } => loop {
            match waitpid(child, None) {
                Ok(WaitStatus::Exited(_, 0)) => return Ok(()),
                Ok(_) => return Err(io::Error::other("could not move a child into its cgroup")),
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
            }
        },
    }
}

impl CgroupHandle {
    pub(super) fn create(&self, key: u64) -> io::Result<JobCgroup> {
        JobCgroup::open(self.jobs_dir.join(format!("j{key}")))
    }

    pub(super) fn sweep_empty_jobs(&self) {
        if let Ok(entries) = fs::read_dir(&self.jobs_dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_str().is_some_and(|name| {
                    name.strip_prefix('j')
                        .is_some_and(|key| key.parse::<u64>().is_ok())
                }) {
                    // The kernel refuses rmdir while a cgroup contains processes or children.
                    let _ = fs::remove_dir(entry.path());
                }
            }
        }
    }
}

pub(super) struct JobCgroup {
    dir: PathBuf,
    procs_fd: File,
}

impl JobCgroup {
    fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir(&dir)?;
        // File descriptors opened by std are close-on-exec on Linux.
        match File::options().write(true).open(dir.join(PROCS)) {
            Ok(procs_fd) => Ok(Self { dir, procs_fd }),
            Err(error) => {
                let _ = fs::remove_dir(dir);
                Err(error)
            }
        }
    }

    pub(super) fn spawn_fd(&self) -> io::Result<OwnedFd> {
        self.procs_fd.try_clone().map(Into::into)
    }

    pub(super) fn pids(&self) -> io::Result<Vec<u32>> {
        // Reopen the original file for a fresh read, even if its path has since been reused.
        let file = File::open(format!("/proc/self/fd/{}", self.procs_fd.as_raw_fd()))?;
        let mut bytes = Vec::new();
        file.take(MAX_PROCS_BYTES).read_to_end(&mut bytes)?;
        Ok(parse_pids(&bytes))
    }

    pub(super) fn remove(&self) -> io::Result<()> {
        let original = self.procs_fd.metadata()?;
        let current = fs::metadata(self.dir.join(PROCS))?;
        if current.dev() == original.dev() && current.ino() == original.ino() {
            fs::remove_dir(&self.dir)?;
        }
        Ok(())
    }

    /// True if the kernel reports the cgroup still contains processes or child cgroups.
    pub(super) fn retry_removal(&self) -> bool {
        self.remove()
            .is_err_and(|error| matches!(error.raw_os_error(), Some(libc::EBUSY | libc::ENOTEMPTY)))
    }
}

fn unified_path(text: &str) -> Option<&Path> {
    let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    if path.ends_with(" (deleted)") {
        return None;
    }
    let path = Path::new(path).strip_prefix("/").ok()?;
    path.components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(path)
}

fn parse_pids(bytes: &[u8]) -> Vec<u32> {
    bytes
        .split_inclusive(|&byte| byte == b'\n')
        .take(MAX_PIDS)
        // A partial line at the read limit may be the prefix of a different PID.
        .filter_map(|line| {
            std::str::from_utf8(line.strip_suffix(b"\n")?)
                .ok()?
                .parse()
                .ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_unified_and_hybrid_cgroup_membership() {
        let path = "user.slice/user-1001.slice/example.scope";
        assert_eq!(
            unified_path(&format!("0::/{path}\n")),
            Some(Path::new(path))
        );
        assert_eq!(
            unified_path(&format!("7:cpu:/other\n0::/{path}\n1:name=systemd:/\n")),
            Some(Path::new(path))
        );
        assert_eq!(unified_path("0::/\n"), Some(Path::new("")));
    }

    #[test]
    fn ignores_missing_deleted_and_unreachable_cgroup_paths() {
        for text in [
            "",
            "4:cpu:/legacy\n",
            "0::/gone (deleted)\n",
            "0::/../outside\n",
            "0::relative\n",
        ] {
            assert_eq!(unified_path(text), None, "{text:?}");
        }
    }

    #[test]
    fn cgroup_procs_ignores_invalid_and_partial_lines() {
        assert_eq!(parse_pids(b"17\nbad\n\xff\n92\n123"), [17, 92]);
        assert!(parse_pids(b"").is_empty());
    }

    #[test]
    fn cgroup_procs_caps_the_number_of_lines_read() {
        let lines = b"42\n".repeat(MAX_PIDS + 1);
        assert_eq!(parse_pids(&lines).len(), MAX_PIDS);
    }
}
