#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Runs Wine's dnsapi tests (record, name, query, cache) under a Linux Wine 11.18 build tree with three
# unix sides: wine (Wine's own dnsapi.so, untouched), off (ours installed, VMMATE_DNSAPI=0: every call
# forwarded to dnsapi_wine.so) and rust (ours, VMMATE_DNSAPI=1), x86_64 and i386 (the WoW64 table).
# Prints one summary line per test, arch and mode, then a parity table. An oracle on Linux, not the engine.
#
#   crates/vmmate-dnsapi/glue/linux-wine-tests.sh <wine-build-dir> [out-dir]
#
# The build tree is Wine 11.18 configured with --enable-archs=i386,x86_64 and its dnsapi tests built
# (make dlls/dnsapi/tests/{x86_64,i386}-windows/dnsapi_test.exe). The script restores Wine's dnsapi.so
# when it ends.
set -euo pipefail
B=$(cd "${1:?usage: linux-wine-tests.sh <wine-build-dir> [out-dir]}" && pwd)
OUT=${2:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/dnsapi-rust/wt}
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
D=$B/dlls/dnsapi
TESTS=(${TESTS:-record name query cache})
mkdir -p "$OUT"
( cd "$ROOT" && cargo rustc -q --release -p vmmate-dnsapi --target x86_64-unknown-linux-gnu --crate-type cdylib )
OURS=${CARGO_TARGET_DIR:-$ROOT/target}/x86_64-unknown-linux-gnu/release/libvmmate_dnsapi.so
if nm -D --undefined-only "$OURS" | grep -E ' (__)?res_|_res$'; then echo "FAIL our dnsapi.so imports the C resolver"; exit 1; fi
[ -f "$D/dnsapi_wine.so" ] || cp "$D/dnsapi.so" "$D/dnsapi_wine.so"
restore() { cp "$D/dnsapi_wine.so" "$D/dnsapi.so"; }
trap restore EXIT
export WINEPREFIX=$OUT/prefix WINEDEBUG=-all
[ -d "$WINEPREFIX" ] || timeout 600 "$B/wine" wineboot -i >/dev/null 2>&1 || true
run() { # mode arch test
  local exe=$D/tests/$2-windows/dnsapi_test.exe log=$OUT/$1_$2_$3.log
  if [ "$1" = rust ]; then env VMMATE_DNSAPI=1 VMMATE_DNSAPI_STATS=1 timeout 300 "$B/wine" "$exe" "$3" >"$log" 2>&1 || true
  else env VMMATE_DNSAPI=0 timeout 300 "$B/wine" "$exe" "$3" >"$log" 2>&1 || true; fi
  local s; s=$(grep -E "^[0-9a-f]+:$3: [0-9]+ tests executed" "$log" | tail -1 | sed -E 's/^[0-9a-f]+://') || true
  echo "$1 $2 $3: ${s:-NO SUMMARY (see $log)}"
}
for mode in wine off rust; do
  case $mode in wine) restore ;; *) cp "$OURS" "$D/dnsapi.so" ;; esac
  for arch in x86_64 i386; do for t in "${TESTS[@]}"; do run $mode $arch "$t"; done; done
done | tee "$OUT/summary.txt"
grep -h '^vmmate-dnsapi stats' "$OUT"/rust_*.log | sort | uniq -c | head -5 || true
