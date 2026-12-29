#!/bin/bash
# SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
# K6d context differential fuzz: Wine's context_to_server/context_from_server (extracted at run time from a
# Wine tree's dlls/ntdll/unix/thread.c into $OUT/wine_ctx.inc, never committed) against vmmate-nt's
# vmm_context_to/from_server (the vmmate-ntmem staticlib, host release build). See README.md here.
#   ctxfuzz.sh [iterations]        (default 200000; prints "ctxfuzz: N cases, M mismatches" and timings)
# Env: CTXFUZZ_WINE_SRC  the engine's patched Wine source tree (default ~/.vmmate/wine-ref/cx/sources/wine,
#                        only read). Its thread.c is copied; if it carries engine/patches-arm64ec/0018 (Wine's
#                        functions renamed wine_context_*), 0018 is reverse-applied to the copy. The pristine CX
#                        tree is not the oracle: earlier engine patches change these conversions.
#      CTXFUZZ_WINE_BUILD a configured build tree for generated headers (default ~/.vmmate/wine-ref/build;
#                        only its include/ is read)
#      CTXFUZZ_OUT       output directory (default ${TMPDIR:-/tmp}/vmmate-ctxfuzz)
#      CFL (clang flags, default -O1), NORUN=1 (build only)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
R=$(cd "$HERE/../../../.." && pwd)
SRC=${CTXFUZZ_WINE_SRC:-$HOME/.vmmate/wine-ref/cx/sources/wine}
BLD=${CTXFUZZ_WINE_BUILD:-$HOME/.vmmate/wine-ref/build}
OUT=${CTXFUZZ_OUT:-${TMPDIR:-/tmp}/vmmate-ctxfuzz}
T=$SRC/dlls/ntdll/unix/thread.c
[ -f "$T" ] || { echo "ctxfuzz: no $T (set CTXFUZZ_WINE_SRC)" >&2; exit 2; }
[ -f "$BLD/include/config.h" ] || { echo "ctxfuzz: no $BLD/include/config.h (set CTXFUZZ_WINE_BUILD)" >&2; exit 2; }
mkdir -p "$OUT/tree/dlls/ntdll/unix"
cp "$T" "$OUT/tree/dlls/ntdll/unix/thread.c"
T=$OUT/tree/dlls/ntdll/unix/thread.c
if grep -q 'wine_context_to_server' "$T"; then
  patch -s -R -p1 -F0 -d "$OUT/tree" -i "$R/engine/patches-arm64ec/0018-ntdll-k6d-context-views.patch" \
    || { echo "ctxfuzz: could not reverse arm64ec/0018 on a copy of thread.c" >&2; exit 2; }
fi
a=$(grep -n '^ \*           fpux_to_fpu$' "$T" | cut -d: -f1)
b=$(grep -n '^ \*           contexts_to_server$' "$T" | cut -d: -f1)
[ -n "$a" ] && [ -n "$b" ] || { echo "ctxfuzz: markers fpux_to_fpu/contexts_to_server not found in $T" >&2; exit 2; }
sed -n "$((a - 1)),$((b - 2))p" "$T" > "$OUT/wine_ctx.inc"
(cd "$R" && CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4} cargo rustc -q --release -p vmmate-ntmem --target aarch64-apple-darwin --crate-type staticlib)
clang ${CFL:--O1} -w -D__WINESRC__ -DWINE_UNIX_LIB -I"$OUT" -I"$SRC/include" -I"$BLD/include" -o "$OUT/ctxfuzz" "$HERE/main.c" \
  "${CARGO_TARGET_DIR:-$R/target}/aarch64-apple-darwin/release/libvmmate_ntmem.a" -framework CoreFoundation -framework Security -lc++ 2>&1 | grep -v "^ld: warning" || true
[ "${NORUN:-0}" = 1 ] || "$OUT/ctxfuzz" "${1:-200000}"
