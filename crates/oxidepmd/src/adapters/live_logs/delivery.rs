use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use oxidepm_adapter_proto::messages::{method, LogBatchData, LogLine};
use oxidepm_adapter_proto::Frame;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{Source, Subscription};
use crate::adapters::conn::AdapterConn;
use crate::adapters::events::ServiceQueue;

const BATCH_LINES: usize = 16;
const BATCH_WAIT: Duration = Duration::from_millis(50);
const QUEUE_BATCHES: usize = 64;
const QUEUE_BYTES: usize = 256 * 1024;

#[derive(Serialize)]
struct Emitter<'a> {
    id: u32,
    name: &'a str,
}

#[derive(Serialize)]
struct Event<'a> {
    seq: u64,
    family: &'static str,
    kind: &'static str,
    at: String,
    app: Emitter<'a>,
    data: &'a LogBatchData,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped_before: Option<u64>,
}

struct Batch {
    app_id: u32,
    app_name: Arc<str>,
    route: Arc<Subscription>,
    data: LogBatchData,
    deadline: Instant,
    deadline_at: DateTime<Utc>,
    sealed_at: Option<DateTime<Utc>>,
    // The wire length with the largest possible drop count, including the final LF.
    bytes: usize,
}

impl Batch {
    fn new(source: &Source, route: &Arc<Subscription>, now: Instant) -> Self {
        Self {
            app_id: source.id,
            app_name: Arc::clone(&source.name),
            route: Arc::clone(route),
            data: LogBatchData { lines: Vec::new() },
            deadline: now + BATCH_WAIT,
            deadline_at: Utc::now() + chrono::TimeDelta::milliseconds(50),
            sealed_at: None,
            bytes: 0,
        }
    }

    fn seal_if_due(&mut self, now: Instant) {
        if now >= self.deadline && self.sealed_at.is_none() {
            self.sealed_at = Some(self.deadline_at);
        }
    }

    fn encode(&self, drops: u64, limit: usize) -> Option<Vec<u8>> {
        let event = Event {
            seq: self.data.lines.first()?.seq,
            family: "log",
            kind: "lines",
            at: self
                .sealed_at
                .unwrap_or(self.deadline_at)
                .to_rfc3339_opts(SecondsFormat::Nanos, true),
            app: Emitter {
                id: self.app_id,
                name: &self.app_name,
            },
            data: &self.data,
            dropped_before: (drops != 0).then_some(drops),
        };
        Frame::notification(method::EVENT, &event)
            .ok()?
            .encode_limited(limit)
            .ok()
    }

    fn push(&mut self, line: &LogLine, limit: usize) -> bool {
        self.data.lines.push(line.clone());
        if let Some(frame) = self.encode(u64::MAX, limit) {
            self.bytes = frame.len();
            if self.data.lines.len() == BATCH_LINES {
                self.sealed_at = Some(Utc::now());
            }
            true
        } else {
            self.data.lines.pop();
            self.sealed_at = Some(Utc::now());
            false
        }
    }

    fn lose(&self) {
        self.route.lose(self.data.lines.len() as u64);
    }
}

struct Staged {
    route: Arc<Subscription>,
    finished: Arc<CancellationToken>,
    frame: Vec<u8>,
    offset: usize,
    bytes: usize,
    drops: u64,
    lines: u64,
}

impl Staged {
    fn partial(&self) -> bool {
        self.offset != 0 && self.offset < self.frame.len()
    }
}

#[derive(Default)]
struct Pending {
    batches: VecDeque<Batch>,
    staged: Option<Staged>,
    bytes: usize,
    closed: bool,
}

impl Pending {
    fn exceeds_budget(&self) -> bool {
        self.bytes > QUEUE_BYTES
            || self.batches.len() + usize::from(self.staged.is_some()) > QUEUE_BATCHES
    }

    fn drop_staged(&mut self) -> bool {
        let Some(staged) = self.staged.take() else {
            return false;
        };
        self.bytes -= staged.bytes;
        staged.finished.cancel();
        staged.route.lose(staged.lines);
        staged.partial()
    }

    fn evict(&mut self) {
        while self.exceeds_budget() {
            if self.staged.as_ref().is_some_and(|frame| frame.offset == 0) {
                self.drop_staged();
            } else if let Some(batch) = self.batches.pop_front() {
                self.bytes -= batch.bytes;
                batch.lose();
            } else {
                break;
            }
        }
    }
}

/// A connection's independent log queue, including the frame currently owned by the writer.
pub(in crate::adapters) struct LogQueue {
    state: Mutex<Pending>,
    changed: Notify,
    connection: Weak<AdapterConn>,
    priority: Weak<ServiceQueue>,
    frame_limit: usize,
}

impl LogQueue {
    pub(in crate::adapters) fn new(
        connection: &Arc<AdapterConn>,
        priority: &Arc<ServiceQueue>,
        frame_limit: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            changed: Notify::new(),
            connection: Arc::downgrade(connection),
            priority: Arc::downgrade(priority),
            frame_limit,
        })
    }

    pub(super) fn offer(
        &self,
        source: &Source,
        route: &Arc<Subscription>,
        launch: &AtomicBool,
        line: &LogLine,
    ) {
        let mut state = self.state.lock();
        if state.closed || !route.is_active() {
            return;
        }
        if !launch.load(Ordering::Acquire) {
            route.lose(1);
            return;
        }
        let now = Instant::now();
        if let Some(batch) = state
            .batches
            .iter_mut()
            .rev()
            .find(|batch| Arc::ptr_eq(&batch.route, route))
        {
            batch.seal_if_due(now);
            if batch.sealed_at.is_none() {
                let old_bytes = batch.bytes;
                if batch.push(line, self.frame_limit) {
                    let growth = batch.bytes - old_bytes;
                    state.bytes += growth;
                    state.evict();
                    self.wake();
                    return;
                }
            }
        }
        let mut batch = Batch::new(source, route, now);
        if !batch.push(line, self.frame_limit) {
            route.lose(1);
            return;
        }
        state.bytes += batch.bytes;
        state.batches.push_back(batch);
        state.evict();
        self.wake();
    }

    pub(super) fn revoke(&self, route: &Arc<Subscription>) {
        let mut state = self.state.lock();
        route.active.store(false, Ordering::Release);
        let mut removed = 0;
        state.batches.retain(|batch| {
            let keep = !Arc::ptr_eq(&batch.route, route);
            if !keep {
                removed += batch.bytes;
            }
            keep
        });
        state.bytes -= removed;
        if state
            .staged
            .as_ref()
            .is_some_and(|stage| Arc::ptr_eq(&stage.route, route))
        {
            self.cancel_stage(&mut state);
        }
        self.wake();
    }

    fn cancel_stage(&self, state: &mut Pending) {
        // Close before waking the writer so a control frame cannot follow an incomplete log frame.
        if state.staged.as_ref().is_some_and(Staged::partial) {
            if let Some(connection) = self.connection.upgrade() {
                connection.close();
            }
        }
        state.drop_staged();
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        self.cancel_stage(&mut state);
        state.batches.clear();
        state.bytes = 0;
        self.wake();
    }

    pub(in crate::adapters) fn wake(&self) {
        self.changed.notify_one();
    }

    pub(in crate::adapters) async fn next(self: &Arc<Self>) -> LogWrite {
        loop {
            let deadline = if self
                .priority
                .upgrade()
                .is_some_and(|queue| queue.pending() != 0)
            {
                None
            } else {
                let mut state = self.state.lock();
                if let Some(batch) = state.batches.front_mut() {
                    batch.seal_if_due(Instant::now());
                    if batch.sealed_at.is_some() {
                        let batch = state.batches.pop_front().expect("front batch exists");
                        let drops = batch.route.losses.load(Ordering::Relaxed);
                        if let Some(frame) = batch.encode(drops, self.frame_limit) {
                            let finished = Arc::new(CancellationToken::new());
                            state.staged = Some(Staged {
                                route: batch.route,
                                finished: Arc::clone(&finished),
                                frame,
                                offset: 0,
                                bytes: batch.bytes,
                                drops,
                                lines: batch.data.lines.len() as u64,
                            });
                            return LogWrite {
                                queue: Arc::clone(self),
                                finished,
                            };
                        }
                        state.bytes -= batch.bytes;
                        batch.lose();
                        continue;
                    }
                    Some(batch.deadline)
                } else {
                    None
                }
            };
            if let Some(deadline) = deadline {
                tokio::select! {
                    _ = self.changed.notified() => {},
                    _ = tokio::time::sleep_until(deadline) => {},
                }
            } else {
                self.changed.notified().await;
            }
        }
    }

    fn finish(&self, ticket: &Arc<CancellationToken>, written: bool) {
        let mut state = self.state.lock();
        if state
            .staged
            .as_ref()
            .is_some_and(|stage| Arc::ptr_eq(&stage.finished, ticket))
        {
            if written {
                let stage = state.staged.take().expect("matching stage exists");
                state.bytes -= stage.bytes;
                stage.route.report(stage.drops);
            } else {
                self.cancel_stage(&mut state);
            }
        }
    }
}

pub(in crate::adapters) struct LogWrite {
    queue: Arc<LogQueue>,
    finished: Arc<CancellationToken>,
}

impl LogWrite {
    pub(in crate::adapters) async fn write<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
    ) -> io::Result<()> {
        let send = async {
            let written = self.write_frame(writer).await?;
            if written {
                writer.flush().await?;
                self.queue.finish(&self.finished, true);
            }
            Ok(())
        };
        tokio::select! {
            biased;
            _ = self.finished.cancelled() => Ok(()),
            result = send => result,
        }
    }

    async fn write_frame<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> io::Result<bool> {
        poll_fn(|cx| loop {
            // Revocation and a nonblocking write attempt share this lock. Revocation may run
            // between writes even if the pipe has stopped accepting data.
            let mut state = self.queue.state.lock();
            let Some(stage) = state
                .staged
                .as_mut()
                .filter(|stage| Arc::ptr_eq(&stage.finished, &self.finished))
            else {
                return Poll::Ready(Ok(false));
            };
            if stage.offset == stage.frame.len() {
                return Poll::Ready(Ok(true));
            }
            let count = std::task::ready!(
                Pin::new(&mut *writer).poll_write(cx, &stage.frame[stage.offset..])
            )?;
            if count == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            stage.offset += count;
        })
        .await
    }
}

impl Drop for LogWrite {
    fn drop(&mut self) {
        self.queue.finish(&self.finished, false);
    }
}
