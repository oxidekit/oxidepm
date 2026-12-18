//! A cluster reload replaces and checks one instance at a time.

use super::actor::{AbortOnDrop, ActorCtx};
use super::group::derive_status;
use super::handle::{Cause, CmdCtx, Command, HandleKind, ProcessHandle, Reply, RestartCause};
use super::handle::{RestartKind, RestartOutcome};
use super::holds::held_restart;
use oxidepm_core::{AppSpec, AppStatus, Error, ReloadSpec, Result};
use oxidepm_runtime::{run_script, script_env, ScriptGroupCleanup, ScriptOutcome, ScriptSpec};
use oxidepm_time::Timestamp;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fallback {
    NotCluster,
    TooFewInstances,
    NoRunningInstance,
}

impl Fallback {
    pub(super) fn message(self, name: &str) -> String {
        let reason = match self {
            Self::NotCluster => "it is not a cluster",
            Self::TooFewInstances => "it has fewer than two instances",
            Self::NoRunningInstance => "no instance is running",
        };
        format!(
            "Graceful reload is unavailable for '{name}' because {reason}. Restarting instead. Service may be interrupted."
        )
    }
}

pub(super) fn eligible(
    kind: HandleKind,
    children: &[ProcessHandle],
) -> std::result::Result<(), Fallback> {
    if kind != HandleKind::Group {
        return Err(Fallback::NotCluster);
    }
    if children.len() < 2 {
        return Err(Fallback::TooFewInstances);
    }
    if !children.iter().any(running) {
        return Err(Fallback::NoRunningInstance);
    }
    Ok(())
}

fn running(child: &ProcessHandle) -> bool {
    !child.is_closed() && child.snapshot().state.status == AppStatus::Running
}

pub(super) struct Active {
    signals: Signals,
    _task: AbortOnDrop,
}

#[derive(Clone)]
struct Signals {
    cancel: CancellationToken,
    finished: CancellationToken,
    abort: AbortHandle,
}

impl Active {
    pub(super) fn is_running(&self) -> bool {
        !self.signals.finished.is_cancelled()
    }

    pub(super) async fn cancel(self) {
        self.signals.cancel().await;
    }
}

impl Signals {
    async fn cancel(&self) {
        self.cancel.cancel();
        // Dropping a running script future kills its process group.
        if tokio::time::timeout(Duration::from_secs(2), self.finished.cancelled())
            .await
            .is_err()
        {
            self.abort.abort();
        }
    }
}

/// Shared with layered stops, which reach the children before the group actor.
#[derive(Default)]
pub(super) struct Control(Mutex<ControlState>);

#[derive(Default)]
struct ControlState {
    active: Option<Signals>,
    stops: usize,
}

impl Control {
    pub(super) fn is_stopping(&self) -> bool {
        self.0.lock().stops > 0
    }

    pub(super) fn prepare_stop(&self) -> StopGuard<'_> {
        let mut state = self.0.lock();
        state.stops += 1;
        StopGuard {
            control: self,
            active: state.active.clone(),
        }
    }

    pub(super) fn cancel_now(&self) {
        if let Some(active) = &self.0.lock().active {
            active.cancel.cancel();
        }
    }

    pub(super) fn spawn(
        &self,
        ctx: Arc<ActorCtx>,
        spec: Arc<AppSpec>,
        children: Vec<ProcessHandle>,
        command: CmdCtx,
        reply: Reply<RestartOutcome>,
    ) -> Option<Active> {
        let mut state = self.0.lock();
        if state.stops > 0 {
            let _ = reply.send(Err(stopping(&spec.name)));
            return None;
        }
        let cancel = CancellationToken::new();
        let finished = CancellationToken::new();
        let cancellation = cancel.clone();
        let done = finished.clone().drop_guard();
        let task = tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    Err(Error::Cancelled(format!("reload aborted for '{}'", spec.name)))
                }
                result = roll(&ctx, &spec, &children, command) => result,
            };
            drop(done);
            let _ = reply.send(result);
        });
        let signals = Signals {
            cancel,
            finished,
            abort: task.abort_handle(),
        };
        state.active = Some(signals.clone());
        Some(Active {
            signals,
            _task: AbortOnDrop::new(task),
        })
    }
}

pub(super) struct StopGuard<'a> {
    control: &'a Control,
    active: Option<Signals>,
}

impl StopGuard<'_> {
    pub(super) async fn cancel_roll(&self) {
        if let Some(active) = &self.active {
            active.cancel().await;
        }
    }
}

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.control.0.lock().stops -= 1;
    }
}

pub(super) fn stopping(name: &str) -> Error {
    Error::Busy(format!("app '{name}' is stopping"))
}

async fn roll(
    ctx: &ActorCtx,
    spec: &AppSpec,
    children: &[ProcessHandle],
    command: CmdCtx,
) -> Result<RestartOutcome> {
    let defaults = ReloadSpec::default();
    let settings = spec.reload.as_ref().unwrap_or(&defaults);
    let drain_timeout = Duration::from_secs(settings.drain_timeout_secs);
    let ready_timeout = Duration::from_secs(settings.ready_timeout_secs);
    let app = &spec.name;
    if children
        .iter()
        .filter(|child| running(child))
        .take(2)
        .count()
        < 2
    {
        return Err(Error::Busy(format!(
            "reload aborted for '{app}': fewer than two instances are running; nothing was changed"
        )));
    }
    let held = || {
        ctx.store
            .holds
            .effective(spec.id, Cause::Reload, Timestamp::now())
            .is_some()
    };

    for (position, child) in children.iter().enumerate() {
        if held() {
            return Err(held_restart(app));
        }
        let instance = child.snapshot();
        let index = instance.spec.instance_id.unwrap_or(position as u32);
        let check_backoff = || {
            if child.snapshot().state.status == AppStatus::Backoff {
                return Err(Error::Busy(format!(
                    "reload aborted for '{app}': instance {index} is waiting for its automatic restart"
                )));
            }
            Ok(())
        };
        check_backoff()?;
        let other_running = || {
            children
                .iter()
                .any(|other| other.id != child.id && running(other))
        };
        if !other_running() {
            return Err(Error::Busy(format!(
                "reload aborted for '{app}': no other instance is running; nothing was changed for instance {index}"
            )));
        }
        if let Some(script) = &settings.drain_cmd {
            run_phase_cmd(app, index, &instance.spec, "drain", script, drain_timeout).await?;
            if held() {
                return Err(held_restart(app));
            }
            check_backoff()?;
            if !other_running() {
                return Err(Error::Busy(format!(
                    "reload aborted for '{app}': no other instance is running; instance {index} was not restarted"
                )));
            }
        }
        child
            .request(|reply| Command::Restart {
                cause: RestartCause::Reload,
                ctx: command.clone(),
                reply,
            })
            .await
            .map_err(|error| {
                Error::ProcessStartFailed(format!(
                    "reload aborted for '{app}': instance {index} could not restart: {error}"
                ))
            })?;

        let mut snapshots = child.subscribe();
        let ready = async {
            loop {
                match snapshots.borrow_and_update().state.status {
                    AppStatus::Running => return Ok(()),
                    AppStatus::Errored | AppStatus::Stopped => break,
                    _ => {}
                }
                if snapshots.changed().await.is_err() {
                    break;
                }
            }
            Err(Error::ProcessStartFailed(format!(
                "reload aborted for '{app}': instance {index} exited before it was ready"
            )))
        };
        tokio::time::timeout(ready_timeout, ready)
            .await
            .map_err(|_| {
                Error::Timeout(format!(
                    "reload aborted for '{app}': instance {index} did not become ready within {} s",
                    ready_timeout.as_secs()
                ))
            })??;
        if let Some(script) = &settings.ready_cmd {
            run_phase_cmd(app, index, &instance.spec, "ready", script, ready_timeout).await?;
        }
    }

    let statuses: Vec<_> = children
        .iter()
        .map(|child| child.snapshot().state.status)
        .collect();
    Ok(RestartOutcome {
        kind: RestartKind::Rolling,
        status: derive_status(&statuses),
        fallback: None,
    })
}

async fn run_phase_cmd(
    app: &str,
    index: u32,
    instance: &AppSpec,
    phase: &str,
    script: &str,
    timeout: Duration,
) -> Result<()> {
    let env = script_env(
        instance,
        &[
            ("OXIDEPM_RELOAD_APP".into(), app.into()),
            ("OXIDEPM_RELOAD_INSTANCE".into(), index.to_string()),
            (
                "OXIDEPM_RELOAD_PORT".into(),
                instance
                    .port
                    .map(|port| port.to_string())
                    .unwrap_or_default(),
            ),
            ("OXIDEPM_RELOAD_PHASE".into(), phase.into()),
        ],
    );
    let outcome = run_script(ScriptSpec {
        script: script.to_owned(),
        cwd: Some(instance.cwd.clone()),
        env,
        timeout,
        group_cleanup: ScriptGroupCleanup::OnExitOrTimeout,
        output: None,
    })
    .await;
    let message = format!("reload aborted for '{app}': instance {index} {phase} command");
    match outcome {
        ScriptOutcome::Exited(status) if status.success() => Ok(()),
        ScriptOutcome::Exited(status) => Err(Error::ProcessStartFailed(format!(
            "{message} failed ({status})"
        ))),
        ScriptOutcome::TimedOut => Err(Error::Timeout(format!(
            "{message} timed out after {} s",
            timeout.as_secs()
        ))),
        ScriptOutcome::SpawnFailed(error) => Err(Error::ProcessStartFailed(format!(
            "{message} could not run: {error}"
        ))),
    }
}
