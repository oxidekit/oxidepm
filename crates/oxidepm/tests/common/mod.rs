//! Shared helpers for CLI integration tests.
//!
//! Every test runs the real `oxidepm` binary with `HOME` pointing at a temp
//! directory, so nothing here ever touches the real `~/.oxidepm`.
#![allow(dead_code)]

use assert_cmd::Command;
use oxidepm_ipc::{Envelope, Request, Response, ResponseEnvelope};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// An isolated HOME directory.
pub struct TestHome {
    pub dir: TempDir,
}

impl TestHome {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("tempdir"),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn oxidepm_dir(&self) -> PathBuf {
        let d = self.path().join(".oxidepm");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn socket(&self) -> PathBuf {
        self.path().join(".oxidepm").join("daemon.sock")
    }

    /// `oxidepm` command bound to this fixture, with a hard timeout.
    pub fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("oxidepm").expect("oxidepm binary");
        cmd.env("HOME", self.path())
            .env("OXIDEPM_HOME", self.path().join(".oxidepm"))
            .env_remove("RUST_LOG")
            .env_remove("SUDO_USER")
            .current_dir(self.path())
            .timeout(Duration::from_secs(30));
        cmd
    }
}

const MOCK_READ_POLL: Duration = Duration::from_millis(50);
const MOCK_REQUEST_DEADLINE: Duration = Duration::from_secs(10);

type Handler = dyn Fn(&Request) -> Option<Response> + Send + 'static;

/// Minimal in-process stand-in for `oxidepmd`: listens on `$HOME/.oxidepm/daemon.sock`
/// and answers each request through `handler` (`None` closes the connection without a reply).
pub struct MockDaemon {
    pub requests: Arc<Mutex<Vec<Request>>>,
    /// The envelopes the requests arrived in (request id, reveal flag, ...).
    pub envelopes: Arc<Mutex<Vec<Envelope>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockDaemon {
    pub fn start<F>(home: &TestHome, handler: F) -> Self
    where
        F: Fn(&Request) -> Option<Response> + Send + 'static,
    {
        home.oxidepm_dir();
        Self::start_at(&home.socket(), handler)
    }

    /// Like [`start`](Self::start), listening on the socket at `socket`.
    pub fn start_at<F>(socket: &Path, handler: F) -> Self
    where
        F: Fn(&Request) -> Option<Response> + Send + 'static,
    {
        let listener = UnixListener::bind(socket).expect("bind mock socket");
        listener.set_nonblocking(true).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let envelopes = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Box<Handler> = Box::new(handler);

        let (reqs, envs, stop2) = (requests.clone(), envelopes.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let deadline = Instant::now() + MOCK_REQUEST_DEADLINE;
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(MOCK_READ_POLL))
                            .expect("set mock socket read timeout");
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let Some(envelope) =
                            read_mock_request(&mut reader, &stop2, || Instant::now() < deadline)
                        else {
                            continue;
                        };
                        let request = envelope.request.clone();
                        let request_id = envelope.request_id.clone();
                        let reply = handler(&request);
                        reqs.lock().unwrap().push(request);
                        envs.lock().unwrap().push(envelope);
                        if let Some(resp) = reply {
                            let mut out =
                                serde_json::to_string(&ResponseEnvelope::new(request_id, resp))
                                    .unwrap();
                            out.push('\n');
                            let mut stream = stream;
                            let _ = stream.write_all(out.as_bytes());
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });

        Self {
            requests,
            envelopes,
            stop,
            handle: Some(handle),
        }
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for MockDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_mock_request(
    reader: &mut impl BufRead,
    stop: &AtomicBool,
    before_deadline: impl Fn() -> bool,
) -> Option<Envelope> {
    let mut line = Vec::new();
    let active = || !stop.load(Ordering::SeqCst) && before_deadline();
    while active() {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(_) => return None,
        };
        if !active() {
            return None;
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let count = newline.unwrap_or(chunk.len());
        if count > oxidepm_ipc::server::MAX_LINE - line.len() {
            return None;
        }
        line.extend_from_slice(&chunk[..count]);
        let done = chunk.is_empty() || newline.is_some();
        reader.consume(count + usize::from(newline.is_some()));
        if done {
            return serde_json::from_str(std::str::from_utf8(&line).ok()?.trim()).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::io::Read;
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    enum ReadEvent<'a> {
        Data(&'a [u8]),
        Error(io::ErrorKind),
        Stop(&'a AtomicBool),
        Late(&'a [u8], &'a Cell<bool>),
    }

    struct ScriptedReader<'a>(VecDeque<ReadEvent<'a>>);

    impl Read for ScriptedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let bytes = match self.0.pop_front().expect("unexpected read") {
                ReadEvent::Data(bytes) => bytes,
                ReadEvent::Error(kind) => return Err(kind.into()),
                ReadEvent::Stop(stop) => {
                    stop.store(true, Ordering::SeqCst);
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                ReadEvent::Late(bytes, before_deadline) => {
                    before_deadline.set(false);
                    bytes
                }
            };
            buf[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    fn ping_line() -> Vec<u8> {
        let mut line = serde_json::to_vec(&Envelope::new("fixture-ping", Request::Ping)).unwrap();
        line.push(b'\n');
        line
    }

    #[test]
    fn reads_a_fragmented_mock_request_after_idle_reads() {
        let line = ping_line();
        let (prefix, suffix) = line.split_at(line.len() / 2);
        let mut reader = BufReader::new(ScriptedReader(VecDeque::from([
            ReadEvent::Data(prefix),
            ReadEvent::Error(io::ErrorKind::TimedOut),
            ReadEvent::Error(io::ErrorKind::WouldBlock),
            ReadEvent::Error(io::ErrorKind::Interrupted),
            ReadEvent::Data(suffix),
        ])));
        let stop = AtomicBool::new(false);
        let envelope = read_mock_request(&mut reader, &stop, || true).expect("complete request");
        assert_eq!(envelope.request_id, "fixture-ping");
        assert!(matches!(envelope.request, Request::Ping));
    }

    #[test]
    fn mock_request_reader_observes_stop_during_an_idle_read() {
        let stop = AtomicBool::new(false);
        let mut reader = BufReader::new(ScriptedReader(VecDeque::from([
            ReadEvent::Error(io::ErrorKind::WouldBlock),
            ReadEvent::Stop(&stop),
        ])));
        assert!(read_mock_request(&mut reader, &stop, || true).is_none());
        assert!(stop.load(Ordering::SeqCst));
    }

    #[test]
    fn mock_request_reader_rejects_a_suffix_after_the_deadline() {
        let line = ping_line();
        let (prefix, suffix) = line.split_at(line.len() / 2);
        let before_deadline = Cell::new(true);
        let mut reader = BufReader::new(ScriptedReader(VecDeque::from([
            ReadEvent::Data(prefix),
            ReadEvent::Late(suffix, &before_deadline),
        ])));
        let stop = AtomicBool::new(false);
        assert!(read_mock_request(&mut reader, &stop, || before_deadline.get()).is_none());
        assert!(!before_deadline.get());
    }

    #[test]
    fn mock_requests_exclude_the_newline_from_the_line_limit() {
        let mut line = ping_line();
        line.truncate(line.len() - 1);
        let limit = oxidepm_ipc::server::MAX_LINE;
        line.resize(limit, b' ');
        line.push(b'\n');

        let stop = AtomicBool::new(false);
        assert!(read_mock_request(&mut line.as_slice(), &stop, || true).is_some());
        line.insert(limit, b' ');
        assert!(read_mock_request(&mut line.as_slice(), &stop, || true).is_none());
    }

    #[test]
    fn mock_daemon_continues_after_incomplete_or_invalid_requests() {
        let home = TestHome::new();
        let daemon = MockDaemon::start(&home, |request| {
            matches!(request, Request::Ping).then_some(Response::Pong)
        });
        let connect = || {
            let stream = UnixStream::connect(home.socket()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
        };
        for line in [b"{".as_slice(), b"invalid JSON\n".as_slice()] {
            let mut stream = connect();
            stream.write_all(line).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        }

        let mut stream = connect();
        stream.write_all(&ping_line()).unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let response: ResponseEnvelope = serde_json::from_str(&line).unwrap();
        assert_eq!(response.request_id, "fixture-ping");
        assert!(matches!(response.response, Response::Pong));
        assert_eq!(daemon.request_count(), 1);
        assert_eq!(
            daemon.envelopes.lock().unwrap()[0].request_id,
            "fixture-ping"
        );
    }
}
