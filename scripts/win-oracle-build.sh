#!/usr/bin/env bash
# win-oracle-build.sh: builds, on Linux with mingw-w64, everything the real-Windows oracle runs (run by
# .github/workflows/win-oracle.yml, and by hand to check it builds). x86_64 and i686 each:
#   our probes      tests/engine/difffuzz/dfz_{bcrypt,xinput,gdi,wic}.c (scripts/diff-fuzz.py's record format),
#                   tests/winoracle/{d3d9oracle,fontmetrics}.c, tests/engine/{d3d9msaa,d3d9caps}.c
#   Wine's tests    the conformance tests of bcrypt, xinput1_3, gdi32, windowscodecs and msvcrt from the Wine 9.0
#                   source release (LGPL; sha256-pinned; the same version as Ubuntu's wine 9.0, the Wine arm that
#                   scripts/win-oracle.py runs on Linux), configured with no host libraries
#   cases           tests/engine/difffuzz/regress/*.cases
#   spec probes     <arch>/probes/<name>.exe from docs/specs/probes (tests/winoracle/probes.manifest), and probes.txt
# The workflow puts the pinned llvm-mingw (the repository's toolchain) first on PATH, which adds aarch64 probes.
# Static links (no MinGW runtime DLLs to ship) and mingw's own printf (-D__USE_MINGW_ANSI_STDIO=1), so a record
# is formatted by the probe on every system, never by the system's msvcrt.
#   scripts/win-oracle-build.sh OUT_DIR [WINE_SRC_CACHE]     -> OUT_DIR/{x86_64,i686,cases}/, OUT_DIR/MANIFEST.txt
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$(mkdir -p "${1:?usage: win-oracle-build.sh OUT_DIR [WINE_SRC_CACHE]}" && cd "$1" && pwd)
CACHE=${2:-$OUT/../wine-src}
WINE_VER=9.0
WINE_SHA=7cfd090a5395f5b76d95bb5defac8a312c8de4c070c1163b8b58da38330ca6ee
WINE_COMMIT=fd1153552d779e1ac14b0b1c48fbd1cde894eb0a
MODULES="bcrypt xinput1_3 gdi32 windowscodecs msvcrt"
mkdir -p "$OUT/x86_64" "$OUT/i686" "$OUT/cases" "$CACHE"
J=$(nproc)
D=$ROOT/tests/engine
probe() { # probe <arch> <source> <name> <libs...>
    local a=$1 src=$2 name=$3
    shift 3
    "$a-w64-mingw32-gcc" -O2 -w -static -D__USE_MINGW_ANSI_STDIO=1 -o "$OUT/$a/$name.exe" "$src" "$@"
}
ARCHS="x86_64 i686"
# aarch64 (native on Windows on Arm) only with a toolchain that has it, e.g. llvm-mingw; no Wine tests for it
command -v aarch64-w64-mingw32-gcc > /dev/null && ARCHS="$ARCHS aarch64" && mkdir -p "$OUT/aarch64"
for a in $ARCHS; do
    probe "$a" "$D/difffuzz/dfz_bcrypt.c" dfz_bcrypt -lbcrypt
    probe "$a" "$D/difffuzz/dfz_xinput.c" dfz_xinput
    probe "$a" "$D/difffuzz/dfz_gdi.c" dfz_gdi -lgdi32 -luser32 -lmsimg32
    probe "$a" "$D/difffuzz/dfz_wic.c" dfz_wic -lole32 -lwindowscodecs -luuid
    probe "$a" "$ROOT/tests/winoracle/d3d9oracle.c" d3d9oracle -ld3d9 -ldxgi -ld3d11 -lgdi32 -luser32
    probe "$a" "$ROOT/tests/winoracle/fontmetrics.c" fontmetrics -lgdi32
    probe "$a" "$D/d3d9msaa.c" d3d9msaa -ld3d9
    probe "$a" "$D/d3d9caps.c" d3d9caps -ld3d9 -lgdi32
done
cp "$D"/difffuzz/regress/*.cases "$OUT/cases/"
echo "win-oracle-build: probes built"

# The spec probes (sets=probes only): scripts/win-oracle-probes.sh builds the manifest's C probes and writes probes.txt
: > "$OUT/probes.txt"
[ "${WO_SETS:-}" != probes ] || "$ROOT/scripts/win-oracle-probes.sh" "$OUT"

# The release tarball when it is in the cache (sha256-pinned), else the tag from GitHub's Wine mirror (commit-pinned;
# hosted runners reach GitHub even when their DNS fails for other hosts, as on 11 Nov 2026).
TAR=$CACHE/wine-$WINE_VER.tar.xz
SRC=$CACHE/wine-$WINE_VER
if [ ! -f "$SRC/configure" ] && [ -s "$TAR" ]; then
    got=$(sha256sum "$TAR")
    [ "${got%% *}" = "$WINE_SHA" ] || { echo "win-oracle-build: $TAR has sha256 ${got%% *}, want $WINE_SHA" >&2; exit 1; }
    tar -xf "$TAR" -C "$CACHE"
elif [ ! -f "$SRC/configure" ]; then
    git -c advice.detachedHead=false clone -q --depth 1 --branch "wine-$WINE_VER" https://github.com/wine-mirror/wine "$SRC"
    got=$(git -C "$SRC" rev-parse HEAD)
    [ "$got" = "$WINE_COMMIT" ] || { echo "win-oracle-build: wine-$WINE_VER is commit $got, want $WINE_COMMIT" >&2; exit 1; }
fi
# winegcc links with <target>-gcc when one is on PATH and then adds libgcc.a, which llvm-mingw's gcc-named clang
# wrappers lack: build Wine through a copy of the toolchain's bin without the gcc names, with clang told its runtime
MPATH=$PATH
if LB=$(dirname "$(command -v x86_64-w64-mingw32-clang 2>/dev/null)") && [ "$LB" != . ] && [ -x "$LB/x86_64-w64-mingw32-gcc" ]; then
    rm -rf "$CACHE/shim" && mkdir -p "$CACHE/shim"
    for f in "$LB"/*; do case $f in *-gcc | *-g++ | */clang) ;; *) ln -s "$f" "$CACHE/shim/" ;; esac; done
    # Wine 9.0 calls clang with --no-default-config, which drops llvm-mingw's compiler-rt default: winegcc would
    # then ask for libgcc.a
    printf '#!/bin/sh
exec "%s/clang" "$@" --rtlib=compiler-rt -Wno-unused-command-line-argument
' "$LB" > "$CACHE/shim/clang"
    chmod +x "$CACHE/shim/clang"
    MPATH=$(printf '%s' ":$PATH:" | sed "s#:$LB:#:$CACHE/shim:#; s#^:##; s#:\$##")
fi
B=$CACHE/build-$WINE_VER
mkdir -p "$B"
if [ ! -f "$B/Makefile" ]; then
    WO=""
    for x in x freetype gnutls alsa pulse dbus cups sane usb v4l2 gphoto krb5 netapi opencl pcap sdl udev unwind \
             vulkan wayland gstreamer fontconfig capi coreaudio inotify oss osmesa opengl pcsclite xcomposite xcursor \
             xfixes xinerama xinput xinput2 xrandr xrender xshape xshm xxf86vm; do WO="$WO --without-$x"; done
    # shellcheck disable=SC2086
    # llvm-mingw's *-gcc names are clang: name clang itself, or Wine links libgcc.a
    command -v x86_64-w64-mingw32-clang > /dev/null && WO="$WO x86_64_CC=x86_64-w64-mingw32-clang i386_CC=i686-w64-mingw32-clang"
    (cd "$B" && PATH=$MPATH "$SRC/configure" --enable-archs=i386,x86_64 $WO > configure.log 2>&1) \
        || { tail -20 "$B/configure.log" >&2; exit 1; }
fi
T=""
for m in $MODULES; do for wa in x86_64 i386; do T="$T dlls/$m/tests/$wa-windows/${m}_test.exe"; done; done
# shellcheck disable=SC2086
PATH=$MPATH make -C "$B" -j"$J" $T > "$B/make.log" 2>&1 || { tail -30 "$B/make.log" >&2; exit 1; }
for m in $MODULES; do
    cp "$B/dlls/$m/tests/x86_64-windows/${m}_test.exe" "$OUT/x86_64/"
    cp "$B/dlls/$m/tests/i386-windows/${m}_test.exe" "$OUT/i686/"
done
echo "win-oracle-build: Wine $WINE_VER tests built"
{
    echo "commit $(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
    echo "wine $WINE_VER $WINE_SHA"
    echo "cc $(command -v x86_64-w64-mingw32-gcc) $(x86_64-w64-mingw32-gcc --version | head -1)"
    (cd "$OUT" && find $ARCHS cases probes.txt -type f | sort | xargs sha256sum)
} > "$OUT/MANIFEST.txt"
echo "WIN-ORACLE BUILD OK $(grep -c . "$OUT/MANIFEST.txt") lines"
