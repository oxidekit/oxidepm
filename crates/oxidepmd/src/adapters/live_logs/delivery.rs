use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

use oxidepm_adapter_proto::messages::{method, LogBatchData, LogLine};
use oxidepm_adapter_proto::Frame;
use oxidepm_time::{Precision, SignedDuration, Timestamp};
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
    deadline_at: Timestamp,
    sealed_at: Option<Timestamp>,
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
            deadline_at: Timestamp::now()
                + SignedDuration::from_millis(BATCH_WAIT.as_millis() as i64),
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
                .rfc3339(Precision::Nanos),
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
                self.sealed_at = Some(Timestamp::now());
            }
            true
        } else {
            self.data.lines.pop();
            self.sealed_at = Some(Timestamp::now());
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use oxidepm_adapter_proto::messages::LogLevel;
    use oxidepm_adapter_proto::{AsyncFrameReader, HostScope, Read};
    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, BufReader};

    use super::super::{CaptureOrder, Routes};
    use super::*;
    use crate::adapters::conn::{ConnConfig, NoHostApi};
    use crate::adapters::events::EventHub;
    use crate::supervisor::{Cause, EventDetail, LifecycleEvent, LifecycleKind};

    const FRAME: usize = 16 * 1024;

    fn queue() -> Arc<LogQueue> {
        Arc::new(LogQueue {
            state: Mutex::default(),
            changed: Notify::new(),
            connection: Weak::new(),
            priority: Weak::new(),
            frame_limit: FRAME,
        })
    }

    fn source(id: u32, queue: &Arc<LogQueue>) -> (Source, Arc<Subscription>) {
        let route = Arc::new(Subscription {
            queue: Arc::downgrade(queue),
            levels: 127,
            losses: AtomicU64::new(0),
            active: AtomicBool::new(true),
        });
        let source = Source {
            id,
            name: Arc::from("service-app"),
            routes: parking_lot::RwLock::new(Routes::from([Arc::clone(&route)])),
            capture: Mutex::new(CaptureOrder::new()),
        };
        (source, route)
    }

    fn line(seq: u64, text: &str) -> LogLine {
        LogLine {
            stream: oxidepm_adapter_proto::messages::LogStream::Stdout,
            seq,
            ts: Timestamp::from_unix(1_765_000_000, 0).unwrap(),
            level: LogLevel::Unknown,
            line: text.to_owned(),
            untrusted: true,
        }
    }

    fn add(queue: &LogQueue, source: &Source, sub: &Arc<Subscription>, seq: u64, text: &str) {
        queue.offer(source, sub, &AtomicBool::new(true), &line(seq, text));
    }

    fn seal(queue: &LogQueue) {
        for batch in &mut queue.state.lock().batches {
            batch.seal_if_due(batch.deadline);
        }
    }

    fn frame(queue: &LogQueue) -> Value {
        serde_json::from_slice(&queue.state.lock().staged.as_ref().unwrap().frame).unwrap()
    }

    #[test]
    fn frame_budget_includes_escaping_and_space_for_the_largest_drop_count() {
        let queue = queue();
        let (source, sub) = source(1, &queue);
        let mut batch = Batch::new(&source, &sub, Instant::now());
        let controls = "\0".repeat(1024);
        assert!(batch.push(&line(1, &controls), FRAME));
        assert!(batch.push(&line(2, &controls), FRAME));
        assert!(batch.push(&line(3, ""), FRAME));
        let room = FRAME + 1 - batch.bytes;
        batch.data.lines.pop();
        let last = format!("{}{}", "\0".repeat(room / 6), "x".repeat(room % 6));
        assert!(last.len() <= 1024);
        assert!(batch.push(&line(3, &last), FRAME));
        assert_eq!(batch.encode(u64::MAX, FRAME).unwrap().len(), FRAME + 1);
        assert!(!batch.push(&line(4, ""), FRAME));
        assert_eq!(batch.data.lines.len(), 3);
        assert!(batch.sealed_at.is_some());
    }

    #[test]
    fn batches_seal_at_sixteen_lines_or_fifty_milliseconds() {
        let queue = queue();
        let (source, sub) = source(1, &queue);
        let now = Instant::now();
        let mut slow = Batch::new(&source, &sub, now);
        assert!(slow.push(&line(1, "short"), FRAME));
        slow.seal_if_due(now + Duration::from_millis(49));
        assert!(slow.sealed_at.is_none());
        slow.seal_if_due(now + Duration::from_millis(50));
        assert_eq!(slow.sealed_at, Some(slow.deadline_at));

        let mut busy = Batch::new(&source, &sub, now);
        for seq in 1..16 {
            assert!(busy.push(&line(seq, "short"), FRAME));
            assert!(busy.sealed_at.is_none());
        }
        assert!(busy.push(&line(16, "short"), FRAME));
        assert!(busy.sealed_at.is_some());
    }

    #[tokio::test]
    async fn a_staged_frame_counts_toward_the_batch_budget_and_can_be_evicted() {
        let queue = queue();
        let (first, first_sub) = source(1, &queue);
        for seq in 1..=3 {
            add(&queue, &first, &first_sub, seq, "discarded");
        }
        seal(&queue);
        let staged = queue.next().await;
        assert_eq!(frame(&queue)["params"]["seq"], 1);
        for id in 2..=(QUEUE_BATCHES as u32 + 1) {
            let (other, sub) = source(id, &queue);
            add(&queue, &other, &sub, 1, "retained");
        }
        let pending = queue.state.lock();
        assert_eq!(pending.batches.len(), QUEUE_BATCHES);
        assert!(pending.staged.is_none());
        assert!(!pending.exceeds_budget());
        drop(pending);
        assert_eq!(first_sub.losses.load(Ordering::Relaxed), 3);
        assert!(staged.finished.is_cancelled());
    }

    #[tokio::test]
    async fn the_byte_budget_evicts_oldest_batches_and_counts_lines_per_app() {
        let queue = queue();
        let (app, sub) = source(1, &queue);
        let (peer, peer_sub) = source(2, &queue);
        let big = "\0".repeat(1024);
        for seq in 1..=80 {
            add(&queue, &app, &sub, seq, &big);
        }
        {
            let pending = queue.state.lock();
            assert!(pending.batches.len() < QUEUE_BATCHES);
            assert!(!pending.exceeds_budget());
            let first = pending.batches.front().unwrap();
            assert_eq!(
                first.data.lines[0].seq - 1,
                sub.losses.load(Ordering::Relaxed)
            );
            assert!(first.data.lines[0].seq > 1);
        }
        assert_eq!(peer_sub.losses.load(Ordering::Relaxed), 0);
        queue.revoke(&sub);
        add(&queue, &peer, &peer_sub, 1, "peer only");
        seal(&queue);
        let write = queue.next().await;
        let value = frame(&queue);
        assert_eq!(value["params"]["app"]["id"], 2);
        assert!(value["params"].get("dropped_before").is_none());
        write.write(&mut tokio::io::sink()).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_write_carries_the_drop_count_to_the_next_batch() {
        let queue = queue();
        let (app, route) = source(1, &queue);
        route.lose(3);
        add(&queue, &app, &route, 4, "lost in writer");
        seal(&queue);
        let failed = queue.next().await;
        assert_eq!(frame(&queue)["params"]["dropped_before"], 3);
        drop(failed);
        add(&queue, &app, &route, 5, "reported");
        seal(&queue);
        let sent = queue.next().await;
        assert_eq!(frame(&queue)["params"]["dropped_before"], 4);
        route.lose(2);
        sent.write(&mut tokio::io::sink()).await.unwrap();
        assert_eq!(route.losses.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn withdrawing_a_staged_log_cancels_the_write_and_discards_the_old_loss_count() {
        let queue = queue();
        let (app, old) = source(1, &queue);
        old.lose(4);
        add(&queue, &app, &old, 5, "old staged line");
        seal(&queue);
        let staged = queue.next().await;
        add(&queue, &app, &old, 6, "old assembling line");
        queue.revoke(&old);
        add(&queue, &app, &old, 7, "old line offered after withdrawal");
        assert!(queue.state.lock().batches.is_empty());
        assert_eq!(queue.state.lock().bytes, 0);
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        staged.write(&mut writer).await.unwrap();
        drop(writer);
        let mut unexpected = Vec::new();
        reader.read_to_end(&mut unexpected).await.unwrap();
        assert!(unexpected.is_empty());
        let (same_app, fresh) = source(1, &queue);
        add(&queue, &same_app, &fresh, 8, "fresh line");
        seal(&queue);
        let write = queue.next().await;
        assert!(frame(&queue)["params"].get("dropped_before").is_none());
        write.write(&mut tokio::io::sink()).await.unwrap();
    }

    #[tokio::test]
    async fn withdrawing_a_partly_written_log_closes_the_connection() {
        let hub = EventHub::new();
        let service = hub
            .register("observer", &["log".into()], HostScope::All)
            .unwrap();
        let (input, _peer_input) = tokio::io::duplex(8);
        let conn = AdapterConn::start(
            input,
            tokio::io::sink(),
            ConnConfig::default(),
            Arc::new(NoHostApi),
        );
        let queue = LogQueue::new(&conn, &service, FRAME);
        let (app, route) = source(1, &queue);
        add(&queue, &app, &route, 1, "a synthetic line");
        seal(&queue);
        let staged = queue.next().await;
        let (mut writer, mut reader) = tokio::io::duplex(8);
        {
            let mut write = std::pin::pin!(staged.write(&mut writer));
            assert!(futures::poll!(&mut write).is_pending());
            assert_eq!(queue.state.lock().staged.as_ref().unwrap().offset, 8);
            queue.revoke(&route);
            assert!(conn.is_closed());
            write.await.unwrap();
        }
        drop(writer);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes.len(), 8);
        assert!(!bytes.contains(&b'\n'));
    }

    #[tokio::test]
    async fn a_stalled_log_frame_yields_to_critical_lifecycle_and_control_at_the_next_boundary() {
        let hub = EventHub::new();
        let service = hub
            .register(
                "observer",
                &["log".into(), "lifecycle".into()],
                HostScope::All,
            )
            .unwrap();
        let (input, _peer_input) = tokio::io::duplex(8);
        let (output, peer_output) = tokio::io::duplex(64);
        let conn = AdapterConn::start(input, output, ConnConfig::default(), Arc::new(NoHostApi));
        let queue = LogQueue::new(&conn, &service, FRAME);
        let pump = service.attach(Arc::clone(&conn));
        conn.bind_live_logs(Arc::clone(&queue));
        let (app, route) = source(1, &queue);
        add(&queue, &app, &route, 1, &"x".repeat(1024));
        seal(&queue);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !queue
                .state
                .lock()
                .staged
                .as_ref()
                .is_some_and(Staged::partial)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for seq in 2..=40 {
            add(&queue, &app, &route, seq, &"x".repeat(1024));
        }
        seal(&queue);
        let spec = Arc::new(oxidepm_core::AppSpec::new(
            "service-app".into(),
            oxidepm_core::Runtime::CMD,
            "true".into(),
            "/".into(),
        ));
        hub.publish_lifecycle(&LifecycleEvent {
            seq: 1,
            at: chrono::Utc::now(),
            app_id: 1,
            app: Arc::from("service-app"),
            kind: LifecycleKind::Crashed,
            cause: Cause::Crash,
            actor: None,
            detail: EventDetail::new(&spec),
        });
        conn.notify("control", &json!({})).unwrap();
        let mut reader = AsyncFrameReader::new(BufReader::new(peer_output), FRAME);
        let mut next = async || {
            let read = tokio::time::timeout(Duration::from_secs(3), reader.read_frame())
                .await
                .unwrap()
                .unwrap();
            let Read::Frame(frame) = read else {
                panic!("expected frame: {read:?}")
            };
            frame.to_value()
        };
        assert_eq!(next().await["params"]["family"], "log");
        let first = next().await;
        let second = next().await;
        assert!([&first, &second].iter().any(|f| f["method"] == "control"));
        assert!([&first, &second]
            .iter()
            .any(|f| f["params"]["kind"] == "crashed"));
        assert_eq!(next().await["params"]["family"], "log");
        drop(pump);
        conn.close();
    }

    #[test]
    fn a_batch_is_stamped_with_nine_fraction_digits_and_lines_keep_their_own_times() {
        let at = |secs: i64, nanos: u32| Timestamp::from_unix(secs, nanos).unwrap();
        let base = 1_796_906_096;
        let queue = queue();
        let (source, sub) = source(1, &queue);
        for ((secs, nanos), stamp, line_ts) in [
            (
                (base, 0),
                "2026-12-10T12:34:56.000000000Z",
                "2026-12-10T12:34:56Z",
            ),
            (
                (base, 1_000),
                "2026-12-10T12:34:56.000001000Z",
                "2026-12-10T12:34:56.000001Z",
            ),
            (
                (base, 120_000_000),
                "2026-12-10T12:34:56.120000000Z",
                "2026-12-10T12:34:56.120Z",
            ),
            (
                (base, 123_400_000),
                "2026-12-10T12:34:56.123400000Z",
                "2026-12-10T12:34:56.123400Z",
            ),
            (
                (base, 123_456_789),
                "2026-12-10T12:34:56.123456789Z",
                "2026-12-10T12:34:56.123456789Z",
            ),
            (
                (4_102_444_799, 500_000_000),
                "2099-12-31T23:59:59.500000000Z",
                "2099-12-31T23:59:59.500Z",
            ),
        ] {
            let mut batch = Batch::new(&source, &sub, Instant::now());
            let mut logged = line(1, "ready");
            logged.ts = at(secs, nanos);
            assert!(batch.push(&logged, FRAME));
            batch.sealed_at = Some(at(secs, nanos));
            let frame: Value = serde_json::from_slice(&batch.encode(0, FRAME).unwrap()).unwrap();
            assert_eq!(frame["params"]["at"], stamp);
            assert_eq!(frame["params"]["data"]["lines"][0]["ts"], line_ts);
        }
    }
}
