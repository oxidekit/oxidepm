//! Live app output is captured independently of ordinary logs and service events.

mod capture;
mod delivery;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use oxidepm_adapter_proto::messages::LogLevel;
use oxidepm_core::AppSpec;
use oxidepm_db::AppLogSubscriptions;
use oxidepm_logs::CaptureTap;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{mpsc, Semaphore};
use tokio::time::Instant;

use super::conn::TokenBucket;

use capture::{Launch, RawLine};
pub(super) use delivery::{LogQueue, LogWrite};

const RAW_LINES: usize = 64;
const RAW_BYTES: usize = 4 * 1024 * 1024;
const RATE: f64 = 100.0;
const BURST: f64 = 200.0;

/// A route is scoped to one app, a set of selected levels and one ready connection.
struct Subscription {
    queue: Weak<LogQueue>,
    levels: u8,
    losses: AtomicU64,
    active: AtomicBool,
}

impl Subscription {
    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn lose(&self, lines: u64) {
        let mut previous = self.losses.load(Ordering::Relaxed);
        loop {
            match self.losses.compare_exchange_weak(
                previous,
                previous.saturating_add(lines),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => previous = current,
            }
        }
    }

    fn report(&self, lines: u64) {
        self.losses.fetch_sub(lines, Ordering::Relaxed);
    }

    fn selects(&self, level: LogLevel) -> bool {
        crate::supervisor::log_subscriptions::selects(self.levels, level)
    }
}

type Routes = Arc<[Arc<Subscription>]>;

struct Source {
    id: u32,
    name: Arc<str>,
    routes: RwLock<Routes>,
    capture: Mutex<CaptureOrder>,
}

struct CaptureOrder {
    sequence: u64,
    rate: TokenBucket,
}

impl CaptureOrder {
    fn new() -> Self {
        Self {
            sequence: 0,
            rate: TokenBucket::new(RATE, BURST, Instant::now()),
        }
    }

    fn candidate(&mut self, now: Instant) -> Option<(u64, bool)> {
        self.sequence = self.sequence.checked_add(1)?;
        Some((self.sequence, self.rate.try_take(1.0, now)))
    }
}

struct App {
    owner: u32,
    source: Arc<Source>,
    launch: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    services: BTreeMap<String, Arc<LogQueue>>,
    apps: BTreeMap<u32, App>,
    configs: BTreeMap<u32, Arc<AppLogSubscriptions>>,
}

/// The daemon's capture handoff and the current app and service authorizations.
pub(crate) struct LiveLogs {
    state: Mutex<State>,
    raw_tx: OnceLock<mpsc::Sender<RawLine>>,
    raw_bytes: Arc<Semaphore>,
}

impl LiveLogs {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            raw_tx: OnceLock::new(),
            raw_bytes: Arc::new(Semaphore::new(RAW_BYTES)),
        })
    }

    pub(super) fn connect(&self, name: &str, queue: Arc<LogQueue>) {
        let mut state = self.state.lock();
        if let Some(previous) = state.services.insert(name.to_string(), queue) {
            previous.close();
        }
        state.refresh(None);
    }

    pub(super) fn disconnect(&self, name: &str, queue: &Arc<LogQueue>) {
        let mut state = self.state.lock();
        if state
            .services
            .get(name)
            .is_some_and(|current| Arc::ptr_eq(current, queue))
        {
            state.services.remove(name);
            queue.close();
            state.refresh(None);
        }
    }

    pub(crate) fn configure(&self, owner: u32, approved: Arc<AppLogSubscriptions>) {
        let mut state = self.state.lock();
        if state
            .configs
            .get(&owner)
            .is_some_and(|old| **old == *approved)
        {
            return;
        }
        state.configs.insert(owner, approved);
        state.refresh(Some(owner));
    }

    pub(crate) fn remove_app(&self, id: u32) {
        let mut state = self.state.lock();
        state.configs.remove(&id);
        if let Some(app) = state.apps.remove(&id) {
            app.launch.store(false, Ordering::Release);
            let routes = std::mem::take(&mut *app.source.routes.write());
            for route in routes.iter() {
                if let Some(queue) = route.queue.upgrade() {
                    queue.revoke(route);
                }
            }
        }
        state.refresh(Some(id));
    }

    pub(crate) fn start_capture(
        &self,
        spec: Arc<AppSpec>,
        owner: u32,
        approved: Arc<AppLogSubscriptions>,
        secrets: Option<Arc<crate::supervisor::secrets::SecretValues>>,
    ) -> [Option<Box<dyn CaptureTap>>; 2] {
        let (source, generation) = {
            let mut state = self.state.lock();
            state.configs.entry(owner).or_insert(approved);
            let app = state.apps.entry(spec.id).or_insert_with(|| App {
                owner,
                source: Arc::new(Source {
                    id: spec.id,
                    name: Arc::from(spec.name.as_str()),
                    capture: Mutex::new(CaptureOrder::new()),
                    routes: RwLock::new(Arc::from([])),
                }),
                launch: Arc::new(AtomicBool::new(false)),
            });
            app.launch.store(false, Ordering::Release);
            app.launch = Arc::new(AtomicBool::new(true));
            let result = (Arc::clone(&app.source), Arc::clone(&app.launch));
            state.refresh_app(spec.id);
            result
        };
        let raw_tx = self.raw_tx.get_or_init(|| {
            let (tx, rx) = mpsc::channel(RAW_LINES);
            tokio::spawn(capture::scrub_lines(rx));
            tx
        });
        Launch::taps(
            source,
            generation,
            spec,
            secrets,
            raw_tx.clone(),
            Arc::clone(&self.raw_bytes),
        )
    }
}

impl State {
    fn refresh(&self, owner: Option<u32>) {
        for app in self
            .apps
            .values()
            .filter(|app| owner.is_none_or(|id| app.owner == id))
        {
            self.update_routes(app);
        }
    }

    fn refresh_app(&self, id: u32) {
        if let Some(app) = self.apps.get(&id) {
            self.update_routes(app);
        }
    }

    fn update_routes(&self, app: &App) {
        let old = Arc::clone(&app.source.routes.read());
        let next: Routes = self
            .configs
            .get(&app.owner)
            .into_iter()
            .flat_map(|config| config.iter())
            .filter_map(|(name, &levels)| {
                let queue = Arc::downgrade(self.services.get(name)?);
                let matching = old
                    .iter()
                    .find(|sub| sub.levels == levels && sub.queue.ptr_eq(&queue));
                Some(matching.cloned().unwrap_or_else(|| {
                    Arc::new(Subscription {
                        queue,
                        levels,
                        losses: AtomicU64::new(0),
                        active: AtomicBool::new(true),
                    })
                }))
            })
            .collect();
        if old.len() == next.len() && old.iter().zip(&*next).all(|(a, b)| Arc::ptr_eq(a, b)) {
            return;
        }
        *app.source.routes.write() = Arc::clone(&next);
        for route in old
            .iter()
            .filter(|old| !next.iter().any(|new| Arc::ptr_eq(old, new)))
        {
            if let Some(queue) = route.queue.upgrade() {
                queue.revoke(route);
            }
        }
    }
}
