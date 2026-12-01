# Fuzzing the daemon socket and the adapter protocol

Targets for what the daemon reads from `daemon.sock`, the terminal session socket, and the adapter protocol (frames, manifests, the catalogue index and its signature). This crate
is not part of the main workspace, so normal builds, tests and the minimum Rust version check
never build it.

| Target | What it feeds |
| --- | --- |
| `ipc_line` | one request line through `classify_line` (the protocol gate, then the envelope) |
| `ipc_frames` | a byte stream through the server's line framing over a socket pair (line limit, cut-off lines, several lines, the lower limit for AI callers) |
| `ipc_request` | `Request`, `Envelope`, `AdapterRequest`, `Response` and `ResponseEnvelope` parsed straight from bytes; whatever parses must serialise and parse again |
| `session_line` | the lines of the session socket (`ClientLine`, `ServerLine`) |
| `proto_frame` | one adapter frame, and the same bytes as a bare params object, through every message type the daemon uses; a frame that decodes must encode to a line that decodes to the same frame |
| `proto_reader` | a stream cut at different places (the first five bytes choose the cuts) through the bounded line reader, async and blocking, with the 256 KiB line limit; frames, violations and overflows must not depend on the cuts, and the buffer must stay within the limit |
| `manifest_parse` | `Manifest::parse` and validation with default contexts; an accepted manifest serialises to one that is accepted again, a manifest never grows over itself, and a changed copy never panics the comparison |
| `index_parse` | `Index::parse`; an accepted index serialises to one that parses to the same value, and the freshness and offer queries never panic |
| `signing_verify` | `verify_index` with a fixed test key (input: two bytes of signature length, the signature, the body); only the golden signed index may verify, and one flipped byte in it must not |

The seed corpus in `corpus/` is built from real requests, the golden frames of the adapter protocol,
the adapter manifests and a signed index (`cargo run --bin smoke -- --write-seeds --adapters DIR`
rewrites it; `DIR` is a checkout of the adapters repository, left out when you have none). Keep
unrelated seed files out of a rewrite with `git checkout`.

## Stable run (no extra tools)

    fuzz/smoke.sh 10

Feeds the corpus, then mutated and random inputs, to every target for 10 seconds each. A panic or an
input that takes more than 5 seconds fails the run and is saved under `fuzz/artifacts/<target>/`.

## Coverage-guided run (nightly and cargo-fuzz)

    cargo install cargo-fuzz
    cargo +nightly fuzz run --features libfuzzer ipc_request -- -max_total_time=300

A longer campaign on the adapter protocol, one target after another (single threaded, so it
leaves the machine free for other work):

    for t in proto_frame proto_reader manifest_parse index_parse signing_verify; do
      cargo +nightly fuzz run --features libfuzzer $t -- -max_total_time=3600 -max_len=1048576
    done

`proto_reader` and `proto_frame` take inputs up to 1 MiB, so pass `-max_len=1048576`.

`cargo test` in this directory runs every seed through its target.

## When something crashes

Minimise the input (`cargo +nightly fuzz tmin`), add it as a test next to the code it broke, and fix
the code. Keep the minimised input in that test, not in `corpus/`.
