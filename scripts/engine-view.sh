#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    cat <<'USAGE'
Usage:
  engine-view.sh create <name> <absolute-engine-directory>
  engine-view.sh enter [--no-net] <name> [-- <command> [args...]]
  engine-view.sh remove <name>
  engine-view.sh --help

ENGINE_VIEWS_DIR sets the absolute views directory (default: ~/engine-views).
USAGE
}

usage_error() {
    usage >&2
    exit 2
}

die() {
    printf 'engine-view: %s\n' "$*" >&2
    exit 1
}

require_non_root() {
    (( EUID != 0 )) || die "run without sudo or root privileges"
}

set_view_path() {
    local name="$1"
    case "$name" in
        ''|.|..|*[!a-zA-Z0-9._-]*) die "invalid view name: $name" ;;
    esac

    local base_path="${ENGINE_VIEWS_DIR:-${HOME:?set HOME or ENGINE_VIEWS_DIR}/engine-views}"
    [[ "$base_path" == /* ]] || die "ENGINE_VIEWS_DIR must be absolute"
    IFS= read -r -d '' base < <(realpath -zm -- "$base_path") ||
        die "cannot resolve views directory: $base_path"

    # OverlayFS uses commas and colons to separate mount options and layers.
    case "$base" in
        *[,:\\]*|*$'\n'*) die "views directory must not contain commas, colons, backslashes or newlines" ;;
    esac
    view="${base%/}/$name"
}

is_inside() {
    [[ "$1" == "$2" || "$1" == "${2%/}/"* ]]
}

set_engine_path() {
    local path="$1"
    [[ "$path" == /* ]] || die "engine path must be absolute"
    IFS= read -r -d '' lower < <(realpath -ze -- "$path") && [[ -d "$lower" ]] ||
        die "engine directory does not exist: $path"
    [[ "$lower" != *$'\n'* ]] || die "engine directory must not contain newlines"

    if is_inside "$view" "$lower"; then
        die "upper and work paths must be outside the engine directory: $lower"
    fi
    if is_inside "$lower" "$view"; then
        die "engine directory must not be inside the view: $view"
    fi
}

require_read_only_engine() {
    [[ ! -w "$lower" ]] || die "engine directory is writable: $lower (make it read-only first)"
}

require_view() {
    local resolved
    [[ -d "$view" ]] || die "view directory not found: $view"
    IFS= read -r -d '' resolved < <(realpath -ze -- "$view") ||
        die "cannot resolve view directory: $view"
    [[ "$resolved" == "$view" && ! -L "$view" ]] ||
        die "view path must resolve inside the views directory: $view"
    [[ -f "$view/engine.path" && ! -L "$view/engine.path" ]] ||
        die "not an engine view: $view"
}

lock_view() {
    local view_lock
    # The open descriptor stays locked while unshare supervises the view.
    exec {view_lock}< "$view" || die "cannot open view directory: $view"
    flock -n "$view_lock" || die "view is in use: $view"
    [[ "$view" -ef "/proc/self/fd/$view_lock" ]] || die "view directory changed: $view"
}

cmd_create() {
    [[ "$#" -eq 2 ]] || usage_error
    set_view_path "$1"
    set_engine_path "$2"
    require_non_root
    require_read_only_engine

    mkdir -p -- "$base"
    mkdir -- "$view"
    mkdir -- "$view"/{lower,upper,work,merged}
    printf '%s\n' "$lower" > "$view/engine.path"
    printf 'Created view %s\n  lower:  %s\n  merged: %s\n' "$1" "$lower" "$view/merged"
}

cmd_enter() {
    local -a unshare_args=(
        --user --map-root-user --mount --pid --fork --kill-child=SIGKILL --mount-proc
    )
    if [[ "${1:-}" == "--no-net" ]]; then
        unshare_args+=(--net)
        shift
    fi
    [[ "$#" -ge 1 ]] || usage_error
    local name="$1" path entry upper_device work_device options
    shift
    if [[ "$#" -gt 0 ]]; then
        [[ "$1" == "--" && "$#" -ge 2 ]] || usage_error
        shift
    fi

    set_view_path "$name"
    require_non_root
    require_view
    lock_view

    IFS= read -r path < "$view/engine.path" || die "cannot read engine path: $view"
    set_engine_path "$path"
    require_read_only_engine
    for entry in lower upper work merged; do
        [[ -d "$view/$entry" && ! -L "$view/$entry" ]] ||
            die "expected a directory in the view: $view/$entry"
    done
    upper_device=$(stat -c %d -- "$view/upper")
    work_device=$(stat -c %d -- "$view/work")
    [[ "$upper_device" == "$work_device" ]] ||
        die "upper and work directories must be on the same filesystem"

    options="lowerdir=$view/lower,upperdir=$view/upper,workdir=$view/work,userxattr,redirect_dir=nofollow,index=off,metacopy=off"
    exec unshare "${unshare_args[@]}" bash -euo pipefail -c '
        name="$1"
        view="$2"
        lower="$3"
        options="$4"
        shift 4

        mount --bind -- "$lower" "$view/lower"
        mount -o remount,bind,ro -- "$view/lower"
        flags=$(findmnt -nro VFS-OPTIONS --mountpoint "$view/lower")
        case ",$flags," in
            *,ro,*) ;;
            *) printf "engine-view: lower bind is not read-only: %s\n" "$view/lower" >&2; exit 1 ;;
        esac
        mount -t overlay overlay -o "$options" -- "$view/merged"

        export ENGINE_VIEW_NAME="$name" ENGINE_VIEW_DIR="$view" ENGINE_VIEW_MERGED="$view/merged"
        cd -- "$ENGINE_VIEW_MERGED" || exit 1
        if [[ "$#" -eq 0 ]]; then
            set -- "${SHELL:-/bin/bash}"
        fi
        exec -- "$@"
    ' engine-view "$name" "$view" "$lower" "$options" "$@"
}

cmd_remove() {
    [[ "$#" -eq 1 ]] || usage_error
    set_view_path "$1"
    require_view
    require_non_root
    lock_view

    local mounts target
    mounts=$(findmnt -rn -o TARGET) || die "cannot check for mounts under $view"
    while IFS= read -r target; do
        # Raw findmnt output escapes characters such as spaces as hex bytes.
        printf -v target '%b' "$target"
        if is_inside "$target" "$view"; then
            die "active mount found at $target; unmount it before removing the view"
        fi
    done <<< "$mounts"

    # Restore searchable directories before descending. Leave symlink targets alone.
    find -P "$view" -xdev -type d ! -perm -u=rwx -exec chmod u+rwx -- {} \;
    find -P "$view" -xdev -depth -delete
    printf 'Removed view %s (%s)\n' "$1" "$view"
}

case "${1:-}" in
    create) shift; cmd_create "$@" ;;
    enter)  shift; cmd_enter "$@" ;;
    remove) shift; cmd_remove "$@" ;;
    --help) [[ "$#" -eq 1 ]] || usage_error; usage ;;
    *)      usage_error ;;
esac
