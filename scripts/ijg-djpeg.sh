#!/usr/bin/env bash
# ijg-djpeg.sh: builds IJG libjpeg 9e's djpeg, the reference for the diff-fuzz rule wic-jpeg-ijg-upsampling
# (scripts/diff-fuzz.py). Wine's windowscodecs links its bundled IJG libjpeg (Wine 9.0: 9e, Wine 10/11 and
# CrossOver 26.3: 9f) with default decompress settings, so IJG djpeg with no switches reproduces the oracle's JPEG
# pixels. The tarball is fetched from ijg.org and pinned by sha256 (also conan-center-index's
# pin); nothing is committed as a binary. Prints the djpeg path; idempotent.
#   scripts/ijg-djpeg.sh            builds into ${VMMATE_DFZ_TOOLS:-~/.cache/vmmate-difffuzz}/jpeg-9e/djpeg
# diff-fuzz.py finds it there (or through VMMATE_DFZ_DJPEG_IJG).
set -euo pipefail
URL=https://www.ijg.org/files/jpegsrc.v9e.tar.gz
SHA=4077d6a6a75aeb01884f708919d25934c93305e49f7e3f36db9129320e6f4f3d
DIR=${VMMATE_DFZ_TOOLS:-$HOME/.cache/vmmate-difffuzz}
OUT=$DIR/jpeg-9e/djpeg
is9e() { [ -x "$1" ] && grep -q "DJPEG, version 9e" <<<"$("$1" -verbose </dev/null 2>&1 || true)"; }
if is9e "$OUT"; then
    echo "$OUT"; exit 0
fi
mkdir -p "$DIR"
T=$(mktemp -d "$DIR/build.XXXXXX")
trap 'rm -rf "$T"' EXIT
curl -fsSL "$URL" -o "$T/src.tar.gz"
if command -v sha256sum >/dev/null; then got=$(sha256sum "$T/src.tar.gz"); else got=$(shasum -a 256 "$T/src.tar.gz"); fi
[ "${got%% *}" = "$SHA" ] || { echo "ijg-djpeg: sha256 mismatch for $URL: ${got%% *}" >&2; exit 1; }
tar xzf "$T/src.tar.gz" -C "$T"
( cd "$T/jpeg-9e" && ./configure -q --disable-shared >/dev/null && make -s -j4 djpeg >/dev/null 2>&1 )
mkdir -p "$DIR/jpeg-9e"
cp "$T/jpeg-9e/djpeg" "$OUT.tmp" && mv "$OUT.tmp" "$OUT"
is9e "$OUT" || { echo "ijg-djpeg: built djpeg is not 9e" >&2; exit 1; }
echo "$OUT"
