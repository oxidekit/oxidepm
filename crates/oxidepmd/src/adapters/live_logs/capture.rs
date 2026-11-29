use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use oxidepm_adapter_proto::messages::{LogLevel, LogLine, LogStream};
use oxidepm_core::redact::scrub_message;
use oxidepm_core::AppSpec;
use oxidepm_logs::CaptureTap;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::{Routes, Source};

const INPUT_BYTES: usize = 64 * 1024;
const LINE_BYTES: usize = 1024;
const SECRET_BYTES: usize = 6;

pub(super) struct Launch {
    source: Arc<Source>,
    current: Arc<AtomicBool>,
    spec: Arc<AppSpec>,
    tx: mpsc::Sender<RawLine>,
    budget: Arc<Semaphore>,
}

impl Launch {
    pub(super) fn taps(
        source: Arc<Source>,
        current: Arc<AtomicBool>,
        spec: Arc<AppSpec>,
        tx: mpsc::Sender<RawLine>,
        budget: Arc<Semaphore>,
    ) -> [Option<Box<dyn CaptureTap>>; 2] {
        let launch = Arc::new(Self {
            source,
            current,
            spec,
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
                        ts: Utc::now(),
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
    ts: DateTime<Utc>,
    input: Buffer,
}

impl RawLine {
    fn scrub(&self) -> Option<LogLine> {
        let input = std::str::from_utf8(&self.input.data).ok()?;
        let spec = &self.launch.spec;
        let values: Vec<_> = spec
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
        let text = scrub_message(input, &values);
        if values.iter().any(|value| text.contains(value)) {
            return None;
        }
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
