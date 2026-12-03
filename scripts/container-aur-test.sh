#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
umask 077

usage() {
    printf 'Usage: %s TAG WORKDIR [--assets DIR]\n' "$0" >&2
    exit 2
}

if [[ $# != 2 && $# != 4 ]]; then usage; fi
tag=$1
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+([-+][A-Za-z0-9.+-]+)?$ ]] || usage
assets=''
if [[ $# == 4 ]]; then
    [[ $3 == --assets && -d $4 ]] || usage
    assets=$(cd -- "$4" && pwd)
fi
if ! command -v minisign >/dev/null; then
    printf '%s\n' 'FAIL assets: Install minisign with your system package manager and retry.' >&2
    exit 2
fi

scripts=$(cd -- "$(dirname -- "$0")" && pwd)
mkdir -p -- "$2"
work=$(cd -- "$2" && pwd)
results=$(mktemp -d "$work/aur.XXXXXXXX")
summary=$results/results.log
staged=$results/assets
mkdir -- "$staged" "$results/context"
printf 'Results: %s\n' "$summary"

lane=${OXIDEPM_DOCKER_LANE:-aur}
[[ $lane =~ ^[a-z0-9]+(-[a-z0-9]+)*$ ]] || usage
suffix=${results##*.}
prefix=oxd-$lane-${suffix,,}
label=oxidepm.lane=$lane
url=https://github.com/oxidekit/oxidepm/releases/download/$tag
public_key=RWQMeVEZKn2/BHzgJLldWbECE2BqKV4a0rmNXEzn5N0lxrSi/dDuFjHC
source=oxidepm-source.tar.gz
source_root=oxidepm-${tag#v}
archives=("$source" oxidepm-adapters-x86_64-unknown-linux-gnu.tar.gz)
recipes=(PKGBUILD oxidepm.install)
missing_recipes=()

result() {
    printf '%s\n' "$*" | tee -a "$summary"
}

fail() {
    result "FAIL $*"
    exit 1
}

fetch() {
    local file=$1 status rc=0
    if [[ -n $assets ]]; then
        if [[ ! -f $assets/$file ]]; then return 4; fi
        cp -- "$assets/$file" "$staged/$file"
    else
        status=$(curl -q --fail --silent --show-error --location --proto '=https' \
            --proto-redir '=https' --output "$staged/$file" --write-out '%{http_code}' "$url/$file") || rc=$?
        if [[ $rc == 22 && $status == 404 ]]; then return 4; fi
        return "$rc"
    fi
}

verify_asset() {
    local file=$1
    awk -v name="$file" '
        $2 == name { count++; hash = $1 }
        END {
            if (count != 1 || length(hash) != 64 || hash ~ /[^0-9a-f]/) exit 1
            printf "%s  %s\n", hash, name
        }
    ' "$staged/checksums.txt" | (cd "$staged" && sha256sum --check --strict) ||
        fail "assets: missing, invalid, or mismatched checksum for $file"
}

for file in checksums.txt checksums.txt.minisig; do
    fetch "$file" || fail "assets: could not get $file"
done
awk 'NR == 1 && $0 !~ /^untrusted comment: / { exit 1 } END { if (NR != 4) exit 1 }' \
    "$staged/checksums.txt.minisig" || fail 'assets: invalid release signature format'
comment=$(minisign -V -H -Q -P "$public_key" -m "$staged/checksums.txt" \
    -x "$staged/checksums.txt.minisig") || fail 'assets: release signature did not verify'
[[ $comment == "oxidepm release checksums tag=$tag" ]] || fail 'assets: unexpected release signature comment'
printf '%s\n' "$comment"

for file in "${archives[@]}"; do
    fetch "$file" || fail "assets: could not get $file"
    verify_asset "$file"
done
# Inspect the verified source archive for the licenses shipped by this release.
tar -tzf "$staged/$source" > "$staged/source-files" || fail 'assets: could not list the source tarball'
for file in "${recipes[@]}"; do
    if fetch "$file"; then
        verify_asset "$file"
    elif [[ $? == 4 ]]; then
        missing_recipes+=("$file")
    else
        fail "assets: could not get $file"
    fi
done
for file in "${missing_recipes[@]}"; do
    result "NOTICE $file is missing from the release assets. Reconstructing it from the verified source tarball."
    case "$file" in
        PKGBUILD)
            mkdir -p -- "$results/render/dist/aur" "$results/render/scripts"
            cp -- "$scripts/render-pkgbuild.sh" "$results/render/scripts/"
            tar -xOzf "$staged/$source" "$source_root/dist/aur/PKGBUILD" > "$results/render/dist/aur/PKGBUILD" ||
                fail 'assets: could not retrieve the package template from the verified source archive'
            sh "$results/render/scripts/render-pkgbuild.sh" "$tag" "$staged/checksums.txt" > "$staged/PKGBUILD" ||
                fail 'assets: could not render the package recipe'
            ;;
        oxidepm.install)
            tar -xOzf "$staged/$source" "$source_root/dist/aur/oxidepm.install" > "$staged/oxidepm.install" ||
                fail 'assets: could not retrieve the install hook from the verified source archive'
            ;;
    esac
    if awk -v name="$file" '$2 == name { found=1 } END { exit !found }' "$staged/checksums.txt"; then
        verify_asset "$file"
    fi
done
docker info >/dev/null || fail 'docker: Docker is unavailable'
arches=(x86_64)
if docker buildx inspect 2>/dev/null | awk '/^[[:space:]]*Platforms:/ && /linux\/arm64([, /]|$)/ { found=1 } END { exit !found }'; then
    arches+=(aarch64)
    file=oxidepm-adapters-aarch64-unknown-linux-gnu.tar.gz
    archives+=("$file")
    fetch "$file" || fail "assets: could not get $file"
    verify_asset "$file"
else
    result 'aarch64: SKIPPED (no emulation available)'
fi
if [[ -z $assets ]]; then
    mkdir -p -- "$work/assets"
    cp -- "$staged"/checksums.txt{,.minisig} "${archives[@]/#/$staged/}" \
        "$staged/PKGBUILD" "$staged/oxidepm.install" "$work/assets/"
fi

# The official Arch image is x86_64. For aarch64, verify the Arch Linux ARM
# root filesystem with the published release key before importing it.
arm_base() (
    set -euo pipefail
    local_image=$1
    arm=$results/arm
    key=68B3537F39A313B3E574D06777193F152BDBE6A6
    command -v gpg >/dev/null || { echo 'Install GnuPG to verify the Arch Linux ARM root filesystem.'; exit 1; }
    mkdir -m 700 -p -- "$arm/gnupg" || exit 1
    curl -qfsSL "https://keyserver.ubuntu.com/pks/lookup?op=get&search=0x$key" -o "$arm/key.asc" || exit 1
    gpg --homedir "$arm/gnupg" --batch --import "$arm/key.asc" || exit 1
    for file in ArchLinuxARM-aarch64-latest.tar.gz{,.sig}; do
        curl -qfsSL "https://de3.mirror.archlinuxarm.org/os/$file" -o "$arm/$file" || exit 1
    done
    gpg --homedir "$arm/gnupg" --batch --status-fd 1 --verify "$arm/ArchLinuxARM-aarch64-latest.tar.gz.sig" \
        "$arm/ArchLinuxARM-aarch64-latest.tar.gz" |
        awk -v key="$key" '$2 == "VALIDSIG" && ($3 == key || $NF == key) { ok = 1 } END { exit !ok }' || exit 1
    docker image import --platform linux/arm64 --change "LABEL $label" \
        "$arm/ArchLinuxARM-aarch64-latest.tar.gz" "$local_image"
)

id=''
image=''
arm_image=''
cleanup() {
    local rc=$?
    trap - EXIT
    if [[ -n $id ]] && ! docker rm -f "$id" >/dev/null; then rc=1; fi
    for tag_to_remove in "$image" "$arm_image"; do
        if [[ -n $tag_to_remove ]] && docker image inspect "$tag_to_remove" >/dev/null 2>&1; then
            docker image rm "$tag_to_remove" >/dev/null || rc=1
        fi
    done
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

run_container() {
    local scenario=$1 network=$2 status=0
    shift 2
    id=$(docker create --platform "linux/$platform" --network "$network" --init \
        --label "$label" --name "$prefix-$arch-$scenario" \
        --mount "type=bind,source=$inputs,target=/inputs,readonly" \
        --mount "type=bind,source=$scripts/container-aur-scenarios.sh,target=/scenarios.sh,readonly" \
        "$@" "$image" bash /scenarios.sh "$scenario" "$tag" "$arch" "${release:-}" "${upgrade:-}") || return
    docker start --attach "$id" || status=$?
    docker rm -f "$id" >/dev/null || return 1
    id=''
    return "$status"
}

scenarios=(namcap_pkgbuild namcap_package file_list_is_exact install_starts_nothing binaries_run
           update_guard upgrade_cycle remove_cycle version_order source_integrity)
uid=$(id -u)
gid=$(id -g)
if [[ $uid == 0 ]]; then uid=1000; gid=1000; fi
build_root=${CARGO_TARGET_DIR:-$work}
mkdir -p -- "$build_root"
build_root=$(mktemp -d "$(cd -- "$build_root" && pwd)/aur-build.XXXXXXXX")
status=0
for arch in "${arches[@]}"; do
    result "Architecture: $arch"
    platform=amd64
    base=archlinux:base-devel
    image=$prefix-$arch
    logs=$results/$arch
    build=$build_root/$arch
    inputs=$logs/inputs
    mkdir -p -- "$build/packages" "$inputs"
    file=oxidepm-adapters-$arch-unknown-linux-gnu.tar.gz
    install -m 0644 -t "$inputs" "$staged"/{PKGBUILD,oxidepm.install,source-files}
    install -m 0644 "$staged/$file" "$inputs/oxidepm-adapters-$tag-$arch.tar.gz"
    install -m 0644 "$staged/$source" "$inputs/oxidepm-$tag.tar.gz"
    install -m 0644 -t "$build" "$inputs"/{PKGBUILD,oxidepm.install,*.tar.gz}
    chmod 755 "$inputs" "$build"
    if [[ $(id -u) == 0 ]]; then chown -R "$uid:$gid" "$build"; fi

    image_failure=''
    build_failure=''
    release=''
    upgrade=''
    if [[ $arch == aarch64 ]]; then
        platform=arm64
        arm_image=$prefix-arm-base
        base=$arm_image
        if ! arm_base "$arm_image" > "$logs/base.log" 2>&1; then
            image_failure="Arch Linux ARM base unavailable (see $logs/base.log)"
        fi
    fi
    if [[ -z $image_failure ]] &&
        ! docker build --platform "linux/$platform" --label "$label" --tag "$image" \
            --build-arg "BASE_IMAGE=$base" --build-arg "BUILDER_UID=$uid" --build-arg "BUILDER_GID=$gid" \
            -f "$scripts/container-aur-test.Dockerfile" "$results/context" > "$logs/image.log" 2>&1; then
        image_failure="image build failed (see $logs/image.log)"
    fi
    if [[ -z $image_failure ]]; then
        printf 'Building %s packages. See %s\n' "$arch" "$logs/build.log"
        if run_container build bridge --user builder \
            --mount "type=bind,source=$build,target=/build" > "$logs/build.log" 2>&1; then
            shopt -s nullglob
            # makepkg can also emit a split oxidepm-debug archive.
            first=("$build/packages"/oxidepm-[0-9]*-1-"$arch".pkg.tar.zst)
            second=("$build/packages"/oxidepm-[0-9]*-2-"$arch".pkg.tar.zst)
            if [[ ${#first[@]} == 1 && ${#second[@]} == 1 ]]; then
                release=/packages/${first[0]##*/}
                upgrade=/packages/${second[0]##*/}
            else
                build_failure="expected two package releases (see $logs/build.log)"
            fi
        else
            build_failure="makepkg failed (see $logs/build.log)"
        fi
    fi

    for scenario in "${scenarios[@]}"; do
        reason=$image_failure
        case "$scenario" in
            namcap_pkgbuild|version_order|source_integrity) ;;
            *) reason=${reason:-$build_failure} ;;
        esac
        log=$logs/$scenario.log
        if [[ -z $reason ]]; then
            if run_container "$scenario" none \
                --mount "type=bind,source=$build/packages,target=/packages,readonly" > "$log" 2>&1; then
                result "PASS $scenario"
                continue
            fi
            reason=$(sed -n 's/^Audit error: //p' "$log" | tail -n 1)
            reason="${reason:-container check failed} (see $log)"
        fi
        result "FAIL $scenario: $reason"
        status=1
    done
    docker image rm "$image" >/dev/null 2>&1 || [[ -n $image_failure ]]
    image=''
    if [[ -n $arm_image ]]; then
        if docker image inspect "$arm_image" >/dev/null 2>&1; then docker image rm "$arm_image" >/dev/null; fi
        arm_image=''
    fi
    if [[ -n $build_failure ]] &&
        grep -Ei 'requires rustc|rustc .* is not supported|rust-version .* is newer' "$logs/build.log"; then
        exit 1
    fi
done
exit "$status"
