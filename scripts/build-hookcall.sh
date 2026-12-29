#!/usr/bin/env bash
# Build hookcall.dll, the ARM64EC helper of the hook test (crates/vmmate-fixture/src/hooktest):
# it calls the hooked functions from native code.
# Usage: scripts/build-hookcall.sh   -> <target dir>/arm64ec-pc-windows-msvc/release/hookcall.dll
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
MINGW=$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null) || { echo "no verified llvm-mingw (engine/install-llvm-mingw.sh)" >&2; exit 1; }
OUT="${CARGO_TARGET_DIR:-$ROOT/target}/arm64ec-pc-windows-msvc/release"
mkdir -p "$OUT"
"$MINGW/arm64ec-w64-mingw32-clang" -shared -O2 -Wall -Werror -Wl,--section-alignment,0x10000 \
  -Wl,--file-alignment,0x4000 -o "$OUT/hookcall.dll" "$ROOT/crates/vmmate-fixture/src/hooktest/hookcall.c"
"$MINGW/llvm-readobj" --file-headers "$OUT/hookcall.dll" | grep -q 'IMAGE_FILE_MACHINE_ARM64EC' \
  || { echo "hookcall.dll is not ARM64EC" >&2; exit 1; }
echo "built $OUT/hookcall.dll"
