#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    printf 'Usage: %s [TAG | --local-bin DIR] WORKDIR\n' "$0" >&2
    exit 2
}

tag='' local_bin=''
case $# in
    1) [[ $1 != -* ]] || usage ;;
    2) [[ $1 =~ ^v?[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.]+)?$ ]] || usage
       tag=$1
       shift ;;
    3) [[ $1 == --local-bin ]] || usage
       local_bin=$(cd -- "$2" && pwd)
       shift 2 ;;
    *) usage ;;
esac
scripts=$(cd -- "$(dirname -- "$0")" && pwd)
lane=${OXIDEPM_DOCKER_LANE:-desktop}
[[ $lane =~ ^[a-z0-9][a-z0-9-]*$ ]] || usage
mkdir -p -- "$1"
work=$(mktemp -d "$(cd -- "$1" && pwd)/desktop.XXXXXXXX")
suffix=${work##*.}
name=oxd-$lane-${suffix,,}
image=$name
scenarios=(startup_unit_is_written_and_nothing_else boot_starts_daemon_and_resurrects
           apps_live_in_the_service_cgroup service_crash_restarts_and_adopts
           user_logout_without_linger user_logout_with_linger_started_by_systemd_run
           two_sessions_one_daemon)

cleanup_container() {
    [[ -n $container_id ]] || return 0
    docker stop --time 170 "$container_id" >/dev/null || return
    docker rm "$container_id" >/dev/null || return
    container_id=''
}

cleanup() {
    local rc=$?
    trap - EXIT
    if ! cleanup_container; then
        printf 'Could not clean up container %s\n' "$container_id" >&2
        exit 1
    fi
    if [[ -s $work/image.id ]] && ! docker image rm "$(< "$work/image.id")" >/dev/null; then
        printf 'Could not remove the test image\n' >&2
        exit 1
    fi
    exit "$rc"
}

prepare_context() {
    mkdir -p "$work/context/local-bin"
    install -m 0644 -t "$work/context" "$scripts/install.sh" "$scripts/container-desktop-scenarios.sh"
    if [[ -n $local_bin ]]; then
        install -m 0755 "$local_bin/oxidepm" "$local_bin/oxidepmd" "$work/context/local-bin/"
        if [[ -f $local_bin/oxidepm-sandbox ]]; then
            install -m 0755 "$local_bin/oxidepm-sandbox" "$work/context/local-bin/"
        fi
    fi
}

wait_for_systemd() {
    local state
    state=$(timeout 60s docker exec "$container_id" sh -c '
        while :; do
            state=$(systemctl is-system-running --wait)
            case "$state" in
                offline|unknown|initializing|"") sleep .2 ;;
                *) printf "%s\n" "$state"; exit ;;
            esac
        done
    ') || :
    printf 'systemctl is-system-running: %s\n' "${state:-no state reported}"
    case "$state" in
        running) ;;
        degraded) docker exec "$container_id" systemctl --failed --no-pager || return ;;
        *) return 1 ;;
    esac
}

boot() {
    local mode=$1
    local options=() command=()
    case "$mode" in
        default) ;;
        sys-admin) options+=(--cap-add SYS_ADMIN) ;;
        private-remount)
            options+=(--cap-add SYS_ADMIN)
            # Check that the cgroup mount is private and rooted at PID 1's cgroup.
            # A bind remount changes the VFS flags on this mount only.
            command=(/bin/bash -ec '
                [[ $(< /proc/self/cgroup) == 0::/ ]]
                findmnt -n --mountpoint /sys/fs/cgroup -o TARGET,FSTYPE,FSROOT,PROPAGATION,VFS-OPTIONS
                [[ $(findmnt -rn --mountpoint /sys/fs/cgroup -o FSTYPE,PROPAGATION) == "cgroup2 private" ]]
                grep -Fxq 1 /sys/fs/cgroup/cgroup.procs
                mount -o remount,bind,rw,nosuid,nodev,noexec /sys/fs/cgroup
                exec /lib/systemd/systemd
            ')
            ;;
    esac
    printf 'Boot attempt: %s\n' "$mode"
    container_id=$(docker create --name "$name-$mode" --label "oxidepm.lane=$lane" \
        --cgroupns=private --network none --memory 4g --tty \
        --tmpfs /run --tmpfs /run/lock --tmpfs /tmp "${options[@]}" "$image" "${command[@]}") || return
    docker start "$container_id" >/dev/null || return
    wait_for_systemd
}

boot_log() {
    [[ -n $container_id ]] || return 0
    docker logs "$container_id" || :
    docker inspect --format 'Container state: {{json .State}}' "$container_id" || :
}

scenario() {
    timeout 240s docker exec --user app --workdir /home/app \
        --env HOME=/home/app --env USER=app \
        "$container_id" bash /tests/container-desktop-scenarios.sh "$@"
}

run_scenarios() {
    scenario "${scenarios[0]}" || return 1
    if ! scenario seed-boot; then
        printf 'FAIL %s: could not start and save the boot fixtures\n' "${scenarios[1]}"
        return 1
    fi
    if ! docker restart --time 170 "$container_id" >/dev/null || ! wait_for_systemd; then
        boot_log
        printf 'FAIL %s: systemd did not boot after docker restart\n' "${scenarios[1]}"
        return 2
    fi
    scenario "${scenarios[1]}" || return 1
    # Stop and crash recovery use the same two saved apps in separate service runs.
    scenario "${scenarios[2]}" || return 1
    scenario "${scenarios[3]}" || return 1
    scenario sessions
}

report_scenarios() {
    local range
    range=$(IFS=' '; printf '%s' "${scenarios[*]}")
    awk -v names="$range" '
        /^(PASS|FAIL|SKIP) / {
            name = $2
            sub(/:$/, "", name)
            count[name]++
            result[name] = $0
            outcome[name] = $1
            next
        }
        { print }
        END {
            n = split(names, expected, " ")
            for (i = 1; i <= n; i++) {
                name = expected[i]
                if (count[name] != 1) {
                    why = count[name] ? "multiple results" : "no result reported"
                    print "FAIL " name ": " why
                    failed = 1
                } else if (outcome[name] == "SKIP" && i <= 4) {
                    print "FAIL " name ": required scenario was skipped"
                    failed = 1
                } else {
                    print result[name]
                    if (outcome[name] == "FAIL") failed = 1
                }
            }
            exit failed
        }
    ' "$work/scenarios.log"
}

main() (
    local container_id='' info mode booted=false use_local=false release_lookup=''

    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    info=$(docker info --format 'cgroup_version={{.CgroupVersion}} cgroup_driver={{.CgroupDriver}} security_options={{json .SecurityOptions}}') || return 2
    printf '%s\n' "$info"
    if [[ $info != cgroup_version=2\ * ]]; then
        printf 'Systemd boot requires cgroup v2.\n'
        return 2
    fi
    prepare_context
    [[ -z $local_bin ]] || use_local=true
    if [[ -z $tag && $use_local == false ]]; then release_lookup=$name; fi
    docker build --iidfile "$work/image.id" --tag "$image" \
        --label "oxidepm.lane=$lane" --label "oxidepm.run=$name" \
        --build-arg "OXIDEPM_VERSION=$tag" --build-arg "USE_LOCAL_BIN=$use_local" \
        --build-arg "RELEASE_LOOKUP=$release_lookup" \
        -f "$scripts/container-desktop.Dockerfile" "$work/context"

    for mode in default sys-admin private-remount; do
        if boot "$mode"; then
            booted=true
            break
        fi
        boot_log
        cleanup_container || return 2
    done
    if [[ $booted != true ]]; then
        printf 'Systemd could not boot with a private cgroup namespace. See the boot errors above.\n'
        return 2
    fi

    local rc=0
    run_scenarios > "$work/scenarios.log" 2>&1 || rc=$?
    report_scenarios || { [[ $rc != 0 ]] || rc=1; }
    return "$rc"
)

printf 'Results: %s/results.log\n' "$work"
main 2>&1 | tee "$work/results.log"
