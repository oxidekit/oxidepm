#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
: "${TMPDIR:?set TMPDIR to a scratch directory}"
work=$(mktemp -d "$TMPDIR/lane.XXXXXXXX")
trap 'rm -rf -- "$work"' 0
mkdir "$work/bin"
export PROOF_ROOT="$root"
REAL_AWK=$(command -v awk)
export REAL_AWK

cat > "$work/bin/awk" <<'MOCK'
#!/bin/sh
if [ "$#" -eq 2 ] && [ "$2" = /proc/sys/fs/binfmt_misc/qemu-aarch64 ]; then
    exit 0
fi
exec "$REAL_AWK" "$@"
MOCK
cat > "$work/bin/uname" <<'MOCK'
#!/bin/sh
test "$*" = '-m' || exit 2
echo x86_64
MOCK
cat > "$work/bin/taskset" <<'MOCK'
#!/bin/sh
test "$1 $2" = '-c 0,1' || exit 2
shift 2
exec "$@"
MOCK
cat > "$work/bin/cargo" <<'MOCK'
#!/bin/sh
printf '%s\n' "$*" >> "$CAPTURE/cargo"
case "$1" in
    vendor|metadata|build) ;;
    test) echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' ;;
    *) exit 2 ;;
esac
MOCK
cat > "$work/bin/docker" <<'MOCK'
#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$CAPTURE/docker"
case "$1 $2" in
    'buildx version'|'image inspect'|'image rm'|'rm --force') ;;
    'info --format') echo x86_64 ;;
    'build --platform')
        if [ "$MOCK_FAILURE" = build ]; then exit 41; fi ;;
    'create --platform')
        if [ "$MOCK_FAILURE" = create ]; then exit 42; fi
        for arch do :; done
        printf 'fixture-%s-id\n' "$arch" ;;
    'start --attach')
        if [ "$MOCK_FAILURE" = start ]; then
            echo 'fixture did not start' >&2
            exit 43
        fi
        arch=${3#fixture-}
        arch=${arch%-id}
        # Use the proof's scenario list to supply its normal fixture output.
        "$REAL_AWK" '/^scenarios=\(/ {sub(/^scenarios=\(/, ""); sub(/\)$/, ""); print; next}
            /^scenarios=\047/, /\047$/ {gsub(/scenarios=|\047/, ""); print}' \
            "$PROOF_ROOT/scripts/container-$PROOF-test.sh" |
            xargs printf "PASS $arch/%s\n" ;;
    'stop fixture-'*'-id'|'rm fixture-'*'-id') ;;
    *) printf '%s\n' "$*" >> "$CAPTURE/unexpected"; exit 2 ;;
esac
MOCK
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH"

fail() {
    printf '%s proof: %s\n' "$PROOF" "$*" >&2
    exit 1
}

run_proof() {
    capture=$(mktemp -d "$work/run.XXXXXXXX") || fail 'could not create capture directory'
    mkdir "$capture/home" "$capture/state" || fail 'could not create temporary homes'
    : > "$capture/docker"
    : > "$capture/cargo"
    run_rc=0
    (
        unset OXIDEPM_DOCKER_LANE
        if [ "$1" != unset ]; then export OXIDEPM_DOCKER_LANE="$1"; fi
        export CAPTURE="$capture" MOCK_FAILURE="$2"
        export HOME="$capture/home" OXIDEPM_HOME="$capture/state"
        "$root/scripts/container-$PROOF-test.sh" "$capture/private work" "$capture/target"
    ) > "$capture/output" 2>&1 || run_rc=$?
    [ ! -s "$capture/unexpected" ] || { cat "$capture/unexpected" >&2; fail 'unexpected Docker command'; }
}

docker_option() {
    "$REAL_AWK" -v command="$1" -v platform="linux/$2" -v option="$3" '
        $1 == command && $2 == "--platform" && $3 == platform {
            for (i = 4; i < NF; i++) if ($i == option) print $(i+1)
        }' "$capture/docker"
}

check_objects() {
    name=$(docker_option create "$1" --name)
    label=$(docker_option create "$1" --label)
    if ! printf '%s\n' "$name" | grep -Eq "^oxd-$2-[a-z0-9-]+-$1\$" || [ "$label" != "oxidepm.lane=$2" ]; then
        fail "expected a lane-owned $1 container name and label, got '$name' and '$label'"
    fi
    image=$(docker_option build "$1" --tag)
    [ "$image" = "$name" ] || fail "unexpected $1 image tag '$image'"
    [ "$(docker_option build "$1" --label)" = "oxidepm.lane=$2
oxidepm.run=$name" ] || fail "missing $1 image labels"
    [ "$(docker_option create "$1" --network)" = none ] || fail "expected an isolated $1 network"
    grep -Fq -- " $image $3" "$capture/docker" || fail "expected the $1 image and scenario argument"
    [ "$(grep -c "^PASS $3/" "$capture/output")" -eq 6 ] || fail "missing $1 scenario results"
}

container_cleanup() {
    if [ "$PROOF" = core ]; then
        printf 'stop fixture-%s-id\nrm fixture-%s-id\n' "$1" "$1"
    else
        printf 'rm --force fixture-%s-id\n' "$1"
    fi
}

check_cleanup() {
    "$REAL_AWK" '$1 == "stop" || $1 == "rm" || ($1 == "image" && $2 == "rm")' \
        "$capture/docker" > "$capture/cleanup"
    diff -u "$capture/expected" "$capture/cleanup" || fail 'unexpected cleanup commands'
}

check_success() {
    run_proof "$1" none
    [ "$run_rc" -eq 0 ] || { cat "$capture/output" >&2; fail 'expected proof success'; }
    check_objects amd64 "$2" x86_64
    amd64=$name
    check_objects arm64 "$2" aarch64
    arm64=$name
    {
        container_cleanup x86_64
        printf 'image rm %s\n' "$amd64"
        container_cleanup aarch64
        printf 'image rm %s\n' "$arm64"
    } > "$capture/expected"
    check_cleanup
}

check_proof() {
    export PROOF="$1"
    check_success proof-7 proof-7
    first_amd64=$amd64 first_arm64=$arm64
    check_success proof-7 proof-7
    [ "$amd64" != "$first_amd64" ] && [ "$arm64" != "$first_arm64" ] ||
        fail 'container names were reused across invocations'
    echo "ok - $PROOF labels each architecture and uses unique run names"

    check_success unset "$PROOF"
    check_success '' "$PROOF"
    echo "ok - $PROOF uses its own default lane"

    for input in '-proof' 'Proof' 'proof/7' 'proof 7' 'proof_7'; do
        run_proof "$input" none
        [ ! -s "$capture/docker" ] || fail "called Docker for invalid lane '$input'"
        [ ! -s "$capture/cargo" ] || fail "called Cargo for invalid lane '$input'"
        [ "$run_rc" -eq 2 ] || fail "expected invalid lane '$input' to exit 2"
        grep -Fq 'OXIDEPM_DOCKER_LANE' "$capture/output" || fail 'missing invalid lane diagnostic'
    done
    echo "ok - $PROOF rejects invalid lanes before invoking tools"

    for phase in build create start; do
        run_proof proof-7 "$phase"
        [ "$run_rc" -eq 1 ] || fail "expected proof failure at Docker $phase"
        grep -Fq 'Container phase' "$capture/output" || fail "missing $phase failure summary"
        grep -Fq 'FAIL x86_64/' "$capture/output" || fail "missing $phase scenario failure"
        image=$(docker_option build amd64 --tag)
        [ -n "$image" ] || fail 'missing image build command'
        {
            case "$phase" in
                start) container_cleanup x86_64; printf 'image rm %s\n' "$image" ;;
                create) printf 'image rm %s\n' "$image" ;;
                build) : ;;
            esac
        } > "$capture/expected"
        check_cleanup
        echo "ok - $PROOF cleans owned objects after a Docker $phase failure"
    done
}

failed=0
for proof in core reload; do
    (check_proof "$proof") || failed=1
done
exit "$failed"
