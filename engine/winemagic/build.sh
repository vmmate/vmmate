#!/usr/bin/env bash
# Build winemagic (VMMate's headless display driver) against a configured Wine build tree
# and install it into an engine bundle:
#   lib/wine/x86_64-unix/winemagic.so             LGPL C glue (glue.c, gl.c) for Wine's driver ABI
#   lib/wine/x86_64-unix/libvmmate_display.dylib  the Rust core (crates/vmmate-display; own (GPL)), its own
#                                                 dylib: winemagic.so loads it at run time from its own
#                                                 directory and never links it (vmmate_display.h; licence
#                                                 rule, scripts/check-licences.py)
#   lib/wine/{x86_64,i386}-windows/winemagic.drv
# Usage: engine/winemagic/build.sh <wine-build-dir> <wine-src-dir> <Wine.app>
# WINEMAGIC_ARCH=arm64x (the default since the native-only directive, 2026-10-16: an ARM64X .drv for the
# native WoW64 engine) or arm64 (a plain arm64 engine), docs/designs/arm64-wine.md, engine/build-arm64.sh:
#   lib/wine/aarch64-unix/{winemagic.so,libvmmate_display.dylib} and lib/wine/aarch64-windows/winemagic.drv
#   (+ i386 when present).
# WINEMAGIC_ARCH=x86_64 builds the Rosetta engines' x86_64 driver (frozen baselines). It is also the
# default when the script itself runs under Rosetta, as engine/build-v2.sh starts it (arch -x86_64).
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
if [ -z "${WINEMAGIC_ARCH:-}" ]; then
  if [ "$(uname -m)" = x86_64 ]; then WINEMAGIC_ARCH=x86_64; else WINEMAGIC_ARCH=arm64x; fi
fi
case "$WINEMAGIC_ARCH" in
  arm64x|arm64|x86_64) ;;
  *) echo "winemagic: unknown WINEMAGIC_ARCH=$WINEMAGIC_ARCH (expected arm64x, arm64, or x86_64)" >&2; exit 2 ;;
esac
B=$(cd "${1:?wine build dir}" && pwd); S=$(cd "${2:?wine source dir}" && pwd); APP=${3:?Wine.app}
HERE=$(cd "$(dirname "$0")" && pwd); ROOT=$(cd "$HERE/../.." && pwd)
ES="$ROOT/engine/arm64/engine-stamp.py"
TARGET="${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-$ROOT/target}}"
case "$TARGET" in
  /*) ;;
  *) TARGET="$ROOT/$TARGET" ;;
esac
while [ "$TARGET" != "/" ] && [ "${TARGET%/}" != "$TARGET" ]; do TARGET="${TARGET%/}"; done
export CARGO_TARGET_DIR="$TARGET"
. "$HERE/../macos-floor.sh"  # minos = the macOS floor (release-v1 R0)
OUT="$ROOT/target/winemagic"; mkdir -p "$OUT"
W="$APP/Contents/Resources/wine/lib/wine"

python3 -I "$ROOT/scripts/check-ffi.py"   # C header == Rust exports, or stop

# The Rust core as its own dynamic library, with the Direct3D 11 executor bridge (feature gpu:
# vmmate-gpu on Metal). One crate type per build (cdylib only) keeps fat LTO.
core_dylib() { # rust-target out
  (cd "$ROOT" && "$HOME/.cargo/bin/cargo" rustc -q --release -p vmmate-display --lib --features gpu --target "$1" \
    --crate-type cdylib -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_display.dylib)
  install -m 755 "$TARGET/$1/release/libvmmate_display.dylib" "$2"
}

if [ "$WINEMAGIC_ARCH" = arm64 ] || [ "$WINEMAGIC_ARCH" = arm64x ]; then
  LLVM=/opt/homebrew/opt/llvm/bin
  MINGW="$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin"
  core_dylib aarch64-apple-darwin "$OUT/libvmmate_display-arm64.dylib"
  "$HERE/build-glue.sh" "$B" "$S" "$OUT/winemagic-arm64.so" arm64 > /dev/null
  PEFLAGS=(-I"$B/include" -I"$S/include" -I"$S/include/msvcrt" -D_UCRT -D__WINESRC__ -D__WINE_PE_BUILD -O2 -Wall)
  PELIBS=("$B/dlls/winecrt0/aarch64-windows/libwinecrt0.a" "$B/dlls/ucrtbase/aarch64-windows/libucrtbase.a"
    "$B/dlls/kernel32/aarch64-windows/libkernel32.a" "$B/dlls/ntdll/aarch64-windows/libntdll.a")
  if [ "$WINEMAGIC_ARCH" = arm64x ]; then
    # ARM64X (the ARM64EC engine, engine/build-arm64.sh with VMM_ARM64EC=1): one file with a native
    # arm64 half and an ARM64EC half, so processes running x86-64 code (emulated) load it too.
    # Built like Wine's own modules: both objects, winegcc -b arm64ec -marm64x.
    "$MINGW/aarch64-w64-mingw32-clang" --no-default-config -c -o "$OUT/dllmain-aarch64.o" "$HERE/dllmain.c" "${PEFLAGS[@]}" ${WINEMAGIC_PE_CFLAGS:-}
    "$MINGW/arm64ec-w64-mingw32-clang" --no-default-config -c -o "$OUT/dllmain-arm64ec.o" "$HERE/dllmain.c" "${PEFLAGS[@]}" ${WINEMAGIC_PE_CFLAGS:-}
    PATH="$MINGW:$PATH" "$B/tools/winegcc/winegcc" -o "$OUT/winemagic-aarch64.drv" --wine-objdir "$B" -b arm64ec-w64-mingw32 -marm64x \
      -Wl,--wine-builtin -shared "$HERE/winemagic.drv.spec" "$OUT/dllmain-aarch64.o" "$OUT/dllmain-arm64ec.o" "${PELIBS[@]}" --no-default-config
  else
    "$LLVM/clang" --target=aarch64-windows --no-default-config -c -o "$OUT/dllmain-aarch64.o" "$HERE/dllmain.c" "${PEFLAGS[@]}" ${WINEMAGIC_PE_CFLAGS:-}
    "$B/tools/winegcc/winegcc" -o "$OUT/winemagic-aarch64.drv" --wine-objdir "$B" -b aarch64-windows -Wl,--wine-builtin -shared \
      "$HERE/winemagic.drv.spec" "$OUT/dllmain-aarch64.o" "${PELIBS[@]}" --no-default-config
  fi
  "$LLVM/llvm-strip" --strip-debug "$OUT/winemagic-aarch64.drv"
  # The GPU process (VMMATE_GPU_PROCESS=1, gpuproc.rs) next to winemagic.so: without it the
  # executor silently stays in the app process ("GPU process unavailable").
  (cd "$ROOT" && "$HOME/.cargo/bin/cargo" build -q --release -p vmmate-display --features gpu --bin vmmate-gpu-host --target aarch64-apple-darwin)
  # New inodes (rm first): a running engine keeps its mapped copies.
  rm -f "$W/aarch64-unix/vmmate-gpu-host" "$W/aarch64-unix/winemagic.so" "$W/aarch64-unix/libvmmate_display.dylib"
  install -m 755 "$TARGET/aarch64-apple-darwin/release/vmmate-gpu-host" "$W/aarch64-unix/vmmate-gpu-host"
  install -m 755 "$OUT/libvmmate_display-arm64.dylib" "$W/aarch64-unix/libvmmate_display.dylib"
  install -m 755 "$OUT/winemagic-arm64.so" "$W/aarch64-unix/winemagic.so"
  install -m 644 "$OUT/winemagic-aarch64.drv" "$W/aarch64-windows/winemagic.drv"
  wm_files=(
    lib/wine/aarch64-unix/vmmate-gpu-host
    lib/wine/aarch64-unix/libvmmate_display.dylib
    lib/wine/aarch64-unix/winemagic.so
    lib/wine/aarch64-windows/winemagic.drv
  )
  # An i386 side (WoW64 engine, arm64-wine.md section 10): the 32-bit driver for 32-bit GUI apps
  # (the unix side's __wine_unix_call_wow64_funcs serve it). KUSER_SHARED_DATA at 0x7ffe0000.
  if [ -f "$B/dlls/winecrt0/i386-windows/libwinecrt0.a" ]; then
    "$MINGW/i686-w64-mingw32-clang" --no-default-config -c -o "$OUT/dllmain-i386.o" "$HERE/dllmain.c" \
      -I"$B/include" -I"$S/include" -I"$S/include/msvcrt" -D_UCRT -D__WINESRC__ -D__WINE_PE_BUILD -O2 -Wall
    PATH="$MINGW:$PATH" "$B/tools/winegcc/winegcc" -o "$OUT/winemagic-i386.drv" --wine-objdir "$B" -b i686-w64-mingw32 \
      -Wl,--wine-builtin -shared "$HERE/winemagic.drv.spec" "$OUT/dllmain-i386.o" "$B/dlls/winecrt0/i386-windows/libwinecrt0.a" \
      "$B/dlls/ucrtbase/i386-windows/libucrtbase.a" "$B/dlls/kernel32/i386-windows/libkernel32.a" \
      "$B/dlls/ntdll/i386-windows/libntdll.a" -Wl,--disable-stdcall-fixup --no-default-config
    "$LLVM/llvm-strip" --strip-debug "$OUT/winemagic-i386.drv"
    install -m 644 "$OUT/winemagic-i386.drv" "$W/i386-windows/winemagic.drv"
    wm_files+=(lib/wine/i386-windows/winemagic.drv)
    echo "winemagic i386 (WoW64) installed"
  fi
  wm_actual_arch=$(python3 -I - "$W/aarch64-windows/winemagic.drv" <<'PY'
import os
import stat
import struct
import sys

path = sys.argv[1]
fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
try:
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode):
        raise ValueError("not a regular file: {}".format(path))
    fh = os.fdopen(fd, "rb")
except Exception:
    os.close(fd)
    raise
with fh:
    d = fh.read()

if len(d) < 0x40 or d[:2] != b"MZ":
    raise ValueError("not a PE image: {}".format(path))
pe = struct.unpack_from("<I", d, 0x3C)[0]
if pe + 24 > len(d) or d[pe:pe + 4] != b"PE\x00\x00":
    raise ValueError("missing PE signature: {}".format(path))
machine, nsec = struct.unpack_from("<HH", d, pe + 4)
optsz, = struct.unpack_from("<H", d, pe + 20)
opt = pe + 24
if opt + optsz > len(d) or optsz < 2:
    raise ValueError("truncated PE optional header: {}".format(path))
magic, = struct.unpack_from("<H", d, opt)

if magic == 0x20B:
    sec_base = opt + optsz
    if sec_base + 40 * nsec > len(d):
        raise ValueError("truncated PE section table: {}".format(path))
    secs = []
    for i in range(nsec):
        vsize, va, rsize, roff = struct.unpack_from("<IIII", d, sec_base + 40 * i + 8)
        secs.append((va, min(vsize or rsize, rsize), rsize, roff))

    def rva_to_off(rva, need=1):
        for va, span, rsize, roff in secs:
            if va <= rva < va + span:
                rel = rva - va
                if rel + need <= rsize and roff + rel + need <= len(d):
                    return roff + rel
        return None

    has_chpe = False
    if optsz >= 112 + 8 * 11:
        base, = struct.unpack_from("<Q", d, opt + 24)
        ndirs, = struct.unpack_from("<I", d, opt + 108)
        if ndirs > 10:
            lc_rva, lc_size = struct.unpack_from("<II", d, opt + 112 + 8 * 10)
            if lc_rva != 0 and lc_size >= 4:
                lc_off = rva_to_off(lc_rva, 4)
                if lc_off is not None:
                    own_size, = struct.unpack_from("<I", d, lc_off)
                    eff_size = min(own_size, lc_size)
                    chpe_off = rva_to_off(lc_rva + 0xC8, 8) if eff_size >= 0xC8 + 8 else None
                    if chpe_off is not None:
                        chpe_va, = struct.unpack_from("<Q", d, chpe_off)
                        if chpe_va > base and rva_to_off(chpe_va - base, 12) is not None:
                            has_chpe = True

    if machine == 0xA64E or (machine == 0xAA64 and has_chpe):
        print("arm64x")
    elif machine == 0xAA64:
        print("arm64")
    elif machine == 0xA641 or (machine == 0x8664 and has_chpe):
        print("arm64ec")
    elif machine == 0x8664:
        print("x86_64")
    else:
        print("unknown-0x{:x}".format(machine))
elif magic == 0x10B:
    print("i386" if machine == 0x014C else "unknown-0x{:x}".format(machine))
else:
    raise ValueError("unknown PE optional header magic 0x{:x}: {}".format(magic, path))
PY
)
  if [ "$wm_actual_arch" != "$WINEMAGIC_ARCH" ]; then
    echo "winemagic: built $W/aarch64-windows/winemagic.drv is $wm_actual_arch, expected $WINEMAGIC_ARCH" >&2
    exit 1
  fi
  wm_pe_cflags=$(printf '%s' "${WINEMAGIC_PE_CFLAGS:-}" | tr '\t\r\n' '   ' | tr -s ' ' | sed 's/^ //; s/ $//')
  wm_unix_cflags=$(printf '%s' "${WINEMAGIC_CFLAGS:-}" | tr '\t\r\n' '   ' | tr -s ' ' | sed 's/^ //; s/ $//')
  wm_teb_tsd=
  if [ -n "${VMM_TEB_TSD:-}" ]; then wm_teb_tsd=1; fi
  case " $wm_pe_cflags " in
    *"WINE_ARM64_TEB_TSD"*) wm_teb_tsd=1 ;;
  esac
  wm_pe_has_teb_tsd() {
    local defs
    defs=$("$@" -dM -E "$HERE/dllmain.c" "${PEFLAGS[@]}" ${WINEMAGIC_PE_CFLAGS:-} 2>/dev/null) || return 1
    grep -qE '^#define WINE_ARM64_TEB_TSD([[:space:]]|$)' <<<"$defs"
  }
  if [ -z "$wm_teb_tsd" ]; then
    if [ "$WINEMAGIC_ARCH" = arm64x ]; then
      if wm_pe_has_teb_tsd "$MINGW/aarch64-w64-mingw32-clang" --no-default-config || \
         wm_pe_has_teb_tsd "$MINGW/arm64ec-w64-mingw32-clang" --no-default-config; then
        wm_teb_tsd=1
      fi
    elif wm_pe_has_teb_tsd "$LLVM/clang" --target=aarch64-windows --no-default-config; then
      wm_teb_tsd=1
    fi
  fi
  if [ -z "$wm_teb_tsd" ] && [ -f "$B/Makefile" ] && [ ! -L "$B/Makefile" ]; then
    if python3 -I - "$B/Makefile" <<'PY'
import os, re, stat, sys
pat = re.compile(rb"(?:^|\s)-D\s*WINE_ARM64_TEB_TSD(?:=|\s|$)")
fd = os.open(sys.argv[1], os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
try:
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        sys.exit(1)
    fh = os.fdopen(fd, "rb")
except Exception:
    os.close(fd)
    raise
with fh:
    for line in fh:
        if line.lstrip().startswith(b"#"):
            continue
        if b"WINE_ARM64_TEB_TSD" in line and pat.search(line):
            sys.exit(0)
sys.exit(1)
PY
    then
      wm_teb_tsd=1
    fi
  fi
  python3 -I "$ES" record "$APP" --component winemagic --root "$ROOT" \
    --crate vmmate-display --flag "WINEMAGIC_ARCH=$wm_actual_arch" \
    --flag "VMM_TEB_TSD=$wm_teb_tsd" \
    --flag "WINEMAGIC_PE_CFLAGS=$wm_pe_cflags" \
    --flag "WINEMAGIC_CFLAGS=$wm_unix_cflags" \
    "${wm_files[@]}"
  echo "winemagic ($wm_actual_arch) installed into $APP"
  exit 0
fi

# Rust core, x86_64 like the engine (aarch64 build for the native track: same source).
core_dylib x86_64-apple-darwin "$OUT/libvmmate_display-x86_64.dylib"

# Unix side: the LGPL glue (build-glue.sh, also in the engine source drop).
"$HERE/build-glue.sh" "$B" "$S" "$OUT/winemagic.so" x86_64 > /dev/null

# PE side, both architectures (WoW64 processes load the 32-bit one).
pe() { # arch triple extra-ldflags
  local a=$1 t=$2
  "$t-gcc" -c -o "$OUT/dllmain-$a.o" "$HERE/dllmain.c" -I"$B/include" -I"$S/include" -I"$S/include/msvcrt" \
    -D_UCRT -D__WINESRC__ -D__WINE_PE_BUILD -O2 -Wall
  "$B/tools/winegcc/winegcc" -o "$OUT/winemagic-$a.drv" --wine-objdir "$B" -b "$t" -Wl,--wine-builtin -shared \
    "$HERE/winemagic.drv.spec" "$OUT/dllmain-$a.o" "$B/dlls/winecrt0/$a-windows/libwinecrt0.a" "$B/dlls/ucrtbase/$a-windows/libucrtbase.a" \
    "$B/dlls/kernel32/$a-windows/libkernel32.a" "$B/dlls/ntdll/$a-windows/libntdll.a" ${3:-}
}
pe x86_64 x86_64-w64-mingw32
pe i386 i686-w64-mingw32 -Wl,--disable-stdcall-fixup

# PE modules ship without DWARF, like the rest of the engine (apps hash loaded modules).
x86_64-w64-mingw32-strip --strip-debug "$OUT/winemagic-x86_64.drv"
i686-w64-mingw32-strip --strip-debug "$OUT/winemagic-i386.drv"
# The native GPU process (VMMATE_GPU_PROCESS=1, gpuproc.rs): arm64, next to winemagic.so.
(cd "$ROOT" && "$HOME/.cargo/bin/cargo" build -q --release -p vmmate-display --features gpu --bin vmmate-gpu-host --target aarch64-apple-darwin)
rm -f "$W/x86_64-unix/vmmate-gpu-host" "$W/x86_64-unix/winemagic.so" "$W/x86_64-unix/libvmmate_display.dylib"
install -m 755 "$TARGET/aarch64-apple-darwin/release/vmmate-gpu-host" "$W/x86_64-unix/vmmate-gpu-host"
install -m 755 "$OUT/libvmmate_display-x86_64.dylib" "$W/x86_64-unix/libvmmate_display.dylib"
install -m 755 "$OUT/winemagic.so" "$W/x86_64-unix/winemagic.so"
install -m 644 "$OUT/winemagic-x86_64.drv" "$W/x86_64-windows/winemagic.drv"
install -m 644 "$OUT/winemagic-i386.drv" "$W/i386-windows/winemagic.drv"
echo "winemagic installed into $APP"
