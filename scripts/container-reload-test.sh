#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
    echo "Usage: $0 <private-work-directory> <cargo-target-directory>" >&2
    exit 2
fi

lane=${OXIDEPM_DOCKER_LANE:-reload}
case "$lane" in
    -*|*[!abcdefghijklmnopqrstuvwxyz0123456789-]*)
        echo 'Invalid OXIDEPM_DOCKER_LANE: use lowercase letters, digits and hyphens, starting with a letter or digit.' >&2
        exit 2 ;;
esac

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
umask 077
mkdir -p -- "$1" "$2"
work=$(mktemp -d "$(CDPATH='' cd -- "$1" && pwd)/reload.XXXXXXXX")
suffix=$(printf '%s' "${work##*.}" | LC_ALL=C tr '[:upper:]' '[:lower:]')
CARGO_TARGET_DIR=$(CDPATH='' cd -- "$2" && pwd)
export CARGO_TARGET_DIR CARGO_BUILD_JOBS=8 TMPDIR="$work/tmp"
mkdir "$TMPDIR"
cd "$root"

scenarios='reload_cluster_under_load
reload_twice_both_orders
reload_with_a_failing_ready_check_aborts
single_app_reload_falls_back_and_interrupts
no_leftovers
recipe_commands_run_as_written'

run_container() (
    arch=$1 platform=$2
    target=$arch-unknown-linux-gnu
    name="oxd-$lane-reload-$suffix-$platform"
    container_id=''
    image_built=0
    trap '
        rc=$?
        if [ -n "$container_id" ]; then
            docker rm --force "$container_id" || rc=1
        fi
        if [ "$image_built" -eq 1 ]; then
            docker image rm "$name" || rc=1
        fi
        exit "$rc"
    ' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    set -- --locked --release --target "$target" --workspace
    if cargo metadata --locked --offline --format-version 1 >/dev/null 2>&1; then
        set -- "$@" --offline
    fi
    cargo build "$@" || exit

    docker build --platform "linux/$platform" --target "$platform" --tag "$name" \
        --label "oxidepm.lane=$lane" --label "oxidepm.run=$name" "$work/context" || exit
    image_built=1
    docker image inspect "$name" --format 'Image {{.Id}} ({{.Os}}/{{.Architecture}})' || exit
    mkdir -m 700 "$work/$arch" || exit
    container_id=$(docker create --platform "linux/$platform" --name "$name" --label "oxidepm.lane=$lane" \
        --init --network none \
        --user "$(id -u):$(id -g)" \
        --mount "type=bind,source=$CARGO_TARGET_DIR/$target/release,destination=/opt/oxidepm,readonly" \
        --mount "type=bind,source=$work/$arch,destination=/work" \
        "$name" "$arch") || exit
    timeout 300s docker start --attach "$container_id"
)

results() {
    arch=$1 log=$2 failed=0
    for scenario in $scenarios; do
        name=$arch/$scenario
        line=$(awk -v name="$name" '$0 == "PASS " name || index($0, "FAIL " name ": ") == 1' "$log")
        case "$line" in
            *'
'*) printf 'FAIL %s: multiple results\n' "$name"; failed=1 ;;
            'PASS '*|"FAIL $name: "*)
                printf '%s\n' "$line"
                if [ "$line" != "PASS $name" ]; then failed=1; fi ;;
            *) printf 'FAIL %s: scenario did not report a result\n' "$name"; failed=1 ;;
        esac
    done
    return "$failed"
}

main() {
    printf 'Results: %s/results.log\n' "$work"
    printf 'Commit: %s\n' "$(git rev-parse HEAD)"
    arches=x86_64
    if awk '$0 == "enabled" { found = 1 } END { exit !found }' /proc/sys/fs/binfmt_misc/qemu-aarch64 2>/dev/null; then
        arches="$arches aarch64"
    else
        echo 'aarch64: SKIPPED (no emulation available)'
    fi
    available=1
    if [ "$(uname -m)" != x86_64 ] || [ "$(docker info --format '{{.Architecture}}')" != x86_64 ]; then
        echo 'A native x86_64 host and Docker engine are required.' >&2
        available=0
    fi

    mkdir "$work/context" || return
    install -m 0644 -t "$work/context" scripts/tests/ref_router.py scripts/tests/reload_backend.py \
        scripts/tests/reload_scenarios.py README.md || return
    cat > "$work/context/Dockerfile" <<'EOF' || return
ARG BUILDPLATFORM=linux/amd64
FROM --platform=$BUILDPLATFORM python:3.13-slim-trixie AS native-python
FROM python:3.13-slim-trixie AS proof
RUN apt-get update && apt-get install -y --no-install-recommends curl \
    && rm -rf /var/lib/apt/lists/*
ENV PATH=/opt/oxidepm:$PATH PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
COPY . /proof/
ENTRYPOINT ["python3", "/proof/reload_scenarios.py"]

FROM proof AS amd64

FROM proof AS arm64
COPY --from=native-python /usr/local /opt/fixture/usr/local
COPY --from=native-python /usr/lib/x86_64-linux-gnu /opt/fixture/usr/lib/x86_64-linux-gnu
COPY --chmod=0755 fixture-python /opt/fixture/bin/python3
ENV PATH=/opt/fixture/bin:$PATH
EOF
    cat > "$work/context/fixture-python" <<'EOF' || return
#!/bin/sh
export PYTHONHOME=/opt/fixture/usr/local
exec /opt/fixture/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 \
    --library-path /opt/fixture/usr/local/lib:/opt/fixture/usr/lib/x86_64-linux-gnu \
    /opt/fixture/usr/local/bin/python3.13 "$@"
EOF

    failed=0
    for arch in $arches; do
        case "$arch" in x86_64) platform=amd64 ;; aarch64) platform=arm64 ;; esac
        log=$work/$arch.log
        : > "$log"
        if [ "$available" -eq 1 ]; then
            printf 'Building and testing linux/%s (see %s)\n' "$platform" "$log"
            if ! run_container "$arch" "$platform" > "$log" 2>&1; then
                printf 'Container phase failed for %s (see %s)\n' "$arch" "$log"
                available=0
                failed=1
            fi
        fi
        if ! results "$arch" "$log"; then failed=1; fi
    done
    return "$failed"
}

rc=0
main > "$work/results.log" 2>&1 || rc=$?
cat "$work/results.log"
exit "$rc"
