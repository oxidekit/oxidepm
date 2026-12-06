#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/oxidepm-aur-prepare-test.XXXXXXXX")
trap '[ -n "${KEEP:-}" ] || rm -rf -- "$work"' EXIT
script=$root/scripts/prepare-aur.sh

command -v minisign >/dev/null || { echo 'minisign is required for this test' >&2; exit 1; }
minisign -G -W -p "$work/key.pub" -s "$work/key.sec" >/dev/null
OXIDEPM_AUR_PUBKEY=$(tail -n 1 "$work/key.pub")
export OXIDEPM_AUR_PUBKEY

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# make_release TAG DIR: a small signed release folder.
make_release() {
    tag=$1 dir=$2
    mkdir "$dir"
    printf 'source %s\n' "$tag" > "$dir/oxidepm-source.tar.gz"
    printf 'x86_64 %s\n' "$tag" > "$dir/oxidepm-adapters-x86_64-unknown-linux-gnu.tar.gz"
    printf 'aarch64 %s\n' "$tag" > "$dir/oxidepm-adapters-aarch64-unknown-linux-gnu.tar.gz"
    printf 'post_install() { :; }\n' > "$dir/oxidepm.install"
    (cd "$dir" && sha256sum oxidepm-source.tar.gz oxidepm-adapters-*.tar.gz oxidepm.install > checksums.txt)
    sh "$root/scripts/render-pkgbuild.sh" "$tag" "$dir/checksums.txt" > "$dir/PKGBUILD"
    (cd "$dir" && sha256sum PKGBUILD >> checksums.txt)
    sign "$tag" "$dir"
}

sign() {
    rm -f "$2/checksums.txt.minisig"
    minisign -S -s "$work/key.sec" -m "$2/checksums.txt" -x "$2/checksums.txt.minisig" \
        -t "oxidepm release checksums tag=$1" >/dev/null < /dev/null
}

have_makepkg=0
command -v makepkg >/dev/null && have_makepkg=1

make_release v1.2.3 "$work/good"
out=$work/out-good
set +e
sh "$script" v1.2.3 "$work/good" "$out" > "$work/good.log" 2>&1
rc=$?
set -e
if [ "$have_makepkg" = 1 ]; then
    [ "$rc" = 0 ] || { cat "$work/good.log" >&2; fail 'a good release folder was refused'; }
    for f in PKGBUILD oxidepm.install .SRCINFO; do
        [ -f "$out/$f" ] || fail "missing $f"
    done
    grep -q '^pkgname = oxidepm$' "$out/.SRCINFO" || fail '.SRCINFO has no pkgname'
    grep -q '^	pkgver = 1.2.3$' "$out/.SRCINFO" || fail '.SRCINFO has no pkgver'
    n=$(grep -c '^	sha256sums\(_[a-z0-9_]*\)\? = [0-9a-f]\{64\}$' "$out/.SRCINFO")
    [ "$n" = 3 ] || fail ".SRCINFO has $n sha256sums entries, expected 3"
else
    echo 'note - makepkg is unavailable; .SRCINFO is not generated here'
    [ "$rc" = 2 ] || fail "without makepkg the script must exit 2, got $rc"
    [ -f "$out/PKGBUILD" ] && [ -f "$out/oxidepm.install" ] || fail 'recipe files were not copied'
fi
grep -q 'git clone ssh://aur@aur.archlinux.org/oxidepm.git' "$work/good.log" || [ "$have_makepkg" = 0 ] ||
    fail 'the upload commands are not printed'
cmp -s "$out/PKGBUILD" "$work/good/PKGBUILD" || fail 'PKGBUILD was changed on the way'

expect_refused() {
    name=$1 pattern=$2
    shift 2
    if sh "$script" "$@" > "$work/refused.log" 2>&1; then
        fail "$name was accepted"
    fi
    grep -q "$pattern" "$work/refused.log" || { cat "$work/refused.log" >&2; fail "$name: unexpected message"; }
}

# A changed byte in an archive.
cp -R "$work/good" "$work/flipped"
printf 'X' | dd of="$work/flipped/oxidepm-source.tar.gz" bs=1 seek=0 conv=notrunc 2>/dev/null
expect_refused 'a changed archive' 'hash mismatch' v1.2.3 "$work/flipped" "$work/out-flipped"

# A signature made for another tag.
cp -R "$work/good" "$work/wrongtag"
sign v1.2.4 "$work/wrongtag"
expect_refused 'a signature for another tag' 'another release' v1.2.3 "$work/wrongtag" "$work/out-wrongtag"

# A signature from another key.
cp -R "$work/good" "$work/badsig"
minisign -G -W -p "$work/other.pub" -s "$work/other.sec" >/dev/null
minisign -S -s "$work/other.sec" -m "$work/badsig/checksums.txt" -x "$work/badsig/checksums.txt.minisig" \
    -t 'oxidepm release checksums tag=v1.2.3' >/dev/null < /dev/null
expect_refused 'a signature from another key' 'did not verify' v1.2.3 "$work/badsig" "$work/out-badsig"

# A PKGBUILD that is signed and hashed correctly but differs from the template.
cp -R "$work/good" "$work/edited"
printf '# extra line\n' >> "$work/edited/PKGBUILD"
(cd "$work/edited" && grep -v ' PKGBUILD$' checksums.txt > checksums.new && sha256sum PKGBUILD >> checksums.new \
    && mv checksums.new checksums.txt)
sign v1.2.3 "$work/edited"
expect_refused 'a PKGBUILD that differs from the template' 'differs from the rendered' \
    v1.2.3 "$work/edited" "$work/out-edited"

# Pre-releases: refused unless asked for.
make_release v1.2.3-rc.1 "$work/pre"
expect_refused 'a pre-release' 'Final releases only' v1.2.3-rc.1 "$work/pre" "$work/out-pre"
[ ! -e "$work/out-pre" ] || fail 'a refused pre-release wrote output'
set +e
sh "$script" --allow-prerelease v1.2.3-rc.1 "$work/pre" "$work/out-pre" > "$work/pre.log" 2>&1
rc=$?
set -e
if [ "$have_makepkg" = 1 ]; then
    [ "$rc" = 0 ] || { cat "$work/pre.log" >&2; fail '--allow-prerelease did not pass'; }
else
    [ "$rc" = 2 ] || { cat "$work/pre.log" >&2; fail '--allow-prerelease did not get past the checks'; }
fi
[ -f "$work/out-pre/PKGBUILD" ] || fail '--allow-prerelease wrote no PKGBUILD'

echo 'aur-prepare: ok'
