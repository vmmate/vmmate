#!/bin/bash
# check.sh gate: scripts/jobs.py (registry) and scripts/detach.sh (nohup + timeout + register) in a throwaway HOME.
set -u
cd "$(dirname "$0")/.." || exit 1
python3 -I scripts/jobs.py --selftest || exit 1
command -v timeout >/dev/null 2>&1 || command -v gtimeout >/dev/null 2>&1 || { echo "detach selftest: SKIPPED (no timeout command)"; exit 0; }
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
export HOME=$T
r=$(scripts/detach.sh --owner dt --purpose "selftest" --max 2s --out "$T/out" -- sh -c 'echo "dl=$LK_DEADLINE mw=$LK_MAX_WAIT"; sleep 60'); rc=$?
pid=$(echo "$r" | sed -n 's/^pid=\([0-9]*\) .*/\1/p')
lst=$(python3 -I scripts/jobs.py list)
dl=$(grep -c '^dl=[0-9]' "$T/out")
for _ in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.25; done
if [ "$rc" = 0 ] && [ -n "$pid" ] && echo "$lst" | grep -q "dt .*alive" && [ "$dl" = 1 ] && ! kill -0 "$pid" 2>/dev/null; then
  echo "ok    detach.sh: registered, LK_DEADLINE set, ended by its time limit"
else
  echo "FAIL  detach.sh (rc $rc, pid '$pid', list '$lst', dl $dl, alive $(kill -0 "$pid" 2>/dev/null && echo yes || echo no))"
  kill "$pid" 2>/dev/null
  exit 1
fi
if grep -q ' mw=0$' "$T/out"; then echo "ok    detach.sh: LK_MAX_WAIT=0 (waits follow the deadline)"; else echo "FAIL  detach.sh LK_MAX_WAIT"; exit 1; fi
timeout 5 scripts/detach.sh --owner dt --purpose x --max >/dev/null 2>&1; rc=$?
[ "$rc" = 2 ] && echo "ok    detach.sh: an option without a value is an error" || { echo "FAIL  detach.sh missing value (rc $rc)"; exit 1; }
r=$(scripts/detach.sh --owner dt --purpose "append" --max 5s --out "$T/out" --append -- sh -c 'echo appended; sleep 1')
pid=$(echo "$r" | sed -n 's/^pid=\([0-9]*\) .*/\1/p')
for _ in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.25; done
if grep -q ' mw=0$' "$T/out" && grep -qx appended "$T/out"; then echo "ok    detach.sh: --append keeps the old output"; else echo "FAIL  detach.sh --append"; exit 1; fi
echo "jobs selftest: ok"
