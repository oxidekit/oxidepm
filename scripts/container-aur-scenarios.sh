#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

scenario=$1
tag=$2
arch=$3
cd /inputs
version=${tag#v}
source=oxidepm-$tag.tar.gz
adapter=oxidepm-adapters-$tag-$arch.tar.gz

die() {
    printf 'Audit error: %s\n' "$*" >&2
    exit 1
}

as_builder() {
    runuser -u builder -- "$@"
}

build_packages() {
    cd /build
    rustc --version
    export MAKEFLAGS=-j8 CARGO_BUILD_JOBS=8 CARGO_INCREMENTAL=0
    export CARGO_HOME=/build/cargo
    export TMPDIR=/build/tmp PKGDEST=/build/packages
    mkdir -p "$TMPDIR" "$CARGO_HOME" "$PKGDEST"
    # The image has all declared dependencies and the release sources are already local.
    local info
    info=$(makepkg --printsrcinfo)
    local -a deps
    mapfile -t deps < <(awk -v arch="$arch" '$1 ~ ("^(depends|makedepends)(_(" arch "))?$") {print $3}' <<< "$info")
    pacman -T -- "${deps[@]}" || die 'a declared build dependency is missing from the image'
    cp /etc/makepkg.conf makepkg-audit.conf
    printf '\nMAKEFLAGS=-j8\nDLAGENTS=()\n' >> makepkg-audit.conf
    makepkg --config makepkg-audit.conf --syncdeps --noconfirm
    [[ $(grep -c '^pkgrel=1$' PKGBUILD) == 1 ]] || die 'expected pkgrel=1 for the upgrade fixture'
    sed 's/^pkgrel=1$/pkgrel=2/' PKGBUILD > PKGBUILD-upgrade
    CARGO_NET_OFFLINE=true makepkg --config makepkg-audit.conf --syncdeps --noconfirm -p PKGBUILD-upgrade
}

namcap_check() {
    namcap "$1" 2>&1 | tee /run/namcap.log
    if grep -Eq '(^|[[:space:]])E:[[:space:]]' /run/namcap.log; then
        die 'namcap reported an error'
    fi
}

file_list() {
    local package=$1
    {
        printf '%s\n' /usr/ /usr/bin/ /usr/share/ /usr/share/oxidepm/ \
            /usr/share/oxidepm/adapters/ /usr/share/licenses/ /usr/share/licenses/oxidepm/ \
            /usr/bin/oxidepm /usr/bin/oxidepmd /usr/bin/oxidepm-sandbox \
            /usr/share/oxidepm/packaged-by /usr/share/licenses/oxidepm/LICENSE-APACHE
        if grep -Fxq "oxidepm-$version/LICENSE-MIT" source-files; then
            printf '%s\n' /usr/share/licenses/oxidepm/LICENSE-MIT
        fi
        bsdtar -tf "$adapter" | sed -e 's|^\./||' -e '/^$/d' -e 's|^|/usr/share/oxidepm/adapters/|'
    } | sort -u > /run/expected-files

    pacman -Qqlp "$package" | sort > /run/package-files
    diff -u /run/expected-files /run/package-files || die 'unexpected package file list'

    # Pacman omits its metadata from the file list. Check those archive entries too.
    { cat /run/expected-files; printf '%s\n' /.BUILDINFO /.INSTALL /.MTREE /.PKGINFO; } |
        sort > /run/expected-archive
    bsdtar -tf "$package" | sed 's|^|/|' | sort > /run/package-archive
    diff -u /run/expected-archive /run/package-archive || die 'unexpected archive entries'
    tar --zstd --numeric-owner -tvf "$package" | awk '
        $2 != "0/0" || $1 !~ /^[-d]/ || $1 ~ /[sStT]/ || substr($1, 9, 1) == "w" {
            print; bad = 1
        }
        END { exit bad }
    ' || die 'archive has an unsafe owner, type or mode'
}

install_package() {
    pacman -U --noconfirm "$1" | tee /run/install.log
}

check_install_messages() {
    grep -Fq 'OxidePM: the runtimes' /run/install.log &&
        grep -Fq 'oxidepm adapter import --bundled' /run/install.log ||
        die 'pacman did not print the adapter import instructions'
}

install_starts_nothing() {
    # The only permitted actions are printing literal messages and reusing them on upgrade.
    local literal_echo='^[[:space:]]*echo "[^"$`\\]*"$' line body=''
    bsdtar -xOf "$release" .INSTALL > /run/install-hook
    cmp oxidepm.install /run/install-hook || die 'the packaged install hook differs from the release asset'
    bash -n /run/install-hook
    while IFS= read -r line; do
        case "$line" in
            '') ;;
            'post_install() {'|'post_upgrade() {'|'}'|'    post_install') body+="$line"$'\n' ;;
            *)
                [[ $line =~ $literal_echo ]] ||
                    die 'the install hook does more than print literal messages'
                body+='    echo'$'\n'
                ;;
        esac
    done < /run/install-hook
    [[ $body == $'post_install() {\n    echo\n    echo\n}\npost_upgrade() {\n    post_install\n}\n' ]] ||
        die 'unexpected install or upgrade hook'

    install_package "$release"
    check_install_messages
    if pidof oxidepmd; then
        die 'package installation started oxidepmd'
    fi
    local -a units=()
    local dir found
    for dir in /etc/systemd /usr/lib/systemd; do
        if [[ -d $dir ]]; then units+=("$dir"); fi
    done
    if ((${#units[@]})); then
        found=$(find "${units[@]}" \( -iname '*oxidepm*' -o -lname '*oxidepm*' \) -print)
        [[ -z $found ]] || die 'package installation added an OxidePM unit'
        if grep -rils oxidepm "${units[@]}"; then
            die 'a systemd file mentions OxidePM'
        fi
    fi
    found=$(find / -xdev -name .oxidepm -print)
    [[ -z $found ]] || die 'package installation created an OxidePM home'
}

binaries_run() {
    install_package "$release"
    [[ $(as_builder oxidepm --version) == "oxidepm $version" ]] || die 'unexpected oxidepm version'
    local home
    home=$(as_builder mktemp -d)
    [[ $(stat -c '%U:%a' "$home") == builder:700 ]] || die 'the temporary home is not private'
    as_builder env OXIDEPM_HOME="$home" oxidepmd --check
    as_builder oxidepm-sandbox selftest --profile "{
        \"memory_mb\":0,\"nofile\":256,\"fsize_bytes\":67108864,\"nice\":10,\"oom_score_adj\":1000,
        \"network\":\"none\",\"listen_ports\":[],\"read_any\":false,\"read\":[],\"write\":[],
        \"spawn\":\"none\",\"programs\":[],\"state_dir\":\"$home\",\"daemon_home\":\"$home/daemon\",\"require\":[]
    }" --plan '{}' || die 'oxidepm-sandbox selftest failed'
}

update_guard() {
    install_package "$release"
    local home output option
    home=$(as_builder mktemp -d)
    local -a flags
    for option in dry-run standard force dry-run-force; do
        case "$option" in
            dry-run) flags=(--dry-run) ;;
            standard) flags=() ;;
            force) flags=(--force) ;;
            dry-run-force) flags=(--dry-run --force) ;;
        esac
        if output=$(as_builder env OXIDEPM_HOME="$home" oxidepm update "${flags[@]}" 2>&1); then
            die "update succeeded with $option"
        fi
        printf '%s\n' "$output"
        [[ $output == *'OxidePM is managed by pacman. Update it with `sudo pacman -Syu oxidepm`.'* ]] ||
            die "update did not give the pacman refusal with $option"
    done
}

upgrade_cycle() {
    install_package "$release"
    install_package "$upgrade"
    check_install_messages
    local installed
    installed=$(pacman -Q oxidepm)
    [[ $installed == *-2 ]] || die 'pacman did not install the new package release'
    local check
    check=$(pacman -Qk oxidepm && pacman -Qkk oxidepm)
    printf '%s\n' "$check"
    grep -Fq '0 missing files' <<< "$check" && grep -Fq '0 altered files' <<< "$check" ||
        die 'pacman found missing or altered package files'
    file_list "$upgrade"
}

remove_cycle() {
    install_package "$release"
    file_list "$release"
    local home path
    home=$(as_builder mktemp -d)
    as_builder env OXIDEPM_HOME="$home" oxidepmd --check
    as_builder sh -c 'echo retained > "$1/user-data"' sh "$home"
    find "$home" -type f -exec sha256sum {} + | sort > /run/user-before
    pacman -R --noconfirm oxidepm
    local query
    if query=$(pacman -Qk oxidepm 2>&1); then
        die 'pacman still knows about the package'
    fi
    [[ $query == "error: package 'oxidepm' was not found" ]] || die "$query"
    while IFS= read -r path; do
        case "$path" in /usr/|/usr/bin/|/usr/share/|/usr/share/licenses/) continue ;; esac
        [[ ! -e $path && ! -L $path ]] || die "package path remains: $path"
    done < /run/package-files
    find "$home" -type f -exec sha256sum {} + | sort > /run/user-after
    diff -u /run/user-before /run/user-after || die 'the user home was changed'
}

version_order() {
    local failed=0 earlier later comparison
    for pair in '0.5.0rc.3 0.5.0' '0.5.0rc.3 0.5.0rc.4' '0.5.0 0.5.1' '0.5.0rc.3 0.5.0rc.10'; do
        read -r earlier later <<< "$pair"
        comparison=$(vercmp "$earlier" "$later")
        printf 'vercmp %s %s = %s\n' "$earlier" "$later" "$comparison"
        if [[ $comparison != -1 || $(vercmp "$later" "$earlier") != 1 ]]; then failed=1; fi
    done
    (( ! failed )) || die 'pacman does not order the package versions as expected'
}

source_integrity() {
    local positive negative first replacement=0
    positive=$(as_builder mktemp -d)
    negative=$(as_builder mktemp -d)
    as_builder cp -- PKGBUILD oxidepm.install "$source" "$adapter" "$positive/"
    as_builder cp -- PKGBUILD oxidepm.install "$source" "$adapter" "$negative/"
    (cd "$positive" && as_builder makepkg --verifysource --noconfirm)
    first=$(od -An -N1 -tu1 "$negative/$source")
    if (( first == 0 )); then replacement=1; fi
    printf '%b' "\\0$replacement" | as_builder dd of="$negative/$source" bs=1 count=1 conv=notrunc status=none
    if (cd "$negative" && as_builder makepkg --verifysource --noconfirm) > /run/tampered.log 2>&1; then
        die 'makepkg accepted the modified source tarball'
    fi
    cat /run/tampered.log
    grep -Fq "$source ... FAILED" /run/tampered.log || die 'makepkg failed for a reason other than the modified tarball'
}

release=${4-}
upgrade=${5-}
case "$scenario" in
    build) build_packages ;;
    namcap_pkgbuild) namcap_check PKGBUILD ;;
    namcap_package) namcap_check "$release" ;;
    file_list_is_exact) file_list "$release" ;;
    install_starts_nothing|binaries_run|update_guard|upgrade_cycle|remove_cycle|version_order|source_integrity)
        "$scenario"
        ;;
    *) die "unknown scenario: $scenario" ;;
esac
