#!/usr/bin/env bash
# Reproducible build of VMMate engine v1 (wine-cx26.3-vmm2): CodeWeavers' published LGPL
# Wine (crossover-sources-26.3.0 = Wine 11.0 + msync + Rosetta-safe wow64cpu + more),
# built x86_64 under Rosetta, installed as a Wine.app-style bundle VMMate can use.
#
# Inputs (verified by sha256):
#   crossover-sources-26.3.0.tar.gz  ac99c8ca4b3848f3e81784135f023df266b61c2345726ea55a50b3e030dd6872
#   Gcenx wine-devel 11.18 bundle    (only for its prebuilt x86_64 FreeType + deps dylibs)
# Needs: Homebrew mingw-w64, bison (>= 3), Xcode clang. ~1 h on an M2 (Rosetta).
#
# Usage: engine/build-v1.sh <work-dir> <gcenx-Wine-Devel.app>
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
WORK=${1:?work dir}; GCENX=${2:?path to Gcenx Wine Devel.app}
SRC_URL=https://media.codeweavers.com/pub/crossover/source/crossover-sources-26.3.0.tar.gz
SRC_SHA=ac99c8ca4b3848f3e81784135f023df266b61c2345726ea55a50b3e030dd6872
PREFIX="$HOME/.vmmate/engines/wine-cx26.3-vmm2/Wine.app/Contents/Resources/wine"
export PATH="/opt/homebrew/opt/bison/bin:$PATH"

mkdir -p "$WORK" && cd "$WORK"
[ -f crossover-sources-26.3.0.tar.gz ] || curl -fsSL -o crossover-sources-26.3.0.tar.gz "$SRC_URL"
echo "$SRC_SHA  crossover-sources-26.3.0.tar.gz" | shasum -a 256 -c -
mkdir -p cx && tar -xzf crossover-sources-26.3.0.tar.gz -C cx sources/wine sources/freetype

# Space-free path to Gcenx's x86_64 dylibs (configure's link test splits on spaces).
ln -sfn "$GCENX/Contents/Resources/wine/lib" gcenx-lib

mkdir -p build64 && cd build64
# Host build tools (sfnt2fon) link the bare name libfreetype.dylib; resolved from cwd.
ln -sf ../gcenx-lib/libfreetype.6.dylib libfreetype.dylib
arch -x86_64 /bin/bash -c "CC='clang -arch x86_64' \
  FREETYPE_CFLAGS='-I$WORK/cx/sources/freetype/include' FREETYPE_LIBS='-L$WORK/gcenx-lib -lfreetype' \
  ../cx/sources/wine/configure --prefix='$PREFIX' --enable-archs=i386,x86_64 --without-x \
  --without-gstreamer --without-cups --without-gphoto --without-sane --without-krb5 --without-netapi \
  --without-pcap --without-usb --without-v4l2 --without-wayland --without-vulkan --without-opencl \
  --without-gnutls --without-sdl --without-capi --without-dbus --without-pulse --without-oss \
  --without-alsa --without-inotify --without-opengl" > configure.log 2>&1

# config.h fixes (build-only):
#  - CodeWeavers' win32u/vulkan.c references SONAME_LIBVULKAN unconditionally (Vulkan is
#    dlopen()ed and optional at run time).
#  - configure mis-parses otool output for FreeType's soname; Wine dlopen()s this name.
grep -q '^#define SONAME_LIBVULKAN' include/config.h || printf '\n#define SONAME_LIBVULKAN "libvulkan.1.dylib"\n' >> include/config.h
sed -i '' 's|^#define SONAME_LIBFREETYPE .*|#define SONAME_LIBFREETYPE "libfreetype.6.dylib"|' include/config.h

arch -x86_64 /bin/bash -c 'make -j"$(sysctl -n hw.ncpu)" > make.log 2>&1'
arch -x86_64 /bin/bash -c 'make install > install.log 2>&1'

# Runtime libraries: bundle Gcenx's x86_64 dylibs; Wine dlopen()s from the unix module dir.
cp -n "$WORK"/gcenx-lib/*.dylib "$PREFIX/lib/" || true
for d in libfreetype.6.dylib libpng16.16.dylib libbz2.1.0.dylib libbrotlidec.1.dylib libbrotlicommon.1.dylib libz.1.dylib; do
  [ -e "$PREFIX/lib/$d" ] && ln -sf "../../$d" "$PREFIX/lib/wine/x86_64-unix/$d"
done

# Engine manifest: allowlisted environment for every engine process (msync on).
cat > "$PREFIX/../vmmate-engine.json" <<'JSON'
{"name":"wine-cx26.3-vmm2","source":"crossover-sources-26.3.0 (LGPL, Wine 11.0 + CodeWeavers patches incl. msync and the Rosetta-safe wow64cpu), built by vmmate","env":{"WINEMSYNC":"1"}}
JSON
echo "engine v1 installed at ${PREFIX%/Contents/Resources/wine}"
