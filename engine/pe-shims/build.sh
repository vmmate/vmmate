#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Build VMMate's LGPL PE modules for the native arm64 WoW64 engine from their published sources
# (decision D5; docs/designs/packaging.md "LGPL options for the PE shims"):
#   vmmate_x64.dll    ARM64EC   crates/vmmate-xtajit/pe/xtajit64.c + xtajit64.spec  (Wow64\amd64 CPU DLL)
#   xtajit.dll         aarch64   crates/vmmate-xtajit/pe/wowcpu.c   + wowcpu.spec    (Wow64\x86 CPU DLL)
#   winemagic.drv      ARM64X    engine/winemagic/dllmain.c + winemagic.drv.spec     (display driver, PE side)
#   winemagic-i386.drv i386      the same source for 32-bit processes
#   winemagic.so       arm64     engine/winemagic/glue.c + gl.c (display driver, unix side: LGPL glue,
#                                engine/winemagic/build-glue.sh)
# Each links Wine's winecrt0 and import libraries from a Wine build tree configured like
# engine/build-arm64.sh does (VMM_WOW64=1: --enable-archs=arm64ec,aarch64,i386), with the pinned
# llvm-mingw (engine/install-llvm-mingw.sh). The code these modules call at run time is VMMate's
# own (GPL) code and is not built here: the emulator's unix side (vmmate_x64.so, xtajit.so) and
# the display core (libvmmate_display.dylib, which winemagic.so loads). A rebuilt DLL replaces the
# released one in lib/wine/aarch64-windows (or i386-windows), a rebuilt winemagic.so the one in
# lib/wine/aarch64-unix, next to them.
#
# Usage: engine/pe-shims/build.sh <wine-build-dir> <wine-src-dir> <out-dir>
# Works the same from the repository and from the engine source drop (same relative paths).
set -euo pipefail
B=$(cd "${1:?wine build dir}" && pwd); S=$(cd "${2:?wine source dir}" && pwd)
OUT=$(mkdir -p "${3:?out dir}" && cd "$3" && pwd)
HERE=$(cd "$(dirname "$0")" && pwd); ROOT=$(cd "$HERE/../.." && pwd)
MINGW=$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null || echo "$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin")
export PATH="$MINGW:$PATH"
PE="$ROOT/crates/vmmate-xtajit/pe"; WM="$ROOT/engine/winemagic"
for f in "$PE/xtajit64.c" "$PE/xtajit64.spec" "$PE/wowcpu.c" "$PE/wowcpu.spec" "$PE/xtajit_abi.h" "$WM/dllmain.c" "$WM/winemagic.drv.spec" \
         "$WM/glue.c" "$WM/gl.c" "$WM/vmmate_display.h" "$WM/vmmate_display_api.h" "$WM/build-glue.sh"; do
  [ -f "$f" ] || { echo "missing source $f" >&2; exit 1; }
done
for l in dlls/winecrt0/aarch64-windows/libwinecrt0.a dlls/ntdll/aarch64-windows/libntdll.a dlls/wow64/aarch64-windows/libwow64.a \
         dlls/ucrtbase/aarch64-windows/libucrtbase.a dlls/kernel32/aarch64-windows/libkernel32.a tools/winegcc/winegcc; do
  [ -e "$B/$l" ] || { echo "$B is not a built arm64ec/aarch64/i386 Wine tree (no $l)" >&2; exit 1; }
done
W=(--wine-objdir "$B" -Wl,--wine-builtin -shared --no-default-config)
INC=(-I"$B/include" -I"$S/include" -I"$S/include/msvcrt")

# vmmate_x64.dll (ARM64EC) - as crates/vmmate-xtajit/build.sh builds it
cp "$PE/xtajit64.spec" "$OUT/vmmate_x64.spec"
arm64ec-w64-mingw32-clang -c -o "$OUT/xtajit64.o" "$PE/xtajit64.c" -I"$PE" "${INC[@]}" -D_MSVCR_VER=0 -D__WINESRC__ \
  -D_CRTIMP= -D__WINE_PE_BUILD -DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000 -fno-strict-aliasing -ffunction-sections -O2 -Wall --no-default-config
"$B/tools/winegcc/winegcc" -o "$OUT/vmmate_x64.dll" -b arm64ec-w64-mingw32 "${W[@]}" "$OUT/vmmate_x64.spec" -nodefaultlibs \
  "$OUT/xtajit64.o" "$B/dlls/ntdll/aarch64-windows/libntdll.a" "$B/dlls/winecrt0/aarch64-windows/libwinecrt0.a"

# xtajit.dll (aarch64), the WoW64 x86 CPU DLL under its Windows name
cp "$PE/wowcpu.spec" "$OUT/xtajit.spec"
aarch64-w64-mingw32-clang -c -o "$OUT/wowcpu.o" "$PE/wowcpu.c" -I"$PE" "${INC[@]}" -D_MSVCR_VER=0 -D__WINESRC__ \
  -D_CRTIMP= -D__WINE_PE_BUILD -fno-strict-aliasing -ffunction-sections -O2 -Wall --no-default-config
"$B/tools/winegcc/winegcc" -o "$OUT/xtajit.dll" -b aarch64-w64-mingw32 "${W[@]}" "$OUT/xtajit.spec" -nodefaultlibs \
  "$OUT/wowcpu.o" "$B/dlls/wow64/aarch64-windows/libwow64.a" "$B/dlls/ntdll/aarch64-windows/libntdll.a" \
  "$B/dlls/winecrt0/aarch64-windows/libwinecrt0.a"

# winemagic.drv (ARM64X: native and ARM64EC halves) - as engine/winemagic/build.sh (WINEMAGIC_ARCH=arm64x)
WMF=("${INC[@]}" -D_UCRT -D__WINESRC__ -D__WINE_PE_BUILD -O2 -Wall ${VMM_TEB_TSD:+-DWINE_ARM64_TEB_TSD} -DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000)
WML=("$B/dlls/winecrt0/aarch64-windows/libwinecrt0.a" "$B/dlls/ucrtbase/aarch64-windows/libucrtbase.a"
     "$B/dlls/kernel32/aarch64-windows/libkernel32.a" "$B/dlls/ntdll/aarch64-windows/libntdll.a")
aarch64-w64-mingw32-clang --no-default-config -c -o "$OUT/dllmain-aarch64.o" "$WM/dllmain.c" "${WMF[@]}"
arm64ec-w64-mingw32-clang --no-default-config -c -o "$OUT/dllmain-arm64ec.o" "$WM/dllmain.c" "${WMF[@]}"
"$B/tools/winegcc/winegcc" -o "$OUT/winemagic.drv" -b arm64ec-w64-mingw32 -marm64x "${W[@]}" "$WM/winemagic.drv.spec" \
  "$OUT/dllmain-aarch64.o" "$OUT/dllmain-arm64ec.o" "${WML[@]}"

# winemagic.drv for i386 (WoW64) processes
if [ -f "$B/dlls/winecrt0/i386-windows/libwinecrt0.a" ]; then
  i686-w64-mingw32-clang --no-default-config -c -o "$OUT/dllmain-i386.o" "$WM/dllmain.c" "${INC[@]}" -D_UCRT -D__WINESRC__ -D__WINE_PE_BUILD -O2 -Wall
  "$B/tools/winegcc/winegcc" -o "$OUT/winemagic-i386.drv" -b i686-w64-mingw32 "${W[@]}" "$WM/winemagic.drv.spec" "$OUT/dllmain-i386.o" \
    "$B/dlls/winecrt0/i386-windows/libwinecrt0.a" "$B/dlls/ucrtbase/i386-windows/libucrtbase.a" \
    "$B/dlls/kernel32/i386-windows/libkernel32.a" "$B/dlls/ntdll/i386-windows/libntdll.a" -Wl,--disable-stdcall-fixup
fi
for f in vmmate_x64.dll xtajit.dll winemagic.drv winemagic-i386.drv; do
  [ -f "$OUT/$f" ] && llvm-strip --strip-debug "$OUT/$f" && echo "built $OUT/$f"
done

# winemagic.so, the display driver's unix side: LGPL glue that loads the own (GPL) display core
# (libvmmate_display.dylib, not built here) at run time from its own directory
WINEMAGIC_CFLAGS="-DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000" "$WM/build-glue.sh" "$B" "$S" "$OUT/winemagic.so" arm64
