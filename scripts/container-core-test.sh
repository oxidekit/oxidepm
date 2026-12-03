#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "Usage: $0 <private-work-directory> <cargo-target-directory>" >&2
    exit 2
fi

lane=${OXIDEPM_DOCKER_LANE:-core}
case "$lane" in
    -*|*[!abcdefghijklmnopqrstuvwxyz0123456789-]*)
        echo 'Invalid OXIDEPM_DOCKER_LANE: use lowercase letters, digits and hyphens, starting with a letter or digit.' >&2
        exit 2 ;;
esac

root=$(cd -- "$(dirname -- "$0")/.." && pwd)
umask 077
mkdir -p -- "$1" "$2"
work=$(mktemp -d "$(cd -- "$1" && pwd)/core.XXXXXXXX")
suffix=$(printf '%s' "${work##*.}" | LC_ALL=C tr '[:upper:]' '[:lower:]')
if command -v setfacl >/dev/null; then
    setfacl -k "$work"
fi
export CARGO_TARGET_DIR=$(cd -- "$2" && pwd)
export CARGO_BUILD_JOBS=8 TMPDIR="$work/tmp"
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
mkdir "$TMPDIR"
unset OXIDEPM_HOME OXIDEPM_SOCKET OXIDEPM_ACTOR OXIDEPM_TEST_LANDLOCK_ABI
cd "$root"

scenarios=(fresh-install status reaper hold approval recipe)
timing=(hung_runtime_adapter_does_not_delay_cmd_launches
        session_ends_at_its_time_limit session_ends_when_the_connection_closes)

container_results() {
    local arch=$1 log=$2 failure=$3 scenario line rc=0
    for scenario in "${scenarios[@]}"; do
        line=$(awk -v name="$arch/$scenario" '$0 == "PASS " name || index($0, "FAIL " name ": ") == 1' "$log")
        case "$line" in
            *$'\n'*) printf 'FAIL %s/%s: multiple results\n' "$arch" "$scenario"; rc=1 ;;
            'PASS '*) printf '%s\n' "$line" ;;
            'FAIL '*) printf '%s\n' "$line"; rc=1 ;;
            '') printf 'FAIL %s/%s: %s\n' "$arch" "$scenario" "$failure"; rc=1 ;;
        esac
    done
    return "$rc"
}

prepare_context() {
    context=$work/context
    mkdir -p "$context/cargo-cache/.cargo" || return
    git ls-files -z -- Cargo.toml Cargo.lock crates | tar --null -T - -cf - | tar -xf - -C "$context" || return
    install -m 0644 -t "$context" scripts/container-core-scenarios.py docs/recipes/core-status-hold-approve.md || return
    offline=false
    if (cd "$context/cargo-cache" && cargo vendor --locked --offline --manifest-path "$root/Cargo.toml" vendor) \
        > "$context/cargo-cache/.cargo/config.toml" 2> "$work/vendor.log"; then
        offline=true
    else
        rm -rf -- "$context/cargo-cache/vendor" "$context/cargo-cache/.cargo/config.toml" || return
        echo "Local Cargo sources unavailable. The image build will fetch the locked dependencies."
    fi
}

run_container() (
    local arch=$1 platform=$2 container_id='' image_built=0 rc=0
    local name="oxd-$lane-core-$suffix-$platform"
    trap 'if [[ -n $container_id ]]; then
              docker stop "$container_id" >/dev/null
              docker rm "$container_id" >/dev/null
          fi
          if [[ $image_built == 1 ]]; then
              docker image rm "$name" >/dev/null 2>&1 || true
          fi' EXIT

    docker build --platform "linux/$platform" --tag "$name" \
        --label "oxidepm.lane=$lane" --label "oxidepm.run=$name" \
        --build-arg "TARGETARCH=$platform" --build-arg "CARGO_NET_OFFLINE=$offline" \
        -f "$root/scripts/container-core-test.Dockerfile" "$context" || return
    image_built=1
    container_id=$(docker create --platform "linux/$platform" --name "$name" --label "oxidepm.lane=$lane" \
        --init --network none "$name" "$arch") || return
    timeout 240s docker start --attach "$container_id" || rc=$?
    return "$rc"
)

timing_test() {
    local binary=$1 test=$2 log="$work/$2.log" attempt session passed=0
    for attempt in {1..20}; do
        if ! session=$(mktemp -d "$work/run.XXXXXXXX") ||
            ! mkdir -p "$session/home" "$session/state" "$session/tmp"; then
            printf 'FAIL %s: could not create a temporary home\n' "$test"
            return 1
        fi
        printf '\nRun %s of 20\n' "$attempt" >> "$log"
        if HOME="$session/home" OXIDEPM_HOME="$session/state" TMPDIR="$session/tmp" \
            taskset -c 0,1 cargo test "${cargo_options[@]}" -p oxidepmd --test "$binary" "$test" -- --exact \
            > "$session/test.log" 2>&1 && grep -q '^test result: ok\. 1 passed; 0 failed;' "$session/test.log"; then
            passed=$((passed + 1))
        fi
        cat "$session/test.log" >> "$log"
        rm -rf -- "$session"
    done
    printf 'Timing %s %s/20\n' "$test" "$passed"
    if [[ $passed == 20 ]]; then
        printf 'PASS %s\n' "$test"
    else
        printf 'FAIL %s: %s/20 passed (see %s)\n' "$test" "$passed" "$log"
        return 1
    fi
}

main() {
    echo "Results: $work/results.log"
    local arch platform log test rc=0 container_rc=0
    local arches=(x86_64) cargo_options=(--locked)
    if docker buildx version >/dev/null 2>&1 &&
        awk '$0 == "enabled" { found = 1 } END { exit !found }' /proc/sys/fs/binfmt_misc/qemu-aarch64 2>/dev/null; then
        arches+=(aarch64)
    else
        echo 'aarch64: SKIPPED (no emulation available)'
    fi
    if [[ $(uname -m) != x86_64 || $(docker info --format '{{.Architecture}}') != x86_64 ]]; then
        echo 'A native x86_64 host and Docker engine are required.' >&2
        rc=1
    elif ! prepare_context; then
        echo 'Could not prepare the Docker build context.' >&2
        rc=1
    fi

    for arch in "${arches[@]}"; do
        case "$arch" in x86_64) platform=amd64 ;; aarch64) platform=arm64 ;; esac
        log="$work/$arch.log"
        : > "$log"
        if [[ $rc == 0 ]]; then
            printf 'Building and testing linux/%s\n' "$platform"
            container_rc=0
            run_container "$arch" "$platform" > "$log" 2>&1 || container_rc=$?
            if [[ $container_rc != 0 ]]; then
                printf 'Container phase for %s exited %s (see %s)\n' "$arch" "$container_rc" "$log"
                rc=1
            fi
        fi
        if ! container_results "$arch" "$log" 'scenario did not run or report a result'; then
            rc=1
        fi
    done
    if [[ $rc != 0 ]]; then
        for test in "${timing[@]}"; do
            printf 'FAIL %s: container phase failed before timing checks\n' "$test"
        done
        return 1
    fi

    if ! taskset -c 0,1 true; then
        for test in "${timing[@]}"; do
            printf 'FAIL %s: cannot use CPUs 0 and 1\n' "$test"
        done
        return 1
    fi
    if cargo metadata --locked --offline --format-version 1 >/dev/null 2>&1; then
        cargo_options+=(--offline)
    fi
    timing_test adapter_runtime "${timing[0]}" || rc=1
    timing_test adapter_sessions "${timing[1]}" || rc=1
    timing_test adapter_sessions "${timing[2]}" || rc=1
    return "$rc"
}

main 2>&1 | tee "$work/results.log"
