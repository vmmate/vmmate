#!/usr/bin/env bash
# d3d-w64-diff.sh: the stream differential of A' (docs/designs/d3d-wow64-w3a.md "Stream
# differential"). The seeded programs of crates/vmmate-d3d-ndll/src/diffprog.rs run through today's i686
# vmmate-d3d (its lib test w64diff_streams, real COM objects under wine32) and through the native core
# (x86_64 host, and aarch64 under qemu-user); the gpucmd streams must match line for line.
#
#   scripts/d3d-w64-diff.sh [out-dir]       default out-dir ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/w3a/diff
#
# Env: W64DIFF_SKIP_WINE=1 reuses the i686 streams already in out-dir, W64DIFF_NATIVE=x86_64 skips aarch64,
# VMMATE_W64DIFF_SEEDS (default 1,2,3), VMMATE_W64DIFF_OPS (default 4000), W64DIFF_WINEPREFIX (default
# ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/w3a/wineprefix-diff), W64DIFF_WIN64=1 also runs the test's x86_64 build under wine64
# (x86_64-<seed>.*, compared with i686 for information only), VMMATE_W64DIFF_FPCR=odd0|odd1 runs the native
# side under an odd guest FP state and compares native-<arch>-oddK-<seed>.* instead.
#
# Files per seed: i686-<seed>.{stream,results,program}, native-x86_64-<seed>.*, native-aarch64-<seed>.*.
# A stream is a '#' header, the setup's commands, SETUP-END, the calls' commands, END. Each native stream
# is compared with the i686 one in two parts, setup (creation: W3b's) and calls (W3a's); a difference
# prints the first differing line with 3 lines of context. The i686 side runs deferred contexts on
# com/deferred.rs's serial path (VMMATE_D3D11_DEFERRED_PAR=0), the path the native core ports; the
# parallel path's stream (mode 2) is a listed gap. Producer memory addresses read A on both sides.
#
# Exit: 0 every native calls part matches i686's; 1 a calls part differs, or a side failed to run; 2 no
# native side produced a stream (nothing compared).
set -euo pipefail
cd "$(dirname "$0")/.."

OUT=${1:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/w3a/diff}
SEEDS=${VMMATE_W64DIFF_SEEDS:-1,2,3}
OPS=${VMMATE_W64DIFF_OPS:-4000}
PREFIX=${W64DIFF_WINEPREFIX:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/w3a/wineprefix-diff}
WIN64=${W64DIFF_WIN64:-0}
mkdir -p "$OUT" "$PREFIX"
rc=0

# test_exe <target>: builds vmmate-d3d's lib tests for target and prints the test executable
test_exe() {
  cargo test --no-run -p vmmate-d3d --lib --target "$1" --message-format=json \
    | python3 -Ic 'import json, sys
for l in sys.stdin:
    try:
        m = json.loads(l)
    except ValueError:
        continue
    if m.get("profile", {}).get("test") and m.get("executable"):
        print(m["executable"])'
}

# wine_side <target> <arch>: the COM side's streams under Wine (<arch>-<seed>.*)
wine_side() {
  local exe log
  exe=$(test_exe "$1") && [ -n "$exe" ] || { echo "$2: no test executable built"; return 1; }
  log=$OUT/$2.log
  rm -f "$OUT/$2"-*.stream
  WINEPREFIX=$PREFIX WINEDEBUG=-all VMMATE_D3D11_DEFERRED_PAR=0 VMMATE_W64DIFF_OUT="Z:$OUT" VMMATE_W64DIFF_SEEDS=$SEEDS \
    VMMATE_W64DIFF_OPS=$OPS timeout 1800 wine "$exe" --test-threads=1 --nocapture --exact \
    com::w64diff_tests::w64diff_streams >"$log" 2>&1 || { echo "$2: test failed (log $log)"; tail -20 "$log"; return 1; }
  grep -h '^w64diff_streams: ' "$log" | sed "s/^/$2: /"
  grep -q '^test result: ok. 1 passed' "$log" || { echo "$2: the test did not run (log $log)"; return 1; }
}

# native_side <rust target> <arch>: the native core's streams (native-<arch>-<seed>.*)
native_side() {
  local log=$OUT/native-$2$TAG.log
  rm -f "$OUT/native-$2$TAG"-[0-9]*.stream
  VMMATE_W64DIFF_OUT=$OUT VMMATE_W64DIFF_SEEDS=$SEEDS VMMATE_W64DIFF_OPS=$OPS timeout 1800 \
    cargo test -p vmmate-d3d-ndll --lib --target "$1" -- --exact --nocapture \
    ctx::w64diff::w64diff_native_streams >"$log" 2>&1 || { echo "native $2: test failed (log $log)"; tail -20 "$log"; return 1; }
  grep -h '^w64diff_native_streams: ' "$log" | sed "s/^/native $2: /"
  grep -q '^test result: ok. 1 passed' "$log" || { echo "native $2: the test did not run (log $log)"; return 1; }
}

case "${VMMATE_W64DIFF_FPCR:-}" in
  "") TAG= ;;
  odd0 | odd1) TAG=-$VMMATE_W64DIFF_FPCR ;;
  *) echo "VMMATE_W64DIFF_FPCR=$VMMATE_W64DIFF_FPCR: expected odd0 or odd1"; exit 2 ;;
esac

if [ "${W64DIFF_SKIP_WINE:-0}" = 1 ]; then
  echo "i686: reusing $OUT/i686-*.stream (W64DIFF_SKIP_WINE=1)"
else
  wine_side i686-pc-windows-gnu i686 || rc=1
  WINEPREFIX=$PREFIX wineserver -k 2>/dev/null || true
fi
if [ "$WIN64" = 1 ]; then
  wine_side x86_64-pc-windows-gnu x86_64 || rc=1
  WINEPREFIX=$PREFIX wineserver -k 2>/dev/null || true
fi

native_side x86_64-unknown-linux-gnu x86_64 || rc=1
if [ "${W64DIFF_NATIVE:-all}" = x86_64 ]; then
  echo "native aarch64: skipped (W64DIFF_NATIVE=x86_64)"
elif [ -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ]; then
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc QEMU_LD_PREFIX=/usr/aarch64-linux-gnu
  native_side aarch64-unknown-linux-gnu aarch64 || rc=1
else
  echo "native aarch64: SKIP: /proc/sys/fs/binfmt_misc/qemu-aarch64 is missing (run the binfmt-qemu-aarch64 startup entry)"
fi

# compare <a> <b> <label>: setup and calls parts of two stream files; returns 1 when the calls differ
compare() {
  python3 -I - "$1" "$2" "$3" <<'PY'
import sys

def parts(path):
    lines = [l.rstrip("\n") for l in open(path, encoding="utf-8") if not l.startswith("#")]
    if "SETUP-END" not in lines or "END" not in lines:
        sys.exit(f"{path}: no SETUP-END or END line (interrupted run)")
    i, j = lines.index("SETUP-END"), lines.index("END")
    return {"setup": lines[:i], "calls": lines[i + 1:j]}

a, b, label = sys.argv[1], sys.argv[2], sys.argv[3]
pa, pb = parts(a), parts(b)
calls_ok = True
for part in ("setup", "calls"):
    x, y = pa[part], pb[part]
    if x == y:
        print(f"{label} {part}: match ({len(x)} lines)")
        continue
    if part == "calls":
        calls_ok = False
    n = next((k for k in range(min(len(x), len(y))) if x[k] != y[k]), min(len(x), len(y)))
    print(f"{label} {part}: DIFFER at line {n + 1} of {part} ({len(x)} vs {len(y)} lines)")
    for k in range(max(0, n - 3), n):
        print(f"    {x[k]}")
    print(f"  - {x[n] if n < len(x) else '<end>'}")
    print(f"  + {y[n] if n < len(y) else '<end>'}")
    for k in range(n + 1, min(n + 4, len(x))):
        print(f"    {x[k]}")
sys.exit(0 if calls_ok else 1)
PY
}

compared=0
for seed in ${SEEDS//,/ }; do
  ref=$OUT/i686-$seed.stream
  [ -f "$ref" ] || { echo "seed $seed: no i686 stream"; rc=1; continue; }
  if [ "$WIN64" = 1 ] && [ -f "$OUT/x86_64-$seed.stream" ]; then
    compare "$ref" "$OUT/x86_64-$seed.stream" "seed $seed i686 vs x86_64 (information)" || true
  fi
  for side in native-x86_64$TAG native-aarch64$TAG; do
    f=$OUT/$side-$seed.stream
    [ -f "$f" ] || continue
    compared=$((compared + 1))
    compare "$ref" "$f" "seed $seed i686 vs $side" || rc=1
  done
done
if [ "$rc" = 0 ] && [ "$compared" = 0 ]; then
  echo "W64DIFF INCOMPLETE: no native stream to compare"
  exit 2
fi
if [ "$rc" = 0 ]; then echo "W64DIFF PASS ($compared comparisons)"; else echo "W64DIFF FAIL"; fi
exit "$rc"
