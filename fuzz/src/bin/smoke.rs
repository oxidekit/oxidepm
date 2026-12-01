//! Bounded fuzz run on stable Rust: feeds every corpus file, then mutated and generated inputs,
//! through the same entry points as the coverage-guided targets.
//!
//! usage: smoke [--seconds N] [--target NAME] [--write-seeds [--adapters DIR]] [--corpus DIR]
//!              [--artifacts DIR]
//!
//! A panic or an input that takes longer than a few seconds is a failure: the input is written to
//! the artifacts directory and the exit code is 1.

use oxidepm_core::{AppSpec, Runtime, Selector};
use oxidepm_ipc::{Envelope, Request};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SLOW_INPUT: Duration = Duration::from_secs(5);

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const TOKENS: &[&str] = &[
    "{",
    "}",
    "[",
    "]",
    "\"",
    ":",
    ",",
    "\n",
    "\r\n",
    "\\u0000",
    "\\ud800",
    "null",
    "true",
    "-1",
    "18446744073709551615",
    "4294967296",
    "1e999",
    "\"protocol\"",
    "\"request\"",
    "\"request_id\"",
    "\"actor\":\"ai:x\"",
    "\"type\":\"start\"",
    "\"type\":\"adapter\"",
    "\"op\":\"invoke\"",
    "\"by\":\"all\"",
    "\"by\":\"id\"",
    "\"spec\"",
    "\"mode\"",
    "\"selector\"",
];

fn mutate(rng: &mut Rng, seed: &[u8], pool: &[Vec<u8>]) -> Vec<u8> {
    let mut out = seed.to_vec();
    for _ in 0..1 + rng.below(6) {
        match rng.below(9) {
            0 if !out.is_empty() => {
                let i = rng.below(out.len());
                out[i] ^= 1 << rng.below(8);
            }
            1 if !out.is_empty() => {
                let i = rng.below(out.len());
                out[i] = rng.next() as u8;
            }
            2 => {
                let i = rng.below(out.len() + 1);
                out.insert(i, rng.next() as u8);
            }
            3 if !out.is_empty() => {
                let i = rng.below(out.len());
                out.remove(i);
            }
            4 => {
                let n = rng.below(out.len() + 1);
                out.truncate(n);
            }
            5 => {
                let t = TOKENS[rng.below(TOKENS.len())].as_bytes();
                let i = rng.below(out.len() + 1);
                out.splice(i..i, t.iter().copied());
            }
            6 if !pool.is_empty() => {
                let other = &pool[rng.below(pool.len())];
                let a = rng.below(out.len() + 1);
                let b = rng.below(other.len() + 1);
                out.truncate(a);
                out.extend_from_slice(&other[b..]);
            }
            7 if !out.is_empty() => {
                let a = rng.below(out.len());
                let n = rng.below(out.len() - a + 1).min(64);
                let chunk = out[a..a + n].to_vec();
                let times = 1 + rng.below(40);
                let at = rng.below(out.len() + 1);
                for _ in 0..times {
                    out.splice(at..at, chunk.iter().copied());
                }
            }
            8 => {
                // a long line, or a newline in the middle
                let n = rng.below(6000);
                let at = rng.below(out.len() + 1);
                out.splice(at..at, std::iter::repeat_n(b'a', n));
                if rng.below(2) == 0 {
                    out.push(b'\n');
                }
            }
            _ => {}
        }
        if out.len() > 70_000 {
            out.truncate(70_000);
        }
    }
    out
}

fn random_bytes(rng: &mut Rng) -> Vec<u8> {
    let n = rng.below(300);
    (0..n).map(|_| rng.next() as u8).collect()
}

fn read_corpus(dir: &Path) -> Vec<Vec<u8>> {
    let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    files
        .into_iter()
        .filter(|p| p.is_file())
        .filter_map(|p| std::fs::read(p).ok())
        .collect()
}

fn run_one(name: &str, f: fn(&[u8]), input: &[u8], artifacts: &Path) -> bool {
    let started = Instant::now();
    let result = catch_unwind(AssertUnwindSafe(|| f(input)));
    let slow = started.elapsed() > SLOW_INPUT;
    if result.is_ok() && !slow {
        return true;
    }
    let mut hasher = DefaultHasher::new();
    input.hash(&mut hasher);
    let kind = if result.is_err() { "crash" } else { "slow" };
    let dir = artifacts.join(name);
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{kind}-{:016x}", hasher.finish()));
    let _ = std::fs::write(&path, input);
    eprintln!("{name}: {kind}, input saved to {}", path.display());
    false
}

fn write_seeds(corpus: &Path) {
    let envelope = |id: &str, request: Request| {
        let mut e = Envelope::new(id, request);
        e.actor = Some("human:cli".into());
        serde_json::to_vec(&e).unwrap()
    };
    let spec = AppSpec::new(
        "web".into(),
        Runtime::CMD,
        "sleep".into(),
        PathBuf::from("/srv/web"),
    );
    let mut with_args = spec.clone();
    with_args.args = vec!["300".into()];
    with_args.env.insert("PORT".into(), "8080".into());
    let mut dry = Envelope::new("r-dry", Request::Status);
    dry.dry_run = true;
    dry.reveal = true;
    let requests: Vec<(&str, Vec<u8>)> = vec![
        ("hello", envelope("r1", Request::Hello { client: "oxidepm 0.5.0".into() })),
        ("ping", envelope("r2", Request::Ping)),
        ("status", envelope("r3", Request::Status)),
        ("status_snapshot", envelope("r4", Request::StatusSnapshot)),
        ("start", envelope("r5", Request::Start { spec: spec.clone() })),
        ("start_args", envelope("r6", Request::Start { spec: with_args.clone() })),
        (
            "start_batch",
            envelope("r7", Request::StartBatch { specs: vec![spec, with_args] }),
        ),
        ("stop_all", envelope("r8", Request::Stop { selector: Selector::All })),
        ("stop_id", envelope("r9", Request::Stop { selector: Selector::ById(3) })),
        (
            "restart_name",
            envelope("r10", Request::Restart { selector: Selector::ByName("web".into()) }),
        ),
        (
            "delete_tag",
            envelope("r11", Request::Delete { selector: Selector::ByTag("api".into()) }),
        ),
        ("show", envelope("r12", Request::Show { selector: Selector::ById(1) })),
        ("dry_run", serde_json::to_vec(&dry).unwrap()),
        (
            "hold",
            envelope(
                "r13",
                Request::SetHold {
                    app: Selector::ByName("web".into()),
                    reason: "maintenance".into(),
                    expires: Some("2030-01-01T00:00:00Z".into()),
                    gate_crash_restarts: true,
                },
            ),
        ),
        (
            "old_client_ping",
            serde_json::to_vec(&serde_json::json!({"type": "ping"})).unwrap(),
        ),
        (
            "approval_request",
            br#"{"protocol":2,"request_id":"a1","request":{"type":"approval.request","kind":"adapter","subject":"example","purpose":"install it"}}"#.to_vec(),
        ),
        (
            "adapter_list",
            br#"{"protocol":2,"request_id":"a2","request":{"type":"adapter","op":"list"}}"#.to_vec(),
        ),
        (
            "adapter_info",
            br#"{"protocol":2,"request_id":"a3","request":{"type":"adapter","op":"info","name":"example"}}"#.to_vec(),
        ),
        (
            "future_protocol",
            br#"{"protocol":99,"request_id":"a4","request":{"type":"something_new"}}"#.to_vec(),
        ),
    ];
    let sessions: Vec<(&str, &[u8])> = vec![
        ("attach", br#"{"op":"attach","token":"abc123","tty":true}"#),
        ("attach_plain", br#"{"op":"attach","token":"abc123"}"#),
        ("winch", br#"{"op":"winch"}"#),
        ("done", br#"{"event":"done","exit_code":0}"#),
        (
            "done_message",
            br#"{"event":"done","exit_code":2,"message":"stopped"}"#,
        ),
        (
            "error",
            br#"{"event":"error","code":"bad_request","message":"no"}"#,
        ),
    ];
    let put = |target: &str, name: &str, bytes: &[u8]| {
        let dir = corpus.join(target);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), bytes).unwrap();
    };
    for (name, bytes) in &requests {
        put("ipc_line", name, bytes);
        put("ipc_request", name, bytes);
        // the request alone, without its envelope
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) {
            if let Some(r) = v.get("request") {
                put(
                    "ipc_request",
                    &format!("{name}_bare"),
                    &serde_json::to_vec(r).unwrap(),
                );
            }
        }
        let mut framed = bytes.clone();
        framed.push(b'\n');
        put("ipc_frames", name, &framed);
    }
    // several lines on one connection, and a line cut off by the end of the stream
    let mut many = Vec::new();
    for (_, bytes) in requests.iter().take(6) {
        many.extend_from_slice(bytes);
        many.push(b'\n');
    }
    put("ipc_frames", "pipelined", &many);
    let mut cut = requests[4].1.clone();
    cut.truncate(cut.len() / 2);
    put("ipc_frames", "cut_off", &cut);
    let mut long = vec![b'a'; 5000];
    long.push(b'\n');
    long.extend_from_slice(&requests[1].1);
    long.push(b'\n');
    put("ipc_frames", "long_line", &long);
    for (name, bytes) in &sessions {
        put("session_line", name, bytes);
    }
}

/// Seeds for the adapter protocol targets: the golden frames, manifests (the adapters repository
/// when `--adapters` names it), a signed index, and edge cases.
fn write_proto_seeds(corpus: &Path, adapters: Option<&Path>) {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let golden = here.join("../crates/oxidepm-adapter-proto/tests/golden");
    let put = |target: &str, name: &str, bytes: &[u8]| {
        let dir = corpus.join(target);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), bytes).unwrap();
    };
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut names: Vec<PathBuf> = std::fs::read_dir(&golden)
        .expect("the golden directory")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    names.sort();
    for path in names {
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let line = serde_json::to_vec(&value).unwrap();
        put("proto_frame", &stem, &line);
        if let Some(p) = value.get("params").or(value.get("result")) {
            put(
                "proto_frame",
                &format!("{stem}.params"),
                &serde_json::to_vec(p).unwrap(),
            );
        }
        lines.push(line);
    }
    // the reader targets: five bytes of cut schedule, then the stream
    let stream = |schedule: [u8; 5], body: &[u8]| {
        let mut v = schedule.to_vec();
        v.extend_from_slice(body);
        v
    };
    let mut all = Vec::new();
    for l in &lines {
        all.extend_from_slice(l);
        all.push(b'\n');
    }
    put(
        "proto_reader",
        "golden_whole",
        &stream([255, 255, 255, 255, 255], &all),
    );
    put(
        "proto_reader",
        "golden_small_cuts",
        &stream([1, 2, 3, 4, 1], &all),
    );
    put(
        "proto_reader",
        "golden_bytewise",
        &stream([0, 0, 0, 0, 0], &all),
    );
    put(
        "proto_reader",
        "golden_cut_off",
        &stream([7, 9, 3, 11, 5], &all[..all.len() - 9]),
    );
    let mut long = vec![b'a'; 300 * 1024];
    long.push(b'\n');
    long.extend_from_slice(&lines[0]);
    long.push(b'\n');
    put(
        "proto_reader",
        "long_line_300k",
        &stream([200, 13, 100, 1, 50], &long),
    );
    let mut exact = br#"{"jsonrpc":"2.0","method":"x","params":{"a":""#.to_vec();
    exact.resize(256 * 1024 - 2, b'a');
    exact.extend_from_slice(b"\"}}\n");
    put(
        "proto_reader",
        "line_at_limit",
        &stream([100, 100, 100, 100, 100], &exact),
    );
    let mut edge: Vec<u8> = Vec::new();
    edge.extend_from_slice(b"\n\n   \n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":1}\r\n[]\n");
    edge.extend_from_slice(b"\xff\xfe\n{\"a\":\x00}\n");
    edge.extend_from_slice(br#"{"jsonrpc":"2.0","id":18446744073709551616,"result":{}}"#);
    edge.extend_from_slice(
        b"\n{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-1,\"message\":\"m\"}}",
    );
    put(
        "proto_reader",
        "edge_lines",
        &stream([3, 5, 7, 9, 2], &edge),
    );
    // the frame target: odd frames
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let odd: Vec<(&str, Vec<u8>)> = vec![
        (
            "deep_nesting",
            format!(r#"{{"jsonrpc":"2.0","method":"event","params":{{"a":{deep}}}}}"#).into_bytes(),
        ),
        (
            "huge_number",
            br#"{"jsonrpc":"2.0","id":1,"result":{"n":1e999,"m":123456789012345678901234567890}}"#
                .to_vec(),
        ),
        (
            "max_id",
            br#"{"jsonrpc":"2.0","id":18446744073709551615,"method":"ping","params":{}}"#.to_vec(),
        ),
        (
            "duplicate_keys",
            br#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping","method":"pong","params":{}}"#
                .to_vec(),
        ),
        (
            "invalid_utf8",
            b"{\"jsonrpc\":\"2.0\",\"method\":\"p\xff\"}".to_vec(),
        ),
        (
            "nul_byte",
            b"{\"jsonrpc\":\"2.0\",\"method\":\"p\x00\"}".to_vec(),
        ),
        ("batch", br#"[{"jsonrpc":"2.0","method":"ping"}]"#.to_vec()),
        (
            "lone_surrogate",
            br#"{"jsonrpc":"2.0","method":"ping","params":{"s":"\ud800"}}"#.to_vec(),
        ),
    ];
    for (name, bytes) in &odd {
        put("proto_frame", name, bytes);
        put(
            "proto_reader",
            &format!("odd_{name}"),
            &stream([5, 5, 5, 5, 5], &[bytes.as_slice(), b"\n"].concat()),
        );
    }
    let mut big = br#"{"jsonrpc":"2.0","method":"event","params":{"x":""#.to_vec();
    big.resize(300 * 1024, b'a');
    big.extend_from_slice(b"\"}}");
    put("proto_frame", "line_300k", &big);

    // manifests
    let mut manifests: Vec<(String, Vec<u8>)> = Vec::new();
    if let Some(root) = adapters {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
            .expect("the adapters directory")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        dirs.sort();
        for dir in dirs {
            if let Ok(bytes) = std::fs::read(dir.join("manifest.json")) {
                manifests.push((
                    dir.file_name().unwrap().to_string_lossy().to_string(),
                    bytes,
                ));
            }
        }
    }
    let example = serde_json::json!({
        "schema": 1, "name": "runtime-demo", "version": "0.1.0", "kind": "tool",
        "summary": "Run demo apps.", "description": "Provides the demo runtime.\nIt returns steps and a plan.",
        "tags": ["runtime"], "protocol": [1], "min_daemon": "0.4.0", "exec": "bin/runtime-demo",
        "provides": {"runtimes": ["demo"], "verbs": [{"name": "check", "summary": "Check an app.", "tier": "safe",
            "mode": "relayed", "writes": false, "dry_run": true, "max_runtime_secs": 600, "args_summary": "<dir>"}],
            "serves": [], "programs": ["demo", "demo-build"], "capture_programs": ["demo-build"], "env_set": ["DEMO_MODE"]},
        "permissions": {"host": {"level": "read", "scope": "all"}, "events": [], "env_pass": [],
            "network": {"mode": "none"}, "fs": {"read": ["$STATE"], "write": []}, "spawn": {"mode": "none"},
            "memory_mb": 64, "requires_enforcement": ["network"]}
    });
    manifests.push(("example".into(), serde_json::to_vec(&example).unwrap()));
    for (name, bytes) in &manifests {
        put("manifest_parse", name, bytes);
    }
    let base = manifests.last().unwrap().1.clone();
    let text = String::from_utf8(base.clone()).unwrap();
    put(
        "manifest_parse",
        "deep_nesting",
        format!(r#"{{"schema":1,"name":{deep}}}"#).as_bytes(),
    );
    put(
        "manifest_parse",
        "huge_numbers",
        text.replace("\"memory_mb\":64", "\"memory_mb\":18446744073709551616")
            .as_bytes(),
    );
    put(
        "manifest_parse",
        "negative_numbers",
        text.replace("\"memory_mb\":64", "\"memory_mb\":-1")
            .as_bytes(),
    );
    put(
        "manifest_parse",
        "duplicate_keys",
        text.replace("\"schema\":1,", "\"schema\":1,\"schema\":2,")
            .as_bytes(),
    );
    put(
        "manifest_parse",
        "nul_in_name",
        text.replace("runtime-demo", "runtime\\u0000demo")
            .as_bytes(),
    );
    let mut bad_utf8 = base.clone();
    let at = text.find("Run demo").unwrap();
    bad_utf8[at] = 0xff;
    put("manifest_parse", "invalid_utf8", &bad_utf8);
    put("manifest_parse", "empty_object", b"{}");
    put("manifest_parse", "empty", b"");
    let mut oversize = base.clone();
    oversize.truncate(oversize.len() - 1);
    oversize.extend_from_slice(b",\"x\":\"");
    oversize.resize(17 * 1024, b'a');
    oversize.extend_from_slice(b"\"}");
    put("manifest_parse", "over_16k", &oversize);

    // the index and its signature
    let index = br#"{"schema":1,"sequence":42,"generated":"2026-11-20T10:00:00Z","expires":"2027-01-20T10:00:00Z","revoked":[{"exe_sha256":"ee56ee56ee56ee56ee56ee56ee56ee56ee56ee56ee56ee56ee56ee56ee56ee56","reason":"credentials leaked"}],"adapters":[{"name":"notifier","kind":"service","tags":["notifier"],"summary":"Notifications.","description":"Sends a message when an app stops.","releases":[{"version":"0.1.0","released":"2026-11-20","min_daemon":"0.4.0","protocol":[1],"yanked":false,"yank_reason":null,"artifacts":{"x86_64-unknown-linux-gnu":{"url":"https://example.invalid/notifier.tar.gz","size":2200000,"sha256":"ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12","exe_sha256":"cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34cd34"}}}]}]}"#.to_vec();
    put("index_parse", "one_adapter", &index);
    put("index_parse", "empty_catalogue", br#"{"schema":1,"sequence":0,"generated":"2026-11-20T10:00:00Z","expires":"2027-01-20T10:00:00Z","revoked":[],"adapters":[]}"#);
    let itext = String::from_utf8(index.clone()).unwrap();
    put(
        "index_parse",
        "huge_sequence",
        itext
            .replace("\"sequence\":42", "\"sequence\":18446744073709551616")
            .as_bytes(),
    );
    put(
        "index_parse",
        "max_sequence",
        itext
            .replace("\"sequence\":42", "\"sequence\":18446744073709551615")
            .as_bytes(),
    );
    put(
        "index_parse",
        "duplicate_keys",
        itext
            .replace("\"schema\":1,", "\"schema\":1,\"schema\":1,")
            .as_bytes(),
    );
    put(
        "index_parse",
        "bad_date",
        itext
            .replace("2026-11-20T10:00:00Z", "2026-13-40T10:00:00Z")
            .as_bytes(),
    );
    put(
        "index_parse",
        "http_url",
        itext.replace("https://", "http://").as_bytes(),
    );
    put(
        "index_parse",
        "deep_nesting",
        format!(r#"{{"schema":1,"adapters":{deep}}}"#).as_bytes(),
    );
    let mut bad = index.clone();
    bad[40] = 0xff;
    put("index_parse", "invalid_utf8", &bad);
    put("index_parse", "nul", &[index.as_slice(), b"\x00"].concat());

    let signed = |body: &[u8], sig: &str| {
        let mut v = (sig.len() as u16).to_le_bytes().to_vec();
        v.extend_from_slice(sig.as_bytes());
        v.extend_from_slice(body);
        v
    };
    let (body, sig) = oxidepm_fuzz::golden_signed();
    put("signing_verify", "golden", &signed(&body, &sig));
    let mut flipped = body.clone();
    flipped[20] ^= 1;
    put("signing_verify", "flipped_body", &signed(&flipped, &sig));
    put("signing_verify", "empty_signature", &signed(&body, ""));
    put("signing_verify", "empty", b"");
    let other = oxidepm_fuzz::sign_body(&body, "index sequence=8 generated=2026-11-20T10:00:00Z");
    put("signing_verify", "other_comment", &signed(&body, &other));
    let wrong_len = sig.replace("ED", "Ed");
    put(
        "signing_verify",
        "legacy_marker",
        &signed(&body, &wrong_len),
    );
}

fn main() {
    let mut seconds = 5u64;
    let mut only: Option<String> = None;
    let mut seeds = false;
    let mut adapters: Option<PathBuf> = None;
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut corpus = here.join("corpus");
    let mut artifacts = here.join("artifacts");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--seconds" => {
                seconds = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("--seconds N")
            }
            "--target" => only = args.next(),
            "--write-seeds" => seeds = true,
            "--corpus" => corpus = PathBuf::from(args.next().expect("--corpus DIR")),
            "--adapters" => adapters = args.next().map(PathBuf::from),
            "--artifacts" => artifacts = PathBuf::from(args.next().expect("--artifacts DIR")),
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    if seeds {
        write_seeds(&corpus);
        write_proto_seeds(&corpus, adapters.as_deref());
        return;
    }
    std::panic::set_hook(Box::new(|info| eprintln!("panic: {info}")));
    let mut failed = false;
    for (name, f) in oxidepm_fuzz::TARGETS {
        if only.as_deref().is_some_and(|o| o != *name) {
            continue;
        }
        let seeds = read_corpus(&corpus.join(name));
        assert!(
            !seeds.is_empty(),
            "no corpus for {name} in {}",
            corpus.display()
        );
        let mut ok = true;
        for seed in &seeds {
            ok &= run_one(name, *f, seed, &artifacts);
        }
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ name.len() as u64);
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut count = 0u64;
        while Instant::now() < deadline {
            let input = if rng.below(10) == 0 {
                random_bytes(&mut rng)
            } else {
                let seed = &seeds[rng.below(seeds.len())];
                mutate(&mut rng, seed, &seeds)
            };
            ok &= run_one(name, *f, &input, &artifacts);
            count += 1;
        }
        println!(
            "{name}: {} corpus inputs and {count} generated inputs, {}",
            seeds.len(),
            if ok { "ok" } else { "FAILED" }
        );
        failed |= !ok;
    }
    if failed {
        std::process::exit(1);
    }
}
