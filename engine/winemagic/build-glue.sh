#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Build winemagic.so, the unix side of vmmate's display driver: the LGPL glue for Wine's driver ABI
# (glue.c, gl.c) and the loader of the display core (vmmate_display.h). The core itself,
# libvmmate_display.dylib, is closed, not built here and never linked: winemagic.so loads it at run
# time from its own directory, so a rebuilt winemagic.so replaces the released one in
# lib/wine/aarch64-unix next to the released core (docs/designs/winemagic-boundary.md).
#
# Usage: engine/winemagic/build-glue.sh <wine-build-dir> <wine-src-dir> <out.so> [arm64|x86_64]
# The Wine tree is one configured and built like engine/build-arm64.sh does (arm64, the default) or
# engine/build-v2.sh (x86_64, the frozen Rosetta engines). Extra compiler flags: WINEMAGIC_CFLAGS
# (engine/build-arm64.sh passes -DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000). Works the same from the
# repository and from the engine source drop. engine/winemagic/build.sh calls it.
set -euo pipefail
B=$(cd "${1:?wine build dir}" && pwd); S=$(cd "${2:?wine source dir}" && pwd); OUT=${3:?out.so}; ARCH=${4:-arm64}
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/../macos-floor.sh"  # minos = the macOS floor (release-v1 R0)
case "$ARCH" in arm64) CC=(/usr/bin/clang -arch arm64) ;; x86_64) CC=(/usr/bin/clang -arch x86_64 -m64) ;;
  *) echo "unknown arch $ARCH" >&2; exit 2 ;; esac
for f in glue.c gl.c vmmate_display.h vmmate_display_api.h; do
  [ -f "$HERE/$f" ] || { echo "missing source $HERE/$f" >&2; exit 1; }
done
for l in dlls/ntdll/ntdll.so dlls/win32u/win32u.so include/config.h; do
  [ -e "$B/$l" ] || { echo "$B is not a built Wine tree (no $l)" >&2; exit 1; }
done
OBJ=$(mktemp -d); trap 'rm -rf "$OBJ"' EXIT
for c in glue gl; do
  # the flags Wine uses for driver unix libraries
  "${CC[@]}" -c -o "$OBJ/$c.o" "$HERE/$c.c" -I"$HERE" -I"$B/include" -I"$S/include" \
    -D__WINESRC__ -DWINE_UNIX_LIB -D_FORTIFY_SOURCE=0 -fPIC -fvisibility=hidden -fno-strict-aliasing \
    -fno-stack-protector -fasynchronous-unwind-tables -O2 -Wall ${WINEMAGIC_CFLAGS:-}
done
"${CC[@]}" -dynamiclib -install_name @rpath/winemagic.so -Wl,-rpath,@loader_path/ \
  -o "$OUT" "$OBJ/glue.o" "$OBJ/gl.o" "$B/dlls/ntdll/ntdll.so" "$B/dlls/win32u/win32u.so"
# The core must stay out: no link-time dependency on it and none of its code inside.
# (whole outputs captured first: `cmd | grep -q` under pipefail can lose a match to SIGPIPE)
deps=$(otool -L "$OUT"); syms=$(nm -gU "$OUT")
if grep -q 'vmmate_display\|vmmate_display' <<<"$deps"; then echo "$OUT links the display core" >&2; exit 1; fi
if grep -q ' _vmm_' <<<"$syms"; then echo "$OUT carries the display core's code" >&2; exit 1; fi
echo "built $OUT (LGPL glue; loads libvmmate_display.dylib from its own directory at run time)"
