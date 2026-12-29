#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Builds the LGPL FFmpeg subset vmmate loads for WMV1/WMV2/WMA, MPEG-4 Part 2 and ASF (docs/designs/mfplat-rust.md
# §9.2/§9.3): four dylibs (libavcodec, libavformat, libavutil, libswresample) with install names
# relative to their own directory, which LGPL glue loads at run time on first use. No vmmate code
# is in them and none links them.
#
#   engine/media/ffmpeg/build.sh <ffmpeg-7.1.6.tar.xz> <out-dir> [<Wine.app>]
#
# Verifies the tarball (pinned sha256, and the release signature against FFmpeg's release key,
# engine/media/ffmpeg/ffmpeg-release-key.asc, fingerprint pinned below), configures it with the
# flags below only, builds it, and refuses the result unless the licence gate
# (engine/media/ffmpeg/licence-gate.sh: LGPL v2.1+ only, no GPL, nonfree or v3 part) and the
# decoder gate (engine/media/ffmpeg/decoder-gate.sh: exact allowed decoder set, no WMV3/VC-1) pass. With
# <Wine.app> it installs the dylibs into lib/wine/aarch64-unix/vmmate-ffmpeg/ of that engine
# (refusing the reference engine unless VMM_REF_INSTALL=1). The tarball's signature file must sit
# beside it (<tarball>.asc). Heavy builds take the host lock: scripts/with-lock.sh heavy-build ...
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); ROOT=$(cd "$HERE/../../.." && pwd)
ES="$ROOT/engine/arm64/engine-stamp.py"
. "$HERE/../../macos-floor.sh"  # minos = the macOS floor (release-v1 R0)
TARBALL=${1:?ffmpeg-7.1.6.tar.xz}; OUT=${2:?out dir}; APP=${3:-}
VERSION=7.1.6
SHA256=d1406dea139dba8b99409d78222272fe25fe30cc5dad7e11c70874f45e4ed17f
KEY_FPR=FCF986EA15E6E293A5644F10B4322F04D67658D8
# The subset (§9.3): exactly these decoders and demuxer; everything else off.
# Only wmv3, vc1, wmv3image, vc1image and mss2 pull VC-1 in; wmv2 still needs intrax8 and the
# shared table file msmpeg4_vc1_data.c (MS-MPEG4 tables, not a VC-1 decoder).
FLAGS=(--enable-shared --disable-static --disable-everything --disable-programs --disable-doc
  --disable-network --disable-autodetect --disable-iconv --disable-avdevice --disable-avfilter
  --disable-swscale --disable-postproc --disable-gpl --disable-nonfree --disable-version3
  --enable-decoder=wmv1,wmv2,wmav1,wmav2,wmapro,wmalossless,mpeg4 --enable-demuxer=asf
  --enable-bsf=null
  --enable-swresample --enable-pic --arch=aarch64 --cc=/usr/bin/clang
  --install-name-dir=@loader_path)

echo "$SHA256  $TARBALL" | shasum -a 256 -c --quiet - || { echo "sha256 mismatch: $TARBALL" >&2; exit 1; }
[ -f "$TARBALL.asc" ] || { echo "no signature $TARBALL.asc" >&2; exit 1; }
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
export GNUPGHOME="$W/gnupg"; mkdir -m 700 "$GNUPGHOME"
gpg -q --import "$HERE/ffmpeg-release-key.asc" 2>/dev/null
# the signature must be good and made by the pinned key
gpg --status-fd 1 --verify "$TARBALL.asc" "$TARBALL" 2>/dev/null | grep -q "^\[GNUPG:\] VALIDSIG $KEY_FPR " \
  || { echo "bad or unexpected signature on $TARBALL (want key $KEY_FPR)" >&2; exit 1; }
mkdir -p "$W/src" "$W/build" "$OUT"
tar -xJf "$TARBALL" -C "$W/src"
(cd "$W/build" && "$W/src/ffmpeg-$VERSION/configure" --prefix="$W/prefix" "${FLAGS[@]}" > configure.log 2>&1) \
  || { tail -20 "$W/build/configure.log" >&2; echo "configure failed" >&2; exit 1; }
make -C "$W/build" -j"${MAKE_JOBS:-2}" > "$W/build/make.log" 2>&1 || { tail -20 "$W/build/make.log" >&2; exit 1; }
make -C "$W/build" install > /dev/null 2>&1
"$HERE/licence-gate.sh" "$W/build" "$W/src/ffmpeg-$VERSION"
rm -f "$OUT"/lib*.dylib "$OUT/.vmmate-ffmpeg-receipt"
for l in avcodec.61 avformat.61 avutil.59 swresample.5; do
  cp "$W/prefix/lib/lib$l.dylib" "$OUT/lib$l.dylib"
done
if ! "$HERE/decoder-gate.sh" "$OUT" "$W/build"; then
  rm -f "$OUT"/lib*.dylib "$OUT/.vmmate-ffmpeg-receipt"
  exit 1
fi
# install names relative to the loading directory, nothing outside it or the system
for f in "$OUT"/lib*.dylib; do
  otool -L "$f" | tail -n +2 | awk '{print $1}' | while read -r dep; do
    case "$dep" in @loader_path/*|/usr/lib/*|/System/Library/*) ;; *) echo "$f links $dep" >&2; exit 1 ;; esac
  done
done
# the public headers, for the glue that loads the libraries (engine/media/build.sh)
rm -rf "$OUT/include"; cp -R "$W/prefix/include" "$OUT/include"
rm -f "$OUT/.vmmate-ffmpeg-receipt"
ff_flag_args=()
for fl in "${FLAGS[@]}"; do ff_flag_args+=(--ff-flag="$fl"); done
python3 -I "$ES" ffmpeg-receipt-write "$W/vmmate-ffmpeg-receipt" \
  --root "$ROOT" --ffmpeg-dir "$OUT" \
  --version "$VERSION" --tarball-sha256 "$SHA256" --macos-floor "$MACOS_FLOOR" \
  ${ff_flag_args[@]+"${ff_flag_args[@]}"}
install -m 600 "$W/vmmate-ffmpeg-receipt" "$OUT/.vmmate-ffmpeg-receipt"
echo "built: $OUT/{libavcodec.61,libavformat.61,libavutil.59,libswresample.5}.dylib ($(du -ch "$OUT"/lib*.dylib | tail -1 | cut -f1))"
if [ -n "$APP" ]; then
  case "$APP" in */wine-arm64x-wow-ref1/*|*/wine-arm64x-wow-ref1) [ -n "${VMM_REF_INSTALL:-}" ] || { echo "refusing to modify the reference engine (VMM_REF_INSTALL=1 for the merge step)" >&2; exit 1; } ;; esac
  D="$APP/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg"
  mkdir -p "$D"
  ff_files=()
  for l in avcodec.61 avformat.61 avutil.59 swresample.5; do
    leaf="lib$l.dylib"
    rm -f "$D/$leaf"
    install -m 755 "$OUT/$leaf" "$D/"
    ff_files+=("lib/wine/aarch64-unix/vmmate-ffmpeg/$leaf")
  done
  ff_tp_lines=$(python3 -I "$ES" ffmpeg-third-party \
    --root "$ROOT" --ffmpeg-dir "$OUT" --installed-dir "$D" --macos-floor "$MACOS_FLOOR")
  ff_tp=()
  while IFS= read -r tp; do
    if [ -n "$tp" ]; then ff_tp+=(--third-party "$tp"); fi
  done <<< "$ff_tp_lines"
  python3 -I "$ES" record "$APP" --component ffmpeg --root "$ROOT" \
    "${ff_tp[@]}" "${ff_files[@]}"
  echo "installed into $D"
fi
