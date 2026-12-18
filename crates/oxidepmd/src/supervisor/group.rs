//! The group actor: the parent of a cluster.
//!
//! A cluster is a group app (the parent, no process) plus one ordinary app per instance. The
//! group takes the same commands as a process actor and fans them out to its children, and it
//! publishes a status derived from its children's snapshots every time one of them changes, so
//! a waiter on a cluster dependency wakes when the derived status flips.
//!
//! Starting a cluster that this very call created is all or nothing: if an instance cannot
//! launch, the cluster is deleted (one transaction, then the actors exit) and the instance's
//! error comes back. Starting a cluster that exists starts the instances that are at rest,
//! counts the ones that are up as done and leaves everything alone when an instance fails.
//! Deleting removes the parent's row (its instances' rows go with it) before any actor exits.

use super::actor::{AbortOnDrop, ActorCtx};
use super::handle::{
    AppId, Cause, CmdCtx, Command, HandleKind, HandleParts, ProcessHandle, Reply, RestartCause,
    RestartKind, RestartOutcome, ScaleOutcome, Snapshot, StartOrigin, StartOutcome, StopOutcome,
};
use super::holds::held_restart;
use super::instance_count_message;
use super::roll;
use super::stats::{Counted, Kind};
use oxidepm_core::{AppSpec, AppStatus, Desired, Error, Result, RunState};
use oxidepm_time::Timestamp;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// What a group is made of.
pub struct GroupInit {
    pub spec: Arc<AppSpec>,
    pub log_subscriptions: oxidepm_db::AppLogSubscriptions,
    pub desired: Desired,
    pub children: Vec<AppId>,
}

/// How long scale-up waits for every newly added instance to reach `running`:
/// at least 60 s, or `2 * start_period + interval * retries`, capped at 600 s.
pub(super) fn scale_ready_timeout(spec: &AppSpec) -> Duration {
    const MIN_SECS: u64 = 60;
    const MAX_SECS: u64 = 600;
    let health_secs = spec.health_check.as_ref().map_or(0, |hc| {
        hc.start_period_secs
            .saturating_mul(2)
            .saturating_add(hc.interval_secs.saturating_mul(u64::from(hc.retries)))
    });
    Duration::from_secs(health_secs.clamp(MIN_SECS, MAX_SECS))
}

/// The port of cluster instance `index`: `start + index` of the range if there is one, else
/// the base port plus the index. `None` if the spec has no port, or (never for a validated
/// spec, which has room for every instance) if the index does not fit.
pub fn instance_port(spec: &AppSpec, index: u32) -> Option<u16> {
    if let Some((start, end)) = spec.port_range {
        let port = u32::from(start).checked_add(index)?;
        return (port <= u32::from(end)).then_some(port as u16);
    }
    let port = u32::from(spec.port?).checked_add(index)?;
    u16::try_from(port).ok()
}

/// Derive the parent's status from its children's: all running is running, all
/// stopped is stopped, all errored is errored; any stopping child makes it stopping; children
/// on their way up (and none failed) make it starting; anything else is a degraded cluster,
/// shown as unhealthy.
pub fn derive_status(children: &[AppStatus]) -> AppStatus {
    if children.is_empty() {
        return AppStatus::Stopped;
    }
    let all = |status: AppStatus| children.iter().all(|s| *s == status);
    if all(AppStatus::Running) {
        return AppStatus::Running;
    }
    if all(AppStatus::Stopped) {
        return AppStatus::Stopped;
    }
    if all(AppStatus::Errored) {
        return AppStatus::Errored;
    }
    if children.contains(&AppStatus::Stopping) {
        return AppStatus::Stopping;
    }
    let failed = children.iter().any(|s| {
        matches!(
            s,
            AppStatus::Errored | AppStatus::Stopped | AppStatus::Unhealthy | AppStatus::Backoff
        )
    });
    let coming_up = children.iter().any(|s| {
        matches!(
            s,
            AppStatus::Waiting | AppStatus::Building | AppStatus::Starting
        )
    });
    if coming_up && !failed {
        AppStatus::Starting
    } else {
        AppStatus::Unhealthy
    }
}

pub struct GroupActor {
    id: AppId,
    spec: Arc<AppSpec>,
    log_subscriptions: Arc<oxidepm_db::AppLogSubscriptions>,
    desired: Desired,
    children: Vec<AppId>,
    rx: mpsc::Receiver<Command>,
    snap_tx: watch::Sender<Arc<Snapshot>>,
    kill: CancellationToken,
    closed: Arc<std::sync::atomic::AtomicBool>,
    ctx: Arc<ActorCtx>,
    changed: Arc<Notify>,
    roll: Option<roll::Active>,
    reload: Arc<roll::Control>,
    watchers: Vec<(AppId, AbortOnDrop)>,
    _alive: Counted,
}

fn spawn_child_watcher(
    ctx: &Arc<ActorCtx>,
    changed: &Arc<Notify>,
    child: &ProcessHandle,
) -> Option<(AppId, AbortOnDrop)> {
    let registry = ctx.registry()?;
    let id = child.id;
    let mut snapshots = child.subscribe();
    let changed = Arc::clone(changed);
    let registry = Arc::downgrade(&registry);
    let task = AbortOnDrop::new(tokio::spawn(async move {
        loop {
            while snapshots.changed().await.is_ok() {
                changed.notify_one();
            }
            changed.notify_one();
            loop {
                let Some(current) = registry.upgrade() else {
                    return;
                };
                let Some(child) = current.get(id) else { return };
                let next = child.subscribe();
                if !snapshots.same_channel(&next) {
                    snapshots = next;
                    changed.notify_one();
                    break;
                }
                if current.is_closed() {
                    return;
                }
                drop(current);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }));
    Some((id, task))
}

/// Create a group actor over children that are already registered, spawn it and return its
/// handle.
pub fn spawn_group_actor(ctx: &Arc<ActorCtx>, init: GroupInit) -> ProcessHandle {
    let GroupInit {
        spec,
        log_subscriptions,
        desired,
        children,
    } = init;
    let id = spec.id;
    let mut initial = Snapshot::new(Arc::clone(&spec), desired, None);
    initial.children = children.clone();
    initial.log_subscriptions =
        Arc::new(super::log_subscriptions::matching(&spec, log_subscriptions));
    let log_subscriptions = Arc::clone(&initial.log_subscriptions);
    let (mut handle, parts) = ProcessHandle::channel(id, HandleKind::Group, initial);
    let reload = Arc::clone(handle.reload.as_ref().expect("group reload control"));
    let HandleParts {
        rx,
        snap_tx,
        kill,
        closed,
        ..
    } = parts;

    // one forwarder per child: any change of a child's snapshot wakes the group
    let changed = Arc::new(Notify::new());
    let mut watchers = Vec::new();
    if let Some(registry) = ctx.registry() {
        for child in children.iter().filter_map(|id| registry.get(*id)) {
            if let Some(watcher) = spawn_child_watcher(ctx, &changed, &child) {
                watchers.push(watcher);
            }
        }
    }

    let mut actor = GroupActor {
        id,
        spec,
        log_subscriptions,
        desired,
        children,
        rx,
        snap_tx,
        kill,
        closed,
        ctx: Arc::clone(ctx),
        changed,
        roll: None,
        reload,
        watchers,
        _alive: Counted::new(&ctx.stats, Kind::Actor),
    };
    actor.publish();
    let join = tokio::spawn(actor.run());
    handle.attach_task(join.abort_handle());
    handle
}

impl GroupActor {
    async fn run(mut self) {
        loop {
            let exit = tokio::select! {
                biased;
                cmd = self.rx.recv() => match cmd {
                    Some(cmd) => self.handle(cmd).await,
                    None => true,
                },
                _ = self.changed.notified() => false,
                _ = self.kill.cancelled() => true,
            };
            self.publish();
            if exit {
                break;
            }
        }
        self.rx.close();
        self.cancel_roll().await;
        let shutting_down = self.closed.load(std::sync::atomic::Ordering::SeqCst);
        while let Ok(cmd) = self.rx.try_recv() {
            let err = || {
                if shutting_down {
                    Error::ShuttingDown
                } else {
                    Error::AppNotFound(self.spec.name.clone())
                }
            };
            match cmd {
                Command::Start { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                Command::Stop { reply, .. } | Command::Delete { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                Command::Restart { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                Command::Scale { reply, .. } => {
                    let _ = reply.send(Err(err()));
                }
                Command::Shutdown { reply, .. } => {
                    let _ = reply.send(Ok(false));
                }
                Command::FlushLogs { reply } => {
                    let _ = reply.send(Err(err()));
                }
                _ => {}
            }
        }
    }

    fn child_handles(&self) -> Vec<ProcessHandle> {
        match self.ctx.registry() {
            Some(registry) => self
                .children
                .iter()
                .filter_map(|id| registry.get(*id))
                .collect(),
            None => Vec::new(),
        }
    }

    fn derived(&self) -> (RunState, usize) {
        let handles = self.child_handles();
        let statuses: Vec<AppStatus> = handles.iter().map(|h| h.snapshot().state.status).collect();
        let mut state = RunState::new(self.id);
        state.status = if !handles.is_empty()
            && handles.len() == self.children.len()
            && handles.iter().all(|h| h.snapshot().hold_parked)
        {
            AppStatus::Waiting
        } else {
            derive_status(&statuses)
        };
        state.port = self.spec.port;
        state.started_at = handles
            .iter()
            .filter_map(|h| h.snapshot().state.started_at)
            .min();
        state.restarts = handles.iter().map(|h| h.snapshot().state.restarts).sum();
        state.healthy = state.status == AppStatus::Running;
        (state, handles.len())
    }

    fn publish(&mut self) {
        let (state, _) = self.derived();
        let snapshot = Snapshot {
            spec: Arc::clone(&self.spec),
            log_subscriptions: Arc::clone(&self.log_subscriptions),
            hold_parked: state.status == AppStatus::Waiting,
            wait_reason: None,
            state,
            desired: self.desired,
            parent_id: None,
            children: self.children.clone(),
            generation: 0,
        };
        self.snap_tx.send_replace(Arc::new(snapshot));
    }

    /// True if the actor is done.
    async fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Start {
                spec,
                origin,
                created,
                ctx,
                reply,
            } => {
                let (result, exit) = self.on_start(spec, origin, created, ctx).await;
                let _ = reply.send(result);
                exit
            }
            Command::Stop { ctx, reply } => {
                let result = self.on_stop(ctx).await;
                let _ = reply.send(result);
                false
            }
            Command::Restart { cause, ctx, reply } => {
                self.on_restart(cause, ctx, reply).await;
                false
            }
            Command::Scale {
                instances,
                ctx,
                reply,
            } => {
                let result = self.on_scale(instances, ctx).await;
                let _ = reply.send(result);
                false
            }
            Command::Delete {
                row_removed,
                ctx,
                reply,
            } => self.on_delete(row_removed, ctx, reply).await,
            Command::FlushLogs { reply } => {
                let flushes = self.child_handles().into_iter().map(|child| async move {
                    child.request(|reply| Command::FlushLogs { reply }).await
                });
                let result = futures::future::join_all(flushes)
                    .await
                    .into_iter()
                    .collect::<Result<Vec<()>>>()
                    .map(|_| ());
                let _ = reply.send(result);
                false
            }
            Command::Shutdown { reply, .. } => {
                // the children get their own Shutdown; the group just closes
                self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                self.cancel_roll().await;
                let _ = reply.send(Ok(false));
                true
            }
            // commands for a process; a group has none
            Command::HealthOk { .. }
            | Command::HealthFailed { .. }
            | Command::CronRestart { .. }
            | Command::LimitExceeded { .. } => false,
            #[cfg(feature = "test-hooks")]
            Command::TestPanic => panic!("test panic requested"),
        }
    }

    /// The answer of a start that changed nothing.
    fn outcome(&self, changed: bool) -> StartOutcome {
        StartOutcome {
            id: self.id,
            name: self.spec.name.clone(),
            status: self.derived().0.status,
            child_ids: self.children.clone(),
            changed,
        }
    }

    /// Start the cluster. The second value says the actor is done (a new cluster that was
    /// rolled back).
    async fn on_start(
        &mut self,
        spec: Arc<AppSpec>,
        origin: StartOrigin,
        created: bool,
        ctx: CmdCtx,
    ) -> (Result<StartOutcome>, bool) {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return (Err(Error::ShuttingDown), false);
        }
        // Resurrect starts a cluster only if it is at rest and still meant to run.
        if origin == StartOrigin::Resurrect
            && (self.desired != Desired::Running || self.derived().0.status.is_active())
        {
            return (Ok(self.outcome(false)), false);
        }
        // the number of instances is the cluster's for good
        if !created && spec.instances != self.spec.instances {
            let message = instance_count_message(&self.spec.name, self.spec.instances);
            return (Err(Error::InvalidSpec(message)), false);
        }
        let handles = self.child_handles();
        // A new cluster starts every instance. One that exists starts the instances that are at
        // rest; the ones already up are done, and if all of them are the start has nothing to do.
        let targets: Vec<(usize, &ProcessHandle)> = handles
            .iter()
            .enumerate()
            .filter(|(_, child)| created || child.snapshot().state.status.is_terminal())
            .collect();
        if targets.is_empty() {
            return (Err(Error::AppAlreadyExists(self.spec.name.clone())), false);
        }

        let mut spec = (*spec).clone();
        spec.id = self.id;
        if !created {
            spec.created_at = self.spec.created_at;
        }
        let approved =
            super::log_subscriptions::for_start(&spec, origin, &ctx, &self.log_subscriptions);
        if !created || !approved.is_empty() {
            if let Err(e) = self
                .ctx
                .store
                .apply_start(self.id, &spec, &approved, created)
                .await
            {
                let exit = created && self.rollback(&ctx).await;
                return (Err(e), exit);
            }
        }
        if !created {
            self.desired = Desired::Running;
        }
        self.log_subscriptions = Arc::new(approved);
        if let Some(logs) = self.ctx.live_logs.get() {
            logs.configure(self.id, Arc::clone(&self.log_subscriptions));
        }
        let spec = Arc::new(spec);
        self.spec = Arc::clone(&spec);

        let instance_ctx = ctx.for_instance();
        let starts = targets.iter().map(|(index, child)| {
            let child_spec =
                Arc::new(spec.for_instance(*index as u32, instance_port(&spec, *index as u32)));
            let name = child_spec.name.clone();
            let instance_ctx = instance_ctx.clone();
            let request = child.request(move |reply| Command::Start {
                spec: child_spec,
                origin: StartOrigin::Group,
                created,
                ctx: instance_ctx.clone(),
                reply,
            });
            async move { (name, request.await) }
        });
        // The group keeps publishing what its children report while their starts are in flight
        // (a start can take as long as a build or a startup delay), so a dependent of the
        // cluster that waits for its derived status sees it change.
        let all = futures::future::join_all(starts);
        tokio::pin!(all);
        let results = loop {
            tokio::select! {
                results = &mut all => break results,
                _ = self.changed.notified() => self.publish(),
            }
        };

        let mut started = 0;
        let mut failures: Vec<(String, Error)> = Vec::new();
        for (name, result) in results {
            match result {
                Ok(_) => started += 1,
                // up already, or started by someone else a moment ago
                Err(Error::AppAlreadyExists(_)) => {}
                Err(e) => {
                    warn!(
                        "Failed to start instance {} of {}: {}",
                        name, self.spec.name, e
                    );
                    failures.push((name, e));
                }
            }
        }
        if !failures.is_empty() {
            if created {
                // the cluster never worked: it goes, and the first error is what the caller hears
                let (_, first) = failures.swap_remove(0);
                let exit = self.rollback(&ctx).await;
                return (Err(first), exit);
            }
            // an existing cluster keeps what it has; the instances that failed stay errored
            let list: Vec<String> = failures
                .iter()
                .map(|(name, e)| format!("{}: {}", name, e))
                .collect();
            let message = format!(
                "{} of {} instances of '{}' did not start ({}); the others were left as they are",
                failures.len(),
                self.children.len(),
                self.spec.name,
                list.join("; ")
            );
            self.publish();
            return (Err(Error::ProcessStartFailed(message)), false);
        }
        if created && self.derived().0.status == AppStatus::Waiting {
            if let Err(error) = self.ctx.store.set_desired(self.id, Desired::Running).await {
                let exit = self.rollback(&ctx).await;
                return (Err(error), exit);
            }
            self.desired = Desired::Running;
        } else if created {
            // every instance launched: the cluster is meant to run
            match self.ctx.store.set_desired(self.id, Desired::Running).await {
                Ok(()) => self.desired = Desired::Running,
                Err(e) => warn!(
                    "Could not persist the desired state of {}: {}",
                    self.spec.name, e
                ),
            }
        }
        self.publish();
        info!(
            "Cluster '{}' started {} of {} instances",
            self.spec.name,
            started,
            self.children.len()
        );
        (Ok(self.outcome(started > 0)), false)
    }

    /// A new cluster whose start failed: delete it (one transaction, then the actors exit).
    /// True if the actor is done. If the row cannot be removed the instances are stopped and
    /// the cluster stays, registered and at rest, so nothing is half deleted.
    async fn rollback(&mut self, ctx: &CmdCtx) -> bool {
        match self.ctx.store.delete(self.id).await {
            Ok(_) => {
                self.finish_delete(ctx).await;
                true
            }
            Err(e) => {
                warn!(
                    "Could not remove the cluster {} that failed to start: {}",
                    self.spec.name, e
                );
                let _ = self.on_stop(ctx.clone()).await;
                false
            }
        }
    }

    /// The row is gone (the instances' rows with it): every instance that is still there is
    /// deleted without touching the database, and the cluster leaves the registry.
    async fn finish_delete(&mut self, ctx: &CmdCtx) {
        if let Some(logs) = self.ctx.live_logs.get() {
            logs.remove_app(self.id);
        }
        let deletes = self.child_handles().into_iter().map(|child| async move {
            // the rows went with the parent's
            child
                .request_unchecked(|reply| Command::Delete {
                    row_removed: true,
                    ctx: ctx.for_instance(),
                    reply,
                })
                .await
        });
        for result in futures::future::join_all(deletes).await {
            if let Err(e) = result {
                warn!("Could not delete an instance of {}: {}", self.spec.name, e);
            }
        }
        if let Some(registry) = self.ctx.registry() {
            registry.remove(self.id);
        }
    }

    async fn on_stop(&mut self, ctx: CmdCtx) -> Result<StopOutcome> {
        self.cancel_roll().await;
        let warning = match self.ctx.store.set_desired(self.id, Desired::Stopped).await {
            Ok(()) => None,
            Err(e) => Some(format!("could not save the desired state: {}", e)),
        };
        self.desired = Desired::Stopped;
        let instance_ctx = ctx.for_instance();
        let stops = self.child_handles().into_iter().map(|child| {
            let instance_ctx = instance_ctx.clone();
            async move {
                child
                    .request(|reply| Command::Stop {
                        ctx: instance_ctx.clone(),
                        reply,
                    })
                    .await
            }
        });
        let mut changed = false;
        let mut failure: Option<Error> = None;
        for result in futures::future::join_all(stops).await {
            match result {
                Ok(outcome) => changed |= outcome.changed,
                Err(e) => {
                    failure.get_or_insert(e);
                }
            }
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(StopOutcome { changed, warning }),
        }
    }

    async fn cancel_roll(&mut self) {
        if let Some(active) = self.roll.take() {
            active.cancel().await;
        }
    }

    async fn on_restart(&mut self, cause: RestartCause, ctx: CmdCtx, reply: Reply<RestartOutcome>) {
        let children = self.child_handles();
        if let Err(error) = self.admit_restart(cause, &children).await {
            let _ = reply.send(Err(error));
            return;
        }
        let instance_ctx = ctx.for_instance();
        let fallback = if cause == RestartCause::Reload {
            match roll::eligible(HandleKind::Group, &children) {
                Ok(()) => {
                    self.roll = self.reload.spawn(
                        Arc::clone(&self.ctx),
                        Arc::clone(&self.spec),
                        children,
                        instance_ctx,
                        reply,
                    );
                    return;
                }
                Err(reason) => Some(reason),
            }
        } else {
            None
        };
        let result = self.restart_children(children, cause, instance_ctx).await;
        let _ = reply.send(result.map(|mut outcome| {
            outcome.fallback = fallback;
            outcome
        }));
    }

    async fn admit_restart(
        &mut self,
        cause: RestartCause,
        children: &[ProcessHandle],
    ) -> Result<()> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::ShuttingDown);
        }
        if self.roll.as_ref().is_some_and(roll::Active::is_running) {
            return Err(Error::Busy(format!(
                "a reload of '{}' is already running",
                self.spec.name
            )));
        }
        self.roll = None;
        if cause == RestartCause::Reload && self.reload.is_stopping() {
            return Err(roll::stopping(&self.spec.name));
        }
        let held = self
            .ctx
            .store
            .holds
            .effective(self.id, cause.cause(), Timestamp::now())
            .is_some();
        if held
            && children
                .iter()
                .any(|child| child.snapshot().state.pid.is_some())
        {
            return Err(held_restart(&self.spec.name));
        }
        if !held {
            self.ctx.runtimes.ready(&self.spec.mode)?;
        }
        if self.desired != Desired::Running {
            self.ctx
                .store
                .set_desired(self.id, Desired::Running)
                .await?;
            self.desired = Desired::Running;
        }
        Ok(())
    }

    async fn restart_children(
        &mut self,
        children: Vec<ProcessHandle>,
        cause: RestartCause,
        instance_ctx: CmdCtx,
    ) -> Result<RestartOutcome> {
        let restarts = children.into_iter().map(|child| {
            let instance_ctx = instance_ctx.clone();
            async move {
                child
                    .request(move |reply| Command::Restart {
                        cause,
                        ctx: instance_ctx.clone(),
                        reply,
                    })
                    .await
            }
        });
        let mut failure: Option<Error> = None;
        for result in futures::future::join_all(restarts).await {
            if let Err(e) = result {
                failure.get_or_insert(e);
            }
        }
        match failure {
            Some(e) => Err(e),
            None => {
                self.publish();
                Ok(RestartOutcome {
                    kind: RestartKind::Restart,
                    status: self.derived().0.status,
                    fallback: None,
                })
            }
        }
    }

    async fn on_scale(&mut self, instances: u32, ctx: CmdCtx) -> Result<ScaleOutcome> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::ShuttingDown);
        }
        if self.roll.as_ref().is_some_and(roll::Active::is_running) {
            return Err(Error::Busy(format!(
                "a reload of '{}' is already running",
                self.spec.name
            )));
        }
        self.roll = None;
        super::validate_scale_target(&self.spec, instances)?;

        let from = self.children.len() as u32;
        if instances == from {
            return Ok(ScaleOutcome {
                from,
                to: from,
                added: Vec::new(),
                removed: Vec::new(),
            });
        }
        if instances > from {
            self.scale_up(from, instances, ctx).await
        } else {
            self.scale_down(from, instances, ctx).await
        }
    }

    async fn scale_up(&mut self, from: u32, to: u32, ctx: CmdCtx) -> Result<ScaleOutcome> {
        if self.desired == Desired::Running {
            if self
                .ctx
                .store
                .holds
                .effective(self.id, Cause::User, Timestamp::now())
                .is_some()
            {
                return Err(held_restart(&self.spec.name));
            }
            self.ctx.runtimes.ready(&self.spec.mode)?;
        }

        let old_spec = Arc::clone(&self.spec);
        let (updated_parent, new_handles) =
            super::add_instances(&self.ctx, self.id, &self.spec, from, to).await?;
        let new_ids: Vec<AppId> = new_handles.iter().map(|h| h.id).collect();
        let added_names: Vec<String> = new_handles
            .iter()
            .map(|h| h.snapshot().spec.name.clone())
            .collect();

        self.spec = Arc::new(updated_parent);
        self.children.extend(&new_ids);
        for child in &new_handles {
            if let Some(watcher) = spawn_child_watcher(&self.ctx, &self.changed, child) {
                self.watchers.push(watcher);
            }
        }

        if self.desired == Desired::Stopped {
            self.publish();
            info!(
                "Cluster '{}' scaled from {} to {} instances (stopped)",
                self.spec.name, from, to
            );
            return Ok(ScaleOutcome {
                from,
                to,
                added: added_names,
                removed: Vec::new(),
            });
        }

        let instance_ctx = ctx.for_instance();
        let starts = new_handles.iter().map(|child| {
            let child_spec = Arc::clone(&child.snapshot().spec);
            let name = child_spec.name.clone();
            let instance_ctx = instance_ctx.clone();
            let request = child.request(move |reply| Command::Start {
                spec: child_spec,
                origin: StartOrigin::Group,
                created: false,
                ctx: instance_ctx.clone(),
                reply,
            });
            async move { (name, request.await) }
        });
        let all = futures::future::join_all(starts);
        tokio::pin!(all);
        let results = loop {
            tokio::select! {
                results = &mut all => break results,
                _ = self.changed.notified() => self.publish(),
            }
        };

        let mut first_error: Option<Error> = None;
        for (name, result) in results {
            if let Err(err) = result {
                warn!(
                    "Failed to start scaled instance {} of {}: {}",
                    name, self.spec.name, err
                );
                first_error.get_or_insert(err);
            }
        }
        if let Some(err) = first_error {
            self.rollback_scale_up(&old_spec, &new_handles, &new_ids, &ctx)
                .await;
            return Err(err);
        }

        self.wait_scaled_ready(from, to, &new_handles).await?;

        self.publish();
        info!(
            "Cluster '{}' scaled up from {} to {} instances",
            self.spec.name, from, to
        );
        Ok(ScaleOutcome {
            from,
            to,
            added: added_names,
            removed: Vec::new(),
        })
    }

    async fn wait_scaled_ready(
        &mut self,
        from: u32,
        to: u32,
        new_handles: &[ProcessHandle],
    ) -> Result<()> {
        let timeout = scale_ready_timeout(&self.spec);
        let deadline = tokio::time::Instant::now() + timeout;
        let mut watchers: Vec<ScaleWatcher> = new_handles
            .iter()
            .map(|h| ScaleWatcher {
                id: h.id,
                name: h.snapshot().spec.name.clone(),
                rx: h.subscribe(),
                closed: false,
            })
            .collect();

        let kill = self.kill.clone();
        let changed = Arc::clone(&self.changed);
        let ctx = Arc::clone(&self.ctx);
        let outcome = drive_scale_watchers(
            &mut watchers,
            deadline,
            &kill,
            &changed,
            || self.publish(),
            |id| ctx.registry().and_then(|r| r.get(id)).map(|h| h.subscribe()),
        )
        .await;

        let timed_out = match outcome {
            ScaleWaitOutcome::AllRunning => {
                self.publish();
                return Ok(());
            }
            ScaleWaitOutcome::ShuttingDown => return Err(Error::ShuttingDown),
            ScaleWaitOutcome::Failed => false,
            ScaleWaitOutcome::TimedOut => true,
        };

        self.publish();
        let failed: Vec<String> = watchers
            .iter_mut()
            .filter_map(|watcher| {
                if watcher.closed {
                    return Some(format!("{} (closed)", watcher.name));
                }
                let status = watcher.rx.borrow_and_update().state.status;
                (status != AppStatus::Running).then(|| format!("{} ({status})", watcher.name))
            })
            .collect();
        let not_running = self
            .child_handles()
            .iter()
            .filter(|h| h.snapshot().state.status != AppStatus::Running)
            .count();
        let verb = if not_running == 1 { "is" } else { "are" };
        let reason = if timed_out {
            format!("timed out after {} s waiting for health", timeout.as_secs())
        } else {
            "did not reach running".to_string()
        };
        let message = format!(
            "scale of '{}' {}: {}; the cluster now has {} instances of which {} {} not running (run `oxidepm scale {} {}` to return to the previous count)",
            self.spec.name,
            reason,
            failed.join(", "),
            to,
            not_running,
            verb,
            self.spec.name,
            from
        );
        if timed_out {
            Err(Error::Timeout(message))
        } else {
            Err(Error::ProcessStartFailed(message))
        }
    }

    async fn rollback_scale_up(
        &mut self,
        old_spec: &Arc<AppSpec>,
        new_handles: &[ProcessHandle],
        new_ids: &[AppId],
        ctx: &CmdCtx,
    ) {
        if let Err(e) = self
            .ctx
            .store
            .scale_down_group(self.id, old_spec, new_ids)
            .await
        {
            warn!(
                "Could not revert database rows after failed scale-up of {}: {}",
                old_spec.name, e
            );
        }
        let instance_ctx = ctx.for_instance();
        let deletes = new_handles.iter().map(|child| {
            let instance_ctx = instance_ctx.clone();
            async move {
                let _ = child
                    .request_unchecked(|reply| Command::Delete {
                        row_removed: true,
                        ctx: instance_ctx,
                        reply,
                    })
                    .await;
            }
        });
        futures::future::join_all(deletes).await;
        if let Some(registry) = self.ctx.registry() {
            for id in new_ids {
                registry.remove(*id);
            }
        }
        self.children.retain(|id| !new_ids.contains(id));
        self.watchers.retain(|(id, _)| !new_ids.contains(id));
        self.spec = Arc::clone(old_spec);
        self.publish();
    }

    async fn scale_down(&mut self, from: u32, to: u32, ctx: CmdCtx) -> Result<ScaleOutcome> {
        let mut removed = Vec::new();
        let instance_ctx = ctx.for_instance();
        let stop_budget =
            Duration::from_millis(self.spec.kill_timeout_ms).saturating_add(super::REPLY_GRACE);

        while self.children.len() as u32 > to {
            let child_id = *self.children.last().expect("scale target is at least 1");
            let child = self.ctx.registry().and_then(|r| r.get(child_id));
            let child_name = child
                .as_ref()
                .map(|h| h.snapshot().spec.name.clone())
                .unwrap_or_else(|| format!("{}-{}", self.spec.name, self.children.len() - 1));

            if let Some(child) = &child {
                let stop_res = tokio::time::timeout(
                    stop_budget,
                    child.request(|reply| Command::Stop {
                        ctx: instance_ctx.clone(),
                        reply,
                    }),
                )
                .await;
                let stop_err = match stop_res {
                    Ok(Ok(_)) => None,
                    Ok(Err(e)) => Some(e),
                    Err(_) => Some(Error::Timeout(format!(
                        "instance '{}' did not stop within {} s",
                        child_name,
                        stop_budget.as_secs()
                    ))),
                };
                if let Some(err) = stop_err {
                    self.publish();
                    return Err(scale_down_abort_error(
                        &self.spec.name,
                        &removed,
                        &child_name,
                        &err,
                    ));
                }
            }

            let mut next_spec = (*self.spec).clone();
            next_spec.instances = (self.children.len() - 1) as u32;
            if let Err(err) = self
                .ctx
                .store
                .scale_down_group(self.id, &next_spec, &[child_id])
                .await
            {
                self.publish();
                return Err(scale_down_abort_error(
                    &self.spec.name,
                    &removed,
                    &child_name,
                    &err,
                ));
            }

            if let Some(child) = child {
                if let Err(e) = child
                    .request_unchecked(|reply| Command::Delete {
                        row_removed: true,
                        ctx: instance_ctx.clone(),
                        reply,
                    })
                    .await
                {
                    warn!(
                        "Could not delete scaled-down instance {}: {}",
                        child_name, e
                    );
                }
            }
            if let Some(registry) = self.ctx.registry() {
                registry.remove(child_id);
            }
            self.children.pop();
            self.watchers.retain(|(id, _)| *id != child_id);
            self.spec = Arc::new(next_spec);
            removed.push(child_name);
            self.publish();
        }

        info!(
            "Cluster '{}' scaled down from {} to {} instances",
            self.spec.name, from, to
        );
        Ok(ScaleOutcome {
            from,
            to,
            added: Vec::new(),
            removed,
        })
    }

    /// One delete removes the parent row (its children go with it) before any actor exits; if
    /// that fails nothing changes.
    async fn on_delete(
        &mut self,
        row_removed: bool,
        ctx: CmdCtx,
        reply: oneshot::Sender<Result<StopOutcome>>,
    ) -> bool {
        self.cancel_roll().await;
        if !row_removed {
            if let Err(e) = self.ctx.store.delete(self.id).await {
                let _ = reply.send(Err(e));
                return false;
            }
        }
        let was_active = self.derived().0.status.is_active();
        self.finish_delete(&ctx).await;
        let _ = reply.send(Ok(StopOutcome {
            changed: was_active,
            warning: None,
        }));
        true
    }
}

fn scale_down_abort_error(
    cluster: &str,
    removed: &[String],
    failed_instance: &str,
    err: &Error,
) -> Error {
    let removed_note = if removed.is_empty() {
        "0 instances were removed".to_string()
    } else {
        format!(
            "{} instance(s) were removed ({})",
            removed.len(),
            removed.join(", ")
        )
    };
    Error::Internal(format!(
        "scale down of '{}' aborted while stopping '{}': {}; {}",
        cluster, failed_instance, err, removed_note
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_status_follows_the_children() {
        use AppStatus::*;
        assert_eq!(derive_status(&[Running, Running]), Running);
        assert_eq!(derive_status(&[Stopped, Stopped]), Stopped);
        assert_eq!(derive_status(&[Errored, Errored]), Errored);
        assert_eq!(derive_status(&[Running, Stopping]), Stopping);
        assert_eq!(derive_status(&[Running, Building]), Starting);
        assert_eq!(derive_status(&[Waiting, Building, Starting]), Starting);
        // some alive, some not (or not well): degraded
        assert_eq!(derive_status(&[Running, Errored]), Unhealthy);
        assert_eq!(derive_status(&[Running, Stopped]), Unhealthy);
        assert_eq!(derive_status(&[Running, Unhealthy]), Unhealthy);
        assert_eq!(derive_status(&[Running, Backoff]), Unhealthy);
        assert_eq!(derive_status(&[Starting, Errored]), Unhealthy);
        assert_eq!(derive_status(&[]), Stopped);
    }

    #[test]
    fn instance_ports_come_from_the_range_or_count_up_from_the_base() {
        let mut spec = AppSpec::new(
            "p".into(),
            oxidepm_core::Runtime::CMD,
            "true".into(),
            "/".into(),
        );
        assert_eq!(instance_port(&spec, 0), None);
        spec.port = Some(4100);
        assert_eq!(instance_port(&spec, 2), Some(4102));
        spec.port = None;
        spec.port_range = Some((5000, 5001));
        assert_eq!(instance_port(&spec, 1), Some(5001));
    }

    #[test]
    fn instance_ports_never_wrap_or_leave_their_range() {
        let mut spec = AppSpec::new(
            "p".into(),
            oxidepm_core::Runtime::CMD,
            "true".into(),
            "/".into(),
        );
        // counted up from the base: the last port is the last that exists
        spec.port = Some(65_535);
        assert_eq!(instance_port(&spec, 0), Some(65_535));
        assert_eq!(instance_port(&spec, 1), None);
        // an index above u16 does not wrap around to a low port
        spec.port = Some(100);
        assert_eq!(instance_port(&spec, 65_537), None);
        // from a range: no fallback to the base port, the range ends where it ends
        spec.port = None;
        spec.port_range = Some((7000, 7002));
        assert_eq!(instance_port(&spec, 2), Some(7002));
        assert_eq!(instance_port(&spec, 3), None);
        spec.port_range = Some((65_534, 65_535));
        assert_eq!(instance_port(&spec, 1), Some(65_535));
        assert_eq!(instance_port(&spec, 65_537), None);
    }

    #[test]
    fn scale_ready_timeout_obeys_floor_formula_and_cap() {
        let mut spec = AppSpec::new(
            "p".into(),
            oxidepm_core::Runtime::CMD,
            "true".into(),
            "/".into(),
        );
        // No health check: floor of 60 s.
        assert_eq!(scale_ready_timeout(&spec), Duration::from_secs(60));

        // Short health check: floor of 60 s still wins.
        let mut hc = oxidepm_core::HealthCheck::script("true");
        hc.start_period_secs = 5;
        hc.interval_secs = 5;
        hc.retries = 3;
        spec.health_check = Some(hc.clone());
        assert_eq!(scale_ready_timeout(&spec), Duration::from_secs(60));

        // Larger health check: 2 * 40 + 30 * 4 = 200 s.
        hc.start_period_secs = 40;
        hc.interval_secs = 30;
        hc.retries = 4;
        spec.health_check = Some(hc.clone());
        assert_eq!(scale_ready_timeout(&spec), Duration::from_secs(200));

        // Huge health check: capped at 600 s.
        hc.start_period_secs = 400;
        hc.interval_secs = 60;
        hc.retries = 10;
        spec.health_check = Some(hc);
        assert_eq!(scale_ready_timeout(&spec), Duration::from_secs(600));
    }

    #[tokio::test]
    async fn closed_pending_scale_watcher_exits_promptly_instead_of_spinning() {
        let spec = Arc::new(AppSpec::new(
            "web-1".into(),
            oxidepm_core::Runtime::CMD,
            "true".into(),
            "/".into(),
        ));
        let mut snap = Snapshot::new(spec, Desired::Running, Some(1));
        snap.state.status = AppStatus::Starting;
        let (tx, rx) = watch::channel(Arc::new(snap));
        let mut watchers = vec![ScaleWatcher {
            id: 2,
            name: "web-1".into(),
            rx,
            closed: false,
        }];
        let kill = CancellationToken::new();
        let changed = Notify::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);

        drop(tx);
        let started = tokio::time::Instant::now();
        let outcome = drive_scale_watchers(
            &mut watchers,
            deadline,
            &kill,
            &changed,
            || {},
            |_| None,
        )
        .await;
        assert_eq!(outcome, ScaleWaitOutcome::Failed);
        assert!(watchers[0].closed);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "closed watcher spun for {:?}",
            started.elapsed()
        );
    }
}

struct ScaleWatcher {
    id: AppId,
    name: String,
    rx: watch::Receiver<Arc<Snapshot>>,
    closed: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum ScaleWaitOutcome {
    AllRunning,
    Failed,
    TimedOut,
    ShuttingDown,
}

async fn drive_scale_watchers(
    watchers: &mut [ScaleWatcher],
    deadline: tokio::time::Instant,
    kill: &CancellationToken,
    changed: &Notify,
    mut on_change: impl FnMut(),
    mut resubscribe: impl FnMut(AppId) -> Option<watch::Receiver<Arc<Snapshot>>>,
) -> ScaleWaitOutcome {
    loop {
        let mut all_running = true;
        let mut any_pending = false;
        for watcher in watchers.iter_mut() {
            if watcher.closed {
                all_running = false;
                continue;
            }
            match watcher.rx.borrow_and_update().state.status {
                AppStatus::Running => {}
                AppStatus::Unhealthy | AppStatus::Errored | AppStatus::Stopped => {
                    all_running = false;
                }
                _ => {
                    all_running = false;
                    any_pending = true;
                }
            }
        }
        if all_running {
            return ScaleWaitOutcome::AllRunning;
        }
        if !any_pending {
            return ScaleWaitOutcome::Failed;
        }

        let wait_children = async {
            let mut indices = Vec::new();
            let mut pending = Vec::new();
            for (idx, watcher) in watchers.iter_mut().enumerate() {
                if watcher.closed {
                    continue;
                }
                let is_pending = !matches!(
                    watcher.rx.borrow().state.status,
                    AppStatus::Running
                        | AppStatus::Unhealthy
                        | AppStatus::Errored
                        | AppStatus::Stopped
                );
                if is_pending {
                    indices.push(idx);
                    pending.push(Box::pin(watcher.rx.changed()));
                }
            }
            if pending.is_empty() {
                None
            } else {
                let (res, pos, _) = futures::future::select_all(pending).await;
                Some((indices[pos], res.is_err()))
            }
        };

        tokio::select! {
            biased;
            _ = kill.cancelled() => return ScaleWaitOutcome::ShuttingDown,
            _ = changed.notified() => on_change(),
            ev = wait_children => {
                if let Some((idx, closed)) = ev {
                    if closed {
                        let watcher = &mut watchers[idx];
                        if let Some(fresh) = resubscribe(watcher.id) {
                            if fresh.has_changed().is_ok() {
                                watcher.rx = fresh;
                            } else {
                                watcher.closed = true;
                            }
                        } else {
                            watcher.closed = true;
                        }
                    }
                }
                on_change();
            }
            _ = tokio::time::sleep_until(deadline) => return ScaleWaitOutcome::TimedOut,
        }
    }
}
