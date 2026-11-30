// Benchmark fixture: a silent app with one pathname Unix socket.
//
// usage: fixture <socket-path> <app-id> <run-token>
//
// Every connection gets one JSON line with the run token, the app id, the
// process id and a nonce chosen once at process start. A new launch removes
// a stale socket path first, so a killed predecessor cannot block it.
// The program has no children, no threads and writes nothing while idle.

use std::io::Write;
use std::os::unix::net::UnixListener;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: fixture <socket-path> <app-id> <run-token>");
        std::process::exit(2);
    }
    let (path, app, run) = (&args[1], &args[2], &args[3]);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let nonce = format!("{:x}{:x}", nanos, pid);
    let _ = std::fs::remove_file(path);
    let listener = match UnixListener::bind(path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot bind {path}: {e}");
            std::process::exit(1);
        }
    };
    let reply = format!(
        "{{\"run\":\"{run}\",\"app\":\"{app}\",\"pid\":{pid},\"nonce\":\"{nonce}\"}}\n"
    );
    for conn in listener.incoming() {
        if let Ok(mut c) = conn {
            let _ = c.write_all(reply.as_bytes());
        }
    }
}
