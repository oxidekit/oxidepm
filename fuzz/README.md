# Fuzzing the daemon socket

Targets for what the daemon reads from `daemon.sock` and the terminal session socket. This crate
is not part of the main workspace, so normal builds, tests and the minimum Rust version check
never build it.

| Target | What it feeds |
| --- | --- |
| `ipc_line` | one request line through `classify_line` (the protocol gate, then the envelope) |
| `ipc_frames` | a byte stream through the server's line framing over a socket pair (line limit, cut-off lines, several lines, the lower limit for AI callers) |
| `ipc_request` | `Request`, `Envelope`, `AdapterRequest`, `Response` and `ResponseEnvelope` parsed straight from bytes; whatever parses must serialise and parse again |
| `session_line` | the lines of the session socket (`ClientLine`, `ServerLine`) |

The seed corpus in `corpus/` is built from real requests (`cargo run --bin smoke -- --write-seeds`
rewrites it).

## Stable run (no extra tools)

    fuzz/smoke.sh 10

Feeds the corpus, then mutated and random inputs, to every target for 10 seconds each. A panic or an
input that takes more than 5 seconds fails the run and is saved under `fuzz/artifacts/<target>/`.

## Coverage-guided run (nightly and cargo-fuzz)

    cargo install cargo-fuzz
    cargo +nightly fuzz run --features libfuzzer ipc_request -- -max_total_time=300

## When something crashes

Minimise the input (`cargo +nightly fuzz tmin`), add it as a test next to the code it broke, and fix
the code. Keep the minimised input in that test, not in `corpus/`.
