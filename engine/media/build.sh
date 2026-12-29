#!/usr/bin/env bash
# Build VMMate's Media Foundation codec layer (docs/designs/mfplat-rust.md) for a native WoW64
# engine and install its engine part:
#   lib/wine/aarch64-unix/libvmmate_media.dylib   crates/vmmate-media's native side (VideoToolbox,
#                                           AudioToolbox, the MP4 demultiplexer; own (GPL)), its own dylib
#   lib/wine/aarch64-unix/vmmmedia.so, winedmo.so   LGPL glue (unixlib.c, winedmo.c) that loads it at
#                                           run time (vmmate_media.h), never links it
#   lib/wine/{aarch64,i386}-windows/vmmmedia.dll   the PE call gate (ARM64X + i386)
# and the Windows classes for prefixes (the controller or a base script copies and registers them):
#   target/media/x86_64/vmmate_media.dll   (system32 of an x86-64 view; x86-64 apps)
#   target/media/i686/vmmate_media.dll     (syswow64; 32-bit apps)
#   target/media/aarch64/vmmate_media.dll  (native arm64 apps; not installed yet)
# Usage: engine/media/build.sh <wine-build-dir> <wine-src-dir> [<Wine.app>]   (no app: build only)
# Heavy builds take the host lock: scripts/with-lock.sh heavy-build engine/media/build.sh ...
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
B=$(cd "${1:?wine build dir}" && pwd); S=$(cd "${2:?wine source dir}" && pwd); APP=${3:-}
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
OUT="$ROOT/target/media"; mkdir -p "$OUT"/{x86_64,i686,aarch64}
LLVM=/opt/homebrew/opt/llvm/bin
MINGW="$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin"
CARGO="$HOME/.cargo/bin/cargo"
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}

# Native side: the own (GPL) crate as its own dynamic library (libvmmate_media.dylib). The LGPL glue
# (vmmmedia.so, winedmo.so) never links it: vmmate_media.h loads it at run time from the glue's
# directory across a versioned C boundary (licence rule: own (GPL) code is never linked into a Wine
# module; scripts/check-licences.py checks the build scripts).
(cd "$ROOT" && "$CARGO" rustc -q --release -p vmmate-media --target aarch64-apple-darwin --crate-type cdylib \
  -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_media.dylib)
install -m 755 "$TARGET/aarch64-apple-darwin/release/libvmmate_media.dylib" "$OUT/libvmmate_media.dylib"
GLUE_CFLAGS=(-D__WINESRC__ -DWINE_UNIX_LIB -D_FORTIFY_SOURCE=0 -fPIC -fvisibility=hidden -fno-strict-aliasing
  -fno-stack-protector -fasynchronous-unwind-tables -O2 -Wall)
/usr/bin/clang -arch arm64 -c -o "$OUT/unixlib-arm64.o" "$HERE/unixlib.c" -I"$HERE" -I"$B/include" -I"$S/include" "${GLUE_CFLAGS[@]}"
# winedmo.so: Wine's demuxer interface over the crate's MP4 demultiplexer (engine/media/winedmo.c).
/usr/bin/clang -arch arm64 -c -o "$OUT/winedmo-arm64.o" "$HERE/winedmo.c" -I"$HERE" -I"$S/dlls/winedmo" -I"$B/include" -I"$S/include" \
  "${GLUE_CFLAGS[@]}"
/usr/bin/clang -arch arm64 -dynamiclib -install_name @rpath/winedmo.so -Wl,-rpath,@loader_path/ \
  -o "$OUT/winedmo-arm64.so" "$OUT/winedmo-arm64.o" "$B/dlls/ntdll/ntdll.so"
/usr/bin/clang -arch arm64 -dynamiclib -install_name @rpath/vmmmedia.so -Wl,-rpath,@loader_path/ \
  -o "$OUT/vmmmedia-arm64.so" "$OUT/unixlib-arm64.o" "$B/dlls/ntdll/ntdll.so"

# PE call gate: ARM64X (native arm64 + ARM64EC halves) and i386, built like Wine's own modules.
PEFLAGS=(-I"$B/include" -I"$S/include" -I"$S/include/msvcrt" -D_UCRT -D__WINESRC__ -D__WINE_PE_BUILD -O2 -Wall)
"$MINGW/aarch64-w64-mingw32-clang" --no-default-config -c -o "$OUT/vmmmedia-aarch64.o" "$HERE/vmmmedia.c" "${PEFLAGS[@]}"
"$MINGW/arm64ec-w64-mingw32-clang" --no-default-config -c -o "$OUT/vmmmedia-arm64ec.o" "$HERE/vmmmedia.c" "${PEFLAGS[@]}"
PATH="$MINGW:$PATH" "$B/tools/winegcc/winegcc" -o "$OUT/vmmmedia-aarch64.dll" --wine-objdir "$B" -b arm64ec-w64-mingw32 -marm64x \
  -Wl,--wine-builtin -shared "$HERE/vmmmedia.spec" "$OUT/vmmmedia-aarch64.o" "$OUT/vmmmedia-arm64ec.o" \
  "$B/dlls/winecrt0/aarch64-windows/libwinecrt0.a" "$B/dlls/ucrtbase/aarch64-windows/libucrtbase.a" \
  "$B/dlls/kernel32/aarch64-windows/libkernel32.a" "$B/dlls/ntdll/aarch64-windows/libntdll.a" --no-default-config
"$LLVM/llvm-strip" --strip-debug "$OUT/vmmmedia-aarch64.dll"
"$MINGW/i686-w64-mingw32-clang" --no-default-config -c -o "$OUT/vmmmedia-i386.o" "$HERE/vmmmedia.c" "${PEFLAGS[@]}"
PATH="$MINGW:$PATH" "$B/tools/winegcc/winegcc" -o "$OUT/vmmmedia-i386.dll" --wine-objdir "$B" -b i686-w64-mingw32 \
  -Wl,--wine-builtin -shared "$HERE/vmmmedia.spec" "$OUT/vmmmedia-i386.o" "$B/dlls/winecrt0/i386-windows/libwinecrt0.a" \
  "$B/dlls/ucrtbase/i386-windows/libucrtbase.a" "$B/dlls/kernel32/i386-windows/libkernel32.a" \
  "$B/dlls/ntdll/i386-windows/libntdll.a" -Wl,--disable-stdcall-fixup --no-default-config
"$LLVM/llvm-strip" --strip-debug "$OUT/vmmmedia-i386.dll"

# The Windows classes (vmmate_media.dll) per PE target.
(cd "$ROOT" && "$CARGO" rustc -q --release -p vmmate-media --target x86_64-pc-windows-gnu --crate-type cdylib)
(cd "$ROOT" && "$CARGO" rustc -q --release -p vmmate-media --target i686-pc-windows-gnu --crate-type cdylib 2>&1 \
  | grep -v -e 'resolving _' -e 'stdcall-fixup' -e 'linker stderr' -e 'linker_messages' -e '^ *|$' -e '^ *= note' >&2 || true)
(cd "$ROOT" && PATH="$MINGW:$PATH" "$CARGO" rustc -q --release -p vmmate-media --target aarch64-pc-windows-gnullvm --crate-type cdylib 2>&1 \
  | grep -v -e '/align specified without /driver' -e 'linker stderr' -e 'linker_messages' -e '^ *|$' -e '^ *= note' >&2 || true)
for t in x86_64:x86_64-pc-windows-gnu i686:i686-pc-windows-gnu aarch64:aarch64-pc-windows-gnullvm; do
  a=${t%%:*}; triple=${t#*:}
  install -m 644 "$TARGET/$triple/release/vmmate_media.dll" "$OUT/$a/vmmate_media.dll"
done
# winegstreamer.dll forwarders to vmmate_media.dll's WM sync reader, beside each PE build (the
# controller copies them from next to the helpers, like vmmate_media.dll)
"$HERE/build-forwarders.sh" "$OUT/x86_64" "$OUT/i686"
cp "$OUT/x86_64/winegstreamer.dll" "$TARGET/x86_64-pc-windows-gnu/release/winegstreamer.dll"
cp "$OUT/i686/winegstreamer.dll" "$TARGET/i686-pc-windows-gnu/release/winegstreamer.dll"
echo "built: $OUT/{x86_64,i686,aarch64}/vmmate_media.dll, vmmmedia glue"

if [ -n "$APP" ]; then
  W="$APP/Contents/Resources/wine/lib/wine"
  # The reference engine changes only in the lead's merge step (VMM_REF_INSTALL=1, with a backup).
  case "$APP" in */wine-arm64x-wow-ref1/*|*/wine-arm64x-wow-ref1) [ -n "${VMM_REF_INSTALL:-}" ] || { echo "refusing to modify the reference engine (VMM_REF_INSTALL=1 for the merge step)" >&2; exit 1; } ;; esac
  # New inodes (rm first): a running engine keeps its mapped copies.
  rm -f "$W/aarch64-unix/vmmmedia.so" "$W/aarch64-unix/libvmmate_media.dylib" "$W/aarch64-windows/vmmmedia.dll" "$W/i386-windows/vmmmedia.dll"
  install -m 755 "$OUT/libvmmate_media.dylib" "$W/aarch64-unix/libvmmate_media.dylib"
  install -m 755 "$OUT/vmmmedia-arm64.so" "$W/aarch64-unix/vmmmedia.so"
  # Wine's own winedmo.so (no FFmpeg in vmmate engines) is kept beside ours as winedmo.so.wine.
  [ -e "$W/aarch64-unix/winedmo.so.wine" ] || cp -p "$W/aarch64-unix/winedmo.so" "$W/aarch64-unix/winedmo.so.wine"
  rm -f "$W/aarch64-unix/winedmo.so"
  install -m 755 "$OUT/winedmo-arm64.so" "$W/aarch64-unix/winedmo.so"
  install -m 644 "$OUT/vmmmedia-aarch64.dll" "$W/aarch64-windows/vmmmedia.dll"
  install -m 644 "$OUT/vmmmedia-i386.dll" "$W/i386-windows/vmmmedia.dll"
  python3 -I "$ES" record "$APP" --component media --root "$ROOT" --crate vmmate-media \
    lib/wine/aarch64-unix/libvmmate_media.dylib \
    lib/wine/aarch64-unix/vmmmedia.so \
    lib/wine/aarch64-unix/winedmo.so \
    lib/wine/aarch64-unix/winedmo.so.wine \
    lib/wine/aarch64-windows/vmmmedia.dll \
    lib/wine/i386-windows/vmmmedia.dll
  echo "vmmmedia installed into $APP"
fi
