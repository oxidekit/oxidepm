#!/usr/bin/env bash
# Bounded fuzz run on stable Rust. usage: fuzz/smoke.sh [seconds per target, default 10]
# Needs no nightly toolchain and no cargo-fuzz. Crashing inputs land in fuzz/artifacts/.
set -eu
cd "$(dirname "$0")"
exec cargo run --release --locked --bin smoke -- --seconds "${1:-10}"
