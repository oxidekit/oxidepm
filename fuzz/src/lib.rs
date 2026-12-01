//! Entry points shared by the coverage-guided fuzz targets and the stable smoke runner. Each one
//! takes arbitrary bytes, must never panic or hang, and checks what the daemon relies on.

mod proto;
pub use proto::{
    golden_signed, index_parse, manifest_parse, proto_frame, proto_reader, sign_body,
    signing_verify,
};

use oxidepm_ipc::adapter::AdapterRequest;
use oxidepm_ipc::server::{classify_line, Incoming, IpcConnection, ServerLimits};
use oxidepm_ipc::session::{ClientLine, ServerLine};
use oxidepm_ipc::{Envelope, Request, Response, ResponseEnvelope};
use std::cell::RefCell;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

/// A target: its name and its entry point.
pub type Target = (&'static str, fn(&[u8]));

/// The names of the targets, in the order the smoke runner visits them.
pub const TARGETS: &[Target] = &[
    ("ipc_line", ipc_line),
    ("ipc_frames", ipc_frames),
    ("ipc_request", ipc_request),
    ("session_line", session_line),
    ("proto_frame", proto_frame),
    ("proto_reader", proto_reader),
    ("manifest_parse", manifest_parse),
    ("index_parse", index_parse),
    ("signing_verify", signing_verify),
];

/// Longest input the framing target feeds through a socket pair.
const MAX_FRAME_INPUT: usize = 64 * 1024;

/// Classify one request line the way the daemon does. A line that becomes a request must
/// serialise and parse again.
pub fn ipc_line(data: &[u8]) {
    let line = String::from_utf8_lossy(data);
    if let Incoming::Request(envelope) = classify_line(&line) {
        let json = serde_json::to_vec(&envelope).expect("an accepted envelope serialises");
        let again: Envelope =
            serde_json::from_slice(&json).expect("a serialised envelope parses again");
        assert_eq!(again.request.name(), envelope.request.name());
        assert_eq!(again.protocol, envelope.protocol);
    }
}

/// Parse the request and response types straight from bytes. Anything that parses must
/// serialise and parse again.
pub fn ipc_request(data: &[u8]) {
    if let Ok(request) = serde_json::from_slice::<Request>(data) {
        let _ = (request.name(), request.crosses_versions());
        let json = serde_json::to_vec(&request).expect("a parsed request serialises");
        serde_json::from_slice::<Request>(&json).expect("a serialised request parses again");
    }
    if let Ok(envelope) = serde_json::from_slice::<Envelope>(data) {
        let json = serde_json::to_vec(&envelope).expect("a parsed envelope serialises");
        serde_json::from_slice::<Envelope>(&json).expect("a serialised envelope parses again");
    }
    if let Ok(request) = serde_json::from_slice::<AdapterRequest>(data) {
        let _ = request.op();
        let _ = (request.is_read(), request.is_slow());
        let json = serde_json::to_vec(&request).expect("a parsed request serialises");
        serde_json::from_slice::<AdapterRequest>(&json)
            .expect("a serialised adapter request parses again");
    }
    if let Ok(response) = serde_json::from_slice::<Response>(data) {
        let json = serde_json::to_vec(&response).expect("a parsed response serialises");
        serde_json::from_slice::<Response>(&json).expect("a serialised response parses again");
    }
    if let Ok(envelope) = serde_json::from_slice::<ResponseEnvelope>(data) {
        let json = serde_json::to_vec(&envelope).expect("a parsed response serialises");
        serde_json::from_slice::<ResponseEnvelope>(&json)
            .expect("a serialised response parses again");
    }
}

/// Parse the lines of the terminal session socket.
pub fn session_line(data: &[u8]) {
    if let Ok(line) = serde_json::from_slice::<ClientLine>(data) {
        let json = serde_json::to_vec(&line).expect("a parsed line serialises");
        let again: ClientLine = serde_json::from_slice(&json).expect("it parses again");
        assert_eq!(again, line);
    }
    if let Ok(line) = serde_json::from_slice::<ServerLine>(data) {
        let json = serde_json::to_vec(&line).expect("a parsed line serialises");
        let again: ServerLine = serde_json::from_slice(&json).expect("it parses again");
        assert_eq!(again, line);
    }
}

thread_local! {
    static RUNTIME: RefCell<Option<tokio::runtime::Runtime>> = const { RefCell::new(None) };
}

/// Push the bytes through the server's line framing over a real socket pair: the line limit,
/// a line cut off by the end of the stream, bytes behind a newline, and the lower limit for a
/// caller that says it is an AI client.
pub fn ipc_frames(data: &[u8]) {
    let data = &data[..data.len().min(MAX_FRAME_INPUT)];
    RUNTIME.with(|slot| {
        let mut slot = slot.borrow_mut();
        let runtime = slot.get_or_insert_with(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime")
        });
        runtime.block_on(frames(data));
    });
}

async fn frames(data: &[u8]) {
    let (mut client, server) = UnixStream::pair().expect("a socket pair");
    let limits = ServerLimits {
        max_line: 4096,
        max_connections: None,
        idle_timeout: Duration::from_millis(500),
        write_timeout: Some(Duration::from_millis(500)),
    };
    let mut connection = IpcConnection::with_limits(server, None, limits);
    let input = data.to_vec();
    let writer = tokio::spawn(async move {
        let _ = client.write_all(&input).await;
        let _ = client.shutdown().await;
        // keep the other end open until the reader is done with the buffered bytes
        client
    });
    // every line takes at least one byte, so this ends
    for _ in 0..=data.len() {
        match connection.read_request_with_claim_limit(Some(1024)).await {
            Ok(Some(Incoming::Request(envelope))) => {
                let _ = envelope.request.name();
            }
            Ok(Some(Incoming::Reject { close, .. })) => {
                if close {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    drop(connection);
    let _ = writer.await;
}
