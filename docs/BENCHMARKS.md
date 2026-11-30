# Benchmarks

The harness in `bench/` measures OxidePM on one Linux host, offline. It reads `/proc`, talks to the daemon only over Unix sockets and never opens an IP socket. It is not part of `cargo test` or CI.

## What it measures

| Scenario | Definition |
| --- | --- |
| Idle cost | Daemon `VmRSS` and CPU at 1 Hz after a warm-up, with 0 apps and with each requested count of apps. CPU is 100 times CPU seconds per elapsed second, so 100 is one logical CPU. Overhead per app is the difference to the empty daemon divided by the app count. Proportional set size is read at the start and end as a sharing check. |
| Fleet start | A fresh registry, then `oxidepm start <config>` for N apps. The timer starts just before the CLI is spawned and stops at the last first valid reply from the N distinct apps. The CLI exit time is recorded separately. |
| Status | `oxidepm status --json` as a CLI round trip, and the `status_snapshot` request over the socket, with N apps running. |
| Manual restart | `oxidepm restart` for one healthy app, timed to the first valid reply of the replacement. The old process must be gone by the end. |
| Crash recovery | One `SIGKILL` through a pidfd, sent after the process identity (pid plus start ticks) was rechecked, timed to the first valid reply of the replacement. Each trial uses a fresh registration, so the first restart delay applies and no earlier backoff changes the sample. The result includes OxidePM's own restart delay. |

All times use `CLOCK_MONOTONIC`. The first run of each timed scenario is a warm-up: it is kept in the raw data and left out of the aggregates.

## Workload and probe

Every app is the same small native program, `bench/fixture.rs`, built with `rustc -O` at the start of a run. It has no threads and no child processes, writes nothing while idle and listens on its own Unix socket. A connection returns one JSON line with the run token, the app id, its pid and a nonce chosen at process start. A separate probe in the harness connects to each socket every 2 ms for one app and every 5 ms for fleets, on an absolute schedule. A reply counts only if the run token and app id match and the nonce is not one of the old identities, so a stale reply or a recycled pid is never accepted. Probe overruns and rejected observations are recorded in each trial.

Each scenario uses its own private home: `HOME`, `XDG_*` and `OXIDEPM_HOME` are fresh directories under `--work`, and the environment is reduced to a short `PATH`. The harness signals only processes whose identity it observed itself, and stops its daemons and fixtures at the end of every run.

## Running it

Build the release binaries first, then run the harness with Python 3.9 or newer (standard library only):

```sh
cargo build --release -p oxidepm -p oxidepmd
python3 bench/bench.py --bin-dir target/release --work /var/tmp/oxbench --out results --smoke
```

`--work` must be a short directory on disk. It cannot be under `/tmp` or `/dev/shm`, and Unix socket paths limit its length. `--out` receives the results. `--smoke` is a quick run (scales 1 and 3, two trials, a few seconds of idle sampling) for checking the setup. Without it the defaults follow a full method: scales `1,10` (set `--scales 1,10,100` for 100 apps), ten fleet starts, ten restarts, ten crashes, three idle blocks with 60 s warm-up and 120 s of sampling. Options:

| Option | Meaning |
| --- | --- |
| `--scales` | Comma list of app counts. |
| `--trials`, `--restarts`, `--crashes`, `--status-samples` | Samples after the warm-up. |
| `--idle-blocks`, `--idle-warm`, `--idle-seconds` | Idle blocks use a fresh daemon each. |
| `--manager-cpus`, `--probe-cpus` | CPU lists. The daemon and its apps run under `taskset`, and the harness pins itself. |
| `--seed` | Seeds run tokens and the order of the runs. It is recorded in the manifest. |

Run on a quiet host. Pin the manager and the probe to different CPUs, keep other heavy work off the machine, and read the manifest before comparing two results.

## Results

The output directory holds:

- `manifest.json`: schema version, binary and fixture digests, version, kernel, CPU model and count, memory, governor, affinity and all settings. It contains no local paths and no environment values.
- `trials.jsonl`: one JSON object per trial, warm-ups included and marked, failures included with their reason.
- `summary.json`: the aggregates. Latencies give the valid and failed counts, median, quartiles, minimum and maximum. The 95th percentile (nearest rank) is given only from 40 valid samples. Idle results give the median of the block summaries with the minimum and maximum.
- `summary.txt`: the same numbers as a plain table.

Failures and timeouts stay in the counts. The exit status is 1 if any trial other than a warm-up failed.

## Limits

The harness runs on the host it is given. A run supports claims about that host and configuration only, and a native aarch64 run needs its own results. Results from a shared or virtual machine are noisy; label them as such. Only OxidePM is driven today.

## Checking the harness

```sh
python3 -I -m unittest discover -s bench -p 'test_*.py'
```

The tests use no network and no OxidePM binaries. They cover the statistics, the `/proc` parsing, the probe's handling of stale, foreign and malformed replies, the fixture, the aggregates and the argument checks.
