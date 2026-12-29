#!/usr/bin/env bash
# Native arm64 Wine with an ARM64EC PE side (docs/designs/x86-emulator.md section 6):
# the same tree as engine/build-arm64.sh (crossover-sources-26.3.0 + Rosetta 0004 + patches-arm64
# + patches-arm64ec)
# configured with --enable-archs=arm64ec,aarch64, so every PE module is an ARM64X hybrid (native
# arm64 + ARM64EC halves) and x86-64 programs can load the system DLLs through ARM64EC entry/exit
# thunks. x86-64 app code runs in VMMate's emulator (xtajit64.dll + xtajit64.so from
# crates/vmmate-xtajit, installed by the `xtajit` step).
#
# Toolchain: the pinned llvm-mingw (engine/install-llvm-mingw.sh, lane A; clang/lld 23 with ARM64EC and
# ARM64X support) for all three PE compilers (arm64ec, aarch64, and x86_64 for the few x64-only
# pieces Wine builds for ARM64EC); Apple clang for the unix side. Nothing else is installed.
#
# Usage: engine/build-arm64ec.sh <work-dir> <step...>
#   <work-dir>/cx/sources/wine   Wine source (copy of the pristine tree)
#   steps: patch | configure | make [targets...] | install | deps | xtajit
# The engine goes to ~/.vmmate/engines/${ENGINE_NAME:-wine-arm64ec-dev}.
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
ENGINE_DIR=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$ENGINE_DIR/.." && pwd)
WORK=$(cd "${1:?work dir}" && pwd); shift
ENGINE_NAME=${ENGINE_NAME:-wine-arm64ec-dev}
DEST="$HOME/.vmmate/engines/$ENGINE_NAME"
PREFIX="$DEST/Wine.app/Contents/Resources/wine"
SRC="$WORK/cx/sources/wine"
BUILD="$WORK/build"
MINGW_BIN=$("$ENGINE_DIR/install-llvm-mingw.sh" --verify 2>/dev/null || echo "$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin")
export PATH="$MINGW_BIN:/opt/homebrew/opt/bison/bin:$PATH"
JOBS=$(sysctl -n hw.ncpu)
KUSD="-DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000"

step=${1:?step}; shift
case "$step" in
patch)
  for p in "$ENGINE_DIR"/patches/0004-*.patch "$ENGINE_DIR"/patches-arm64/*.patch "$ENGINE_DIR"/patches-arm64ec/*.patch; do
    [ -e "$p" ] || continue
    patch -p1 -R --dry-run -s -f -d "$SRC" < "$p" >/dev/null 2>&1 || patch -p1 -s -f -d "$SRC" < "$p"  # idempotent
  done
  python3 -I "$ENGINE_DIR/arm64/gen-syscall-abi.py" "$SRC" dlls/ntdll/ntsyscalls.h dlls/ntdll/unix/vmm_syscall_abi.h \
    include/winternl.h include/ddk/wdm.h include/ntsecapi.h dlls/ntdll/unix/file.c
  python3 -I "$ENGINE_DIR/arm64/gen-syscall-abi.py" "$SRC" dlls/win32u/win32syscalls.h dlls/win32u/vmm_syscall_abi.h \
    include/ntuser.h include/ntgdi.h include/ddk/d3dkmthk.h include/winternl.h | cut -c1-120
  ;;
configure)
  mkdir -p "$BUILD" && cd "$BUILD"
  # Both halves read the TEB from x18, which the SDK-11 loader link keeps (VMM_TEB_TSD=1: the
  # aarch64 halves from TSD slot 6, patches-arm64/0001, as engine/build-arm64.sh). clang 23's arm64ec defines __x86_64__ (Wine's headers need it for
  # the AMD64 CONTEXT); patches-arm64ec/0001 keeps winnt.h's x86 asm out of ARM64EC code.
  # M1 baseline by features for the ARM PE compilers, as engine/build-arm64.sh (VMM_PE_MARCH= to disable).
  PE_MARCH=${VMM_PE_MARCH-armv8.4-a+norcpc}
  PE_ARCH=${PE_MARCH:+-march=$PE_MARCH}
  CC=/usr/bin/clang CFLAGS="-g -O2 $KUSD" \
  aarch64_CC=aarch64-w64-mingw32-clang aarch64_CFLAGS="-g -O2 $PE_ARCH ${VMM_TEB_TSD:+-DWINE_ARM64_TEB_TSD} $KUSD" \
  arm64ec_CC=arm64ec-w64-mingw32-clang arm64ec_CFLAGS="-g -O2 $PE_ARCH $KUSD" \
  x86_64_CC=x86_64-w64-mingw32-clang x86_64_CFLAGS="-g -O2 $KUSD" \
  FREETYPE_CFLAGS="-I/opt/homebrew/include/freetype2" FREETYPE_LIBS="-L/opt/homebrew/lib -lfreetype" \
  GNUTLS_CFLAGS="-I/opt/homebrew/include" GNUTLS_LIBS="-L/opt/homebrew/lib -lgnutls" \
  "$SRC/configure" --prefix="$PREFIX" --enable-archs=arm64ec,aarch64 --without-x --disable-tests --disable-winemac.drv \
    --without-gstreamer --without-cups --without-gphoto --without-sane --without-krb5 --without-netapi \
    --without-pcap --without-usb --without-v4l2 --without-wayland --without-opencl \
    --without-sdl --without-capi --without-dbus --without-pulse --without-oss \
    --without-alsa --without-inotify > configure.log 2>&1 || { tail -40 configure.log; exit 1; }
  grep -E "^configure: (WARNING|error)" configure.log || true
  pin() { grep -q "^#define $1 " include/config.h && sed -i '' "s|^#define $1 .*|#define $1 \"$2\"|" include/config.h || printf '\n#define %s "%s"\n' "$1" "$2" >> include/config.h; }
  pin SONAME_LIBFREETYPE libfreetype.6.dylib
  pin SONAME_LIBGNUTLS /opt/homebrew/lib/libgnutls.30.dylib
  pin SONAME_LIBVULKAN libMoltenVK.dylib
  ;;
make)
  cd "$BUILD"
  make -j"$JOBS" "$@" > make.log 2>&1 || { grep -E "error|Error" make.log | head -40; exit 1; }
  echo "make ok: ${*:-all}"
  ;;
install)
  [ -e "$DEST" ] && [ -z "${REINSTALL:-}" ] && { echo "destination exists: $DEST (REINSTALL=1 to replace)" >&2; exit 1; }
  if [ -n "${REINSTALL:-}" ]; then
    case "$DEST" in "$HOME"/.vmmate/engines/wine-arm64ec-*) rm -rf "$DEST" ;; *) exit 1 ;; esac
  fi
  cd "$BUILD" && make install > install.log 2>&1 || { tail -20 install.log; exit 1; }
  cat > "$PREFIX/../vmmate-engine.json" <<JSON
{"name":"$ENGINE_NAME","arch":"arm64","pe_archs":["arm64ec","aarch64"],"x86_64":"vmmate-xtajit","source":"crossover-sources-26.3.0 (LGPL, Wine 11.0 + CodeWeavers patches) + vmmate patches-arm64, native aarch64-apple-darwin unix side + ARM64X (arm64ec+aarch64) PE side, x86-64 app code through VMMate's emulator (xtajit64), built by vmmate (dev, lane B phase 2)","env":{}}
JSON
  echo "installed at $DEST"
  ;;
deps)
  U="$PREFIX/lib/wine/aarch64-unix"
  install -m 644 /opt/homebrew/opt/freetype/lib/libfreetype.6.dylib "$U/libfreetype.6.dylib"
  install -m 644 /opt/homebrew/opt/libpng/lib/libpng16.16.dylib "$U/libpng16.16.dylib"
  install_name_tool -id @rpath/libfreetype.6.dylib \
    -change /opt/homebrew/opt/libpng/lib/libpng16.16.dylib @loader_path/libpng16.16.dylib "$U/libfreetype.6.dylib" 2>/dev/null
  install_name_tool -id @rpath/libpng16.16.dylib "$U/libpng16.16.dylib" 2>/dev/null
  codesign -s - -f "$U/libfreetype.6.dylib" "$U/libpng16.16.dylib"
  ;;
xtajit)
  # VMMate's emulator in place of Wine's stub: the ARM64EC PE shim (xtajit64.dll) and the Rust
  # emulator as its unix library (xtajit64.so, aarch64-apple-darwin).
  "$REPO/crates/vmmate-xtajit/build.sh" "$BUILD" "$SRC" "$PREFIX/lib/wine"
  ;;
*) echo "unknown step $step" >&2; exit 1 ;;
esac
