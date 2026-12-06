#!/bin/sh
# Prepare the files for an AUR upload of a final OxidePM release.
#
# Usage: prepare-aur.sh [--allow-prerelease] TAG ASSETS_DIR OUTDIR
#
# ASSETS_DIR holds the downloaded release files: checksums.txt,
# checksums.txt.minisig, oxidepm-source.tar.gz, the two adapter archives,
# PKGBUILD and oxidepm.install. The script checks the signature and every
# hash, re-renders the PKGBUILD from checksums.txt and requires it to match
# the release asset, then writes PKGBUILD, oxidepm.install and .SRCINFO into
# OUTDIR. It prints the commands for the upload and never runs them. It does
# not contact the AUR.
#
# OXIDEPM_AUR_PUBKEY replaces the pinned release key. It exists only for the
# test in scripts/tests/aur-prepare.sh.
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
LC_ALL=C
export LC_ALL

usage() {
    echo "Usage: $0 [--allow-prerelease] TAG ASSETS_DIR OUTDIR" >&2
    exit 2
}

fail() {
    echo "prepare-aur: $*" >&2
    exit 1
}

allow_pre=0
if [ "${1:-}" = --allow-prerelease ]; then
    allow_pre=1
    shift
fi
[ $# -eq 3 ] || usage
tag=$1
assets=$2
outdir=$3

case "$tag" in
    v[0-9]*.[0-9]*.[0-9]*) ;;
    *) fail "TAG must look like v1.2.3" ;;
esac
case "$tag" in
    *[!A-Za-z0-9.+-]*) fail "invalid tag: $tag" ;;
esac
version=${tag#v}
if [ "$allow_pre" -eq 0 ]; then
    case "$version" in
        *-*) fail "$tag is a pre-release. Final releases only on the AUR (use --allow-prerelease to override)." ;;
    esac
fi
[ -d "$assets" ] || fail "not a directory: $assets"

command -v minisign >/dev/null 2>&1 || {
    echo "prepare-aur: install minisign and retry" >&2
    exit 2
}

# Signature: pinned key(s), trusted comment names this tag.
if [ -n "${OXIDEPM_AUR_PUBKEY:-}" ]; then
    keys=$OXIDEPM_AUR_PUBKEY
else
    keys='RWQMeVEZKn2/BHzgJLldWbECE2BqKV4a0rmNXEzn5N0lxrSi/dDuFjHC RWTuJOozYEG8Y1hYBqUF8CBncU1PUQgqfJ/hr6Zcwgt1cDwfeRrZh+q5'
fi
sums=$assets/checksums.txt
[ -f "$sums" ] && [ -f "$sums.minisig" ] || fail "checksums.txt or checksums.txt.minisig is missing"
comment=
for key in $keys; do
    if comment=$(minisign -V -H -Q -P "$key" -m "$sums" -x "$sums.minisig" 2>/dev/null); then
        break
    fi
    comment=
done
[ -n "$comment" ] || fail "the signature on checksums.txt did not verify"
[ "$comment" = "oxidepm release checksums tag=$tag" ] || fail "the signature is for another release: $comment"
echo "signature ok: $comment"

# Every file the packaging uses must match its listed hash.
for file in oxidepm-source.tar.gz \
    oxidepm-adapters-x86_64-unknown-linux-gnu.tar.gz \
    oxidepm-adapters-aarch64-unknown-linux-gnu.tar.gz \
    PKGBUILD oxidepm.install; do
    [ -f "$assets/$file" ] || fail "missing release file: $file"
    want=$(awk -v name="$file" '
        $2 == name { count++; hash = $1 }
        END { if (count != 1 || length(hash) != 64 || hash ~ /[^0-9a-f]/) exit 1; print hash }
    ' "$sums") || fail "checksums.txt must list $file exactly once"
    have=$(sha256sum "$assets/$file" | awk '{ print $1 }')
    [ "$want" = "$have" ] || fail "hash mismatch for $file"
done
echo "hashes ok"

# The release PKGBUILD must be what the template renders for this tag.
rendered=$(mktemp "${TMPDIR:-/tmp}/aur-pkgbuild.XXXXXXXX")
trap 'rm -f -- "$rendered"' EXIT
sh "$here/render-pkgbuild.sh" "$tag" "$sums" > "$rendered" || fail "could not render the PKGBUILD"
cmp -s "$rendered" "$assets/PKGBUILD" || fail "the PKGBUILD in the release differs from the rendered one"
echo "PKGBUILD matches the template"

mkdir -p -- "$outdir"
cp -- "$assets/PKGBUILD" "$assets/oxidepm.install" "$outdir/"

srcinfo() {
    if command -v makepkg >/dev/null 2>&1; then
        (cd "$outdir" && makepkg --printsrcinfo > .SRCINFO)
    else
        return 1
    fi
}
if ! srcinfo; then
    rm -f -- "$outdir/.SRCINFO"
    echo "prepare-aur: makepkg is not installed. Run this in $outdir on an Arch system:" >&2
    echo "    makepkg --printsrcinfo > .SRCINFO" >&2
    exit 2
fi

cat <<TEXT

Ready in $outdir: PKGBUILD, oxidepm.install, .SRCINFO

To publish (run these yourself; nothing here contacts the AUR):

    git clone ssh://aur@aur.archlinux.org/oxidepm.git aur-oxidepm
    cp "$outdir/PKGBUILD" "$outdir/oxidepm.install" "$outdir/.SRCINFO" aur-oxidepm/
    cd aur-oxidepm
    git add PKGBUILD oxidepm.install .SRCINFO
    git commit -m "Update to $tag"
    git push
TEXT
