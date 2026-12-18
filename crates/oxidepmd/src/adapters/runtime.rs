//! Runtime adapters: how the core gets the launch of an app from an adapter and still owns the
//! child.
//!
//! An adapter that provides a runtime returns data: the steps to run (`runtime.prepare`) and the
//! plan (`runtime.plan`). It does not execute anything and does not hold the child, the pipes or
//! the process group. The core checks every word of it (`oxidepm_runtime::step`), runs the steps
//! itself in their own process group, and spawns the plan through `spawn_group` like any other
//! app. The ready-wait and `runtime.prepare` happen before a launch slot is taken
//! ([`AdapterRunner::consult`]), so a hung adapter holds up the apps of its runtime and no
//! other; the circuit breaker of the entry makes every later call fail at once.

use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use nix::fcntl::{fcntl, FcntlArg, SealFlag};
use nix::sys::memfd::{memfd_create, MemFdCreateFlag};
use oxidepm_adapter_proto::messages::{
    method, Phase, PlanParams, PlanResult, PrepareParams, PrepareResult as PrepareReply, SpecView,
    StepDone,
};
use oxidepm_adapter_proto::{from_params, to_params};
use oxidepm_core::{runtime_hints, scrub_text, AppSpec, Error, Result, Runtime};
use oxidepm_runtime::resolve::{absolute_search_path, anchor_runtime_path};
use oxidepm_runtime::step::{
    canonical_app_dir, open_runtime_cwd, run_step, validate_runtime_plan, validate_steps, BuildLog,
    CheckedPlan, CheckedStep, STEP_TAIL_BYTES,
};
use oxidepm_runtime::{
    build_env, get_runner, GroupChild, LaunchPlan, Origin, PrepareResult, Runner, RuntimeSource,
};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::entry::AdapterEntry;
use super::host::AdapterHost;
use crate::audit::AdapterLine;

/// How long one `runtime.prepare` or `runtime.plan` call may take.
pub const RUNTIME_CALL: Duration = Duration::from_secs(10);

/// The call deadline; a test build can shorten it with `OXIDEPM_TEST_RUNTIME_CALL_MS`.
#[cfg(feature = "test-hooks")]
fn call_deadline() -> Duration {
    std::env::var("OXIDEPM_TEST_RUNTIME_CALL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(RUNTIME_CALL, Duration::from_millis)
}

#[cfg(not(feature = "test-hooks"))]
fn call_deadline() -> Duration {
    RUNTIME_CALL
}

/// Who provides a runtime.
pub enum Provider {
    /// An enabled adapter lists it.
    Enabled(Arc<AdapterEntry>),
    /// An adapter that is installed but not enabled lists it.
    NotEnabled(String),
    None,
}

impl AdapterHost {
    /// The adapter that provides `runtime`: the enabled one if there is one (enabling refuses a
    /// second provider), else an installed one that is not enabled.
    pub fn runtime_provider(&self, runtime: &str) -> Provider {
        let entries = self.entries.read();
        let mut disabled = None;
        for entry in entries.values() {
            if !entry.runtimes().iter().any(|r| r == runtime) {
                continue;
            }
            if entry.is_enabled() {
                return Provider::Enabled(Arc::clone(entry));
            }
            disabled.get_or_insert_with(|| entry.name().to_string());
        }
        match disabled {
            Some(name) => Provider::NotEnabled(name),
            None => Provider::None,
        }
    }

    /// The runtimes the enabled adapters provide.
    pub fn enabled_runtimes(&self) -> Vec<String> {
        self.entries
            .read()
            .values()
            .filter(|e| e.is_enabled())
            .flat_map(|e| e.runtimes().iter().cloned())
            .collect()
    }

    fn audit(&self) -> Option<Arc<crate::audit::Audit>> {
        self.ctx.get().and_then(|c| c.audit.clone())
    }
}

/// The runtime source of the daemon: `cmd`, and the adapters the host has enabled. The supervisor is made before the host is loaded, so the host is bound later.
pub struct DaemonRuntimes {
    host: OnceLock<Arc<AdapterHost>>,
    /// `daemon.toml reuse_plan`: whether a stored plan may be used.
    reuse_plan: bool,
}

impl DaemonRuntimes {
    pub fn new(reuse_plan: bool) -> Arc<Self> {
        Arc::new(Self {
            host: OnceLock::new(),
            reuse_plan,
        })
    }

    /// From now on the adapters of `host` serve runtimes.
    pub fn bind(&self, host: Arc<AdapterHost>) {
        let _ = self.host.set(host);
    }

    fn provider(&self, runtime: &Runtime) -> Provider {
        match self.host.get() {
            Some(host) if !runtime.is_cmd() => host.runtime_provider(runtime.as_str()),
            _ => Provider::None,
        }
    }

    fn builtin_serves(runtime: &Runtime) -> bool {
        runtime.is_cmd() || get_runner(runtime).is_some()
    }

    /// Why nothing can serve `runtime`: the adapter that would, from the hints (names only), and
    /// what to run; or, for a name nobody knows, the runtimes that are available.
    fn missing(&self, runtime: &Runtime) -> Error {
        if let Provider::NotEnabled(adapter) = self.provider(runtime) {
            return Error::AdapterMissing(format!(
                "runtime '{runtime}' is provided by the adapter '{adapter}', which is installed but not enabled. Run: oxidepm adapter enable {adapter}"
            ));
        }
        if let Some(adapter) = runtime_hints::adapter_for_runtime(runtime.as_str()) {
            let installed = self.host.get().is_some_and(|h| h.entry(adapter).is_some());
            let run = if installed {
                format!("oxidepm adapter enable {adapter}")
            } else {
                format!("oxidepm adapter import {adapter} --enable")
            };
            return Error::AdapterMissing(format!(
                "runtime '{runtime}' is provided by the adapter '{adapter}', which is not enabled. Run: {run}"
            ));
        }
        let mut available: Vec<String> = vec!["cmd".to_string()];
        if let Some(host) = self.host.get() {
            available.extend(host.enabled_runtimes());
        }
        available.sort();
        available.dedup();
        Error::AdapterMissing(format!(
            "no adapter provides runtime '{runtime}'; installed runtimes: {}",
            available.join(", ")
        ))
    }

    /// Is there a way to launch `runtime`?
    fn serves(&self, runtime: &Runtime) -> bool {
        matches!(self.provider(runtime), Provider::Enabled(_)) || Self::builtin_serves(runtime)
    }
}

#[async_trait]
impl RuntimeSource for DaemonRuntimes {
    async fn runner_for(&self, runtime: &Runtime, origin: Origin) -> Result<Box<dyn Runner>> {
        if let (Provider::Enabled(entry), Some(host)) = (self.provider(runtime), self.host.get()) {
            if let Some(rules) = entry.runtime_rules(runtime.as_str()) {
                return Ok(Box::new(AdapterRunner {
                    host: Arc::clone(host),
                    entry: Arc::clone(&entry),
                    rules: rules.clone(),
                    runtime: runtime.clone(),
                    origin,
                    reuse_plan: self.reuse_plan,
                    state: Mutex::new(Consulted::default()),
                    pinned: Mutex::new(None),
                }));
            }
        }
        if Self::builtin_serves(runtime) {
            if let Some(runner) = get_runner(runtime) {
                return Ok(runner);
            }
        }
        Err(self.missing(runtime))
    }

    fn check(&self, spec: &AppSpec) -> Result<()> {
        if !self.serves(&spec.mode) {
            return Err(self.missing(&spec.mode));
        }
        for name in spec.adapters.keys() {
            let message = match self.host.get().and_then(|host| host.entry(name)) {
                Some(entry) if entry.is_enabled() => continue,
                Some(_) => format!(
                    "adapter '{name}' is installed but not enabled. Run: oxidepm adapter enable {name}"
                ),
                None => format!(
                    "adapter '{name}' is not enabled. Run: oxidepm adapter import {name} --enable"
                ),
            };
            return Err(Error::AdapterMissing(message));
        }
        Ok(())
    }

    fn ready(&self, runtime: &Runtime) -> Result<()> {
        match self.provider(runtime) {
            Provider::Enabled(entry) => entry.available(),
            _ if Self::builtin_serves(runtime) => Ok(()),
            _ => Err(self.missing(runtime)),
        }
    }

    async fn forget(&self, app_name: &str) {
        let Some(store) = self.host.get().and_then(|h| h.store.lock().clone()) else {
            return;
        };
        if let Err(e) = store.repo().delete_plan(app_name).await {
            warn!("Could not drop the stored launch plan of {app_name}: {e}");
        }
    }
}

/// The runner of an app whose runtime an adapter provides.
pub struct AdapterRunner {
    host: Arc<AdapterHost>,
    entry: Arc<AdapterEntry>,
    rules: oxidepm_runtime::step::RuntimeRules,
    runtime: Runtime,
    origin: Origin,
    reuse_plan: bool,
    state: Mutex<Consulted>,
    pinned: Mutex<Option<Arc<PinnedBinary>>>,
}

/// What `consult` found out, for `prepare`.
#[derive(Default)]
struct Consulted {
    /// The steps the adapter returned, checked.
    steps: Vec<CheckedStep>,
    /// The stored plan of an earlier launch, when plan reuse is allowed for this launch.
    stored: Option<Stored>,
    /// The stored plan has already been checked and selected for this launch.
    selected: Option<ValidatedPlan>,
    /// What the person should be told about this launch.
    warnings: Vec<String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct SavedPlan {
    adapter_version: String,
    #[serde(flatten)]
    reply: PlanResult,
    #[serde(
        rename = "built_sha256",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    executable_sha256: Option<[u8; 32]>,
}

struct Stored {
    saved: SavedPlan,
    had_steps: bool,
}

struct ValidatedPlan {
    plan: CheckedPlan,
    pinned: Option<PinnedBinary>,
}

/// Native binaries keep their on-disk identity. Scripts use a sealed copy, which the
/// interpreter can still open after the kernel has started it.
struct PinnedBinary {
    file: File,
    digest: [u8; 32],
    disk_path: Option<PathBuf>,
}

// The runner owns each descriptor. The launch plan carries its pathname to the spawn site.
static PINNED_BINARIES: Mutex<BTreeMap<RawFd, Weak<PinnedBinary>>> = Mutex::new(BTreeMap::new());

/// Maximum size of a non-ELF executable (script or setuid binary) copied into a sealed memfd.
const MAX_PINNED_MEMFD_BYTES: u64 = 32 * 1024 * 1024;

impl PinnedBinary {
    fn new(source: &File, path: &Path) -> io::Result<Self> {
        if can_run_from_disk(source)? {
            return Ok(Self {
                file: source.try_clone()?,
                digest: executable_digest(source)?,
                disk_path: Some(path.to_path_buf()),
            });
        }

        let len = source.metadata()?.len();
        if len > MAX_PINNED_MEMFD_BYTES {
            return Err(io::Error::other(format!(
                "the executable is too large to pin ({len} bytes; limit {MAX_PINNED_MEMFD_BYTES} bytes)"
            )));
        }

        let flags = MemFdCreateFlag::MFD_CLOEXEC | MemFdCreateFlag::MFD_ALLOW_SEALING;
        let mut file = File::from(memfd_create(c"oxidepm-app", flags)?);
        file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
        read_executable_bounded(source, &mut file, Some(MAX_PINNED_MEMFD_BYTES))?;
        fcntl(
            file.as_raw_fd(),
            FcntlArg::F_ADD_SEALS(
                SealFlag::F_SEAL_WRITE
                    | SealFlag::F_SEAL_GROW
                    | SealFlag::F_SEAL_SHRINK
                    | SealFlag::F_SEAL_SEAL,
            ),
        )?;
        file.rewind()?;
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest)?;
        Ok(Self {
            file,
            digest: digest.finalize().into(),
            disk_path: None,
        })
    }

    fn register(self) -> Arc<Self> {
        let pin = Arc::new(self);
        PINNED_BINARIES
            .lock()
            .insert(pin.file.as_raw_fd(), Arc::downgrade(&pin));
        pin
    }

    fn verify(&self, invocation: Option<&Path>) -> io::Result<Option<Metadata>> {
        let Some(path) = &self.disk_path else {
            return Ok(None);
        };
        let before = self.file.metadata()?;
        if !can_run_from_disk(&self.file)? || executable_digest(&self.file)? != self.digest {
            return Err(executable_changed());
        }
        let meta = self.file.metadata()?;
        let same_file = |other: Metadata| (meta.dev(), meta.ino()) == (other.dev(), other.ino());
        if file_stamp(&before) != file_stamp(&meta)
            || !path.symlink_metadata().is_ok_and(same_file)
            || invocation.is_some_and(|invocation| !invocation.metadata().is_ok_and(same_file))
        {
            return Err(executable_changed());
        }
        Ok(Some(meta))
    }

    fn path(&self) -> PathBuf {
        pinned_directory().join(self.file.as_raw_fd().to_string())
    }
}

impl Drop for PinnedBinary {
    fn drop(&mut self) {
        PINNED_BINARIES.lock().remove(&self.file.as_raw_fd());
    }
}

fn executable_changed() -> io::Error {
    io::Error::other("the verified executable changed")
}

fn file_stamp(meta: &Metadata) -> (u64, i64, i64) {
    (meta.len(), meta.ctime(), meta.ctime_nsec())
}

fn can_run_from_disk(file: &File) -> io::Result<bool> {
    let mut magic = [0; 4];
    if file.read_at(&mut magic, 0)? != magic.len() || &magic != b"\x7fELF" {
        return Ok(false);
    }
    // A sealed copy drops set-ID bits and file capabilities. Preserve that property.
    if file.metadata()?.mode() & 0o6000 != 0 {
        return Ok(false);
    }
    use nix::{errno::Errno, libc};
    // SAFETY: a null buffer and size zero query only the length of the attribute.
    let size = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            c"security.capability".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    match (size, Errno::last()) {
        (size, _) if size >= 0 => Ok(false),
        (_, Errno::ENODATA | Errno::EOPNOTSUPP) => Ok(true),
        (_, error) => Err(error.into()),
    }
}

fn read_executable_bounded(
    source: &File,
    dest: &mut impl io::Write,
    max_bytes: Option<u64>,
) -> io::Result<()> {
    // Open an independent read cursor so verification can reuse the pinned descriptor.
    let file = File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
    let before = file.metadata()?;
    if let Some(limit) = max_bytes {
        if before.len() > limit {
            return Err(io::Error::other(format!(
                "the executable is too large to pin ({} bytes; limit {limit} bytes)",
                before.len()
            )));
        }
    }
    let copied = io::copy(&mut (&file).take(before.len()), dest)?;
    let after = file.metadata()?;
    if copied != before.len() || file_stamp(&before) != file_stamp(&after) {
        return Err(executable_changed());
    }
    Ok(())
}

fn executable_digest(file: &File) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    read_executable_bounded(file, &mut digest, None)?;
    Ok(digest.finalize().into())
}

fn pinned_directory() -> PathBuf {
    PathBuf::from(format!("/proc/{}/fd", std::process::id()))
}

/// A launch through a daemon-owned descriptor needs its runner to stay alive while the child uses
/// the executable. This also keeps scripts readable after the kernel starts their interpreter.
pub(crate) fn uses_pinned_binary(plan: &LaunchPlan) -> bool {
    plan.program
        .parent()
        .is_some_and(|dir| dir == pinned_directory())
}

pub(crate) fn spawn_runtime(
    plan: &LaunchPlan,
    invocation: Option<&Path>,
    spec: &AppSpec,
    extra_secrets: &[(&str, &str)],
) -> Result<GroupChild> {
    let app_dir = canonical_app_dir(&spec.cwd)?;
    let cwd = open_runtime_cwd(&app_dir, &plan.cwd)?;
    let mut env = build_env(spec, &plan.extra_env);
    anchor_runtime_path(&mut env, &app_dir)?;
    let mut cmd = oxidepm_runtime::spawn::job_command(&plan.program);
    if let Some(invocation) = invocation {
        cmd.arg0(invocation);
    }
    cmd.args(&plan.args)
        .current_dir(format!("/proc/self/fd/{}", cwd.as_raw_fd()));
    if env.clear {
        cmd.env_clear();
    }
    cmd.envs(env.vars.iter().map(|(k, v)| (k, v)));
    cmd.envs(extra_secrets.iter().copied());
    let failed = |e: io::Error| {
        let program = invocation.unwrap_or(&plan.program);
        Error::ProcessStartFailed(format!("Failed to start '{}': {e}", program.display()))
    };
    let _pin = if uses_pinned_binary(plan) {
        let invocation = invocation.ok_or_else(|| failed(executable_changed()))?;
        let fd = plan
            .program
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<RawFd>().ok())
            .ok_or_else(|| failed(executable_changed()))?;
        let pin = PINNED_BINARIES
            .lock()
            .get(&fd)
            .and_then(Weak::upgrade)
            .ok_or_else(|| failed(executable_changed()))?;
        if let Some(verified) = pin.verify(Some(invocation)).map_err(failed)? {
            let expected = file_stamp(&verified);
            // SAFETY: fstat is async-signal-safe, the descriptor stays open through spawn,
            // and the closure touches only integers and returns an errno on failure.
            unsafe {
                cmd.pre_exec(move || {
                    let current = nix::sys::stat::fstat(fd)?;
                    if (
                        current.st_size as u64,
                        current.st_ctime,
                        current.st_ctime_nsec,
                    ) != expected
                    {
                        return Err(io::Error::from_raw_os_error(nix::libc::ESTALE));
                    }
                    Ok(())
                });
            }
        }
        Some(pin)
    } else {
        None
    };
    GroupChild::spawn_job(&mut cmd).map_err(failed)
}

/// The errors that mean the adapter could not be asked (not that it said no, and not that it is
/// gone): the only ones a stored plan may stand in for.
fn is_outage(e: &Error) -> bool {
    matches!(
        e,
        Error::AdapterUnavailable(_)
            | Error::AdapterTimeout(_)
            | Error::AdapterCrashed(_)
            | Error::AdapterProtocol(_)
    )
}

/// A digest of what the adapter is shown of the app: a plan is the answer to this view, so it
/// is reused only for the same view.
fn spec_digest(view: &SpecView) -> String {
    let bytes = serde_json::to_vec(view).unwrap_or_default();
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The redacted view of an app the adapter sees: the keys of `env` and not the values, and
/// that adapter's own options.
fn spec_view(spec: &AppSpec, adapter: &str) -> SpecView {
    let mut ports: Vec<u16> = spec.port.into_iter().collect();
    if let Some((lo, hi)) = spec.port_range {
        ports.extend((lo..=hi).take(256));
    }
    SpecView {
        name: spec.name.clone(),
        runtime: spec.mode.to_string(),
        command: spec.command.clone(),
        args: spec.args.clone(),
        cwd: spec.cwd.to_string_lossy().to_string(),
        tags: spec.tags.clone(),
        ports,
        instances: spec.instances,
        env: spec
            .env
            .keys()
            .map(|k| (k.clone(), "<redacted>".to_string()))
            .collect(),
        options: spec
            .adapters
            .get(adapter)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
    }
}

impl AdapterRunner {
    fn refused(&self, what: &str, e: &Error) {
        warn!("Adapter '{}': {what}: {e}", self.entry.name());
        if let Some(audit) = self.host.audit() {
            audit.adapter_line(AdapterLine {
                name: self.entry.name().to_string(),
                event: what.to_string(),
                version: Some(self.entry.version().to_string()),
                sha12: Some(self.entry.exe_sha256().chars().take(12).collect()),
            });
        }
    }

    /// Find the stored plan for this app and adapter. Validate it when it is selected.
    async fn load_stored(&self, spec: &AppSpec, digest: &str) -> Option<Stored> {
        if !self.reuse_plan || !matches!(self.origin, Origin::Resurrect | Origin::Auto) {
            return None;
        }
        let store = self.host.store.lock().clone()?;
        let row = store.repo().get_plan(&spec.name).await.ok().flatten()?;
        if row.spec_digest != digest
            || row.adapter != self.entry.name()
            || row.exe_sha256 != self.entry.exe_sha256()
        {
            return None;
        }
        let saved: SavedPlan = serde_json::from_str(&row.plan_json).ok()?;
        if saved.adapter_version != self.entry.version() {
            return None;
        }
        Some(Stored {
            saved,
            had_steps: row.had_steps,
        })
    }

    async fn check_stored(&self, spec: &AppSpec, stored: &Stored) -> Option<ValidatedPlan> {
        let plan = validate_runtime_plan(&stored.saved.reply, spec, &self.rules)
            .await
            .ok()?;
        if plan.requires_build && !stored.had_steps {
            return None;
        }
        let pinned = Self::pin_binary(&plan).ok()?;
        if pinned.as_ref().map(|binary| binary.digest) != stored.saved.executable_sha256 {
            return None;
        }
        Some(ValidatedPlan { plan, pinned })
    }

    fn ensure_current(&self) -> Result<()> {
        if matches!(
            self.host.runtime_provider(self.runtime.as_str()),
            Provider::Enabled(entry) if Arc::ptr_eq(&entry, &self.entry)
        ) {
            return Ok(());
        }
        Err(Error::AdapterMissing(format!(
            "runtime adapter '{}' changed or was disabled while preparing the launch",
            self.entry.name()
        )))
    }

    /// Remember the plan and the digest of any executable it pins.
    async fn store_plan(&self, spec: &AppSpec, digest: String, saved: &SavedPlan, had_steps: bool) {
        let Some(store) = self.host.store.lock().clone() else {
            return;
        };
        let row = oxidepm_db::PlanRow {
            app_name: spec.name.clone(),
            spec_digest: digest,
            adapter: self.entry.name().to_string(),
            exe_sha256: self.entry.exe_sha256().to_string(),
            had_steps,
            plan_json: serde_json::to_string(saved).unwrap_or_default(),
            created_at: format_plan_created_at(oxidepm_time::Timestamp::now()),
        };
        if let Err(e) = store.repo().put_plan(&row).await {
            warn!("Could not store the launch plan of {}: {e}", spec.name);
        }
    }

    fn pin_binary(plan: &CheckedPlan) -> Result<Option<PinnedBinary>> {
        plan.executable
            .as_deref()
            .map(|file| PinnedBinary::new(file, &plan.launch.program))
            .transpose()
            .map_err(|e| {
                Error::AdapterInvalid(format!(
                    "plan: cannot pin the executable '{}': {e}",
                    plan.launch.program.display()
                ))
            })
    }

    /// An adapter hands the actor the launch path and the invocation path together.
    fn prepared_plan(&self, validated: ValidatedPlan, warnings: Vec<String>) -> PrepareResult {
        let ValidatedPlan { plan, pinned } = validated;
        let mut result = PrepareResult::success("");
        let mut launch = plan.launch;
        result.binary_path = if let Some(pinned) = pinned {
            let program = std::mem::replace(&mut launch.program, pinned.path());
            *self.pinned.lock() = Some(pinned.register());
            Some(plan.invocation.unwrap_or(program))
        } else {
            plan.invocation
        };
        result.plan = Some(launch);
        result.warnings = warnings;
        result
    }

    /// The warning for a launch that went on a stored plan, also written to the audit log.
    fn stored_warning(&self, why: &Error, had_steps: bool) -> String {
        if let Some(audit) = self.host.audit() {
            audit.adapter_line(AdapterLine {
                name: self.entry.name().to_string(),
                event: "stored_plan_used".to_string(),
                version: Some(self.entry.version().to_string()),
                sha12: Some(self.entry.exe_sha256().chars().take(12).collect()),
            });
        }
        let steps = if had_steps {
            "; its build steps were skipped and the earlier build is assumed to be there"
        } else {
            ""
        };
        format!(
            "the runtime adapter '{}' could not be asked ({}); started from the launch plan it made earlier{steps}",
            self.entry.name(),
            why.code().as_str()
        )
    }

    async fn ask<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R> {
        let params = to_params(params).map_err(|e| Error::Internal(format!("{method}: {e}")))?;
        let reply = self.entry.call(method, &params, call_deadline()).await?;
        from_params::<R>(&reply).map_err(|e| {
            Error::AdapterProtocol(format!(
                "adapter '{}': the reply to {method} has the wrong shape: {e}",
                self.entry.name()
            ))
        })
    }
}

#[async_trait]
impl Runner for AdapterRunner {
    /// Wait for the adapter and ask `runtime.prepare`, before a launch slot is taken. The steps
    /// are checked here, so an adapter that asks for a program the manifest does not list fails
    /// the launch before anything runs.
    ///
    /// For resurrection and automatic relaunch, a valid saved plan can be used immediately if
    /// it had no build steps. A saved plan with build steps is a fallback when the adapter is
    /// unavailable.
    async fn consult(&self, spec: &AppSpec) -> Result<()> {
        let view = spec_view(spec, self.entry.name());
        let stored = self.load_stored(spec, &spec_digest(&view)).await;
        self.ensure_current()?;
        if let Some(saved) = stored.as_ref().filter(|stored| !stored.had_steps) {
            if let Some(selected) = self.check_stored(spec, saved).await {
                info!("{} starts from its stored launch plan", spec.name);
                self.state.lock().selected = Some(selected);
                return Ok(());
            }
        }
        // The adapter runs in its own working directory. Resolve relative PATH entries against
        // the app's directory before passing the lookup hint.
        let app_dir = canonical_app_dir(&spec.cwd)?;
        let path_hint = build_env(spec, &[])
            .get("PATH")
            .map(|path| absolute_search_path(&path, &app_dir))
            .transpose()?
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let params = PrepareParams {
            spec: view,
            path_hint,
            phase: if self.origin == Origin::Restart {
                Phase::Restart
            } else {
                Phase::Start
            },
        };
        let reply: PrepareReply = match self.ask(method::RUNTIME_PREPARE, &params).await {
            Ok(reply) => reply,
            Err(e) if is_outage(&e) => {
                self.ensure_current()?;
                let Some(stored) = stored else {
                    return Err(e);
                };
                let Some(selected) = self.check_stored(spec, &stored).await else {
                    return Err(e);
                };
                let warning = self.stored_warning(&e, stored.had_steps);
                let mut state = self.state.lock();
                state.warnings.push(warning);
                state.selected = Some(selected);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        match validate_steps(&reply.steps, spec, &self.rules) {
            Ok(steps) => {
                let mut state = self.state.lock();
                state.steps = steps;
                state.stored = stored;
                Ok(())
            }
            Err(e) => {
                self.refused("steps_refused", &e);
                Err(e)
            }
        }
    }

    /// Run the steps in the core, then ask `runtime.plan` and check the plan. Called while the
    /// launch slot is held.
    async fn prepare(&self, spec: &AppSpec) -> Result<PrepareResult> {
        self.ensure_current()?;
        let (steps, stored, selected, mut warnings) = {
            let mut state = self.state.lock();
            (
                std::mem::take(&mut state.steps),
                state.stored.take(),
                state.selected.take(),
                std::mem::take(&mut state.warnings),
            )
        };
        if let Some(selected) = selected {
            return Ok(self.prepared_plan(selected, warnings));
        }
        let had_steps = !steps.is_empty();
        let log_path = self
            .host
            .ctx
            .get()
            .map(|c| c.paths.logs_dir().join(format!("{}-build.log", spec.name)));
        let mut log = log_path
            .and_then(|p| BuildLog::create(&p).ok())
            .unwrap_or_else(BuildLog::none);
        let mut done = Vec::with_capacity(steps.len());
        let mut built = false;
        for step in &steps {
            info!("Step '{}' of {}: {}", step.id, spec.name, step.description);
            let out = run_step(step, &mut log).await?;
            built |= out.success();
            if !out.success() && !step.optional {
                let why = if out.timed_out {
                    format!("was killed after {} s", step.timeout.as_secs())
                } else {
                    match out.exit_code {
                        Some(code) => format!("exited with {code}"),
                        None => "was killed by a signal".to_string(),
                    }
                };
                // The failure can be returned directly or published as app state. The local
                // build log still has the original output.
                let tail = scrub_text(&out.tail, spec);
                let mut start = tail.len().saturating_sub(STEP_TAIL_BYTES);
                while !tail.is_char_boundary(start) {
                    start += 1;
                }
                return Ok(PrepareResult::failure(format!(
                    "step '{}' ({}) {why}:\n{}",
                    step.id,
                    step.description,
                    &tail[start..]
                )));
            }
            done.push(StepDone {
                id: out.id,
                exit_code: out.exit_code.unwrap_or(-1),
                stdout: out.stdout,
                stderr: out.stderr,
            });
        }

        let view = spec_view(spec, self.entry.name());
        let digest = spec_digest(&view);
        let params = PlanParams {
            spec: view,
            steps_done: done,
        };
        let reply: PlanResult = match self.ask(method::RUNTIME_PLAN, &params).await {
            Ok(reply) => reply,
            Err(e) if is_outage(&e) => {
                self.ensure_current()?;
                let Some(stored) = stored.as_ref() else {
                    return Err(e);
                };
                let Some(selected) = self.check_stored(spec, stored).await else {
                    return Err(e);
                };
                self.ensure_current()?;
                warnings.push(self.stored_warning(&e, false));
                return Ok(self.prepared_plan(selected, warnings));
            }
            Err(e) => return Err(e),
        };
        let checked = validate_runtime_plan(&reply, spec, &self.rules)
            .await
            .and_then(|checked| {
                if checked.requires_build && !built {
                    return Err(Error::AdapterInvalid(
                        "plan: a built executable requires a successful build step".into(),
                    ));
                }
                let pinned = Self::pin_binary(&checked)?;
                Ok((checked, pinned))
            });
        let (checked, pinned) = match checked {
            Ok(checked) => checked,
            Err(e) => {
                self.refused("plan_refused", &e);
                return Err(e);
            }
        };
        if let Some(audit) = self.host.audit() {
            audit.plan_line(
                None,
                &checked.launch.program.to_string_lossy(),
                &checked.launch.args,
            );
        }
        let saved = SavedPlan {
            adapter_version: self.entry.version().to_string(),
            reply,
            executable_sha256: pinned.as_ref().map(|binary| binary.digest),
        };
        self.store_plan(spec, digest, &saved, had_steps).await;
        self.ensure_current()?;
        Ok(self.prepared_plan(
            ValidatedPlan {
                plan: checked,
                pinned,
            },
            warnings,
        ))
    }

    /// The plan comes from `prepare` for a runtime adapter.
    fn plan(&self, _spec: &AppSpec) -> Result<LaunchPlan> {
        Err(Error::Internal(format!(
            "the plan of runtime '{}' comes from its adapter",
            self.runtime
        )))
    }

    fn command_string(&self, spec: &AppSpec) -> String {
        format!("{} {}", spec.command, spec.args.join(" "))
    }

    fn mode_name(&self) -> &'static str {
        "adapter"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_binary_keeps_the_bytes_it_digested() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("artifact");
        std::fs::write(&path, b"first build").unwrap();
        let pinned = PinnedBinary::new(&File::open(&path).unwrap(), &path).unwrap();
        std::fs::write(&path, b"second build").unwrap();

        assert_eq!(
            pinned.digest,
            <[u8; 32]>::from(Sha256::digest(b"first build"))
        );
        assert_eq!(std::fs::read(pinned.path()).unwrap(), b"first build");
        assert!(pinned.file.set_len(0).is_err());
    }

    #[test]
    fn pinning_a_non_elf_executable_refuses_files_over_the_memfd_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.sh");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_PINNED_MEMFD_BYTES + 1).unwrap();
        drop(file);

        let err = PinnedBinary::new(&File::open(&path).unwrap(), &path)
            .err()
            .expect("oversized non-ELF file must be refused");
        assert!(err.to_string().contains("too large to pin"), "{err}");
    }

    #[test]
    fn a_native_binary_must_keep_its_digest_until_spawn() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("app");
        std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        let pinned = PinnedBinary::new(&File::open(&program).unwrap(), &program).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&program)
            .unwrap()
            .write_all(b"updated build")
            .unwrap();
        assert!(pinned.verify(Some(&program)).is_err());
    }

    #[test]
    fn a_replaced_native_binary_is_refused_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("app");
        std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        let pinned = PinnedBinary::new(&File::open(&program).unwrap(), &program)
            .unwrap()
            .register();
        let replacement = dir.path().join("replacement");
        std::fs::copy(&program, &replacement).unwrap();
        std::fs::rename(&replacement, &program).unwrap();
        let plan = LaunchPlan {
            program: pinned.path(),
            args: vec!["--list".into()],
            cwd: dir.path().to_path_buf(),
            extra_env: Vec::new(),
        };
        let spec = AppSpec::new(
            "native-app".into(),
            Runtime::CMD,
            "app".into(),
            plan.cwd.clone(),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _enter = runtime.enter();
        assert!(matches!(
            spawn_runtime(&plan, Some(&program), &spec, &[]),
            Err(Error::ProcessStartFailed(message)) if message.contains("changed")
        ));
    }

    #[test]
    fn only_an_adapter_that_could_not_be_asked_lets_a_stored_plan_stand_in() {
        let s = || "x".to_string();
        for e in [
            Error::AdapterUnavailable(s()),
            Error::AdapterTimeout(s()),
            Error::AdapterCrashed(s()),
            Error::AdapterProtocol(s()),
        ] {
            assert!(is_outage(&e), "{e:?}");
        }
        // a removed adapter is a decision, a tampered one is an attack, an invalid answer is a
        // refusal, a busy one is not down
        for e in [
            Error::AdapterMissing(s()),
            Error::AdapterTampered(s()),
            Error::AdapterInvalid(s()),
            Error::AdapterBusy(s()),
            Error::BuildFailed(s()),
            Error::Internal(s()),
        ] {
            assert!(!is_outage(&e), "{e:?}");
        }
    }
}

fn format_plan_created_at(at: oxidepm_time::Timestamp) -> String {
    at.rfc3339_plus00()
}

#[cfg(test)]
mod plan_time_tests {
    use super::format_plan_created_at;

    type Time = oxidepm_time::Timestamp;

    fn at(secs: i64, nanos: u32) -> Time {
        oxidepm_time::Timestamp::from_unix(secs, nanos).unwrap()
    }

    /// 2026-12-10T12:34:56Z
    const BASE: i64 = 1_796_906_096;

    #[test]
    fn stored_plan_created_at_formats_fixed_instants_with_plus_zero_offset() {
        for ((secs, nanos), want) in [
            ((BASE, 0), "2026-12-10T12:34:56+00:00"),
            ((BASE, 1_000), "2026-12-10T12:34:56.000001+00:00"),
            ((BASE, 100_000), "2026-12-10T12:34:56.000100+00:00"),
            ((BASE, 120_000_000), "2026-12-10T12:34:56.120+00:00"),
            ((BASE, 123_400_000), "2026-12-10T12:34:56.123400+00:00"),
            ((BASE, 123_456_780), "2026-12-10T12:34:56.123456780+00:00"),
            ((BASE, 123_456_789), "2026-12-10T12:34:56.123456789+00:00"),
            ((BASE, 999_999_999), "2026-12-10T12:34:56.999999999+00:00"),
            ((0, 0), "1970-01-01T00:00:00+00:00"),
            (
                (4_102_444_799, 500_000_000),
                "2099-12-31T23:59:59.500+00:00",
            ),
        ] {
            assert_eq!(format_plan_created_at(at(secs, nanos)), want);
        }
    }
}
