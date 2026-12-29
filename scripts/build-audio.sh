#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Build vmmate's audio engine (crates/vmmate-audio) as the engine's winecoreaudio.so and
# optionally install it:
#   lib/wine/aarch64-unix/winecoreaudio.so        crates/vmmate-audio (Rust render engine on CoreAudio)
#   lib/wine/aarch64-unix/winecoreaudio_wine.so   Wine's own driver, kept beside it: every call the
#                                                 Rust engine does not serve, and all of them unless
#                                                 VMMATE_AUDIO=1 in the process (vmmate sets it
#                                                 for every engine process unless VMMATE_AUDIO=0)
# Usage: scripts/build-audio.sh [<Wine.app>]    (no app: build only; out: target/audio/winecoreaudio.so)
# Never links Wine: ntdll.so's functions are looked up at run time (crates/vmmate-audio/src/sys.rs).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ES="$ROOT/engine/arm64/engine-stamp.py"
TARGET="${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-$ROOT/target}}"
case "$TARGET" in
  /*) ;;
  *) TARGET="$ROOT/$TARGET" ;;
esac
while [ "$TARGET" != "/" ] && [ "${TARGET%/}" != "$TARGET" ]; do TARGET="${TARGET%/}"; done
export CARGO_TARGET_DIR="$TARGET"
. "$ROOT/engine/macos-floor.sh"  # minos = the macOS floor (release-v1 R0)
APP=${1:-}
CARGO="$HOME/.cargo/bin/cargo"
OUT="$ROOT/target/audio"; mkdir -p "$OUT"
(cd "$ROOT" && CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2} "$CARGO" rustc -q --release -p vmmate-audio \
  --target aarch64-apple-darwin --crate-type cdylib -- -C link-arg=-Wl,-install_name,@rpath/winecoreaudio.so)
install -m 755 "$TARGET/aarch64-apple-darwin/release/libvmmate_audio.dylib" "$OUT/winecoreaudio.so"
# both tables exported, nothing of Wine linked
nm -gU "$OUT/winecoreaudio.so" | grep -q ' _*__wine_unix_call_funcs$' || { echo "no __wine_unix_call_funcs" >&2; exit 1; }
nm -gU "$OUT/winecoreaudio.so" | grep -q ' _*__wine_unix_call_wow64_funcs$' || { echo "no wow64 table" >&2; exit 1; }
if otool -L "$OUT/winecoreaudio.so" | grep -q ntdll; then echo "links ntdll.so (must not)" >&2; exit 1; fi
echo "built: $OUT/winecoreaudio.so"

if [ -n "$APP" ]; then
  U="$APP/Contents/Resources/wine/lib/wine/aarch64-unix"
  [ -d "$U" ] || { echo "no $U" >&2; exit 1; }
  case "$APP" in */wine-arm64x-wow-ref1/*|*/wine-arm64x-wow-ref1) [ -n "${VMM_REF_INSTALL:-}" ] || { echo "refusing to modify the reference engine (VMM_REF_INSTALL=1 for the merge step)" >&2; exit 1; } ;; esac
  # Wine's driver is kept once (never overwritten by a later install)
  if [ ! -e "$U/winecoreaudio_wine.so" ]; then
    nm -gU "$U/winecoreaudio.so" | grep -q 'vmmate_audio\|_ZN' && { echo "$U/winecoreaudio.so is already ours and no Wine copy is kept" >&2; exit 1; }
    cp -p "$U/winecoreaudio.so" "$U/winecoreaudio_wine.so"
  fi
  # new inode (rm first): running processes keep their mapped copy
  rm -f "$U/winecoreaudio.so"
  install -m 755 "$OUT/winecoreaudio.so" "$U/winecoreaudio.so"
  python3 -I "$ES" record "$APP" --component audio --root "$ROOT" \
    --crate vmmate-audio --path scripts/build-audio.sh \
    lib/wine/aarch64-unix/winecoreaudio.so \
    lib/wine/aarch64-unix/winecoreaudio_wine.so
  echo "installed into $APP (Wine's driver: winecoreaudio_wine.so)"
fi
