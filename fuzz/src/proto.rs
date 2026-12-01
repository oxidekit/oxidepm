//! Entry points for the adapter protocol: frames, the bounded line reader, manifests, the
//! catalogue index and its signature. Each one takes arbitrary bytes, must never panic or hang,
//! and checks what the daemon relies on.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use blake2::{Blake2b512, Digest};
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signer, SigningKey};
use oxidepm_adapter_proto::frame::{from_params, parse_frame, Frame};
use oxidepm_adapter_proto::limits::{INDEX_MAX_BYTES, MANIFEST_MAX_BYTES};
use oxidepm_adapter_proto::messages::*;
use oxidepm_adapter_proto::reader::{FrameReader, LineAssembler, Read};
use oxidepm_adapter_proto::signing::{verify_index, IndexKey};
use oxidepm_adapter_proto::{AsyncFrameReader, Index, Manifest, ValidateCtx};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use std::cell::RefCell;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, BufReader, ReadBuf};

/// Longest input the protocol targets accept.
pub const MAX_INPUT: usize = 1024 * 1024;

/// The line limit of the daemon's adapter readers.
pub const READER_MAX_LINE: usize = 256 * 1024;

/// Equal as JSON, except that two floating point numbers count as equal when they are within a
/// few units in the last place. The JSON parser does not round every long decimal exactly, so a
/// float that is written and read again can move by one unit; that is a known property of the
/// parser (see the ignored test in the adapter protocol crate), not what this target looks for.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x == y {
                return true;
            }
            match (x.as_f64(), y.as_f64()) {
                (Some(x), Some(y)) if x.is_finite() && y.is_finite() => {
                    (x - y).abs() <= x.abs().max(y.abs()) * 1e-14
                }
                _ => false,
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_value(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| same_value(v, w)))
        }
        _ => a == b,
    }
}

/// Decode `params` as `T`. What decodes must serialise to a value that decodes to the same value.
fn typed_roundtrip<T: Serialize + DeserializeOwned>(params: &oxidepm_adapter_proto::Params) {
    if let Ok(value) = from_params::<T>(params) {
        let first = serde_json::to_value(&value).expect("a decoded value serialises");
        let map = match first.clone() {
            Value::Object(m) => m,
            other => panic!("a params type serialised to {other}"),
        };
        let again: T = from_params(&map).expect("a serialised value decodes again");
        let second = serde_json::to_value(&again).expect("it serialises again");
        assert!(
            same_value(&first, &second),
            "params roundtrip of {}: {first} is not {second}",
            std::any::type_name::<T>()
        );
    }
}

fn every_params_type(params: &oxidepm_adapter_proto::Params) {
    typed_roundtrip::<InitializeParams>(params);
    typed_roundtrip::<InitializeResult>(params);
    typed_roundtrip::<PrepareParams>(params);
    typed_roundtrip::<PrepareResult>(params);
    typed_roundtrip::<StepDone>(params);
    typed_roundtrip::<PlanParams>(params);
    typed_roundtrip::<PlanResult>(params);
    typed_roundtrip::<InvokeParams>(params);
    typed_roundtrip::<InvokeResult>(params);
    typed_roundtrip::<EventParams>(params);
    typed_roundtrip::<LogBatchData>(params);
    typed_roundtrip::<CancelParams>(params);
    typed_roundtrip::<HostRequestParams>(params);
    typed_roundtrip::<HostRequestResult>(params);
    typed_roundtrip::<AuditNoteParams>(params);
    typed_roundtrip::<InvokeOutputParams>(params);
}

/// Decode one frame from bytes and push it through every message type the daemon uses. A frame
/// that decodes must encode to a line that decodes to the same frame.
pub fn proto_frame(data: &[u8]) {
    let data = &data[..data.len().min(MAX_INPUT)];
    if let Ok(frame) = parse_frame(data) {
        let line = frame.encode();
        assert_eq!(
            line.last(),
            Some(&b'\n'),
            "an encoded frame ends in a newline"
        );
        assert!(
            !line[..line.len() - 1].contains(&b'\n'),
            "an encoded frame is one line"
        );
        let again = parse_frame(&line[..line.len() - 1]).expect("an encoded frame decodes");
        assert!(
            same_value(&again.to_value(), &frame.to_value()),
            "frame roundtrip: {again:?} is not {frame:?}"
        );
        let _ = frame.method();
        let _ = frame.encode_limited(READER_MAX_LINE);
        match &frame {
            Frame::Request { params, .. } | Frame::Notification { params, .. } => {
                every_params_type(params)
            }
            Frame::Response { result, .. } => every_params_type(result),
            Frame::Error { error, .. } => {
                let _ = error.name();
            }
        }
    }
    // the same bytes as a bare params object
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(data) {
        every_params_type(&map);
    }
}

/// How the stream is cut: the chunk sizes the reader is given, in turn, and the buffer size
/// of the wrapping reader.
struct Cuts {
    sizes: [usize; 4],
    buffer: usize,
}

/// Split the input into the cut schedule (5 bytes) and the stream.
fn split_cuts(data: &[u8]) -> (Cuts, &[u8]) {
    let head = data.len().min(5);
    let mut h = [1u8; 5];
    h[..head].copy_from_slice(&data[..head]);
    let size = |b: u8| 1 + (b as usize) * (b as usize);
    (
        Cuts {
            sizes: [size(h[0]), size(h[1]), size(h[2]), size(h[3])],
            buffer: size(h[4]),
        },
        &data[head..],
    )
}

/// An async reader that hands out its bytes in the given chunk sizes.
struct Chunked<'a> {
    data: &'a [u8],
    pos: usize,
    sizes: Vec<usize>,
    turn: usize,
}

impl AsyncRead for Chunked<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let size = self.sizes[self.turn % self.sizes.len()];
        self.turn += 1;
        let n = size.min(self.data.len() - self.pos).min(buf.remaining());
        let start = self.pos;
        buf.put_slice(&self.data[start..start + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

thread_local! {
    static RUNTIME: RefCell<Option<tokio::runtime::Runtime>> = const { RefCell::new(None) };
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    RUNTIME.with(|slot| {
        let mut slot = slot.borrow_mut();
        let runtime = slot.get_or_insert_with(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime")
        });
        runtime.block_on(future)
    })
}

/// What the reader reports for a stream, as comparable text, and the largest buffer it held.
async fn read_all_async(stream: &[u8], sizes: Vec<usize>, buffer: usize) -> Vec<String> {
    let source = Chunked {
        data: stream,
        pos: 0,
        sizes,
        turn: 0,
    };
    let mut reader =
        AsyncFrameReader::new(BufReader::with_capacity(buffer, source), READER_MAX_LINE);
    let mut out = Vec::new();
    loop {
        let step = reader
            .read_step()
            .await
            .expect("an in-memory read does not fail");
        assert!(
            reader.assembler().buffered() <= READER_MAX_LINE,
            "the line buffer holds more than the limit"
        );
        assert!(
            reader.assembler().peak_capacity() <= READER_MAX_LINE,
            "the line buffer grew past the limit"
        );
        if let Some(event) = step.event {
            let done = matches!(event, Read::Eof);
            out.push(format!("{event:?}"));
            if done {
                return out;
            }
        }
    }
}

fn read_all_sync(stream: &[u8], buffer: usize) -> Vec<String> {
    let mut reader = FrameReader::new(
        std::io::BufReader::with_capacity(buffer, stream),
        READER_MAX_LINE,
    );
    let mut out = Vec::new();
    loop {
        let event = reader
            .read_frame()
            .expect("an in-memory read does not fail");
        let done = matches!(event, Read::Eof);
        out.push(format!("{event:?}"));
        if done {
            return out;
        }
    }
}

/// Feed a stream to the bounded line reader cut in different places. The first five bytes of the
/// input choose the cuts. The frames, protocol violations, overflows and the cut-off end must be
/// the same however the bytes arrive, and the buffer must never pass the line limit.
pub fn proto_reader(data: &[u8]) {
    let data = &data[..data.len().min(MAX_INPUT)];
    let (cuts, stream) = split_cuts(data);
    // the whole stream in one piece is the reference
    let whole = block_on(read_all_async(stream, vec![usize::MAX / 2], MAX_INPUT + 1));
    let cut = block_on(read_all_async(stream, cuts.sizes.to_vec(), cuts.buffer));
    assert_eq!(
        whole, cut,
        "the reader result depends on where the stream is cut"
    );
    let single = block_on(read_all_async(stream, vec![1], 1));
    assert_eq!(
        whole, single,
        "the reader result differs for one byte at a time"
    );
    let blocking = read_all_sync(stream, cuts.buffer);
    assert_eq!(
        whole, blocking,
        "the blocking and the async reader disagree"
    );

    // the assembler on its own, fed in the cut sizes
    let mut asm = LineAssembler::new(READER_MAX_LINE);
    let mut rest = stream;
    let mut turn = 0;
    while !rest.is_empty() {
        let size = cuts.sizes[turn % cuts.sizes.len()].min(rest.len());
        turn += 1;
        let mut piece = &rest[..size];
        rest = &rest[size..];
        while !piece.is_empty() {
            let (used, _) = asm.feed(piece);
            assert!(
                used > 0 && used <= piece.len(),
                "the assembler must consume input"
            );
            piece = &piece[used..];
            assert!(asm.buffered() <= READER_MAX_LINE);
        }
    }
    let _ = asm.finish();
}

/// The context a daemon of a current version validates with.
fn ctx(strict: bool) -> ValidateCtx<'static> {
    let mut ctx = ValidateCtx::new(semver::Version::new(0, 5, 0));
    if !strict {
        ctx.signed_by_embedded_key = true;
        ctx.allow_reserved_name = true;
    }
    ctx
}

/// Replace one value in the manifest with a value taken from another place in it, so that the
/// copy differs in the way a new release would.
fn mutated(manifest: &Manifest, data: &[u8]) -> Option<Manifest> {
    let mut value = serde_json::to_value(manifest).ok()?;
    let mut paths = Vec::new();
    collect_paths(&value, &mut Vec::new(), &mut paths);
    if paths.is_empty() {
        return None;
    }
    let pick = |i: usize| -> usize {
        data.get(i).copied().unwrap_or(0) as usize
            | (data.get(i + 1).copied().unwrap_or(0) as usize) << 8
    };
    let target = paths[pick(0) % paths.len()].clone();
    let source = paths[pick(2) % paths.len()].clone();
    let donor = lookup(&value, &source)?.clone();
    *lookup_mut(&mut value, &target)? = donor;
    serde_json::from_value(value).ok()
}

fn collect_paths(value: &Value, here: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    out.push(here.clone());
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                here.push(k.clone());
                collect_paths(v, here, out);
                here.pop();
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                here.push(i.to_string());
                collect_paths(v, here, out);
                here.pop();
            }
        }
        _ => {}
    }
}

fn lookup<'a>(value: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(value, |v, key| match v {
        Value::Object(m) => m.get(key),
        Value::Array(a) => a.get(key.parse::<usize>().ok()?),
        _ => None,
    })
}

fn lookup_mut<'a>(value: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    path.iter().try_fold(value, |v, key| match v {
        Value::Object(m) => m.get_mut(key),
        Value::Array(a) => a.get_mut(key.parse::<usize>().ok()?),
        _ => None,
    })
}

/// Parse a manifest and validate it. One that is accepted serialises to a manifest that is
/// accepted again; comparing it with itself shows no growth, and comparing it with a changed copy
/// never panics.
pub fn manifest_parse(data: &[u8]) {
    let data = &data[..data.len().min(MANIFEST_MAX_BYTES + 64)];
    let Ok(manifest) = Manifest::parse(data) else {
        return;
    };
    assert!(
        manifest.grows_over(&manifest).is_empty(),
        "a manifest grows over itself"
    );
    let _ = manifest.permissions.normalized();
    let _ = manifest.permissions.broad_items();
    let _ = manifest.permissions.is_pure_class();
    let _ = manifest.permissions.requests_live_logs();
    let _ =
        manifest.fingerprint("0000000000000000000000000000000000000000000000000000000000000000");
    if let Some(other) = mutated(
        &manifest,
        data.get(data.len().saturating_sub(4)..).unwrap_or(&[]),
    ) {
        let _ = other.grows_over(&manifest);
        let _ = manifest.grows_over(&other);
        let _ = other.validate(&ctx(true));
    }
    for strict in [true, false] {
        if manifest.validate(&ctx(strict)).is_err() {
            continue;
        }
        let bytes = serde_json::to_vec(&manifest).expect("an accepted manifest serialises");
        if bytes.len() > MANIFEST_MAX_BYTES {
            continue;
        }
        let again = Manifest::parse_validated(&bytes, &ctx(strict))
            .expect("a serialised accepted manifest is accepted again");
        assert_eq!(again, manifest, "manifest roundtrip");
    }
}

fn instants() -> [DateTime<Utc>; 3] {
    [
        "2026-01-01T00:00:00Z".parse().unwrap(),
        "2027-01-01T00:00:00Z".parse().unwrap(),
        "2100-01-01T00:00:00Z".parse().unwrap(),
    ]
}

/// Parse an index. One that is accepted serialises to an index that parses to the same value, and
/// the questions the client asks of it never panic.
pub fn index_parse(data: &[u8]) {
    let data = &data[..data.len().min(INDEX_MAX_BYTES + 64)];
    let Ok(index) = Index::parse(data) else {
        return;
    };
    let bytes = serde_json::to_vec(&index).expect("an accepted index serialises");
    if bytes.len() <= INDEX_MAX_BYTES {
        let again = Index::parse(&bytes).expect("a serialised accepted index is accepted again");
        assert_eq!(again, index, "index roundtrip");
        let twice = serde_json::to_vec(&again).expect("it serialises again");
        assert_eq!(bytes, twice, "the serialised form is stable");
    }
    let daemon = semver::Version::new(0, 5, 0);
    for now in instants() {
        let _ = index.check_fresh(now, None);
        let _ = index.check_fresh(now, Some(u64::MAX));
    }
    for adapter in &index.adapters {
        let _ = index.adapter(&adapter.name);
        let _ = index.offered(
            &adapter.name,
            &oxidepm_adapter_proto::host_target(),
            &daemon,
            &[1],
        );
        let _ = index.latest_offer(&adapter.name, "x86_64-unknown-linux-gnu", &daemon, &[1, 2]);
    }
    for revoked in &index.revoked {
        assert!(index.is_revoked(&revoked.exe_sha256));
    }
}

/// The signing key of the signature targets: fixed, so that the corpus holds valid signatures.
fn test_key() -> (SigningKey, [u8; 8]) {
    (SigningKey::from_bytes(&[7u8; 32]), [1, 2, 3, 4, 5, 6, 7, 8])
}

fn public_key_text() -> String {
    let (key, id) = test_key();
    let mut bytes = Vec::with_capacity(42);
    bytes.extend_from_slice(b"Ed");
    bytes.extend_from_slice(&id);
    bytes.extend_from_slice(key.verifying_key().as_bytes());
    STANDARD.encode(bytes)
}

/// Sign `body` the way minisign does (prehashed, with a trusted comment).
pub fn sign_body(body: &[u8], trusted_comment: &str) -> String {
    let (key, id) = test_key();
    let sig = key.sign(&Blake2b512::digest(body)).to_bytes();
    let mut line = Vec::with_capacity(74);
    line.extend_from_slice(b"ED");
    line.extend_from_slice(&id);
    line.extend_from_slice(&sig);
    let mut global = sig.to_vec();
    global.extend_from_slice(trusted_comment.as_bytes());
    let global = key.sign(&global).to_bytes();
    format!(
        "untrusted comment: test signature\n{}\ntrusted comment: {}\n{}\n",
        STANDARD.encode(line),
        trusted_comment,
        STANDARD.encode(global)
    )
}

/// A signed index to compare against: its body, the signature, and the trusted comment.
pub fn golden_signed() -> (Vec<u8>, String) {
    let body = br#"{"schema":1,"sequence":7,"generated":"2026-11-20T10:00:00Z","expires":"2027-01-20T10:00:00Z","revoked":[],"adapters":[]}"#.to_vec();
    let sig = sign_body(&body, "index sequence=7 generated=2026-11-20T10:00:00Z");
    (body, sig)
}

/// The signature without its first line: the untrusted comment is not covered by the signature.
fn signed_part(sig: &str) -> String {
    sig.split_once('\n')
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_default()
}

/// Input layout: two bytes with the length of the signature text, the signature text, then the
/// signed body. Verification with the fixed key must refuse every input that is not the golden
/// body with the golden signature, and a single flipped byte in either.
pub fn signing_verify(data: &[u8]) {
    let data = &data[..data.len().min(MAX_INPUT)];
    let key = IndexKey::parse(&public_key_text()).expect("the fixed key parses");
    let keys = [key];
    let (golden_body, golden_sig) = golden_signed();
    assert!(
        verify_index(&golden_body, &golden_sig, &keys).is_ok(),
        "the golden signed index verifies"
    );

    let split = match data {
        [a, b, ..] => (*a as usize | (*b as usize) << 8).min(data.len() - 2),
        _ => 0,
    };
    let rest = data.get(2..).unwrap_or(&[]);
    let (sig_bytes, body) = rest.split_at(split.min(rest.len()));
    let sig = String::from_utf8_lossy(sig_bytes);
    if verify_index(body, &sig, &keys).is_ok() {
        assert_eq!(body, &golden_body[..], "a signature accepted another body");
        assert_eq!(
            signed_part(&sig),
            signed_part(&golden_sig),
            "a signature that is not the golden one was accepted"
        );
    }

    // one flipped byte in the body or in the signed part of the signature
    let at = data.iter().fold(0usize, |h, b| {
        h.wrapping_mul(31).wrapping_add(*b as usize + 1)
    });
    let bit = 1u8 << (at % 8);
    let mut body = golden_body.clone();
    let i = at % body.len();
    body[i] ^= bit;
    assert!(
        verify_index(&body, &golden_sig, &keys).is_err(),
        "a flipped body byte at {i} was accepted"
    );
    let mut sig = golden_sig.clone().into_bytes();
    let first_line = sig.iter().position(|b| *b == b'\n').unwrap() + 1;
    let i = first_line + at % (sig.len() - first_line);
    sig[i] ^= bit;
    if let Ok(text) = String::from_utf8(sig) {
        if verify_index(&golden_body, &text, &keys).is_ok() {
            assert_eq!(
                signed_part(&text),
                signed_part(&golden_sig),
                "a flipped signature byte at {i} was accepted"
            );
        }
    }
}
