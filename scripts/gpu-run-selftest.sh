#!/bin/bash
# Self-test of scripts/gpu-run-lib.sh (gpu_run, the GPU gates' deadlines), with fake steps and no GPU:
# a slow step that keeps printing passes (gates 116-3 and 117-2 failed it under a whole-step budget,
# 2026-11-26), a silent one fails as hung and sets gpu-blocked, one that prints past
# VMMATE_GPU_GATE_MAX fails too, a failing step fails without gpu-blocked. HOME is a throwaway
# directory. GPU_RUN_LIB=<file> tests another copy of gpu_run (e.g. main's, to see the first case fail).
# Printing cases use a 6 s silence deadline so loaded-host scheduling delays (lanegate 2026-12-08, load ~7) cannot fake a hang.
set -u
lib=${GPU_RUN_LIB:-$(cd "$(dirname "$0")" && pwd)/gpu-run-lib.sh}
T=$(mktemp -d "${TMPDIR:-/tmp}/gpu-run-selftest.XXXXXX") || exit 1
trap 'rm -rf "$T"' EXIT
export HOME=$T/home
mkdir -p "$HOME/.vmmate/locks"
# shellcheck source=scripts/gpu-run-lib.sh
. "$lib"
python3() { return 0; }
gate_evidence() { :; }
summaries_ok() { return 0; }
quarantined() { return 1; }
bad=0
# case <label> <want PASS|FAIL> <want gpu-blocked 0|1> <grep pattern in the output> <step...>
case_() {
  local label=$1 want=$2 wblk=$3 pat=$4 got blk; shift 4
  fail=0 GPU_RC=- GPU_OUT=FAIL
  rm -f "$HOME/.vmmate/locks/gpu-blocked"
  gpu_run "$label" "$@" >"$T/out" 2>&1
  got=$(grep -o '^\(PASS\|FAIL\)' "$T/out" | head -1)
  blk=0; [ -f "$HOME/.vmmate/locks/gpu-blocked" ] && blk=1
  if [ "$got" = "$want" ] && [ "$blk" = "$wblk" ] && grep -q -- "$pat" "$T/out"; then
    echo "ok    $label"
  else
    echo "FAIL  $label: want $want blocked=$wblk /$pat/, got ${got:-nothing} blocked=$blk:"; sed 's/^/      /' "$T/out"; bad=1
  fi
}
export VMMATE_GPU_GATE_TIMEOUT=2 VMMATE_GPU_GATE_MAX=60
VMMATE_GPU_GATE_TIMEOUT=6 case_ "slow step that keeps printing" PASS 0 "^PASS" \
  bash -c 'for i in 1 2 3 4 5 6 7 8 9 10; do echo "test t$i ... ok"; sleep 1; done'
case_ "silent step" FAIL 1 "printed nothing for 2 s" \
  bash -c 'echo "test hangs ... "; sleep 6'
grep -q "hung GPU test, not killed" "$HOME/.vmmate/locks/gpu-blocked" 2>/dev/null \
  || { echo "FAIL  silent step: gpu-blocked does not name the hang"; bad=1; }
VMMATE_GPU_GATE_TIMEOUT=6 VMMATE_GPU_GATE_MAX=3 case_ "step past VMMATE_GPU_GATE_MAX" FAIL 1 "still running after 3 s" \
  bash -c 'for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo "line $i"; sleep 0.5; done'
case_ "failing step" FAIL 0 "exit 3 after" bash -c 'echo "test t ... FAILED"; exit 3'
case_ "quick step" PASS 0 "^PASS" bash -c 'echo "test t ... ok"'
wait
[ "$bad" = 0 ] && echo "GPU-RUN SELFTEST PASS" || echo "GPU-RUN SELFTEST FAIL"
exit "$bad"
