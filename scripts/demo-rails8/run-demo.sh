#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    printf 'Usage: %s [TAG | --local-bin DIR] WORKDIR\n' "$0" >&2
    exit 2
}

demo=$(cd -- "$(dirname -- "$0")" && pwd)
tag='' local_bin=''
case $# in
    1)
        [[ $1 != -* ]] || usage
        tag=$(git -C "$demo" tag --sort=-v:refname |
            awk '/^v[0-9]+\.[0-9]+\.[0-9]+-[A-Za-z0-9.]+$/ && !found++ { print }')
        if [[ -z $tag ]]; then
            printf 'No prerelease tag found in this checkout. Pass a tag explicitly.\n' >&2
            exit 2
        fi
        ;;
    2)
        [[ $1 =~ ^v?[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.]+)?$ ]] || usage
        tag=v${1#v}
        shift
        ;;
    3)
        [[ $1 == --local-bin ]] || usage
        local_bin=$(cd -- "$2" && pwd)
        shift 2
        ;;
    *) usage ;;
esac

mkdir -p -- "$1"
work=$(mktemp -d "$(cd -- "$1" && pwd)/rails8.XXXXXXXX")
suffix=${work##*.}
lane=${OXIDEPM_DOCKER_LANE:-rails8}
[[ $lane =~ ^[a-z0-9][a-z0-9-]*$ ]] || usage
name=oxd-$lane-${suffix,,}
scenarios=(import_preview import_and_start css_watcher_survives_closed_stdin
           per_process_logs job_runs restart_one_part crash_recovery
           terminal_close_reopen clean_stop delete_and_kill_leave_nothing
           second_project_isolated)

cleanup() {
    local rc=$?
    trap - EXIT
    if [[ -n $container_id ]] && ! docker rm -f "$container_id" >/dev/null; then
        rc=1
    fi
    if [[ -s $work/image.id ]] && ! docker image rm "$(< "$work/image.id")" >/dev/null; then
        rc=1
    fi
    exit "$rc"
}

prepare_context() {
    mkdir -p "$work/context/local-bin"
    install -m 0644 -t "$work/context" "$demo/Dockerfile" "$demo/scenarios.py" "$demo/../install.sh"
    if [[ -n $local_bin ]]; then
        install -m 0755 -t "$work/context/local-bin" "$local_bin/oxidepm" \
            "$local_bin/oxidepmd" "$local_bin/oxidepm-sandbox"
    fi
}

check_results() {
    local names
    names=$(IFS=' '; printf '%s' "${scenarios[*]}")
    awk -v names="$names" '
        /^(PASS|FAIL) / {
            name = $2
            sub(/:$/, "", name)
            count[name]++
            if ($0 == "PASS " name) passed[name]++
        }
        END {
            n = split(names, expected, " ")
            for (i = 1; i <= n; i++) {
                name = expected[i]
                if (count[name] == 0) print "FAIL " name ": no result reported"
                if (count[name] > 1) print "Multiple results for " name
                if (count[name] != 1 || passed[name] != 1) failed = 1
            }
            exit failed
        }
    ' "$work/scenarios.log"
}

main() (
    local container_id='' rc=0
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    printf 'Results: %s/results.log\n' "$work"
    if [[ -n $local_bin ]]; then
        printf 'Install source: local binaries in %s\n' "$local_bin"
    else
        printf 'Install source: release %s\n' "$tag"
    fi
    prepare_context
    docker build --progress plain --iidfile "$work/image.id" --tag "$name" \
        --label "oxidepm.lane=$lane" --label "oxidepm.run=$name" \
        --build-arg "OXIDEPM_VERSION=$tag" "$work/context"
    container_id=$(docker create --name "$name" --label "oxidepm.lane=$lane" \
        --user app --workdir /home/app --init --network none --memory 4g "$name")
    timeout 900s docker start --attach "$container_id" 2>&1 | tee "$work/scenarios.log" || rc=$?
    check_results || rc=1
    return "$rc"
)

main 2>&1 | tee "$work/results.log"
