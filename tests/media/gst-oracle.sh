#!/usr/bin/env bash
# M0 of docs/designs/mfplat-rust.md: the research-only GStreamer oracle engine
# `wine-arm64x-wow-gst` (Option A, Wine's winegstreamer on GStreamer), whose winetest board gives
# the numbers vmmate-media must reach. NEVER shipped or committed: the GStreamer binaries come from
# gstreamer.freedesktop.org's macOS packages (sha256-pinned below), extracted locally with
# pkgutil (nothing installed system-wide). The plugin set mirrors CrossOver 26.3's (§2.2): no
# gst-libav (FFmpeg) and no GPL plugins, so WMV/WMA stay undecoded as on CrossOver.
#
# The engine is an APFS clone of the reference engine plus winegstreamer built from an APFS clone
# of the reference build tree reconfigured --with-gstreamer (everything else is unchanged and not
# rebuilt). The reference engine and its tree are only read.
#
# Usage (heavy-build lock): scripts/with-lock.sh heavy-build tests/media/gst-oracle.sh <step...>
#   steps: fetch | prefix | clone | configure | make | install
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
W=${VMM_GST_WORK:-$HOME/.vmmate/work/media-gst}
REF_WORK=$HOME/.vmmate/wine-ref
REF_ENGINE=$HOME/.vmmate/engines/wine-arm64x-wow-ref1
ENGINE=$HOME/.vmmate/engines/wine-arm64x-wow-gst
PREFIX=$ENGINE/Wine.app/Contents/Resources/wine
GST=$W/gst
VER=1.28.8
URL=https://gstreamer.freedesktop.org/data/pkg/osx/$VER
RUNTIME_SHA=d371ab04a7632713626836c2fc234e863cc98484c74c473eba99b0fbd9b3a3fe
DEVEL_SHA=e6d380bc17be7eccf13e0154567d4718fc9321da822408c7ca0cd808b3d4a3f7
# Close to CrossOver's set: core (coreelements, typefind, audioconvert, videoconvertscale, app),
# codecs (demuxers isomp4, avi, wavparse, parsers, and its decoders: openh264, vpx, dav1d, opus,
# vorbis, flac, mpg123, ...), codecs-restricted (asf demux and others), playback (decodebin,
# playbin), system (applemedia: the vtdec/vtdec_hw and atdec decoders on VideoToolbox and
# AudioToolbox, osxaudio, opengl). Excluded: gst-libav (FFmpeg) and the GPL plugins.
# lib/gstreamer-oracle in the engine marks it as this oracle: packaging refuses such an engine.
PKGS="base-system-1.0 gstreamer-1.0-core gstreamer-1.0-codecs gstreamer-1.0-codecs-restricted gstreamer-1.0-playback gstreamer-1.0-system gstreamer-1.0-encoding gstreamer-1.0-effects"
MINGW="$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin"
KUSD="-DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000"
JOBS=4

case "${1:?step}" in
fetch)
  mkdir -p "$W/dl" && cd "$W/dl"
  for f in "gstreamer-1.0-$VER-universal.pkg:$RUNTIME_SHA" "gstreamer-1.0-devel-$VER-universal.pkg:$DEVEL_SHA"; do
    n=${f%%:*}; sum=${f##*:}
    [ -f "$n" ] || curl -sfO "$URL/$n"
    [ "$(shasum -a 256 < "$n" | cut -c1-64)" = "$sum" ] || { echo "$n: sha256 mismatch" >&2; exit 1; }
  done
  rm -rf "$W/rt" "$W/devx"
  pkgutil --expand-full "gstreamer-1.0-$VER-universal.pkg" "$W/rt/x"
  pkgutil --expand-full "gstreamer-1.0-devel-$VER-universal.pkg" "$W/devx/x"
  shasum -a 256 "$W/rt/x/Resources/license.txt"
  ;;
prefix)
  rm -rf "$GST"; mkdir -p "$GST"
  for p in $PKGS; do
    rsync -a "$W/rt/x/$p-$VER-universal.pkg/Payload/" "$GST/"
    d="$W/devx/x/$p-devel-$VER-universal.pkg/Payload"
    if [ -d "$d" ]; then rsync -a "$d/" "$GST/"; fi
  done
  [ ! -e "$GST/lib/gstreamer-1.0/libgstlibav.dylib" ] || { echo "libav must not be in the oracle" >&2; exit 1; }
  ;;
clone)
  [ -d "$W/build" ] || cp -c -R -p "$REF_WORK/cx" "$REF_WORK/build" "$REF_WORK/patched" "$REF_WORK/tools" "$W/"
  [ -d "$ENGINE" ] || cp -c -R -p "$REF_ENGINE" "$ENGINE"
  ;;
configure)
  cd "$W/build"
  export PATH="$W/tools/bin:/opt/homebrew/opt/bison/bin:$MINGW:$PATH:/opt/homebrew/opt/llvm/bin"
  export PKG_CONFIG_PATH="$GST/lib/pkgconfig"
  export aarch64_CC="$MINGW/aarch64-w64-mingw32-clang" arm64ec_CC="$MINGW/arm64ec-w64-mingw32-clang" \
    arm64ec_CFLAGS="-g -O2 -DWINE_ARM64_TEB_TSD $KUSD" x86_64_CC="$MINGW/x86_64-w64-mingw32-clang" \
    x86_64_CFLAGS="-g -O2 $KUSD" i386_CC="$MINGW/i686-w64-mingw32-clang" i386_CFLAGS="-g -O2"
  mods="gstreamer-1.0 gstreamer-video-1.0 gstreamer-audio-1.0 gstreamer-tag-1.0"
  cp -p include/config.h config.h.before
  CC=/usr/bin/clang CFLAGS="-g -O2 $KUSD" aarch64_CFLAGS="-g -O2 -DWINE_ARM64_TEB_TSD $KUSD" \
  FREETYPE_CFLAGS="-I/opt/homebrew/include/freetype2" FREETYPE_LIBS="-L/opt/homebrew/lib -lfreetype" \
  GNUTLS_CFLAGS="-I/opt/homebrew/include" GNUTLS_LIBS="-L/opt/homebrew/lib -lgnutls" \
  GSTREAMER_CFLAGS="$(pkg-config --cflags $mods)" GSTREAMER_LIBS="$(pkg-config --libs $mods)" \
  "$W/cx/sources/wine/configure" --prefix="$PREFIX" --enable-archs=arm64ec,aarch64,i386 --without-x --disable-tests \
    --with-gstreamer --without-cups --without-gphoto --without-sane --without-krb5 --without-netapi \
    --without-pcap --without-usb --without-v4l2 --without-wayland --without-opencl \
    --without-sdl --without-capi --without-dbus --without-pulse --without-oss \
    --without-alsa --without-inotify > configure-gst.log 2>&1 || { tail -40 configure-gst.log; exit 1; }
  grep -E "^configure: (WARNING|error)" configure-gst.log || true
  grep -q "^SUBDIRS\|winegstreamer" Makefile
  # The soname pins build-arm64.sh applies; then keep the old config.h (and its mtime) when
  # nothing else changed, so make rebuilds only what --with-gstreamer touches.
  pin() { grep -q "^#define $1 " include/config.h && sed -i '' "s|^#define $1 .*|#define $1 \"$2\"|" include/config.h || printf '\n#define %s "%s"\n' "$1" "$2" >> include/config.h; }
  pin SONAME_LIBFREETYPE libfreetype.6.dylib
  pin SONAME_LIBGNUTLS @rpath/libgnutls.30.dylib
  pin SONAME_LIBVULKAN libMoltenVK.dylib
  if cmp -s include/config.h config.h.before; then cp -p config.h.before include/config.h; echo "config.h unchanged"
  else diff config.h.before include/config.h | head -20; fi
  ;;
make)
  cd "$W/build"
  export PATH="$W/tools/bin:/opt/homebrew/opt/bison/bin:$MINGW:$PATH:/opt/homebrew/opt/llvm/bin"
  make -j$JOBS dlls/winegstreamer/all > make-gst.log 2>&1 || { grep -E "error|Error" make-gst.log | head -40; exit 1; }
  ls -la dlls/winegstreamer/*/winegstreamer.dll dlls/winegstreamer/winegstreamer.so
  ;;
install)
  B=$W/build/dlls/winegstreamer
  L=$PREFIX/lib/wine
  for a in aarch64-windows i386-windows; do install -m 644 "$B/$a/winegstreamer.dll" "$L/$a/winegstreamer.dll"; done
  # The GStreamer prefix's dylibs, plugins and scanner next to the unix modules (the sandbox reads
  # the engine), found by winegstreamer.so through an rpath.
  G=$PREFIX/lib/gstreamer-oracle
  rm -rf "$G"; mkdir -p "$G"
  rsync -a --include='*/' --include='*.dylib' --exclude='*' "$GST/lib/" "$G/lib/"
  rsync -a "$GST/libexec/" "$G/libexec/"
  install -m 755 "$B/winegstreamer.so" "$L/aarch64-unix/winegstreamer.so"
  install_name_tool -add_rpath @loader_path/../../gstreamer-oracle/lib "$L/aarch64-unix/winegstreamer.so"
  codesign -s - -f "$L/aarch64-unix/winegstreamer.so"
  otool -L "$L/aarch64-unix/winegstreamer.so" | grep -i gst
  ;;
*) echo "unknown step $1" >&2; exit 2 ;;
esac
