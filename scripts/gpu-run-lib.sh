# shellcheck shell=bash
# gpu-run-lib.sh: gpu_run, the deadline of check.sh's GPU gates (sourced by scripts/check.sh; tested by
# scripts/gpu-run-selftest.sh). Bash 3.2 (macOS /bin/bash). It uses check.sh's fail, GPU_RC, GPU_OUT,
# gate_evidence, summaries_ok and quarantined.
#
# A GPU gate with a deadline: GPU tests end in seconds or fail inside
# themselves (bounded executor waits, per-test watchdogs), so a step that prints nothing for
# VMMATE_GPU_GATE_TIMEOUT seconds (default 300) is hung. The deadline is on silence, not on the
# step's length: one step runs every test binary of its crates (`cargo test -p vmmate-gpu` is
# about 60 binaries, 200-290 s at the usual load), and a fixed 300 s budget for the whole step
# failed gates 116-3 and 117-2 (2026-11-26, load ~23) with every test still passing: the test
# named in each report was only the one running when the budget ran out. A step
# that keeps printing is cut only at VMMATE_GPU_GATE_MAX seconds (default 1800: a test that
# livelocks while it logs). Either way the gate FAILs and sets ~/.vmmate/locks/gpu-blocked with
# the reason, so no later GPU run piles onto the host (test execution only: the gate's test
# binaries are built by a normal gate before it).
# The process is NOT killed: killing a process whose GPU work cannot complete is what
# wedged IOKit's client teardown; it is left for a person to look at.
gpu_run() {
  local name=$1; shift
  # A deadline far below the WindowServer watchdog's 120 s chain is impossible for a whole test binary,
  # so the liveness probe (gpu-health.py --probe-only: a WindowServer round trip and an empty Metal
  # commit, 3 s deadline + 20 s grace each) runs alongside, 10 s after the previous one ended: a
  # test that wedges the GPU path (incident 2026-10-17: a GPU test held the AGX submit lock while
  # exiting, WindowServer stalled, kernel panic after 120 s) stops all further GPU work within about
  # a minute. Nothing is killed. The probe does NOT prevent a panic: once the GPU path is wedged the
  # watchdog fires whatever we do; the probe only keeps later GPU work off a wedged host.
  # Times are real elapsed seconds ($SECONDS), so a slow probe does not stretch the deadlines.
  local limit=${VMMATE_GPU_GATE_TIMEOUT:-300} max=${VMMATE_GPU_GATE_MAX:-1800}
  local out=/tmp/vmmate-check-gpu.$$ pid rc prc size seen=0 why
  local start=$SECONDS next=$((SECONDS + 10)) probing=1 probe_err= quiet_since=$SECONDS
  "$@" >"$out" 2>&1 &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$probing" = 1 ] && [ "$SECONDS" -ge "$next" ]; then
      python3 -I scripts/gpu-health.py --probe-only >"$out.probe" 2>&1; prc=$?
      next=$((SECONDS + 10))
      if [ "$prc" = 2 ]; then
        echo "$(date '+%Y-%m-%d %H:%M') check.sh gate \"$name\" (pid $pid, $(pwd)): GPU liveness probe failed while it ran: $(head -1 "$out.probe"); not killed" \
          >"$HOME/.vmmate/locks/gpu-blocked"
        echo "FAIL  $name (GPU liveness probe failed after $((SECONDS - start)) s; pid $pid left running; gpu-blocked set)"
        cat "$out.probe"; gate_evidence "$name" "$out"; tail -20 "$out"; fail=1
        rm -f "$out" "$out.probe"
        return 0
      elif [ "$prc" != 0 ]; then
        # the probe could not run (exit 3: not built / failed at once; 64: usage): no gpu-blocked,
        # the gate fails, its deadlines still apply
        probe_err="GPU liveness probe could not run (gpu-health.py exit $prc): $(head -1 "$out.probe")"
        probing=0
      fi
    fi
    size=$(($(wc -c 2>/dev/null <"$out" || echo 0) + 0))
    if [ "$size" != "$seen" ]; then
      seen=$size quiet_since=$SECONDS
    fi
    why=
    if [ $((SECONDS - quiet_since)) -ge "$limit" ]; then
      why="printed nothing for ${limit} s ($((SECONDS - start)) s into the step)"
    elif [ $((SECONDS - start)) -ge "$max" ]; then
      why="still running after ${max} s (VMMATE_GPU_GATE_MAX)"
    fi
    if [ -n "$why" ]; then
      echo "$(date '+%Y-%m-%d %H:%M') check.sh gate \"$name\" (pid $pid, $(pwd)) $why: hung GPU test, not killed; reboot or inspect, then remove this file" \
        >"$HOME/.vmmate/locks/gpu-blocked"
      echo "FAIL  $name ($why; pid $pid left running; gpu-blocked set)"
      gate_evidence "$name" "$out"; tail -20 "$out"; fail=1
      rm -f "$out" "$out.probe"
      return 0
    fi
    sleep 1
  done
  wait "$pid"; rc=$?
  GPU_RC=$rc
  if [ "$rc" = 0 ] && [ -z "$probe_err" ] && ! summaries_ok "$out" "$@" >"$out.sum" 2>&1; then
    echo "FAIL  $name (a test binary ended without its summary)"; cat "$out.sum"; gate_evidence "$name" "$out"; fail=1
  elif [ "$rc" = 0 ] && [ -z "$probe_err" ]; then
    echo "PASS  $name"; GPU_OUT=PASS
  elif [ "$rc" = 0 ]; then
    echo "FAIL  $name ($probe_err)"; gate_evidence "$name" "$out"; fail=1
  elif [ -z "$probe_err" ] && quarantined --gpu-gate "$name" "$out" "$@" >"$out.retry" 2>&1 && summaries_ok "$out" "$@" >"$out.sum" 2>&1; then
    echo "PASS  $name (quarantined test passed alone on retry)"; cat "$out.retry"; GPU_OUT=PASS
  else
    echo "FAIL  $name (step: $*; exit $rc after $((SECONDS - start)) s)"
    [ -n "$probe_err" ] && echo "      $probe_err"
    [ -s "$out.retry" ] && cat "$out.retry"
    gate_evidence "$name" "$out"; tail -20 "$out"; fail=1
  fi
  rm -f "$out" "$out.probe" "$out.sum" "$out.retry"
}
