#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Builds the FFmpeg backend of vmmate's media glue (docs/designs/mfplat-rust.md §9.3;
# engine/media/vmmate_ffmpeg.h): Wine's own winedmo demuxer (dlls/winedmo/unix_demuxer.c,
# unix_media_type.c, unixlib.c, unchanged, LGPL) and the WMV/WMA decoders (engine/media/ffdec.c,
# LGPL) built against vmmate's LGPL FFmpeg subset (engine/media/ffmpeg/build.sh), plus its contract
# check (engine/media/ffmpeg_abi.c), as winedmo_ffmpeg.so. LGPL code linking LGPL libraries: the one
# place FFmpeg is linked (scripts/check-licences.py allows this file only); vmmate's own (GPL) code never
# links or contains either. With <Wine.app> it installs the backend and the subset's dylibs into
# lib/wine/aarch64-unix/vmmate-ffmpeg/, where winedmo.so loads them on first use (install names
# @loader_path: nothing resolves outside that directory).
#   engine/media/build-ffmpeg-glue.sh <wine-build-dir> <wine-src-dir> <ffmpeg-out-dir> [<Wine.app>]
set -euo pipefail
B=$(cd "${1:?wine build dir}" && pwd); S=$(cd "${2:?wine source dir}" && pwd); FF=$(cd "${3:?ffmpeg out dir}" && pwd); APP=${4:-}
HERE=$(cd "$(dirname "$0")" && pwd); ROOT=$(cd "$HERE/../.." && pwd)
ES="$ROOT/engine/arm64/engine-stamp.py"
. "$HERE/../macos-floor.sh"  # minos = the macOS floor (release-v1 R0)
OUT="$ROOT/target/media/ffmpeg-glue"; mkdir -p "$OUT"
LIBS=(libavformat.61.dylib libavcodec.61.dylib libavutil.59.dylib libswresample.5.dylib)
for l in "${LIBS[@]}"; do [ -f "$FF/$l" ] || { echo "no $FF/$l (engine/media/ffmpeg/build.sh)" >&2; exit 1; }; done
ff_inc_sha=$(python3 -I "$ES" dir-hash "$FF/include")
GLUE_CFLAGS=(-arch arm64 -fPIC -fvisibility=hidden -fno-strict-aliasing -fno-stack-protector -fasynchronous-unwind-tables
  -O2 -Wall -D__WINESRC__ -DWINE_UNIX_LIB -D_FORTIFY_SOURCE=0 -DHAVE_FFMPEG -DHAVE_LIBAVCODEC_BSF_H
  -I"$S/dlls/winedmo" -I"$B/include" -I"$S/include" -I"$FF/include")
objs=()
for f in unix_demuxer unix_media_type unixlib; do
  /usr/bin/clang "${GLUE_CFLAGS[@]}" -c -o "$OUT/$f.o" "$S/dlls/winedmo/$f.c"
  objs+=("$OUT/$f.o")
done
/usr/bin/clang "${GLUE_CFLAGS[@]}" -c -o "$OUT/ffmpeg_abi.o" "$HERE/ffmpeg_abi.c"
# ffdec.c faces untrusted media: stack protector and fortified string functions (Wine's own
# flags turn both off for its code)
/usr/bin/clang "${GLUE_CFLAGS[@]}" -I"$HERE" -Werror -fstack-protector-strong -U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=2 \
  -c -o "$OUT/ffdec.o" "$HERE/ffdec.c"
/usr/bin/clang -arch arm64 -dynamiclib -install_name @rpath/winedmo_ffmpeg.so -Wl,-rpath,@loader_path/.. \
  -o "$OUT/winedmo_ffmpeg.so" "${objs[@]}" "$OUT/ffmpeg_abi.o" "$OUT/ffdec.o" "$B/dlls/ntdll/ntdll.so" \
  "$FF/libavformat.61.dylib" "$FF/libavcodec.61.dylib" "$FF/libavutil.59.dylib" "$FF/libswresample.5.dylib"
# only the subset (beside it), ntdll.so (the engine's, by rpath) and the system
otool -L "$OUT/winedmo_ffmpeg.so" | tail -n +2 | awk '{print $1}' | while read -r dep; do
  case "$dep" in @loader_path/lib*.dylib|@rpath/ntdll.so|@rpath/winedmo_ffmpeg.so|/usr/lib/*|/System/Library/*) ;;
    *) echo "winedmo_ffmpeg.so links $dep" >&2; exit 1 ;; esac
done
nm -gU "$OUT/winedmo_ffmpeg.so" | grep -q " _vmmate_ffmpeg_glue_abi$" || { echo "no vmmate_ffmpeg_glue_abi export" >&2; exit 1; }
nm -gU "$OUT/winedmo_ffmpeg.so" | grep -q " ___wine_unix_call_funcs$" || { echo "no __wine_unix_call_funcs export" >&2; exit 1; }
nm -gU "$OUT/winedmo_ffmpeg.so" | grep -q " _vmmate_ffdec_call$" || { echo "no vmmate_ffdec_call export" >&2; exit 1; }
echo "built: $OUT/winedmo_ffmpeg.so"
if [ -n "$APP" ]; then
  case "$APP" in */wine-arm64x-wow-ref1/*|*/wine-arm64x-wow-ref1) [ -n "${VMM_REF_INSTALL:-}" ] || { echo "refusing to modify the reference engine (VMM_REF_INSTALL=1 for the merge step)" >&2; exit 1; } ;; esac
  D="$APP/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg"
  mkdir -p "$D"
  for f in "${LIBS[@]}" winedmo_ffmpeg.so; do rm -f "${D:?}/$f"; done
  for l in "${LIBS[@]}"; do install -m 755 "$FF/$l" "$D/"; done
  install -m 755 "$OUT/winedmo_ffmpeg.so" "$D/"
  [ -n "$ff_inc_sha" ] || { echo "missing FFmpeg include digest for $FF/include" >&2; exit 1; }
  ff_tp_lines=$(python3 -I "$ES" ffmpeg-third-party \
    --root "$ROOT" --ffmpeg-dir "$FF" --installed-dir "$D" \
    --macos-floor "$MACOS_FLOOR" --include-sha256 "$ff_inc_sha")
  glue_tp=()
  while IFS= read -r tp; do
    if [ -n "$tp" ]; then glue_tp+=(--third-party "$tp"); fi
  done <<< "$ff_tp_lines"
  glue_files=()
  for l in "${LIBS[@]}"; do glue_files+=("lib/wine/aarch64-unix/vmmate-ffmpeg/$l"); done
  glue_files+=(lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so)
  python3 -I "$ES" record "$APP" --component ffmpeg-glue --root "$ROOT" "${glue_tp[@]}" "${glue_files[@]}"
  echo "installed into $D"
fi
