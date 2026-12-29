#!/usr/bin/env bash
# Build upstream Wine for Linux (new WoW64: x86_64 + i386 PE, no 32-bit unix libs) so
# scripts/face-wine-tests.py can run Wine's conformance tests against our Rust PE faces
# without a Mac. Scratch only: the LGPL source and build output stay in the cache directory,
# never in the repository, never shipped.
#
# usage: scripts/wine-linux-build.sh [--dir DIR] [--jobs N] [--print-dir] [--print-llvm]
#   DIR defaults to $VMMATE_WINE_LINUX_DIR or ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/flip-parity/wine-linux.
#   Prints the build directory (DIR/build, holding ./wine and the test exes) on success.
#   Also unpacks the Mac's pinned llvm-mingw release (engine/install-llvm-mingw.sh's VER) in its Linux
#   build into DIR/llvm-mingw-<ver>: build-module.py --linux links the fronts with its lld-link, as the
#   Mac does (Ubuntu's lld 18 and 20 mangle i386 .def forward targets to "_<dll>.<name>"; LLVM 23 does not).
#   --print-llvm prints that toolchain's bin directory.
#   Needs mingw-w64 (both targets), flex and bison; libfreetype-dev and libpulse-dev are optional (usp10's
#   shaping and dsound's device). 11.18 is the reference engine's Wine
#   base: move both together.
set -euo pipefail

WINE_VERSION=11.18
WINE_URL="https://dl.winehq.org/wine/source/11.x/wine-${WINE_VERSION}.tar.xz"
WINE_SHA256=c6282f6d4daecf11f3ab9f9a2b6c598f67be7e28c363ba2cae8a3c44b611e7a4
LLVM_MINGW_VER=20261006
LLVM_MINGW_NAME=llvm-mingw-${LLVM_MINGW_VER}-ucrt-ubuntu-22.04-x86_64
LLVM_MINGW_URL="https://github.com/mstorsjo/llvm-mingw/releases/download/${LLVM_MINGW_VER}/${LLVM_MINGW_NAME}.tar.xz"
LLVM_MINGW_SHA256=5f9c6ed95b2d4bdb2869a488c5fd5857fbdabcf288a0aa3eb1da43f6a08d8ab4

dir="${VMMATE_WINE_LINUX_DIR:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/flip-parity/wine-linux}"
jobs="$(nproc 2>/dev/null || echo 4)"
print_only=0
print_llvm=0
while [ $# -gt 0 ]; do
  case "$1" in
    --dir) dir="$2"; shift 2 ;;
    --jobs) jobs="$2"; shift 2 ;;
    --print-dir) print_only=1; shift ;;
    --print-llvm) print_llvm=1; shift ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "wine-linux-build: unknown argument $1" >&2; exit 2 ;;
  esac
done

build="$dir/build"
llvm="$dir/$LLVM_MINGW_NAME/bin"
if [ "$print_only" = 1 ]; then echo "$build"; exit 0; fi
if [ "$print_llvm" = 1 ]; then echo "$llvm"; exit 0; fi

if [ "$(uname -s)" != Linux ]; then
  echo "wine-linux-build: Linux only (the Mac runs scripts/winetest.py against an engine)" >&2
  exit 2
fi
for tool in x86_64-w64-mingw32-gcc i686-w64-mingw32-gcc flex bison make curl pkg-config flock; do
  command -v "$tool" >/dev/null || { echo "wine-linux-build: missing $tool" >&2; exit 2; }
done

mkdir -p "$dir"
# one build per cache directory at a time (two runs would race on the unpack and configure)
exec 9>"$dir/.lock"
flock -n 9 || { echo "wine-linux-build: another run holds $dir/.lock" >&2; exit 1; }
tarball="$dir/wine-${WINE_VERSION}.tar.xz"
src="$dir/wine-${WINE_VERSION}"

if [ ! -f "$tarball" ]; then
  curl -fsSL --retry 3 -o "$tarball.part" "$WINE_URL"
  mv "$tarball.part" "$tarball"
fi
got="$(sha256sum "$tarball" | cut -d' ' -f1)"
if [ "$got" != "$WINE_SHA256" ]; then
  echo "wine-linux-build: sha256 mismatch for $tarball: $got (want $WINE_SHA256)" >&2
  exit 1
fi
# The unpacked trees are tied to the verified tarballs by a stamp: a cache directory unpacked from other
# sources (another pin, or before the stamp existed with no tarball left to check) is refused.
stamp="$dir/sources.sha256"
want="wine-$WINE_VERSION $WINE_SHA256 $LLVM_MINGW_NAME $LLVM_MINGW_SHA256"
if [ -f "$stamp" ] && [ "$(cat "$stamp")" != "$want" ]; then
  echo "wine-linux-build: $dir was unpacked from other sources ($stamp); remove it and rerun" >&2
  exit 1
fi
# unpack beside, then rename: a tar killed half-way never leaves a tree that looks complete
unpack() {  # unpack <tarball> <tree it makes>
  rm -rf "$dir/.unpack"; mkdir "$dir/.unpack"
  tar -C "$dir/.unpack" -xf "$1"
  rm -rf "$2"; mv "$dir/.unpack/$(basename "$2")" "$2"; rm -rf "$dir/.unpack"
}
[ -f "$src/configure" ] || unpack "$tarball" "$src"

lt="$dir/$LLVM_MINGW_NAME.tar.xz"
if [ ! -x "$llvm/lld-link" ] && [ ! -f "$lt" ]; then
  curl -fsSL --retry 3 -o "$lt.part" "$LLVM_MINGW_URL" && mv "$lt.part" "$lt"
fi
if [ -f "$lt" ]; then
  got="$(sha256sum "$lt" | cut -d' ' -f1)"
  if [ "$got" != "$LLVM_MINGW_SHA256" ]; then
    echo "wine-linux-build: sha256 mismatch for $lt: $got (want $LLVM_MINGW_SHA256)" >&2
    exit 1
  fi
elif [ ! -f "$stamp" ]; then
  echo "wine-linux-build: $llvm has no tarball or stamp to check it against; remove it and rerun" >&2
  exit 1
fi
[ -x "$llvm/lld-link" ] || unpack "$lt" "$dir/$LLVM_MINGW_NAME"
echo "$want" > "$stamp.tmp" && mv "$stamp.tmp" "$stamp"

mkdir -p "$build"
# usp10's tests shape real fonts (FreeType) and dsound's need an audio device (PulseAudio, a null sink
# is enough): build them in when the dev packages exist, else Wine's tests skip those paths.
optional=()
for pair in freetype:freetype2 pulse:libpulse; do
  if pkg-config --exists "${pair#*:}" 2>/dev/null; then optional+=("--with-${pair%%:*}"); else optional+=("--without-${pair%%:*}"); fi
done
echo "wine-linux-build: optional packages: ${optional[*]}" >&2
# a build configured with other optional packages (e.g. before libfreetype-dev was installed) is reconfigured
opts="$build/vmmate-configure.opts"
if [ ! -f "$build/Makefile" ] || [ "$(cat "$opts" 2>/dev/null)" != "${optional[*]}" ]; then
  (cd "$build" && "$src/configure" --enable-archs=i386,x86_64 --without-x --without-wayland \
     "${optional[@]}" --without-gstreamer --without-vulkan --without-opengl --without-cups \
     --without-alsa --without-oss --without-sane --without-gphoto \
     --without-usb --without-v4l2 --without-pcap --without-netapi --without-krb5 \
     --without-capi --without-dbus --without-udev --without-unwind --without-sdl \
     --without-ffmpeg --without-inotify --without-xinerama \
     > "$dir/configure.log" 2>&1) || { tail -n 20 "$dir/configure.log" >&2; exit 1; }
  echo "${optional[*]}" > "$opts"
fi

# Wine's tests need the whole runtime (ntdll, kernel32, ole32, ...), so build everything once;
# a rerun is incremental.
make -C "$build" -j"$jobs" > "$dir/make.log" 2>&1 || { tail -n 30 "$dir/make.log" >&2; exit 1; }
test -x "$build/wine" || { echo "wine-linux-build: $build/wine missing after make" >&2; exit 1; }
echo "$build"
