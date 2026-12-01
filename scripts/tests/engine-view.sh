#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
helper=$root/scripts/engine-view.sh
bash -n "$helper"

: "${TMPDIR:?set TMPDIR to a scratch directory}"
work=$(mktemp -d "$TMPDIR/oxidepm-engine-view-test.XXXXXXXX")
cleanup() {
    find "$work" -type d ! -perm -u=rwx -exec chmod u+rwx -- {} \;
    rm -rf -- "$work"
}
trap cleanup 0
trap 'exit 1' HUP INT TERM

export HOME="$work/home" OXIDEPM_HOME="$work/oxidepm"
export ENGINE_VIEWS_DIR="$work/views with spaces"
lower=$work/engine
mkdir "$HOME" "$OXIDEPM_HOME" "$lower" "$ENGINE_VIEWS_DIR"
printf '%s\n' original > "$lower/fixture"
chmod a-w -- "$lower" "$lower/fixture"

fail() {
    printf 'engine-view: %s\n' "$*" >&2
    exit 1
}

reject() {
    message=$1
    shift
    if "$helper" "$@" > "$work/output" 2>&1; then
        fail "accepted arguments: $*"
    fi
    if ! grep -Fq -- "$message" "$work/output"; then
        cat "$work/output" >&2
        fail "expected refusal: $message"
    fi
}

engine_view_arguments_are_checked() {
    reject 'Usage:'
    reject 'Usage:' unknown
    reject 'Usage:' _inside
    reject 'engine path must be absolute' create build relative/engine
    ENGINE_VIEWS_DIR=relative/views reject 'ENGINE_VIEWS_DIR must be absolute' create build "$lower"
    ENGINE_VIEWS_DIR="$lower/views" reject 'upper and work paths must be outside the engine directory' create build "$lower"
    "$helper" --help > "$work/output"
    grep -Fq 'Usage:' "$work/output"
    if [ "$(id -u)" -eq 0 ]; then
        reject 'run without sudo or root privileges' create build "$lower"
    fi
    printf '%s\n' 'ok - engine_view_arguments_are_checked'
}

engine_view_remove_refuses_outside_paths() {
    outside=$work/outside
    mkdir "$outside" "$ENGINE_VIEWS_DIR/ordinary"
    printf '%s\n' keep > "$outside/fixture"
    printf '%s\n' keep > "$ENGINE_VIEWS_DIR/ordinary/fixture"
    printf '%s\n' "$lower" > "$outside/engine.path"
    ln -s -- "$outside" "$ENGINE_VIEWS_DIR/linked"

    reject 'not an engine view' remove ordinary
    reject 'invalid view name' remove ../outside
    reject 'view path must resolve inside the views directory' remove linked
    test -L "$ENGINE_VIEWS_DIR/linked"
    test "$(cat "$outside/fixture")" = keep
    test "$(cat "$ENGINE_VIEWS_DIR/ordinary/fixture")" = keep

    if [ "$(id -u)" -ne 0 ]; then
        "$helper" create disposable "$lower" >/dev/null
        disposable="$ENGINE_VIEWS_DIR/disposable"
        (
            flock -n 9
            reject 'view is in use' remove disposable
        ) 9< "$disposable"

        # Exercise findmnt's raw output for a mount target containing spaces.
        mkdir "$work/bin"
        cat > "$work/bin/findmnt" <<'MOCK'
#!/bin/sh
test "$*" = '-rn -o TARGET' || exit 1
printf '%s\n' "$MOUNT_TARGET" | sed 's/ /\\x20/g'
MOCK
        chmod +x "$work/bin/findmnt"
        PATH="$work/bin:$PATH" MOUNT_TARGET="$disposable/merged" reject 'active mount found at' remove disposable
        test -f "$disposable/engine.path"

        rmdir "$disposable/work"
        ln -s -- "$lower" "$disposable/work"
        reject 'expected a directory in the view' enter disposable
        rm -- "$disposable/work"
        mkdir "$disposable/work" "$disposable/work/private"
        chmod 000 -- "$disposable/work/private"
        ln -s -- "$outside" "$disposable/upper/linked"
        "$helper" remove disposable >/dev/null
        test ! -e "$disposable"
        test "$(cat "$outside/fixture")" = keep
    fi
    printf '%s\n' 'ok - engine_view_remove_refuses_outside_paths'
}

engine_view_cycle_leaves_lower_unchanged() {
    if [ "$(id -u)" -eq 0 ]; then
        printf '%s\n' 'engine-view: mount test SKIPPED (the helper requires a non-root user)'
        return
    fi
    if ! unshare -Urm true > "$work/probe.log" 2>&1; then
        printf '%s\n' 'engine-view: mount test SKIPPED (unprivileged user and mount namespaces unavailable)'
        return
    fi

    mkdir "$work/probe" "$work/probe/upper" "$work/probe/work" "$work/probe/merged"
    if ! unshare -Urm sh -eu -c '
        mount -t overlay overlay -o "lowerdir=$1,upperdir=$2/upper,workdir=$2/work,userxattr" "$2/merged"
    ' sh "$lower" "$work/probe" > "$work/probe.log" 2>&1; then
        printf '%s\n' 'engine-view: mount test SKIPPED (kernel OverlayFS mount with userxattr failed)'
        cat "$work/probe.log" >&2
        return
    fi

    "$helper" create build "$lower"
    "$helper" enter build -- sh -eu -c '
        test "$PWD" = "$ENGINE_VIEW_MERGED"
        test "$(cat fixture)" = original
        chmod u+w fixture
        printf "%s\n" changed > fixture
        printf "%s\n" new > new-file
        test "$(cat fixture)" = changed
        test "$(cat "$1/fixture")" = original
    ' sh "$lower"
    test "$(cat "$lower/fixture")" = original
    test ! -e "$lower/new-file"
    test "$(cat "$ENGINE_VIEWS_DIR/build/upper/new-file")" = new
    "$helper" remove build
    test ! -e "$ENGINE_VIEWS_DIR/build"
    test "$(cat "$lower/fixture")" = original
    printf '%s\n' 'ok - engine_view_cycle_leaves_lower_unchanged'
}

engine_view_arguments_are_checked
engine_view_remove_refuses_outside_paths
engine_view_cycle_leaves_lower_unchanged
