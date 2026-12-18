use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use oxidepm_adapter_proto::messages::{LogLevel, LogLine, LogStream};
use oxidepm_core::redact::{
    contains_secret_match, expand_secret_values, scrub_message, scrub_secret_message,
};
use oxidepm_core::AppSpec;
use oxidepm_logs::CaptureTap;
use oxidepm_time::Timestamp;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::{Routes, Source};
use crate::supervisor::secrets::SecretValues;

const INPUT_BYTES: usize = 64 * 1024;
const LINE_BYTES: usize = 1024;
const SECRET_BYTES: usize = 6;

pub(super) struct Launch {
    source: Arc<Source>,
    current: Arc<AtomicBool>,
    spec: Arc<AppSpec>,
    secrets: Option<Arc<SecretValues>>,
    tx: mpsc::Sender<RawLine>,
    budget: Arc<Semaphore>,
}

impl Launch {
    pub(super) fn taps(
        source: Arc<Source>,
        current: Arc<AtomicBool>,
        spec: Arc<AppSpec>,
        secrets: Option<Arc<SecretValues>>,
        tx: mpsc::Sender<RawLine>,
        budget: Arc<Semaphore>,
    ) -> [Option<Box<dyn CaptureTap>>; 2] {
        let launch = Arc::new(Self {
            source,
            current,
            spec,
            secrets,
            tx,
            budget,
        });
        [LogStream::Stdout, LogStream::Stderr].map(|stream| {
            Some(Box::new(Pipe {
                launch: Arc::clone(&launch),
                stream,
                line: Partial::Boundary,
            }) as Box<dyn CaptureTap>)
        })
    }

    fn buffer(&self, capacity: usize, bytes: &[u8]) -> Option<Buffer> {
        if bytes.len() > capacity || capacity > INPUT_BYTES {
            return None;
        }
        let permit = Arc::clone(&self.budget)
            .try_acquire_many_owned(capacity.max(1) as u32)
            .ok()?;
        let mut data = Vec::with_capacity(capacity);
        data.extend_from_slice(bytes);
        Some(Buffer {
            data,
            _permit: permit,
        })
    }

    fn complete(
        self: &Arc<Self>,
        routes: Routes,
        stream: LogStream,
        input: impl FnOnce() -> Option<Buffer>,
    ) {
        let mut capture = self.source.capture.lock();
        if !self.current.load(Ordering::Acquire) || !routes.iter().any(|route| route.is_active()) {
            return;
        }
        let Some((seq, admitted)) = capture.candidate(Instant::now()) else {
            return;
        };
        if admitted {
            if let Ok(slot) = self.tx.try_reserve() {
                if let Some(input) = input() {
                    slot.send(RawLine {
                        launch: Arc::clone(self),
                        routes,
                        stream,
                        seq,
                        ts: Timestamp::now(),
                        input,
                    });
                    return;
                }
            }
        }
        for route in routes.iter() {
            route.lose(1);
        }
    }
}

struct Buffer {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

pub(super) struct RawLine {
    launch: Arc<Launch>,
    routes: Routes,
    stream: LogStream,
    seq: u64,
    ts: Timestamp,
    input: Buffer,
}

impl RawLine {
    fn scrub(&self) -> Option<LogLine> {
        let input = std::str::from_utf8(&self.input.data).ok()?;
        let spec = &self.launch.spec;
        let mut values: Vec<&str> = spec
            .env
            .values()
            .flat_map(|value| {
                std::iter::once(value.as_str())
                    .chain(value.lines())
                    .filter(|part| {
                        !part.is_empty()
                            && (value.len() >= SECRET_BYTES || part.len() >= SECRET_BYTES)
                    })
            })
            .collect();
        let secret_strs: Vec<&str> = self
            .launch
            .secrets
            .as_ref()
            .map(|bundle| bundle.iter().map(|v| v.as_str()).collect())
            .unwrap_or_default();
        let expanded_secrets = expand_secret_values(&secret_strs);
        let text = if expanded_secrets.is_empty() {
            let scrubbed = scrub_message(input, &values);
            if values.iter().any(|value| scrubbed.contains(value)) {
                return None;
            }
            scrubbed
        } else {
            values.extend(expanded_secrets.iter().copied());
            let scrubbed = scrub_secret_message(input, &values);
            if values.iter().any(|value| {
                value.len() >= oxidepm_core::redact::MIN_SCRUBBED_VALUE_LEN
                    && scrubbed.contains(value)
            }) || contains_secret_match(&scrubbed, &expanded_secrets)
            {
                return None;
            }
            scrubbed
        };
        let level = classify(&text);
        let end = text.floor_char_boundary(LINE_BYTES.min(text.len()));
        Some(LogLine {
            stream: self.stream,
            seq: self.seq,
            ts: self.ts,
            level,
            line: text[..end].to_owned(),
            untrusted: true,
        })
    }
}

fn classify(line: &str) -> LogLevel {
    [
        ("[TRACE] ", LogLevel::Trace),
        ("[DEBUG] ", LogLevel::Debug),
        ("[INFO] ", LogLevel::Info),
        ("[WARN] ", LogLevel::Warn),
        ("[ERROR] ", LogLevel::Error),
        ("[FATAL] ", LogLevel::Fatal),
    ]
    .into_iter()
    .find_map(|(prefix, level)| line.starts_with(prefix).then_some(level))
    .unwrap_or(LogLevel::Unknown)
}

pub(super) async fn scrub_lines(mut rx: mpsc::Receiver<RawLine>) {
    while let Some(raw) = rx.recv().await {
        if !raw.launch.current.load(Ordering::Acquire) {
            for route in raw.routes.iter().filter(|route| route.is_active()) {
                route.lose(1);
            }
            continue;
        }
        let _ = tokio::task::spawn_blocking(move || {
            let line = raw.scrub();
            let source = &raw.launch.source;
            for route in raw.routes.iter().filter(|route| route.is_active()) {
                match &line {
                    Some(line) if route.selects(line.level) => {
                        if let Some(queue) = route.queue.upgrade() {
                            queue.offer(source, route, &raw.launch.current, line);
                        }
                    }
                    Some(_) => {}
                    None => route.lose(1),
                }
            }
        })
        .await;
    }
}

// Each pipe tracks the logical line boundary independently from the file splitter. A route
// that becomes active partway through a line starts at the next boundary.
enum Partial {
    Boundary,
    Skip,
    Buffer {
        routes: Routes,
        input: Option<Buffer>,
    },
}

struct Pipe {
    launch: Arc<Launch>,
    stream: LogStream,
    line: Partial,
}

impl Pipe {
    fn push_part(&mut self, bytes: &[u8], newline: bool) {
        match std::mem::replace(&mut self.line, Partial::Boundary) {
            Partial::Boundary => {
                let routes = Arc::clone(&self.launch.source.routes.read());
                if routes.is_empty() {
                    if !newline {
                        self.line = Partial::Skip;
                    }
                } else if newline {
                    self.launch.complete(routes, self.stream, || {
                        let text = bytes.strip_suffix(b"\r").unwrap_or(bytes);
                        self.launch.buffer(text.len(), text)
                    });
                } else {
                    self.line = Partial::Buffer {
                        routes,
                        input: self.launch.buffer(INPUT_BYTES, bytes),
                    };
                }
            }
            Partial::Skip if !newline => self.line = Partial::Skip,
            Partial::Skip => {}
            Partial::Buffer { routes, mut input } => {
                if !routes.iter().any(|route| route.is_active()) {
                    if !newline {
                        self.line = Partial::Skip;
                    }
                    return;
                }
                if let Some(buffer) = input.as_mut() {
                    if buffer.data.len() + bytes.len() > INPUT_BYTES {
                        input = None;
                    } else {
                        buffer.data.extend_from_slice(bytes);
                    }
                }
                if newline {
                    self.launch.complete(routes, self.stream, || {
                        if let Some(buffer) = input.as_mut() {
                            if buffer.data.last() == Some(&b'\r') {
                                buffer.data.pop();
                            }
                        }
                        input
                    });
                } else {
                    self.line = Partial::Buffer { routes, input };
                }
            }
        }
    }
}

impl CaptureTap for Pipe {
    fn bytes(&mut self, bytes: &[u8]) {
        if matches!(self.line, Partial::Boundary | Partial::Skip)
            && self.launch.source.routes.read().is_empty()
        {
            self.line = if bytes.last() == Some(&b'\n') {
                Partial::Boundary
            } else {
                Partial::Skip
            };
            return;
        }
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            match part.strip_suffix(b"\n") {
                Some(line) => self.push_part(line, true),
                None => self.push_part(part, false),
            }
        }
    }

    fn eof(&mut self) {
        if let Partial::Buffer { routes, input } =
            std::mem::replace(&mut self.line, Partial::Boundary)
        {
            self.launch.complete(routes, self.stream, || input);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::Weak;
    use std::time::Duration;

    use oxidepm_core::Runtime;

    use super::super::{CaptureOrder, Subscription};
    use super::*;

    fn recipient() -> Arc<Subscription> {
        Arc::new(Subscription {
            queue: Weak::new(),
            levels: 127,
            losses: AtomicU64::new(0),
            active: AtomicBool::new(true),
        })
    }

    fn setup(secrets: &[&str], slots: usize, bytes: usize) -> (Pipe, mpsc::Receiver<RawLine>) {
        let mut spec = AppSpec::new("worker".into(), Runtime::CMD, "true".into(), "/".into());
        spec.env.extend(
            secrets
                .iter()
                .enumerate()
                .map(|(i, value)| (format!("E{i}"), (*value).into())),
        );
        let source = Source {
            id: 1,
            name: Arc::from("worker"),
            routes: parking_lot::RwLock::new(Arc::from([recipient()])),
            capture: parking_lot::Mutex::new(CaptureOrder::new()),
        };
        let (tx, rx) = mpsc::channel(slots);
        let launch = Arc::new(Launch {
            source: Arc::new(source),
            current: Arc::new(AtomicBool::new(true)),
            spec: Arc::new(spec),
            secrets: None,
            tx,
            budget: Arc::new(Semaphore::new(bytes)),
        });
        (
            Pipe {
                launch,
                stream: LogStream::Stdout,
                line: Partial::Boundary,
            },
            rx,
        )
    }

    #[test]
    fn live_log_scrubbing_handles_literal_components_and_overlaps() {
        let (mut pipe, mut rx) = setup(
            &[
                "abc123",
                "123456",
                "short",
                "ééé",
                "ab\nsecond-line",
                "hunter",
            ],
            8,
            INPUT_BYTES * 2,
        );
        pipe.bytes("[WARN] short, ééé, ab, second-line, hun".as_bytes());
        pipe.bytes(b"ter, abc123456, hunter\n");
        let line = rx.try_recv().unwrap().scrub().unwrap();
        assert_eq!(line.level, LogLevel::Warn);
        assert_eq!(
            line.line,
            "[WARN] short, <redacted>, <redacted>, <redacted>, <redacted>, <redacted>, <redacted>"
        );
        assert!(line.untrusted);
    }

    #[test]
    fn a_secret_in_the_replacement_marker_drops_the_line() {
        let (mut pipe, mut rx) = setup(&["redacted", "hunter"], 8, INPUT_BYTES);
        pipe.bytes(b"configured value hunter\nclean\n");
        assert!(rx.try_recv().unwrap().scrub().is_none());
        assert_eq!(rx.try_recv().unwrap().scrub().unwrap().line, "clean");
    }

    #[test]
    fn live_log_lines_are_scrubbed_before_a_utf8_safe_cut() {
        let (mut pipe, mut rx) = setup(&["hunter"], 8, INPUT_BYTES);
        for input in [
            "x".repeat(1024),
            "x".repeat(1025),
            format!("{}é", "x".repeat(1023)),
            format!("{}hunter", "x".repeat(1021)),
        ] {
            pipe.bytes(format!("{input}\n").as_bytes());
        }
        for length in [1024, 1024, 1023] {
            let line = rx.try_recv().unwrap().scrub().unwrap();
            assert_eq!(line.line, "x".repeat(length));
            assert_eq!(line.level, LogLevel::Unknown);
        }
        let cut = rx.try_recv().unwrap().scrub().unwrap().line;
        assert_eq!(cut, format!("{}<re", "x".repeat(1021)));
    }

    #[test]
    fn live_log_capture_discards_long_and_invalid_records_and_recovers_at_lf() {
        let (mut pipe, mut rx) = setup(&["hunter"], 8, INPUT_BYTES * 3);
        pipe.bytes(&vec![b'x'; INPUT_BYTES - 3]);
        pipe.bytes(b"hun");
        pipe.bytes(b"ter\n\xff\n[INFO] next\r\n");
        assert_eq!(
            pipe.launch.source.routes.read()[0]
                .losses
                .load(Ordering::Relaxed),
            1
        );
        let invalid = rx.try_recv().unwrap();
        assert_eq!(invalid.seq, 2);
        assert!(invalid.scrub().is_none());
        let recovered = rx.try_recv().unwrap().scrub().unwrap();
        assert_eq!(
            (recovered.seq, recovered.level, recovered.line.as_str()),
            (3, LogLevel::Info, "[INFO] next")
        );
        pipe.bytes(&vec![b'x'; INPUT_BYTES]);
        pipe.bytes(b"\n");
        let exact = rx.try_recv().unwrap();
        assert_eq!(exact.input.data.len(), INPUT_BYTES);
        assert_eq!(exact.scrub().unwrap().line.len(), LINE_BYTES);
    }

    #[test]
    fn level_prefixes_are_exact_after_scrubbing() {
        for (text, expected) in [
            ("[TRACE] text", LogLevel::Trace),
            ("[DEBUG] text", LogLevel::Debug),
            ("[INFO] text", LogLevel::Info),
            ("[WARN] text", LogLevel::Warn),
            ("[ERROR] text", LogLevel::Error),
            ("[FATAL] text", LogLevel::Fatal),
            ("[Warn] text", LogLevel::Unknown),
            (" [WARN] text", LogLevel::Unknown),
            ("[WARN]text", LogLevel::Unknown),
        ] {
            assert_eq!(classify(text), expected);
        }
        let (mut pipe, mut rx) = setup(&["[WARN]"], 8, INPUT_BYTES);
        pipe.bytes(b"[WARN] text\n");
        assert_eq!(
            rx.try_recv().unwrap().scrub().unwrap().level,
            LogLevel::Unknown
        );
    }

    #[test]
    fn changes_in_recipients_take_effect_at_a_line_boundary() {
        let (mut pipe, mut rx) = setup(&[], 8, INPUT_BYTES * 2);
        let previous = Arc::clone(&pipe.launch.source.routes.read()[0]);
        *pipe.launch.source.routes.write() = Arc::from([]);
        pipe.bytes(b"starts while off ");
        let first = recipient();
        *pipe.launch.source.routes.write() = Arc::from([Arc::clone(&first)]);
        pipe.bytes(b"ends while on\nfirst\nstarts before reconnect ");
        assert_eq!(rx.try_recv().unwrap().scrub().unwrap().line, "first");
        first.active.store(false, Ordering::Release);
        let second = recipient();
        *pipe.launch.source.routes.write() = Arc::from([Arc::clone(&second)]);
        pipe.bytes(b"ends after reconnect\nonly fresh bytes");
        pipe.eof();
        let fresh = rx.try_recv().unwrap();
        assert!(Arc::ptr_eq(&fresh.routes[0], &second));
        assert_eq!(fresh.scrub().unwrap().line, "only fresh bytes");
        assert!(rx.try_recv().is_err());
        assert_eq!(previous.losses.load(Ordering::Relaxed), 0);
        assert_eq!(second.losses.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_older_launch_cannot_complete_raw_lines_for_a_new_capture() {
        let (mut old, mut rx) = setup(&[], 8, INPUT_BYTES * 2);
        old.bytes(b"captured before launch change\npartial old");
        let completed = rx.try_recv().unwrap();
        old.launch.current.store(false, Ordering::Release);
        old.bytes(b" launch\nmore old output\n");
        old.eof();
        assert!(!completed.launch.current.load(Ordering::Acquire));
        assert!(rx.try_recv().is_err());
        let mut taps = Launch::taps(
            Arc::clone(&old.launch.source),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&old.launch.spec),
            None,
            old.launch.tx.clone(),
            Arc::clone(&old.launch.budget),
        );
        taps[0].as_mut().unwrap().bytes(b"from the new launch\n");
        let fresh = rx.try_recv().unwrap().scrub().unwrap();
        assert_eq!((fresh.seq, fresh.line.as_str()), (2, "from the new launch"));
    }

    #[test]
    fn capture_uses_one_sequence_and_one_bounded_handoff_for_both_pipes() {
        let (mut out, mut rx) = setup(&[], 1, INPUT_BYTES);
        let mut err = Pipe {
            launch: Arc::clone(&out.launch),
            stream: LogStream::Stderr,
            line: Partial::Boundary,
        };
        out.bytes(b"holds the raw budget");
        err.bytes(b"lost to raw bytes\n");
        out.bytes(b" to LF\nnext line lost to a full channel\n");
        let first = rx.try_recv().unwrap().scrub().unwrap();
        assert_eq!((first.seq, first.stream), (2, LogStream::Stdout));
        err.bytes(b"after channel drains\n");
        let later = rx.try_recv().unwrap().scrub().unwrap();
        assert_eq!((later.seq, later.stream), (4, LogStream::Stderr));
        assert_eq!(
            out.launch.source.routes.read()[0]
                .losses
                .load(Ordering::Relaxed),
            2
        );
    }

    #[test]
    fn candidate_rate_is_per_app_and_sequence_continues_through_drops() {
        let mut app = CaptureOrder::new();
        let mut peer = CaptureOrder::new();
        let now = Instant::now();
        for seq in 1..=200 {
            assert_eq!(app.candidate(now), Some((seq, true)));
        }
        assert_eq!(app.candidate(now), Some((201, false)));
        assert_eq!(peer.candidate(now), Some((1, true)));
        assert_eq!(
            app.candidate(now + Duration::from_millis(9)),
            Some((202, false))
        );
        assert_eq!(
            app.candidate(now + Duration::from_millis(10)),
            Some((203, true))
        );
        app.sequence = u64::MAX - 1;
        assert_eq!(app.candidate(now), Some((u64::MAX, false)));
        assert_eq!(app.candidate(now), None);
    }
}
