#!/usr/bin/env bash
# All local quality gates (test strategy L0-L1 + Windows targets). Run before every commit.
# Exit 0 only if every gate passes.
set -uo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
# Under vmmate's crash handler (scripts/nocrash.sh): test binaries that crash, on purpose or not,
# report to our logs instead of macOS's ReportCrash dialogs on the person's screen (TP1, 2026-11-10).
if [ -z "${VMMATE_NOCRASH_ACTIVE:-}" ] && [ "${VMMATE_NOCRASH:-1}" != 0 ]; then
  exec "$(cd "$(dirname "$0")" && pwd)/nocrash.sh" "$0" "$@"
fi
source "$HOME/.cargo/env" 2>/dev/null || true
# Many agent worktrees each keep a target/; incremental caches grew to 2-6 GB per worktree and
# filled the disk twice on 2026-10-16. Gates build from scratch often enough that they gain little.
export CARGO_INCREMENTAL=0
# A run holding both heavy-build slots (with-lock.sh gives check.sh both by default) builds with 4
# jobs per slot.
CB_RAISED=
case ${VMMATE_LOCK_HEAVY_BUILD_SLOTS:-1}:${CARGO_BUILD_JOBS:-4} in
  [2-9]:4) export CARGO_BUILD_JOBS=$((4 * VMMATE_LOCK_HEAVY_BUILD_SLOTS)) CB_RAISED=1 ;;
esac
# A full run jumps the host-lock queues (lock-lib.sh "priority"; 2026-10-27: the merge gate waited an hour
# behind ~10 lane test runs): every gpu-tests and heavy-build take under it (gpu_gate, nested with-lock.sh,
# unitrun.GpuLock) queues ahead of normal waiters; the holder is never pre-empted. The merge train's gate is
# `LK_PRIORITY=1 scripts/with-lock.sh heavy-build scripts/check.sh` started by an integ / integ-* owner
# (detach.sh --owner integ-trainNN), or the same with LK_TRAIN=1: only that gate (and what it starts, through
# LK_TRAIN=1) skips the lane-check slot and passes the runner's quiet window (lock-lib.sh lk_train).
# Every other run, a full one too, takes a lane-check slot and waits for the window.
# Modes (speed-infra 2026-11-03):
#   check.sh             the merge gate (trains): every gate; static gates first, fail fast after them and
#                        after "clippy host" (VMMATE_CHECK_KEEP_GOING=1 runs on); the run phase in parallel
#   check.sh --static    the static gates only (no build; < 2 min): fmt, ffi header, guards, generated files,
#                        licences, engine scripts and patch series
#   check.sh --precheck  --static plus every clippy gate of the crates the branch affects (scripts/precheck.sh)
#   check.sh --build-only  a lane snapshot's build (test-ops lsnap.sh and laneeng.sh): the full run's
#                        static and build phases, then "BUILD PHASE PASS" / "BUILD PHASE FAILED"; the test gates
#                        build no test binaries (VMMATE_CHECK_BUILD_TESTS=1 builds them) and nothing runs. Never the
#                        merge gate: no LK_PRIORITY, refused (64) under LK_TRAIN=1 or a given LK_PRIORITY=1.
#                        VMM_LANE_PATCHES set skips "source drop" (it refuses engine/patches-lane by design). Its
#                        target dir may be on the bulk volume (the X9; see the X9 rule below)
#   check.sh --fast      a lane's pre-hand-in check: static gates, then only the gates of the crates the branch
#                        affects (scripts/affected.py: owners of changed files + reverse deps) and the script gates
#                        whose files changed; ends "FAST GATES PASS", never "ALL GATES PASS" (not a merge gate)
# Pregate stamps: --fast, --precheck and --static skip every gate that a valid PREGATE PASS stamp for this
# exact tree proves (refs/pregate/<tree>, written by scripts/linux-pregate.sh on a cloud lane and fetched from origin;
# what Linux proves, and what it cannot, is scripts/pregate-stamp.py's PROVES table). The plan is printed first, each
# skipped gate says "SKIP ... (pregate stamp ...)", and the end compares the two. The merge gate never reads a stamp;
# VMMATE_PREGATE_STAMP=0 turns them off. Darwin-only, engine, GPU, app and test gates always run.
# VMMATE_CHECK_PAR (default 3; 1 = serial as before) bounds the run phase's parallel non-GPU gates.
# VMMATE_CHECK_BUILD_PAR (default 1 in full mode; 0 = serial as before) runs the build phase's independent parts
# side by side after "clippy host" (main, x86 release/golden tests in <target>/x86-tests, and source drop; "ndll perf"
# runs alone afterward). VMMATE_CHECK_X86_JOBS (default 6): the x86 part's cargo jobs. VMMATE_CHECK_BEFORE_RUN
# names an optional program (bounded by VMMATE_CHECK_BEFORE_RUN_MAX, default 1800 s) run after the parallel build parts
# finish and the train-gate marker drops its light-build allowance, before "ndll perf" and the run phase; a non-zero
# exit stops the run.
CHECK_MODE=full
CHECK_BUILD_ONLY=0
for a in "$@"; do
  case $a in
    --fast) CHECK_MODE=fast ;; --static) CHECK_MODE=static ;; --precheck) CHECK_MODE=precheck ;;
    --build-only) CHECK_BUILD_ONLY=1 ;;
    *) echo "usage: check.sh [--fast | --static | --precheck | --build-only]" >&2; exit 64 ;;
  esac
done
CK_PRIO_GIVEN=${LK_PRIORITY:-0}  # the caller's, for lk_train (the train command sets it; we export it below)
if [ "$CHECK_BUILD_ONLY" = 1 ]; then
  [ "$CHECK_MODE" = full ] || { echo "usage: check.sh --build-only takes no other mode" >&2; exit 64; }
  if [ "${LK_TRAIN:-0}" = 1 ] || [ "$CK_PRIO_GIVEN" = 1 ]; then
    echo "check.sh --build-only is a lane snapshot's build, never the merge train's gate (LK_TRAIN=1 / LK_PRIORITY=1): not run" >&2
    exit 64
  fi
fi
[ "$CHECK_MODE" = full ] && [ "$CHECK_BUILD_ONLY" = 0 ] && export LK_PRIORITY=1
cd "$(dirname "$0")/.." || exit 1
# Only --static runs with its target dir on a removable volume (/Volumes: the X9). Every other mode executes build
# scripts, test binaries and the controller (call_forwarding starts it) from the target dir, which the X9 rule
# forbids; a controller started from the X9 under load also missed its start limit. Exit 78.
# Except --build-only (a build on the X9 started by the agent app raised no prompt): it builds and
# runs no test binary and no controller, so lsnap.sh and laneeng.sh build there and copy only the snapshot internal.
# It still runs build.rs and proc-macros from that target, which the 12 Nov rule allows only for a build started from a
# process of the agent app, which holds the Removable Volumes grant: never from Terminal or launchd.
# Its volume must be mounted and take a write within 20 s (scripts/bulkroot.sh br_ready), else exit 75.
# And except a lane's --fast or --precheck whose target is a lane target, <lane root>/targets/<lane> (scripts/bulkroot.sh
# br_lane_root: VMMATE_BULK_ROOT, else the X9; decided 2026-11-25: use the external disk for hot and bulk storage; 
# builds and crate tests from an X9 target started by the agent app raised no prompt): it must take a write within
# 20 s (else 75), never under the train (LK_TRAIN=1 or an integ* lane: 78), and a --fast run refuses (78) when the
# branch affects a crate whose tests start the app or the status bar (CK_BULK_APP below), and skips the gates that
# drive the controller or the updater from the target (bulk_skip), which the train's gate runs.
# The target dir: CARGO_TARGET_DIR, CARGO_BUILD_TARGET_DIR, then build.target-dir in this repository's
# .cargo/config.toml or $CARGO_HOME's (a parent directory's config and --config are not read), else target.
if [ "$CHECK_MODE" != static ]; then
  ck_td=${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-}}
  if [ -z "$ck_td" ]; then
    for ck_c in .cargo/config.toml "${CARGO_HOME:-$HOME/.cargo}/config.toml"; do
      [ -f "$ck_c" ] || continue
      ck_td=$(sed -n -E "s/^[[:space:]]*target-dir[[:space:]]*=[[:space:]]*[\"'](.*)[\"'][[:space:]]*$/\1/p" "$ck_c" | head -1)
      [ -n "$ck_td" ] || continue
      case $ck_td in /*) ;; *) ck_td=$(dirname "$(dirname "$ck_c")")/$ck_td ;; esac
      break
    done
  fi
  : "${ck_td:=target}"
  case $ck_td in /*) ;; *) ck_td=$PWD/$ck_td ;; esac
  ck_r=$ck_td
  CK_BULK=
  if [ "$CHECK_BUILD_ONLY" = 0 ] && { [ "$CHECK_MODE" = fast ] || [ "$CHECK_MODE" = precheck ]; }; then
    ck_lr=$(python3 -I scripts/bulkroot.py --lane-root 2>/dev/null) || ck_lr=
    case $ck_lr in /?*) ;; *) ck_lr= ;; esac
    case $ck_td in */../*|*/..|*/./*) ;; "${ck_lr%/}/targets/"?*)
      if [ -n "$ck_lr" ]; then
        if [ "${LK_TRAIN:-0}" = 1 ] || case ${VMMATE_LANE:-} in integ*) true ;; *) false ;; esac; then
          echo "check.sh: target dir $ck_td is a lane target on the bulk volume: the merge train's gate keeps its target internal: not run" >&2
          exit 78
        fi
        # shellcheck source=scripts/bulkroot.sh
        . scripts/bulkroot.sh
        br_ready "$ck_td" || { echo "check.sh --$CHECK_MODE: lane target $ck_td is not usable now: not run (exit 75)" >&2; exit 75; }
        CK_BULK=1
        echo "INFO  check.sh --$CHECK_MODE: lane target $ck_td on the bulk volume (no app or status-bar binary runs from it)"
      fi ;;
    esac
  fi
  if [ -z "$CK_BULK" ]; then
    case $ck_td in
      /Volumes|/Volumes/*) ;;
      *) ck_p=$ck_td
        while [ ! -d "$ck_p" ]; do ck_p=$(dirname "$ck_p"); done
        ck_r=$(cd "$ck_p" 2>/dev/null && pwd -P) || ck_r=
        [ -n "$ck_r" ] || { echo "check.sh: cannot resolve the target dir $ck_td: not run" >&2; exit 78; } ;;
    esac
    case $ck_r in
      /Volumes|/Volumes/*)
        if [ "$CHECK_BUILD_ONLY" = 1 ]; then
          # shellcheck source=scripts/bulkroot.sh
          . scripts/bulkroot.sh
          br_ready "$ck_td" || { echo "check.sh --build-only: target dir $ck_td is not usable now: not run (exit 75)" >&2; exit 75; }
          echo "INFO  check.sh --build-only: target dir $ck_td on the bulk volume (build only: no test binary, no controller)"
        else
          echo "check.sh: target dir $ck_td is on a removable volume: this mode ($CHECK_MODE) runs build scripts, tests and the controller from it (X9 rule); set CARGO_TARGET_DIR to an internal path or a lane target <lane root>/targets/<lane> (--fast, --precheck), or run check.sh --static (or --build-only for a snapshot build)" >&2
          exit 78
        fi ;;
    esac
  fi
fi
# The agent host's secrets (CAPY_API_KEY, *_TOKEN, ...) never reach a gate: the test phase runs outside
# with-lock.sh, and test binaries spawn without the controller's main(). Fail-safe: exit 78.
# shellcheck source=scripts/envscrub-lib.sh
. scripts/envscrub-lib.sh && es_scrub || { echo "check.sh: environment scrub failed: not run" >&2; exit 78; }
fail=0
KEEP_GOING=${VMMATE_CHECK_KEEP_GOING:-0}
CHECK_PAR=${VMMATE_CHECK_PAR:-3}
case $CHECK_PAR in ''|*[!0-9]*|0) CHECK_PAR=1 ;; esac
BUILD_PAR=${VMMATE_CHECK_BUILD_PAR:-1}   # 0 = the build phase's steps one after another, as before
{ [ "$BUILD_PAR" = 1 ] && [ "$CHECK_MODE" = full ] && [ "$CHECK_BUILD_ONLY" = 0 ]; } || BUILD_PAR=0
BUILD_PART=all   # build phase: all | main (this shell) | x86, drop (background) | solo (alone, after the others)
CK_BD=           # the parallel build phase's directory
BP_X86= BP_DROP=
CK_OUT=/tmp/vmmate-check.$$  # this gate's log (a pool job gets its own)
CK_RD=  # the run phase's pool directory (parallel run phase only)
RUN_PART=all  # run phase: all | cpu (the pool, GPU gates skipped) | gpu (the GPU lane: GPU section only)
# A `cargo test` gate also needs every test binary's "test result:" summary: a binary that ends its own
# process early exits 0 without one, cargo carries on and exits 0, and part of the suite never ran
# (2026-10-18, the egress proxy test's watchdog). scripts/test-summaries.py checks the log.
# (`cargo test` and `cargo +<toolchain> test`, not the `cargo t` alias; a gate that is not `--no-run`)
is_cargo_test() { case " $* " in *" cargo test "*|*" cargo +"*" test "*) case " $* " in *" --no-run "*) return 1 ;; esac; return 0 ;; esac; return 1; }
summaries_ok() { ! is_cargo_test "${@:2}" || python3 -I scripts/test-summaries.py "$1"; }
# Quarantine: a `cargo test` gate that failed only in tests listed in
# scripts/flaky-tests.txt runs each of them once more, alone (scripts/flaky-retry.py, RETRY lines), and passes
# only if every retry passes; any other failure is never retried, and nothing is skipped. Test gates run
# with --no-fail-fast (nff) so a failing binary never hides the ones after it: the retries settle the gate.
# Each retried test also adds a line to $QUAR_FILE (pool and GPU-lane subshells share $$): check_end prints
# "QUARANTINED n" when any retry happened.
QUAR_FILE=/tmp/vmmate-check-quarantined.$$
rm -f "$QUAR_FILE"
quarantined() {  # quarantined [--gpu-gate] <name> <log> <cmd...>: exit 0 only if every failure was retried and passed
  local gpu= name log rc=0
  [ "$1" = --gpu-gate ] && { gpu=$1; shift; }
  name=$1 log=$2; shift 2
  is_cargo_test "$@" || return 1
  python3 -I scripts/flaky-retry.py ${gpu:+"$gpu"} --gate "$name" "$log" -- "$@" >"$log.q" 2>&1 || rc=$?
  cat "$log.q"; grep ' once more alone' "$log.q" >>"$QUAR_FILE"; rm -f "$log.q"
  return "$rc"
}
nff() {
  local a args=() prev= put=0
  is_cargo_test "${FA[@]}" || return 0
  for a in "${FA[@]}"; do
    args+=("$a")
    if [ "$put" = 0 ] && [ "$a" = test ] && { [ "$prev" = cargo ] || [ "${prev#+}" != "$prev" ]; }; then
      args+=(--no-fail-fast); put=1
    fi
    prev=$a
  done
  FA=("${args[@]}")
}
# Per-gate timing (speed-infra 2026-11-03: the run was 35 min and nothing said where it went): every gate
# appends one row to VMMATE_CHECK_TIMES (default ~/.vmmate/logs/check-times.tsv; "" turns it off):
# epoch, ISO time, run id (pid.start), phase, gate, seconds, exit code, outcome, branch@commit, worktree.
# `scripts/check-times.py` summarises it (slowest gates, per-run phase totals).
CHECK_TIMES=${VMMATE_CHECK_TIMES-$HOME/.vmmate/logs/check-times.tsv}
CHECK_REV="$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo -)@$(git rev-parse --short HEAD 2>/dev/null || echo -)"
gate_time() {  # gate_time <name> <seconds> <rc> <outcome>
  [ -n "$CHECK_TIMES" ] || return 0
  mkdir -p "$(dirname "$CHECK_TIMES")" 2>/dev/null
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$(date +%s)" "$(date '+%Y-%m-%dT%H:%M:%S')" "$$.$CHECK_T0" \
    "$PHASE" "${1//[$'\t\n']/ }" "$2" "$3" "$4" "$CHECK_REV" "${PWD//[$'\t\n']/ }" >>"$CHECK_TIMES" 2>/dev/null
  return 0
}
# gate_evidence <name> <log>: what every FAIL branch keeps of a failed gate, before its tail and before the log
# is deleted: the failing tests' own output (flaky-retry.py --blocks: libtest's "---- <test> stdout ----" blocks,
# or the panic lines under --nocapture, capped at 40 lines of 300 characters each) and a copy of the whole log at
# $VMMATE_CHECK_LOGS/<rev>-<pid>/<gate>.log (default ~/.vmmate/work/check-logs, "" turns the copy off; every
# character of the gate name outside [A-Za-z0-9._-] replaced; the newest 30 runs kept, and fewer while the kept logs
# pass VMMATE_CHECK_LOGS_MAX_MB, default 2048). No link is followed (the log, the directories, the copy), a copy
# that fails is removed, and it changes no gate's result (the MetalFX dB values were lost).
gate_evidence() {
  local name=$1 log=$2 root=${VMMATE_CHECK_LOGS-$HOME/.vmmate/work/check-logs} rd base f n=0 old oldest kb
  local max_kb=2097152
  case ${VMMATE_CHECK_LOGS_MAX_MB:-} in ''|*[!0-9]*) ;; *) max_kb=$((VMMATE_CHECK_LOGS_MAX_MB * 1024)) ;; esac
  [ -f "$log" ] && [ ! -L "$log" ] || return 0
  if command -v timeout >/dev/null; then timeout 60 python3 -I scripts/flaky-retry.py --blocks "$log" 2>/dev/null
  else python3 -I scripts/flaky-retry.py --blocks "$log" 2>/dev/null; fi
  [ -n "$root" ] || return 0
  mkdir -p "$root" 2>/dev/null && [ -d "$root" ] && [ ! -L "$root" ] || return 0
  rd=$root/$(git rev-parse --short HEAD 2>/dev/null || echo norev)-$$
  if mkdir -m 700 "$rd" 2>/dev/null; then  # this run's first failed gate: the oldest runs beyond 30 or the cap go
    while :; do
      n=0 oldest=
      for old in "$root"/*-[0-9]*; do
        case ${old##*/} in *[!A-Za-z0-9._-]*) continue ;; esac
        [ -d "$old" ] && [ ! -L "$old" ] || continue
        n=$((n + 1))
        [ "$old" != "$rd" ] && { [ -z "$oldest" ] || [ "$old" -ot "$oldest" ]; } && oldest=$old
      done
      kb=$(du -sk "$root" 2>/dev/null | cut -f1)
      { [ "$n" -gt 30 ] || [ "${kb:-0}" -gt "$max_kb" ]; } && [ -n "$oldest" ] || break
      rm -rf -- "$oldest"
    done
  fi
  [ -d "$rd" ] && [ ! -L "$rd" ] || return 0
  base=${name//[!A-Za-z0-9._-]/_}; base=${base:0:120}; f=$rd/$base.log; n=1
  until ( set -C; : >"$f" ) 2>/dev/null; do  # noclobber claims the name: pool gates of one run never share a file
    { [ -e "$f" ] || [ -L "$f" ]; } && [ "$n" -lt 50 ] || return 0
    n=$((n + 1)); f=$rd/$base.$n.log
  done
  if cat -- "$log" >"$f" 2>/dev/null; then echo "      whole log: $f"; else rm -f -- "$f"; fi
  return 0
}
# ck_quiet_wait <gate>: a gate that holds no lock starts only outside the runner's quiet window (QR3, 11-11:
# lane check.sh runs started gates a minute into one). The merge train's gate passes (LK_TRAIN=1, exported below
# for a train run; lock-lib.sh lk_train). Not while our with-lock.sh holds heavy-build (the build phase of a
# wrapped run: holders finish, an idle holder would keep the window's drain from ending). A wait past
# LK_MAX_WAIT/LK_DEADLINE (lk_quiet_wait 75) or an earlier one in this run: the gate is not run (WAIT line,
# CK_PAUSED), and the run ends 75 unless a gate failed.
CK_PAUSED=/tmp/vmmate-check-paused.$$
ck_quiet_wait() {
  [ -s "$CK_PAUSED" ] && { echo "WAIT  $1 (not run: $(head -1 "$CK_PAUSED"))"; return 75; }
  [ "$PHASE" = static ] && return 0
  [ "$PHASE" = build ] && [ -n "${VMMATE_LOCK_HEAVY_BUILD:-}" ] && return 0
  [ -n "${HB_KEPT:-}" ] && return 0
  lk_quiet_wait "$1" && return 0
  echo "quiet window still on at LK_MAX_WAIT/LK_DEADLINE" >>"$CK_PAUSED"
  echo "WAIT  $1 (not run: the quiet window outlasted LK_MAX_WAIT/LK_DEADLINE)"
  return 75
}
# ck_slot_lost: the lane-check slot our with-lock.sh took for this run is gone (that with-lock.sh was
# SIGKILLed, the next taker took the slot over, and a third check would run beside two): no further gate runs
ck_slot_lost() {
  [ -n "${VMMATE_LOCK_LANE_CHECK:-}" ] && [ -z "$LC_TOK" ] && [ "${LK_TRAIN:-0}" != 1 ] || return 1
  lk_reentrant "$LC_LOCK" lane-check && return 1
  echo "the lane-check slot was lost (the with-lock.sh holding it ended)" >>"$CK_PAUSED"
  return 0
}
run_gate() {
  local name=$1 t0=$SECONDS rc=0 out=PASS retried=; shift
  [ -s "$CK_PAUSED" ] || ck_slot_lost
  ck_quiet_wait "$name" || return 0
  t0=$SECONDS
  # plain gates never carry the GPU lock's token (a check.sh run under with-lock.sh gpu-tests
  # must not let GPU tests run here, outside gpu_gate's deadline and health probe)
  env -u VMMATE_LOCK_GPU_TESTS "$@" >"$CK_OUT" 2>&1 || rc=$?
  if [ "$rc" != 0 ]; then
    ( unset VMMATE_LOCK_GPU_TESTS; quarantined "$name" "$CK_OUT" "$@" ) >"$CK_OUT.retry" 2>&1 && retried=1
  fi
  if [ "$rc" = 0 ] || [ -n "$retried" ]; then
    if summaries_ok "$CK_OUT" "$@" >"$CK_OUT.sum" 2>&1; then
      echo "PASS  $name${retried:+ (quarantined test passed alone on retry)}"; [ -n "$retried" ] && cat "$CK_OUT.retry"
    else
      echo "FAIL  $name (a test binary ended without its summary)"; cat "$CK_OUT.sum"; gate_evidence "$name" "$CK_OUT"; fail=1; out=FAIL
    fi
  else
    echo "FAIL  $name"; [ -s "$CK_OUT.retry" ] && cat "$CK_OUT.retry"; gate_evidence "$name" "$CK_OUT"; tail -20 "$CK_OUT"; fail=1; out=FAIL
  fi
  gate_time "$name" $((SECONDS - t0)) "$rc" "$out"
  compiled_warn "$name" "$CK_OUT"
  rm -f "$CK_OUT.sum" "$CK_OUT.retry"
}
# Two passes over the gate list (infra3 2026-11-02: check.sh held both heavy-build slots for its whole
# 30-60 min run, most of it spent running test binaries, while up to 5 builders queued behind it at
# load 4). PHASE=build runs the compile gates (`gate`: clippy, build, rustc, --no-run, and scripts that
# build) and builds every test gate's binaries (`tgate`: its cargo test command with --no-run, quiet when
# it passes); then hb_lend gives heavy-build back and PHASE=run runs the test gates (`tgate`), the gates
# that compile nothing (`rgate`) and the GPU section holding no heavy-build. Nothing is re-taken: no run
# waits behind a lane build. A run-phase gate whose log shows cargo compiling prints a WARN line (it
# built outside heavy-build: move it to `gate` or give it a prebuild). Doctests still compile in their
# `cargo test` run (rustdoc, not covered by --no-run).
PHASE=build PREBUILD_FAILED=
# wine_source_skip <name>: with VMMATE_CHECK_NO_WINE_SOURCE=1 in --static mode only, skip the three static
# gates that need the unpacked CodeWeavers Wine source (full, fast and precheck modes ignore the switch).
wine_source_skip() {
  [ "$CHECK_MODE" = static ] && [ "${VMMATE_CHECK_NO_WINE_SOURCE:-0}" = 1 ] || return 1
  case $1 in
    "engine patch series"|"text tables up to date"|"vkrec tables and winevulkan glue up to date") ;;
    *) return 1 ;;
  esac
  echo "SKIP  $1 (no Wine source: engine/fetch-source.sh)"
  gate_time "$1" 0 0 SKIP
  return 0
}
# sgate: a static gate (builds nothing, needs no lock; PHASE=static runs them first, before any build)
sgate() { [ "$PHASE" != static ] || stamp_skip "$1" || wine_source_skip "$1" || { fast_ok "$@" && run_gate "$@"; }; }
# stamp_skip <name>: 0 (and a SKIP line) when the pregate stamp's plan has this gate (PS_PLAN: scripts/pregate-stamp.py)
NL=$'\n' PS_PLAN= PS_SKIPPED= PS_TREE=
stamp_skip() {
  [ -n "$PS_PLAN" ] || return 1
  case "$NL$PS_PLAN$NL" in *"$NL$1$NL"*) ;; *) return 1 ;; esac
  echo "SKIP  $1 (pregate stamp $PS_TREE: passed on Linux for this tree)"
  PS_SKIPPED="$PS_SKIPPED$1$NL"
  gate_time "$1" 0 0 STAMP
  return 0
}
# build_part <name>: BP_NAME = which part of the parallel build phase owns <name> (no subshell)
BP_NAME=
build_part() {
  case $1 in
    "tests x86 emulator release"|"tests x86 emulator golden (no Rosetta)") BP_NAME=x86 ;;
    "source drop") BP_NAME=drop ;;
    "ndll perf"*) BP_NAME=solo ;;
    *) BP_NAME=main ;;
  esac
}
# in_part <name>: 0 when this build part owns <name>; records every step in seen (from main) and ran (from its owner)
in_part() {
  [ "$BUILD_PART" = all ] && return 0
  build_part "$1"
  if [ "$BUILD_PART" = main ]; then
    printf '%s\n' "$1" >>"$CK_BD/seen" || { echo "FAIL  $1 (cannot record the step in $CK_BD)"; fail=1; }
  fi
  [ "$BP_NAME" = "$BUILD_PART" ] || return 1
  printf '%s\n' "$1" >>"$CK_BD/ran" || { echo "FAIL  $1 (cannot record the step in $CK_BD)"; fail=1; }
  return 0
}
gate() {
  [ "$PHASE" = build ] || return 0
  [ "$CHECK_MODE" != precheck ] || case $1 in clippy*) ;; *) return 0 ;; esac
  in_part "$1" || return 0
  stamp_skip "$1" && return 0
  fast_ok "$@" || { echo "SKIP  $1 (--fast: not affected)"; return 0; }
  fast_profile "$1"
  run_gate "$1" "${FA[@]}"
}
# --fast: host release builds that no later gate reads use [profile.gate] (release without fat LTO,
# 16 codegen units; Cargo.toml) instead of --release: the controller 118 s -> 38 s cold. The train's full
# check.sh links them with the real release profile. Not the release controller (d3d-wine-tests drives
# target/release/vmmate) nor the Windows targets (the PE import tables check reads their release dirs).
fast_profile() {
  local a out=()
  [ "$CHECK_MODE" = fast ] || return 0
  case $1 in
    "build release"|"build statusbar release"|"build present release"|"build warm aarch64"|\
    "build vmmate-server aarch64"|"build vmmate-ntlm-auth aarch64"|"build ntmem staticlib aarch64"|"build gdi dylib") ;;
    *) return 0 ;;
  esac
  for a in "${FA[@]}"; do if [ "$a" = --release ]; then out+=(--profile gate); else out+=("$a"); fi; done
  FA=("${out[@]}")
}
rgate() {
  [ "$PHASE" = run ] && [ "$RUN_PART" != gpu ] || return 0
  stamp_skip "$1" && return 0
  fast_ok "$@" || { echo "SKIP  $1 (--fast: not affected)"; return 0; }
  bulk_skip "$1" && return 0
  pool_gate "$@"
}
# failfast <what>: the merge gate stops after the static gates and after clippy host when they failed (the fix
# changes the code, so the rest of the run would be thrown away); VMMATE_CHECK_KEEP_GOING=1 runs on
failfast() {
  [ "$fail" = 1 ] && [ "$KEEP_GOING" != 1 ] || return 0
  echo "INFO  stopping after $1 failed (fail fast; VMMATE_CHECK_KEEP_GOING=1 runs every gate)"
  PHASE=total gate_time "check.sh" $(( $(date +%s) - CHECK_T0 )) 1 FAIL
  [ "$CHECK_MODE" = full ] && echo "GATES FAILED" || echo "FAST GATES FAILED"
  exit 1
}
# --fast / --precheck: FA = the gate's command restricted to the affected crates (AFFECTED, scripts/affected.py);
# returns 1 when the gate has nothing affected. cargo commands: -p/--package crates must meet the set (the
# command is then kept whole); --workspace becomes -p of the affected members minus its --exclude list.
# Other gates: run when one of their words names a changed file (CHANGED), or by the table below; the
# static gates always run.
FA=()
fast_ok() {
  local name=$1 a w= p c=0 ws=0 hit=0 ex=" " i=; shift
  FA=("$@")
  case $CHECK_MODE in fast|precheck) ;; *) return 0 ;; esac
  [ "$PHASE" = static ] && return 0
  [ "$AFFECTED" = ALL ] && return 0
  for a in "$@"; do [ "$a" = cargo ] && c=1; done
  if [ "$c" = 0 ]; then
    case $name in  # script gates that build or test crates: their crates
      "build d3d"*) fast_any vmmate-d3d vmmate-d3d-ndll vmmate-d3d-w64abi vmmate-dxbc vmmate-dxil vmmate-metal vmmate-gpu || fast_path scripts/build-d3d.sh scripts/arm64ec-link.sh scripts/arm64ec-bridges.py scripts/d3d-native-fs-test.py ;;
      "tests d3d under wine"|"tests d3d i686 under wine") fast_any vmmate-d3d vmmate-dxbc vmmate-dxil vmmate-metal vmmate-gpu || fast_path scripts/d3d-wine-tests.py scripts/compat.py scripts/winetest.py scripts/jobs.py ;;
      "tests d3d native fullscreen") fast_any vmmate-d3d vmmate-d3d-ndll vmmate-d3d-w64abi vmmate-fixture vmmate-dxbc vmmate-dxil vmmate-metal vmmate-gpu || fast_path scripts/d3d-native-fs-test.py scripts/compat.py scripts/winetest.py scripts/jobs.py ;;
      "build module version"*) fast_any vmmate-modrt vmmate-version || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "build module gdi32"*) fast_any vmmate-modrt vmmate-gdi32 vmmate-text || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "build module ucrtbase"*|"build module msvcrt"*) fast_any vmmate-modrt vmmate-crt vmmate-ucrtbase vmmate-msvcrt || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "build module dsound"*) fast_any vmmate-modrt vmmate-dsound vmmate-dsmix || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "build module offreg"*) fast_any vmmate-modrt vmmate-offreg vmmate-regf || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "build module sppc"*|"clippy sppc"*) fast_any vmmate-modrt vmmate-sppc || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "build module appx"*|"clippy appx"*) fast_any vmmate-modrt vmmate-appx || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "build module vmmate_"*|"clippy marta+ndrtl+msiref+cosec"*|"clippy inputpane+speech"*|"clippy kbdus"*|"clippy faudio"*) fast_any vmmate-modrt vmmate-marta vmmate-ndrtl vmmate-msiref vmmate-cosec vmmate-inputpane vmmate-speech vmmate-kbdus vmmate-faudio vmmate-dsmix || fast_path scripts/build-module.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "ndll perf"*) fast_any vmmate-x86 || fast_path engine/ scripts/ndll-perf-gate.sh ;;
      "source drop") fast_any $(python3 -I scripts/check-licences.py --crate-classes | awk -F'\t' '$3 == "engine" {print $1}') \
                       || fast_path engine/ tests/fuzz32/ scripts/engine-source-drop.sh scripts/check-licences.py \
                            .cargo/config.toml scripts/build-module.py scripts/rust-modules.tsv scripts/arm64ec-link.sh scripts/arm64ec-bridges.py \
                            scripts/build-engine-services.sh scripts/build-audio.sh ;;
      "updater e2e"*) fast_any vmmate-update || fast_path scripts/test-updater.sh ;;
      "d3d export tables"*) fast_any vmmate-d3d || fast_path scripts/build-d3d.sh scripts/check-d3d-exports.py ;;
      "arm64 atomics"*) fast_path .cargo/ scripts/check-build-flags.py scripts/arm64ec-link.sh scripts/arm64ec-bridges.py ;;
      "PE import tables (GNU ld builds)") fast_any vmmate-helper vmmate-fixture vmmate-capture vmmate-gpucmd vmmate-svchost vmmate-desktop vmmate-d3d vmmate-playinput vmmate-mci vmmate-coremsg vmmate-uianimation || fast_path scripts/check-pe-imports.py ;;
      "namespace self-test"*|*loader|"media forwarder imports") fast_path engine/ scripts/engine-probes.py ;;
      "FFmpeg subset decoder gate") fast_path engine/media/ffmpeg/ engine/macos-floor.sh ;;
      "engine-probes --only names"*) fast_path engine/ scripts/engine-probes.py scripts/test-engine-probes.py scripts/check.sh scripts/ndll-perf-gate.sh ;;
      "msgq attach"*) fast_path engine/ scripts/engine-probes.py tests/engine/msgqattach.c tests/engine/hitcache.c tests/engine/afdprobe.c ;;
      "gpu gate deadline"*) fast_path scripts/gpu-run-lib.sh scripts/gpu-run-selftest.sh ;;
      "host lock protocol"*) fast_path scripts/with-lock.sh scripts/lock-lib.sh scripts/lock-selftest.sh ;;
      "job registry"*|"jobs registry"*) fast_path scripts/jobs.py scripts/detach.sh scripts/jobs-selftest.sh scripts/lock-lib.sh ;;
      "env scrub"*) fast_path scripts/envscrub.py scripts/envscrub-lib.sh scripts/envscrub-selftest.sh scripts/detach.sh scripts/with-lock.sh scripts/lock-lib.sh crates/vmmate-envscrub/denylist.txt ;;
      "switch plumbing"*) fast_path crates/ scripts/switch-plumbing.py scripts/switch-allow.txt ;;
      "test-par selftest"*) fast_path scripts/test-par.py scripts/test-par-runner.sh ;;
      "flaky-retry selftest"*) fast_path scripts/flaky-retry.py scripts/flaky-tests.txt scripts/check.sh ;;
      "signal TLS guard ("*) fast_any vmmate-x86 vmmate-xtajit || fast_path scripts/check-signal-tls.py ;;
      "customer-path simulated run"*) fast_any vmmate-storestate || fast_path scripts/customer-path.py scripts/test-customer-path.py scripts/launchers.py tests/compat/customer-path.json tests/compat/launchers.json ;;
      "winetest verdicts"*) fast_path scripts/winetest.py scripts/unitrun.py ;;
      *) for a in "$@"; do [ -f "$a" ] && fast_path "$a" && return 0; done; return 1 ;;
    esac
    return
  fi
  # the release controller drives "tests d3d under wine" (d3d-wine-tests.py) and "tests d3d native fullscreen" (d3d-native-fs-test.py)
  [ "$name" = "build controller release" ] && { fast_any vmmate-d3d vmmate-d3d-ndll vmmate-d3d-w64abi vmmate-fixture vmmate-dxbc vmmate-dxil vmmate-metal vmmate-gpu || fast_path scripts/d3d-wine-tests.py scripts/d3d-native-fs-test.py scripts/compat.py scripts/winetest.py scripts/jobs.py; } && return 0
  # d3d-native-fs-test.py needs the built vmmate-d3d-ndll cdylib and both vmmate-fixture.exes before the GPU section
  [ "$name" = "build d3d-ndll dylib" ] && { fast_any vmmate-d3d vmmate-d3d-ndll vmmate-d3d-w64abi vmmate-fixture vmmate-dxbc vmmate-dxil vmmate-metal vmmate-gpu || fast_path scripts/d3d-native-fs-test.py scripts/compat.py scripts/winetest.py scripts/jobs.py; } && return 0
  if [ "$name" = "build i686-pc-windows-gnu" ] || [ "$name" = "build x86_64-pc-windows-gnu" ]; then
    { fast_any vmmate-d3d vmmate-d3d-ndll vmmate-d3d-w64abi || fast_path scripts/d3d-native-fs-test.py; } && return 0
  fi
  # the signal TLS guard reads this build: it runs whenever the guard does
  [ "$name" = "build xtajit dylib (signal TLS guard)" ] && fast_path scripts/check-signal-tls.py scripts/pgo.sh scripts/pgo-rustc.sh profiles/pgo && return 0
  # their harnesses are built here, under heavy-build, whenever the gates that run them will run: never inside the GPU section
  case $name in "build tests d3d under wine"|"build tests d3d i686 under wine")
    fast_path scripts/d3d-wine-tests.py scripts/compat.py scripts/winetest.py scripts/jobs.py && return 0 ;;
  esac
  for a in "$@"; do
    case $w in -p|--package) fast_any "$a" && hit=1 ;; --exclude) ex="$ex$a " ;; esac
    [ "$a" = --workspace ] && ws=1
    w=$a
  done
  [ "$hit" = 1 ] && return 0
  [ "$ws" = 1 ] || return 1
  FA=()
  w=
  for a in "$@"; do
    if [ "$a" = --workspace ]; then
      for p in $AFFECTED; do case $ex in *" $p "*) ;; *) FA+=(-p "$p"); i=1 ;; esac; done
    elif [ "$a" = --exclude ] || [ "$w" = --exclude ]; then :
    else FA+=("$a"); fi
    w=$a
  done
  [ -n "$i" ]
}
fast_any() { local c; for c in "$@"; do case " $AFFECTED " in *" $c "*) return 0 ;; esac; done; return 1; }
fast_path() { local f q; for q in "$@"; do while IFS= read -r f; do case $f in "$q"*) return 0 ;; esac; done <<<"$CHANGED"; done; return 1; }
# pool_gate <name> <cmd...>: a run-phase gate; with VMMATE_CHECK_PAR > 1 it runs in the background pool (at
# most CHECK_PAR at once; its output is printed in gate-list order as the gates end), else inline.
POOL_N=0 POOL_PIDS=() POOL_NEXT=0
pool_gate() {
  if [ -z "$CK_RD" ]; then run_gate "$1" "${FA[@]}"; return 0; fi
  local n=$POOL_N name=$1
  shift
  pool_wait "$CHECK_PAR"
  ( CK_OUT=$CK_RD/$n.log; fail=0; run_gate "$name" "${FA[@]}"; echo "$fail" >"$CK_RD/$n.rc.tmp"; mv "$CK_RD/$n.rc.tmp" "$CK_RD/$n.rc" ) >"$CK_RD/$n.out" 2>&1 &
  POOL_PIDS[$n]=$!
  POOL_N=$((n + 1))
  return 0
}
# pool_wait <max>: wait until fewer than <max> pool gates run, printing finished gates in order
pool_wait() {
  local i alive
  while :; do
    pool_flush
    alive=0
    for ((i = POOL_NEXT; i < POOL_N; i++)); do
      [ -e "$CK_RD/$i.rc" ] || { kill -0 "${POOL_PIDS[$i]}" 2>/dev/null && alive=$((alive + 1)); }
    done
    [ "$alive" -lt "$1" ] && return 0
    sleep 1
  done
}
pool_flush() {
  local r
  while [ "$POOL_NEXT" -lt "$POOL_N" ]; do
    if [ -e "$CK_RD/$POOL_NEXT.rc" ]; then r=$(cat "$CK_RD/$POOL_NEXT.rc")
    elif ! kill -0 "${POOL_PIDS[$POOL_NEXT]}" 2>/dev/null; then
      r=dead; [ -e "$CK_RD/$POOL_NEXT.rc" ] && r=$(cat "$CK_RD/$POOL_NEXT.rc")  # it ended just now
    else return 0; fi
    wait "${POOL_PIDS[$POOL_NEXT]}" 2>/dev/null
    cat "$CK_RD/$POOL_NEXT.out"
    [ "$r" = 0 ] || { fail=1; [ "$r" = dead ] && echo "FAIL  (pool gate $POOL_NEXT ended without a result)"; }
    POOL_NEXT=$((POOL_NEXT + 1))
  done
}
compiled_warn() {
  [ "$PHASE" = run ] && grep -qE '^ +Compiling ' "$2" 2>/dev/null \
    && echo "WARN  $1 compiled in the run phase (heavy-build not held): $(grep -cE '^ +Compiling ' "$2") crates"
  return 0
}
# tgate <name> [env K=V...] [wrapper...] cargo test <args...>: build phase: the cargo test part with its
# env settings and --no-run (before a `--`), run phase: the whole command (skipped when its build failed)
tgate() {
  local name=$1 a pre=() put=0; shift
  [ "$PHASE" = static ] && return 0
  [ "$CHECK_BUILD_ONLY" = 1 ] && [ "${VMMATE_CHECK_BUILD_TESTS:-0}" != 1 ] && return 0
  [ "$PHASE" = run ] && [ "$RUN_PART" = gpu ] && return 0
  [ "$CHECK_MODE" = precheck ] && return 0
  if ! fast_ok "$name" "$@"; then [ "$PHASE" = run ] && echo "SKIP  $name (--fast: not affected)"; return 0; fi
  set -- "${FA[@]}"
  if [ "$PHASE" = run ]; then
    case $PREBUILD_FAILED in *"|$name|"*) echo "SKIP  $name (its build failed above)"; return 0 ;; esac
    nff; pool_gate "$name" "$@"; return 0
  fi
  in_part "$name" || return 0
  if [ "${1:-}" = env ]; then
    pre=(env); shift
    while [ $# -gt 0 ]; do case $1 in *=*) pre+=("$1"); shift ;; *) break ;; esac; done
  fi
  while [ $# -gt 0 ] && [ "$1" != cargo ]; do shift; done  # a wrapper (scripts/test-par.py and its options)
  if [ $# -lt 2 ]; then echo "FAIL  $name (tgate: no cargo command)"; fail=1; PREBUILD_FAILED="$PREBUILD_FAILED|$name|"; return 0; fi
  for a in "$@"; do
    if [ "$a" = -- ] && [ "$put" = 0 ]; then pre+=(--no-run); put=1; fi
    pre+=("$a")
  done
  [ "$put" = 1 ] || pre+=(--no-run)
  local t0=$SECONDS rc=0
  env -u VMMATE_LOCK_GPU_TESTS "${pre[@]}" >"$CK_OUT" 2>&1 || rc=$?
  if [ "$rc" != 0 ]; then
    echo "FAIL  $name (build: ${pre[*]})"; gate_evidence "$name (prebuild)" "$CK_OUT"; tail -20 "$CK_OUT"; fail=1
    PREBUILD_FAILED="$PREBUILD_FAILED|$name|"
  fi
  gate_time "$name (prebuild)" $((SECONDS - t0)) "$rc" "$([ "$rc" = 0 ] && echo PASS || echo FAIL)"
  return 0
}
# hb_lend: the end of the build phase: give back the heavy-build slots our with-lock.sh holds (lk_suspend;
# never taken again), log a "lend" line in waits.tsv (hold column = the build phase), and cap
# CARGO_BUILD_JOBS at one slot's 4 for anything that still compiles
hb_lend() {
  local now sd hp=
  now=$(date +%s)
  # only when our with-lock.sh is check.sh's parent (`with-lock.sh heavy-build [env ...] scripts/check.sh`):
  # under a wrapper (`with-lock.sh heavy-build bash -c 'scripts/check.sh && make'`) what runs after
  # check.sh still needs the lock, so it is kept (the GPU section then gives it back and takes it again)
  for sd in "$HB_LOCK" "$HB_LOCK".s[1-9]; do
    [ -n "${VMMATE_LOCK_HEAVY_BUILD:-}" ] && [ "$(cat "$sd/token" 2>/dev/null)" = "$VMMATE_LOCK_HEAVY_BUILD" ] \
      && { hp=$(cat "$sd/pid" 2>/dev/null); break; }
  done
  if [ -n "$hp" ] && { [ "$hp" != "$PPID" ] || [ "${VMMATE_CHECK_LEND:-1}" = 0 ]; }; then
    echo "INFO  build phase $((now - CHECK_T0)) s: heavy-build kept (VMMATE_CHECK_LEND=0, or with-lock.sh pid $hp is not check.sh's parent); serial run phase"
    HB_KEPT=1  # the GPU section must suspend/resume it in this shell: no parallel GPU lane
  elif lk_suspend "$HB_LOCK" heavy-build; then
    echo "INFO  build phase $((now - CHECK_T0)) s: heavy-build ($LK_SUSP_SLOTS slots) given back for the run phase"
    [ "${LK_NO_WAITLOG:-0}" = 1 ] || printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$now" "$(date -r "$now" '+%Y-%m-%dT%H:%M:%S')" lend heavy-build \
      "$LK_SUSP_SLOTS" "${VMMATE_LANE:--}" "$$" - "$((now - CHECK_T0))" "check.sh build phase (${PWD//[$'\t\n']/ })" 2>/dev/null >>"$HOME/.vmmate/locks/waits.tsv"
    [ "$CB_RAISED" = 1 ] && export CARGO_BUILD_JOBS=4
  else
    echo "INFO  build phase $((now - CHECK_T0)) s (no heavy-build of ours to give back)"
  fi
  return 0
}
CHECK_T0=$(date +%s)
# the host-wide lock protocol (with-lock.sh's): lk_acquire, takeover, token re-entry
. scripts/lock-lib.sh
# Metal test binaries each open GPU/IOSurface clients (and an MTLCompilerService); on
# 2026-10-15 many worktrees running these gates at once leaked kernel IOSurface clients up to
# the 1020 limit and only a reboot recovered. GPU test gates therefore run one worktree at a
# time: a host-wide lock directory holding the owner's pid (taken over when that pid is dead).
# Temp files of this run (gate output, gpu-health output) go on every exit path.
# FLK2: the train gate's marker (written below) goes with this run, from the main shell only (a subshell's $$ is ours)
train_gate_exit() {
  [ -n "${TG_FILE:-}" ] && [ "$(exec sh -c 'echo $PPID')" = "$$" ] || return 0
  [ "$(sed -n '1s/ .*//p' "$TG_FILE" 2>/dev/null)" = "$$" ] && rm -f "$TG_FILE"
  return 0
}
# FLK2 train-67 fix: the GPU section's state (gpu_section_begin below) and its exit handler come before the EXIT trap
# that calls them: an exit before the section (the lane-check give-up below) ran an undefined function
GPU_TOK= GPU_OWN= HB_SUSP= HB_TOK= GPU_BUSY= GPU_OUT= GPU_RC=
HB_LOCK="$HOME/.vmmate/locks/heavy-build" GPU_LOCK="$HOME/.vmmate/locks/gpu-tests"
gpu_section_exit() {
  lk_unticket
  [ -n "${LC_TOK:-}" ] && [ "$(exec sh -c 'echo $PPID')" = "${LC_MAIN:-}" ] && LK_TOKEN=$LC_TOK lk_release "$LC_LOCK"
  if [ -n "${CK_RD:-}" ] && [ "${RUN_PART:-all}" != gpu ]; then
    [ -n "${GPU_LANE:-}" ] && kill -0 "$GPU_LANE" 2>/dev/null && kill "$GPU_LANE" 2>/dev/null
    [ -s "$CK_RD/gpu.tok" ] && LK_TOKEN=$(cat "$CK_RD/gpu.tok") lk_release "$GPU_LOCK"
    rm -rf "$CK_RD"
  fi
  [ "$GPU_OWN" = 1 ] && LK_TOKEN=$GPU_TOK lk_release "$GPU_LOCK"
  [ -n "$HB_TOK" ] && LK_TOKEN=$HB_TOK lk_release "$HB_LOCK"
  return 0
}
# ck_kill_tree <pid>: stop a background build part and its descendants (the parent first, so it starts no further step;
# never pkill/killall)
ck_kill_tree() {
  local c kids
  kids=$(pgrep -P "$1" 2>/dev/null)
  kill "$1" 2>/dev/null || true
  for c in $kids; do ck_kill_tree "$c"; done
}
# build_parts_exit: stop background build parts and clean up their temp dir, from the main shell only
build_parts_exit() {
  local p
  [ "$(exec sh -c 'echo $PPID')" = "$$" ] || return 0
  for p in "${BP_X86:-}" "${BP_DROP:-}"; do
    # only a job this shell still lists as running: an ended part's pid may be another process's by now
    [ -n "$p" ] && jobs -pr | grep -qx "$p" && ck_kill_tree "$p"
  done
  [ -n "${CK_BD:-}" ] && rm -rf "$CK_BD"
  return 0
}
trap 'rm -f /tmp/vmmate-check.$$ /tmp/vmmate-check-paused.$$ /tmp/vmmate-check-sum.$$ /tmp/vmmate-gpuhealth.$$ /tmp/vmmate-check-gpu.$$ /tmp/vmmate-check-gpu.$$.probe /tmp/vmmate-check-gpu.$$.sum "$QUAR_FILE"; build_parts_exit; gpu_section_exit; train_gate_exit' EXIT
# the merge train's gate (lock-lib.sh lk_train: LK_TRAIN=1 given, or an integ-* owner's LK_PRIORITY=1 full run):
# it and everything it starts pass the runner's quiet window; any other run, a full one too, waits for it (QR3)
if [ "$CHECK_MODE" = full ] && [ "$CHECK_BUILD_ONLY" = 0 ] && LK_PRIORITY=$CK_PRIO_GIVEN lk_train; then export LK_TRAIN=1; else unset LK_TRAIN; fi
# tg_build_done: drop line 3 ("light-build ok") from TG_FILE once the parallel build parts end
tg_build_done() {
  [ -n "${TG_FILE:-}" ] && [ "$(sed -n '1s/ .*//p' "$TG_FILE" 2>/dev/null)" = "$$" ] || return 0
  sed -n '1,2p' "$TG_FILE" >"$TG_FILE.$$" && mv -f "$TG_FILE.$$" "$TG_FILE" || rm -f "$TG_FILE.$$"
  return 0
}
# FLK2: while the train's gate runs, new heavy-build and light-build takes that are not LK_TRAIN=1 wait (lock-lib.sh
# lk_train_gate): <locks>/train-gate names this run ("<pid> <start unix s>", lk_start, and "light-build ok" during a
# parallel build phase until tg_build_done drops line 3; only with VMMATE_CHECK_BEFORE_RUN, whose program waits for the
# lane builds to end before "ndll perf" measures); the exit trap removes it
if [ "${LK_TRAIN:-0}" = 1 ]; then
  TG_FILE="$HOME/.vmmate/locks/train-gate"
  mkdir -p "${TG_FILE%/*}" && { echo "$$ $(date +%s)"; lk_start $$; { [ "${BUILD_PAR:-0}" != 1 ] || [ -z "${VMMATE_CHECK_BEFORE_RUN:-}" ]; } || echo "light-build ok"; } >"$TG_FILE.$$" && mv -f "$TG_FILE.$$" "$TG_FILE"
fi
# At most two lane checks run on the host (lock lane-check, 2 slots, LK_NSLOTS_LANE_CHECK), none
# starts under the quiet marker; the merge train's gate is exempt. Under `with-lock.sh <lock> scripts/check.sh`
# with-lock.sh took it before its own lock (re-entered here); a run started bare takes it here, holding nothing.
# One run under a wrapper that already holds heavy-build without it (bash -c '... check.sh ...') does not wait
# (that would hold heavy-build while waiting); VMMATE_CHECK_SLOT=0 turns it off.
LC_LOCK="$HOME/.vmmate/locks/lane-check" LC_TOK= LC_MAIN=$$
if [ -z "${LK_TRAIN:-}" ] && [ "${VMMATE_CHECK_SLOT:-1}" != 0 ] && ! lk_reentrant "$LC_LOCK" lane-check; then
  if [ -n "${VMMATE_LOCK_HEAVY_BUILD:-}${VMMATE_LOCK_GPU_TESTS:-}${VMMATE_LOCK_LIGHT_BUILD:-}" ]; then
    echo "INFO  no lane-check slot: run under a wrapper that already holds a lock (use with-lock.sh <lock> scripts/check.sh)"
  else
    lc_until=$(lk_until lane-check)
    lk_admit lane-check "$lc_until"; lc_rc=$?
    if [ "$lc_rc" = 0 ]; then
      if [ -n "$lc_until" ]; then LK_DEADLINE=$lc_until LK_SLOTS=1 lk_acquire "$LC_LOCK" lane-check 5; lc_rc=$?
      else LK_SLOTS=1 lk_acquire "$LC_LOCK" lane-check 5; lc_rc=$?; fi
    fi
    case $lc_rc in
      0) LC_TOK=$LK_TOKEN; export VMMATE_LOCK_LANE_CHECK=$LK_TOKEN ;;
      10) ;;
      *) echo "check.sh: no lane-check slot before LK_MAX_WAIT/LK_DEADLINE (two lane checks running, or a quiet window): not run" >&2; exit 75 ;;
    esac
  fi
fi
# The GPU section (2026-10-27: check.sh, run under `with-lock.sh heavy-build`, waited an hour in the
# gpu-tests queue while still holding heavy-build, and 12 builders stalled behind it). The GPU gates
# run together between gpu_section_begin and gpu_section_end, which never hold one lock while
# waiting for the other (so no lock order can deadlock, with any version of any taker): begin gives
# back the heavy-build lock our with-lock.sh holds (lk_suspend), then waits for gpu-tests (priority)
# and holds it for the whole section; end releases gpu-tests, then takes heavy-build again
# (priority; lk_resume) for the rest of the run, released on exit. Nothing in the section builds
# (its test binaries and the release controller are built before it, under heavy-build).
gpu_section_begin() {
  local rc
  [ "${PHASE:-run}" = run ] && [ "${RUN_PART:-all}" != cpu ] || return 0
  [ -f "$HOME/.vmmate/locks/gpu-blocked" ] && return 0  # every GPU gate skips: nothing to wait for
  # --fast without an affected GPU crate: every GPU gate skips, so gpu-tests is not taken
  if [ "${CHECK_MODE:-full}" = fast ] && [ "${AFFECTED-ALL}" != ALL ] && ! fast_any vmmate-gpu vmmate-metal vmmate-d3d9 \
    vmmate-display vmmate-media vmmate vmmate-d3d vmmate-dxbc vmmate-dxil; then return 0; fi
  lk_suspend "$HB_LOCK" heavy-build && HB_SUSP=1
  lk_admit gpu-tests "$(lk_until gpu-tests)"; rc=$?  # the quiet window (heavy-build given back first)
  [ "$rc" = 0 ] && { lk_acquire "$GPU_LOCK" gpu-tests 2; rc=$?; }
  case $rc in
    0) GPU_TOK=$LK_TOKEN GPU_OWN=1
       # the GPU lane of a parallel run phase: the parent's exit trap releases it if this lane dies
       [ -n "${CK_RD:-}" ] && printf '%s\n' "$GPU_TOK" >"$CK_RD/gpu.tok" ;;
    10) GPU_TOK=$LK_TOKEN ;;  # under `with-lock.sh gpu-tests`: its lock
    75) GPU_BUSY=1; echo "gpu-tests (or the quiet window) still busy at LK_MAX_WAIT/LK_DEADLINE" >>"$CK_PAUSED"
        echo "WAIT  GPU section (gave up waiting for gpu-tests or the quiet window: LK_MAX_WAIT/LK_DEADLINE); no GPU gate runs, the run ends 75" ;;
    *) echo "FAIL  GPU section (could not write $GPU_LOCK)"; fail=1 ;;
  esac
  return 0
}
gpu_section_end() {
  local rc
  [ "${PHASE:-run}" = run ] && [ "${RUN_PART:-all}" != cpu ] || return 0
  [ "$GPU_OWN" = 1 ] && LK_TOKEN=$GPU_TOK lk_release "$GPU_LOCK"
  GPU_TOK= GPU_OWN=
  if [ "$HB_SUSP" = 1 ]; then
    HB_SUSP=
    lk_resume "$HB_LOCK" heavy-build 2; rc=$?
    case $rc in
      0) HB_TOK=$LK_TOKEN ;;
      # FLK2: a train gate that started meanwhile (its marker) or the queue outlasted LK_MAX_WAIT/
      # LK_DEADLINE: paused, not failed; every later gate prints WAIT (ck_quiet_wait), so nothing builds unlocked
      75) echo "heavy-build re-take after the GPU section still waiting at LK_MAX_WAIT/LK_DEADLINE" >>"$CK_PAUSED"
          echo "WAIT  heavy-build re-take after the GPU section (gave up: LK_MAX_WAIT/LK_DEADLINE); no later gate runs, the run ends 75" ;;
      *)
        # the remaining gates build: never without heavy-build (the exit trap releases what we hold)
        echo "FAIL  heavy-build re-take after the GPU section (stopping: the rest would build unlocked)"
        echo "GATES FAILED"
        exit 1 ;;
    esac
  fi
  return 0
}
gpu_gate() {
  local lock=$GPU_LOCK hrc own=1 rc
  [ "$PHASE" = run ] && [ "$RUN_PART" != cpu ] || return 0  # GPU gates run in the run phase (their binaries are built by gates)
  if ! fast_ok "$@"; then echo "SKIP  $1 (--fast: not affected)"; return 0; fi
  bulk_skip "$1" && return 0
  nff
  set -- "$1" "${FA[@]}"
  # A host-wide stop: set when a GPU process is stuck in kernel exit (it wedges IOKit client
  # termination, so every further GPU run leaks clients until a reboot). Remove after rebooting.
  if [ -f "$HOME/.vmmate/locks/gpu-blocked" ]; then
    echo "SKIP  $1 (GPU blocked on this host: $(cat "$HOME/.vmmate/locks/gpu-blocked"))"
    return 0
  fi
  if [ -n "$GPU_BUSY" ]; then
    echo "WAIT  $1 (not run: gpu-tests was busy, see the GPU section)"; return 0
  fi
  if [ -n "$GPU_TOK" ]; then
    own=0 LK_TOKEN=$GPU_TOK  # the GPU section holds it
  else
    # scripts/lock-lib.sh: taken, or re-entered under `with-lock.sh gpu-tests` (our environment carries
    # the lock's token and its holder is our ancestor), a dead or pid-less lock taken over once
    if lk_reentrant "$lock" gpu-tests; then lk_acquire "$lock" gpu-tests 2; rc=$?
    else lk_admit gpu-tests "$(lk_until gpu-tests)"; rc=$?; [ "$rc" = 0 ] && { lk_acquire "$lock" gpu-tests 2; rc=$?; }; fi
    case $rc in
      0) ;;
      10) own=0 ;;
      75) echo "FAIL  $1 (gave up waiting for gpu-tests: LK_MAX_WAIT/LK_DEADLINE)"; fail=1; return 0 ;;
      *) echo "FAIL  $1 (could not write $lock)"; fail=1; return 0 ;;
    esac
  fi
  # A process stuck exiting with GPU work (state ?E) wedges IOKit's client teardown for the
  # whole host: every later exit leaks its clients until a reboot (scripts/gpu-health.py).
  # Then GPU gates are skipped (and fail the run) instead of making it worse. Only exit 2 means
  # blocked; any other failure (3: the liveness probe could not be built or failed at once,
  # 64: bad arguments) is a plain FAIL.
  local t0=$SECONDS
  GPU_OUT=FAIL GPU_RC=-
  # --cached (speed-infra 2026-11-03): a healthy full check from the last 60 s in this boot on this GPU is reused
  # (the previous gate's pre-check; gpu-health.py never caches 2/3, gpu-blocked or a pending probe), the
  # liveness probe still runs beside every gate
  python3 -I scripts/gpu-health.py --cached >/tmp/vmmate-gpuhealth.$$ 2>&1; hrc=$?
  if [ "$hrc" = 0 ]; then
    VMMATE_LOCK_GPU_TESTS=$LK_TOKEN gpu_run "$@"
  elif [ "$hrc" = 2 ]; then
    echo "SKIP  $1 (GPU blocked: gpu-health.py exit 2)"; cat /tmp/vmmate-gpuhealth.$$; fail=1
  else
    echo "FAIL  $1 (gpu-health.py exit $hrc, not a GPU wedge)"; cat /tmp/vmmate-gpuhealth.$$; fail=1
  fi
  rm -f /tmp/vmmate-gpuhealth.$$
  [ "$hrc" = 0 ] || GPU_RC=health$hrc
  gate_time "$1" $((SECONDS - t0)) "$GPU_RC" "$GPU_OUT"
  [ "$own" = 1 ] && lk_release "$lock"  # only while it still carries our token
  return 0
}
# gpu_run: the GPU gates' deadlines (no output for VMMATE_GPU_GATE_TIMEOUT s, or VMMATE_GPU_GATE_MAX s in all)
# shellcheck source=scripts/gpu-run-lib.sh
. scripts/gpu-run-lib.sh
iosurf=$(ioreg -c IOSurfaceRootUserClient -r -l 2>/dev/null | grep -c IOUserClientCreator)
if [ "${iosurf:-0}" -gt 600 ]; then
  echo "WARN  $iosurf IOSurface clients on this host (limit 1020): GPU gates may fail; check for leaked GPU processes"
fi
# Parallel build phase helpers: launch x86 and drop beside main after "clippy host", collect their output and
# failures, run before_run once they end, and verify every build step ran exactly once across all parts.
# part_jobs <part>: its cargo jobs: x86 VMMATE_CHECK_X86_JOBS, else 6 of the run's 8; the source drop 2 (memory: the
# main part keeps the run's own number beside them)
part_jobs() {
  local all=${CARGO_BUILD_JOBS:-4} n
  if [ "$1" = x86 ]; then n=${VMMATE_CHECK_X86_JOBS:-6}; else n=2; fi
  case $n in ''|*[!0-9]*|0) n=$all ;; esac
  [ "$n" -le "$all" ] || [ -n "${VMMATE_CHECK_X86_JOBS:-}" ] || n=$all
  echo "$n"
}
build_parts_start() {
  local p
  [ "$BUILD_PART" = main ] || return 0
  for p in x86 drop; do
    ( BUILD_PART=$p CK_OUT=$CK_BD/$p.log fail=0 PREBUILD_FAILED=; export CARGO_BUILD_JOBS=$(part_jobs "$p"); gates; printf '%s' "$PREBUILD_FAILED" >"$CK_BD/$p.prebuild"; echo "$fail" >"$CK_BD/$p.rc.tmp"; mv "$CK_BD/$p.rc.tmp" "$CK_BD/$p.rc" ) >"$CK_BD/$p.out" 2>&1 &
    if [ "$p" = x86 ]; then BP_X86=$!; else BP_DROP=$!; fi
  done
}
# after_clippy_host: the gate list's line after "clippy host": fail fast, then start the background parts. Only in the
# pass that ran it: a later part's pass would report another step's failure as clippy host's
after_clippy_host() {
  [ "$PHASE" = build ] && { [ "$BUILD_PART" = all ] || [ "$BUILD_PART" = main ]; } || return 0
  failfast "clippy host"
  build_parts_start
}
build_parts_wait() {
  local p pid r
  for p in x86 drop; do
    if [ "$p" = x86 ]; then pid=$BP_X86; else pid=$BP_DROP; fi
    if [ -z "$pid" ]; then
      echo "FAIL  build part $p ended without a result"
      fail=1
      continue
    fi
    wait "$pid" 2>/dev/null
    if [ "$p" = x86 ]; then BP_X86=; else BP_DROP=; fi
    echo "INFO  build part $p:"
    [ -f "$CK_BD/$p.out" ] && cat "$CK_BD/$p.out"
    r=$(cat "$CK_BD/$p.rc" 2>/dev/null)
    if [ -z "$r" ]; then
      echo "FAIL  build part $p ended without a result"
      fail=1
    elif [ "$r" != 0 ]; then
      fail=1
    fi
    [ -s "$CK_BD/$p.prebuild" ] && PREBUILD_FAILED="$PREBUILD_FAILED$(cat "$CK_BD/$p.prebuild")"
  done
}
build_parts_check() {
  LC_ALL=C sort "$CK_BD/seen" >"$CK_BD/seen.s"
  LC_ALL=C sort "$CK_BD/ran" >"$CK_BD/ran.s"
  if [ ! -s "$CK_BD/seen.s" ] || ! cmp -s "$CK_BD/seen.s" "$CK_BD/ran.s"; then
    echo "FAIL  build phase: steps not run exactly once:"
    diff -u "$CK_BD/seen.s" "$CK_BD/ran.s" 2>&1 | head -20
    fail=1
  fi
  rm -rf "$CK_BD"
  CK_BD=
}
before_run() {
  local t0 rc=0 dt
  tg_build_done
  [ -n "${VMMATE_CHECK_BEFORE_RUN:-}" ] || return 0
  t0=$SECONDS
  timeout -k 10 "${VMMATE_CHECK_BEFORE_RUN_MAX:-1800}" "$VMMATE_CHECK_BEFORE_RUN" </dev/null || rc=$?
  dt=$((SECONDS - t0))
  gate_time "before run" "$dt" "$rc" "$([ "$rc" = 0 ] && echo PASS || echo FAIL)"
  if [ "$rc" = 0 ]; then
    echo "INFO  before-run step done in $dt s"
  else
    echo "FAIL  before-run step (exit $rc): the run phase needs a quiet Mac, stopping"
    PHASE=total gate_time "check.sh" $(( $(date +%s) - CHECK_T0 )) 1 FAIL
    echo "GATES FAILED"
    exit 1
  fi
}
# the gate list, run twice: PHASE=build, then PHASE=run (see run_gate above)
gates() {
[ "$PHASE" != static ] || { echo "PGO: $(bash scripts/pgo.sh line 2>/dev/null || echo "error (scripts/pgo.sh line failed)")"; bash scripts/pgo.sh drift 2>/dev/null | sed 's/^/PGO match: /'; }
sgate "pgo profile provenance (profiles/pgo)" bash scripts/pgo.sh verify
sgate "fmt" cargo fmt --all --check
sgate "ffi header" python3 -I scripts/check-ffi.py
sgate "brand names (no old product name in any spelling)" bash -c 'python3 -I scripts/check-brand.py --selftest && python3 -I scripts/check-brand.py'
# "Will it run?" database (crates/vmmate-compatdb/data) in step with docs/compat results: rebuild with
# python3 scripts/build-compatdb.py after a compat-v1 report or a games list update
sgate "compat database" python3 -I scripts/build-compatdb.py --check
# docs/compatibility.md, the readable list made from that database: rebuild with python3 -I scripts/compat-list.py
sgate "public compatibility list selftest" python3 -I scripts/compat-list.py --selftest
sgate "public compatibility list" python3 -I scripts/compat-list.py --check
sgate "release package policy fixtures" python3 -I -B scripts/release/test_package_policy.py
sgate "no-Rosetta scan selftest (fixtures: Mach-O slices, archives, plists, scripts, zip, live)" scripts/release/test-no-rosetta-scan.sh
sgate "games scorecard (card rules, no \"1% low\" in the lists)" python3 -I scripts/scorecard.py --selftest
rgate "winemagic loader" engine/winemagic/test-loader.sh
rgate "winemagic occlusion order" engine/winemagic/test-occlude.sh
rgate "visible rect keeps a client area in the title area" engine/winemagic/test-visible.sh
rgate "media loader" engine/media/test-loader.sh
rgate "media forwarder imports" engine/media/test-forwarders.sh
sgate "ntmem relink rule self-test" engine/check-ntmem-link.sh --self-test
sgate "FFmpeg subset licence gate" engine/media/ffmpeg/licence-gate.sh --self-test
rgate "FFmpeg subset decoder gate" engine/media/ffmpeg/decoder-gate.sh --self-test
rgate "compat-v1 suite bases" python3 -I scripts/test-compat-v1-bases.py
sgate "macos floor: engine/macos-floor.sh = cli.rs" bash -c '[ "$(sed -n "s/^MACOS_FLOOR=\(.*\)\$/\1/p" engine/macos-floor.sh)" = "$(sed -n "s/^pub const MACOS_FLOOR: &str = \"\(.*\)\";\$/\1/p" crates/vmmate-statusbar/src/cli.rs)" ]'
# every engine/media build script that compiles a Mach-O with /usr/bin/clang sources engine/macos-floor.sh
# (ffmpeg/build.sh did not: minos 27.2 dylibs failed package.sh verify, 2026-11-05)
sgate "macos floor: engine/media build scripts source it" bash -c 'bad=0; for f in $(find engine/media -name "build*.sh"); do grep -q /usr/bin/clang "$f" || continue; grep -Eq "^(\.|source) .*macos-floor\.sh" "$f" || { echo "$f does not source engine/macos-floor.sh" >&2; bad=1; }; done; exit $bad'
sgate "gpu test guards self-test" python3 -I scripts/check-gpu-guards.py --self-test
sgate "gpu test guards" python3 -I scripts/check-gpu-guards.py
sgate "workflow files: allow list, workflow_dispatch only" bash -c 'python3 -I scripts/check-workflows.py --self-test && python3 -I scripts/check-workflows.py && bash tests/winoracle/manifest-test.sh'
gate "clippy host" cargo clippy --workspace --all-targets -- -D warnings
after_clippy_host
# the controller's developer-only tools (feature steam-login, never in package.sh builds)
gate "clippy controller dev features" cargo clippy -p vmmate --features steam-login --all-targets -- -D warnings
# The long test gates run their test binaries side by side (scripts/test-par.py: cargo still builds
# and launches every binary with its usual environment; each runs in full, every time, and prints its
# summary as before; TEST_PAR_JOBS, default half the CPUs). cargo test alone runs one binary at a time
# (2026-10-31: the workspace gate 10.8 min, the x86 gates 5-6 min; per-binary times: the commit
# that added test-par.py). Each such gate has a budget (--timeout, seconds from its first binary's
# start; VMMATE_TEST_PAR_TIMEOUT overrides it): past it the binaries still running are named and
# stopped, and the gate fails instead of hanging the run.
rgate "test-par selftest (deadline, process groups, watchdog)" python3 -I scripts/test-par.py --selftest
rgate "flaky-retry selftest (quarantine: one retry alone, never a skip)" python3 -I scripts/flaky-retry.py --selftest
rgate "customer-path simulated run (harness + vmmate-storestate)" python3 -I scripts/test-customer-path.py
# --history: each test gate starts its binaries longest first by its own last run's times (the slow x86 binaries
# mutation, x87_fcomi, x87_window and carrier sit late in cargo's order and otherwise set the gate's tail alone);
# kept per gate under $TEST_PAR_HISTORY (default ~/.vmmate/cache/test-par); VMMATE_TEST_PAR_ORDER=0 = cargo's order.
X86_TD=${ck_td:-target}/x86-tests
TP=(python3 -I scripts/test-par.py --timeout 1200 --history "${TEST_PAR_HISTORY:-$HOME/.vmmate/cache/test-par}")
# TEST_PAR_JOBS binaries x libtest's one thread per CPU swamped the Mac (gate81-2: load 69-89, ~90 runnable test
# processes); 2 threads per binary keeps the test phase near the core count. A binary that needs its own setting passes
# --test-threads (the GPU gates use 1).
export RUST_TEST_THREADS=${RUST_TEST_THREADS:-2}
# vmmate-x86 (x86-64 emulator, docs/designs/x86-emulator.md): clippy and its unit/oracle tests run
# with the workspace gates; this adds a longer random-instruction campaign against Rosetta (oracle
# tests skip without Rosetta / the x86_64-apple-darwin target) and checks the clang-verified encoder.
tgate "tests x86 emulator fuzz" env VMMATE_X86_FUZZ=2000 VMMATE_X86_FUZZ_SEED=50412 "${TP[@]}" cargo test -p vmmate-x86 --test random --test a64_encodings
# The same tests and the fuzz in release, as the emulator ships: LLVM's optimisations once broke
# the interpreter's MXCSR flags only there (speculated float conversions).
tgate "tests x86 emulator release" env CARGO_TARGET_DIR="$X86_TD" VMMATE_X86_FUZZ=2000 VMMATE_X86_FUZZ_SEED=50412 "${TP[@]}" cargo test --release -p vmmate-x86
# The same fuzz seed and every oracle test against their recorded golden data (tests/golden:
# Rosetta's results, x86's where Rosetta deviates, testkit::GoldenOracle), without Rosetta: the
# oracle-free path keeps working.
# The x86 emulator's signal handlers as they ship (crates/vmmate-xtajit/build.sh's own command, fat LTO): no
# thread-local is reached from them except behind the ready-only boundaries the script names
# (a thread's first thread-local access mallocs in dyld, and a release build computes a thread-local's address
# ahead of the test that guards it). The library is stripped; its packed .dSYM keeps the symbols.
gate "build xtajit dylib (signal TLS guard)" bash scripts/pgo.sh cargo rustc -q --release -p vmmate-xtajit --target aarch64-apple-darwin --crate-type cdylib \
  -- -C link-arg=-Wl,-install_name,@rpath/xtajit.so
rgate "signal TLS guard (no thread-local in the x86 emulator's signal handlers)" python3 -I scripts/check-signal-tls.py "$(bash scripts/pgo.sh dir)/aarch64-apple-darwin/release/libvmmate_xtajit.dylib"
rgate "signal TLS guard self-test" python3 -I scripts/check-signal-tls.py --self-test
rgate "no PGO dumper in the default xtajit build" python3 -I scripts/check-build-flags.py --no-pgo-dumper "$(bash scripts/pgo.sh dir)/aarch64-apple-darwin/release/libvmmate_xtajit.dylib"
tgate "tests x86 emulator golden (no Rosetta)" env CARGO_TARGET_DIR="$X86_TD" VMMATE_X86_GOLDEN=check VMMATE_X86_FUZZ=2000 VMMATE_X86_FUZZ_SEED=50412 "${TP[@]}" cargo test --release -p vmmate-x86 --test random --test deviations --test mxcsr_ops --test mxcsr_ctl --test x87 --test x87_cmp --test x87_fst32 --test conformance --test approx --test nan_hops --test x87_m80 --test x87_rc --test avx --test x87_special --test pcmpistri --test x87_exact --test x87_trig --test x87_pc64 --test game_forms
gate "clippy display gpu" cargo clippy -p vmmate-display --features gpu --all-targets -- -D warnings
for t in i686-pc-windows-gnu x86_64-pc-windows-gnu; do
  gate "clippy $t" cargo clippy -p vmmate-helper -p vmmate-fixture -p vmmate-capture -p vmmate-gpucmd --target "$t" --release -- -D warnings
  gate "build $t" cargo build -p vmmate-helper -p vmmate-fixture -p vmmate-gpucmd --target "$t" --release
  # one crate type per build keeps fat LTO: vmmate-capture's manifest crate type is rlib
  gate "build capture $t" cargo rustc -q --release -p vmmate-capture --target "$t" --crate-type cdylib
done
# vmmate-svchost (64-bit only: the `rust` services profile needs a win64 prefix); its
# protocol and SCM tests run on the host with the workspace tests.
gate "clippy svchost" cargo clippy -p vmmate-svchost --target x86_64-pc-windows-gnu --release -- -D warnings
gate "build svchost" cargo build -p vmmate-svchost --target x86_64-pc-windows-gnu --release
# vmmate-playinput (test tool, never shipped): scripted game input inside a CrossOver bottle for games-v2 play
# runs (docs/designs/gameplay-both-runtimes.md); scripts/gameplay.py takes it from target/x86_64-pc-windows-gnu/release.
gate "clippy playinput" cargo clippy -p vmmate-playinput --target x86_64-pc-windows-gnu --release -- -D warnings
gate "build playinput" cargo build -p vmmate-playinput --target x86_64-pc-windows-gnu --release
# vmmate-desktop (64-bit only, the `rust-desktop` profile's explorer.exe); its tray and
# command-line rules run on the host with the workspace tests.
gate "clippy desktop" cargo clippy -p vmmate-desktop --target x86_64-pc-windows-gnu --release -- -D warnings
gate "build desktop" cargo build -p vmmate-desktop --target x86_64-pc-windows-gnu --release
# vmmate-mci (the virtual CD audio device, docs/designs/mci-cdaudio.md): vmmate_mcicda.dll for
# x86-64 and i686 beside the helpers, where the controller takes it from into environments.
for t in i686-pc-windows-gnu x86_64-pc-windows-gnu; do
  gate "clippy mci $t" cargo clippy -p vmmate-mci --target "$t" --release -- -D warnings
  gate "build mci $t" cargo rustc -q --release -p vmmate-mci --target "$t" --crate-type cdylib
done
# vmmate-coremsg (CoreMessaging's DispatcherQueue, crates/vmmate-coremsg): vmmate_coremessaging.dll for
# x86-64 beside the helper; the controller installs it as an environment's coremessaging.dll.
gate "clippy coremsg" cargo clippy -p vmmate-coremsg --target x86_64-pc-windows-gnu --release -- -D warnings
gate "build coremsg" cargo rustc -q --release -p vmmate-coremsg --target x86_64-pc-windows-gnu --crate-type cdylib
# vmmate-uianimation (the Windows Animation Manager, crates/vmmate-uianimation): vmmate_uianimation.dll
# for x86-64 beside the helper; the controller installs it as an environment's uianimation.dll.
gate "clippy uianimation" cargo clippy -p vmmate-uianimation --target x86_64-pc-windows-gnu --release -- -D warnings
gate "build uianimation" cargo rustc -q --release -p vmmate-uianimation --target x86_64-pc-windows-gnu --crate-type cdylib
# vmmate-dcomp (Windows.UI.Composition, crates/vmmate-dcomp): vmmate_dcomp.dll for x86-64 beside the helper;
# the controller installs it as an environment's dcomp.dll (default on; VMMATE_DCOMP=0 or VMMATE_FLIPS=0 off).
gate "clippy dcomp" cargo clippy -p vmmate-dcomp --target x86_64-pc-windows-gnu --release -- -D warnings
gate "build dcomp" cargo rustc -q --release -p vmmate-dcomp --target x86_64-pc-windows-gnu --crate-type cdylib
# Native arm64 engines (docs/designs/arm64-wine.md): the helper, fixture, capture DLL, service host
# and desktop process for aarch64-windows, linked by the pinned llvm-mingw (engine/install-llvm-mingw.sh).
if LLVM_MINGW=$(engine/install-llvm-mingw.sh --verify 2>/dev/null); then
  A64="-p vmmate-helper -p vmmate-fixture -p vmmate-capture -p vmmate-gpucmd -p vmmate-svchost -p vmmate-desktop"
  gate "clippy aarch64-pc-windows-gnullvm" env PATH="$LLVM_MINGW:$PATH" cargo clippy $A64 --target aarch64-pc-windows-gnullvm --release -- -D warnings
  gate "build aarch64-pc-windows-gnullvm" env PATH="$LLVM_MINGW:$PATH" cargo build -p vmmate-helper -p vmmate-fixture -p vmmate-gpucmd -p vmmate-svchost -p vmmate-desktop --target aarch64-pc-windows-gnullvm --release
  gate "build capture aarch64-pc-windows-gnullvm" env PATH="$LLVM_MINGW:$PATH" cargo rustc -q --release -p vmmate-capture --target aarch64-pc-windows-gnullvm --crate-type cdylib
else
  [ "$PHASE" = build ] && { [ "$BUILD_PART" = all ] || [ "$BUILD_PART" = main ]; } && { echo "FAIL  aarch64-pc-windows-gnullvm (no verified llvm-mingw: run engine/install-llvm-mingw.sh)"; fail=1; }
fi
sgate "d3d generated" bash -c 'python3 -I scripts/gen-d3d-impls.py | diff -q - crates/vmmate-d3d/src/generated.rs'
sgate "d3d retval guards generated" bash -c 'python3 -I scripts/gen-retval-guards.py | diff -q - crates/vmmate-d3d/src/com/retval_guards.rs'
sgate "d3d9 generated" bash -c 'python3 -I scripts/gen-d3d9-impls.py | diff -q - crates/vmmate-d3d/src/d3d9/generated.rs'
# gen-dxbc-opcodes.py takes Microsoft's MIT D3D12TokenizedProgramFormat.hpp and ShaderBinary.cpp (07b6266e36),
# not Wine/vkd3d's tpf.c; run the gate when both inputs are provided via VMMATE_DXBC_HEADER / _SHADERBINARY.
if [ -f "${VMMATE_DXBC_HEADER:-}" ] && [ -f "${VMMATE_DXBC_SHADERBINARY:-}" ]; then
  sgate "dxbc opcodes generated" bash -c 'python3 -I scripts/gen-dxbc-opcodes.py "$1" "$2" | diff -q - crates/vmmate-dxbc/src/opcodes.rs' _ "$VMMATE_DXBC_HEADER" "$VMMATE_DXBC_SHADERBINARY"
fi
gate "clippy d3d" cargo clippy -p vmmate-d3d --target x86_64-pc-windows-gnu --release -- -D warnings
gate "build d3d" scripts/build-d3d.sh
# The same DLL for 32-bit (WoW64) processes: Direct3D 9 games are mostly 32-bit.
gate "clippy d3d i686" cargo clippy -p vmmate-d3d --target i686-pc-windows-gnu --release -- -D warnings
gate "build d3d i686" scripts/build-d3d.sh i686
# GNU ld can leave raw-dylib imports (windows-link) without an import descriptor: never bound, the first
# call crashes (WX-0b's x86-64 vmmate_d3d, GetErrorInfo on any failed HRESULT).
rgate "PE import tables self-test" python3 -I scripts/check-pe-imports.py --self-test
rgate "PE import tables (GNU ld builds)" python3 -I scripts/check-pe-imports.py \
  "${CARGO_TARGET_DIR:-target}/x86_64-pc-windows-gnu/release" "${CARGO_TARGET_DIR:-target}/i686-pc-windows-gnu/release"
# the Direct3D forwarders' exports at Windows 11's ordinals (titles import by ordinal: d3d12.dll #101)
rgate "d3d export tables (GNU ld builds)" python3 -I scripts/check-d3d-exports.py \
  "${CARGO_TARGET_DIR:-target}/x86_64-pc-windows-gnu/release" "${CARGO_TARGET_DIR:-target}/i686-pc-windows-gnu/release"
# ... and for native ARM64 Windows apps on arm64 engines (native-dlls.md N6): the aarch64 build, the
# ARM64EC build and the ARM64X forwarders (linked by llvm-mingw's lld-link).
if LLVM_MINGW=$(engine/install-llvm-mingw.sh --verify 2>/dev/null); then
  gate "clippy d3d aarch64" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-d3d --target aarch64-pc-windows-gnullvm --release -- -D warnings
  gate "build d3d aarch64 + arm64ec" scripts/build-d3d.sh aarch64
  # ... and ARM64EC for x64 processes (native code instead of the translated x86-64
  # build; scripts/arm64ec-link.sh links it; build-d3d.sh aarch64 above builds it as
  # vmmate_d3d_arm64ec.dll). Needs `rustup target add arm64ec-pc-windows-msvc`.
  gate "clippy d3d arm64ec" cargo clippy -p vmmate-d3d --target arm64ec-pc-windows-msvc --release -- -D warnings
  # winevulkan.dll's recorder (VMMATE_VK_BATCH, lane patch winevulkan-vmmate-vkrec) as engine/build-arm64.sh builds it
  gate "clippy vkrec arm64ec" cargo clippy -p vmmate-vkrec --target arm64ec-pc-windows-msvc --release --features pe,panic-handler -- -D warnings
  gate "build vkrec staticlib arm64ec" cargo rustc -q -p vmmate-vkrec --release --target arm64ec-pc-windows-msvc --crate-type staticlib --features pe,panic-handler
  # Module harness (scripts/build-module.py, crates/vmmate-modrt): the toy module on all
  # three faces, its fronts linked and checked against Wine's export tables (the environment A/B is
  # scripts/module-harness.py test version).
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy modrt+version $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-modrt -p vmmate-version --target "$t" --release -- -D warnings
    # dsound: the module and its mixing kernel on every face
    gate "clippy dsound+dsmix $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-dsound -p vmmate-dsmix --target "$t" --release -- -D warnings
  done
  gate "build module version (aarch64, arm64ec, i386)" python3 -I scripts/build-module.py version
  # Uniscribe in Rust (crates/vmmate-text, crates/vmmate-gdi32) as gdi32.dll's front; the
  # environment A/B is scripts/module-harness.py test gdi32 --probe tests/engine/textprobe.c --libs usp10,gdi32
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy text+gdi32 $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-text -p vmmate-gdi32 --target "$t" --release -- -D warnings
  done
  gate "build module gdi32 (aarch64, arm64ec, i386)" python3 -I scripts/build-module.py gdi32
  # The C runtime in Rust (crates/vmmate-crt) as ucrtbase.dll and msvcrt.dll on the native
  # faces (i386 apps get the same families through the emulator's ndll binding); the environment A/B is
  # scripts/module-harness.py test ucrtbase|msvcrt --faces aarch64,arm64ec --probe tests/engine/crtprobe.c --libs kernel32
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc; do
    gate "clippy crt+ucrtbase+msvcrt $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-crt -p vmmate-ucrtbase -p vmmate-msvcrt --target "$t" --release -- -D warnings
  done
  gate "build module ucrtbase (aarch64, arm64ec)" python3 -I scripts/build-module.py ucrtbase --faces aarch64,arm64ec
  gate "build module msvcrt (aarch64, arm64ec)" python3 -I scripts/build-module.py msvcrt --faces aarch64,arm64ec
  gate "build module dsound (aarch64, arm64ec, i386)" python3 -I scripts/build-module.py dsound
  # The Offline Registry Library (crates/vmmate-offreg), a module Wine does not have:
  # no Wine fallback (build-module.py --no-fallback via the crate's metadata), plus a standalone x64 DLL
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu x86_64-pc-windows-gnu; do
    gate "clippy offreg $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-offreg -p vmmate-regf --target "$t" --release -- -D warnings
  done
  gate "build module offreg (aarch64, arm64ec, i386, x86_64; no fallback)" python3 -I scripts/build-module.py offreg --faces aarch64,arm64ec,i386,x86_64
  # The Software Licensing client store (crates/vmmate-sppc), Wine's sppc as the fallback
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy sppc $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-sppc --target "$t" --release -- -D warnings
  done
  gate "build module sppc (aarch64, arm64ec, i386)" python3 -I scripts/build-module.py sppc
  # Windows.Management.Deployment.PackageManager (crates/vmmate-appx), Wine's
  # appxdeploymentclient as the fallback
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy appx $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-appx --target "$t" --release -- -D warnings
  done
  gate "build module appx (aarch64, arm64ec, i386)" python3 -I scripts/build-module.py appxdeploymentclient --crate vmmate-appx
  # vmmate_marta.dll and vmmate_ndrtl.dll (docs/designs/com-install-compat.md), modules Wine does not have
  # that the advapi32 / rpcrt4 glue loads by name (VMMATE_MARTA, VMMATE_NDRTL). No Wine fallback; built beside the
  # helpers (package.sh WIN_A64, WIN_X86), where the controller installs them from (crates/vmmate/src/comcompat.rs)
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy marta+ndrtl+msiref+cosec $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-marta -p vmmate-ndrtl -p vmmate-msiref -p vmmate-cosec --target "$t" --release -- -D warnings
  done
  gate "build module vmmate_marta (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_marta --beside-helpers
  gate "build module vmmate_ndrtl (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_ndrtl --beside-helpers
  # vmmate_msiref.dll (docs/designs/msi-refcount.md): msi's RemoveFiles guard (VMMATE_MSIREF), the same way
  gate "build module vmmate_msiref (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_msiref --beside-helpers
  # vmmate_cosec.dll (docs/designs/proxy-client-security.md): loaded by name by combase's glue (VMMATE_COSEC)
  gate "build module vmmate_cosec (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_cosec --beside-helpers
  # WinRT classes (docs/designs/winrt-classes.md): vmmate_inputpane.dll (FrameworkInputPane) and vmmate_speech.dll (the
  # SpeechSynthesizer class), registered by the controller (crates/vmmate/src/winclasses.rs, VMMATE_INPUTPANE, VMMATE_SPEECH)
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy inputpane+speech $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-inputpane -p vmmate-speech --target "$t" --release -- -D warnings
  done
  gate "build module vmmate_inputpane (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_inputpane --beside-helpers
  gate "build module vmmate_speech (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_speech --beside-helpers
  # the keyboard layout file (docs/designs/keyboard-layout-file.md): vmmate_kbdus.dll, installed and registered by the
  # controller (crates/vmmate/src/kbdlayout.rs, VMMATE_KBDLAYOUT)
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy kbdus $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-kbdus --target "$t" --release -- -D warnings
  done
  gate "build module vmmate_kbdus (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_kbdus --beside-helpers
  # OPT-PLAT-RT item 7 (docs/designs/faudio-native-i386.md): vmmate_faudio.dll, loaded by name by i386 FAudio's glue
  # (VMMATE_FAUDIO_NATIVE); the emulator binds its kernel export natively
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    gate "clippy faudio $t" env PATH="$LLVM_MINGW:$PATH" cargo clippy -p vmmate-faudio --target "$t" --release -- -D warnings
  done
  gate "build module vmmate_faudio (aarch64, arm64ec, i386; no fallback, beside the helpers)" python3 -I scripts/build-module.py vmmate_faudio --beside-helpers
  # The arm64 Windows faces get the M1 target features (.cargo/config.toml), so their atomics are LSE;
  # an image with more load-exclusive instructions than std's and the C runtime's own (128 per DLL, 192 per EXE)
  # was built without them. Each image also needs 64K/16K section/file alignment, so ntdll maps it from the file.
  rgate "arm64 atomics (LSE, load-exclusive allowance, no LDAPR, 16 KB alignment)" python3 -I scripts/check-build-flags.py --binaries \
    "${CARGO_TARGET_DIR:-target}/arm64ec-pc-windows-msvc/release" "${CARGO_TARGET_DIR:-target}/aarch64-pc-windows-gnullvm/release"
fi
sgate "text tables up to date" python3 -I scripts/gen-text-tables.py --check
sgate "urlbroker punctuation table up to date" python3 -I scripts/gen-punct-table.py --check
sgate "one data home (no script starts a second ~/.vmmate)" python3 -I scripts/homeguard.py --selftest
sgate "engine change notices up to date" python3 -I scripts/gen-engine-changes.py --selftest --check
# vmmate-vkrec (VMMATE_VK_BATCH): its tables from vk.xml and Wine's unix call enum, and the winevulkan glue
# patch from glue/mkpatch.py, both regenerated from the pristine tree and compared
sgate "vkrec tables and winevulkan glue up to date" sh -c 'python3 -I scripts/gen-vkrec.py --check && python3 -I crates/vmmate-vkrec/glue/mkpatch.py --check'
# vmmate-vkdrv (the Vulkan interposer, VMMATE_VK_FEATURES): its enum values, struct sizes and SPIR-V opcode facts
# from vk.xml and SPIRV-Headers' grammar
sgate "vkdrv registry facts up to date" python3 -I scripts/gen-vkdrv.py --check
rgate "build-module selftest" python3 -I scripts/build-module.py --selftest
# CPU unit tests always run (also while the host's GPU is blocked); the crates whose tests
# open Metal devices run in the GPU gate below.
# The controller's unit tests (binary `vmmate`) run their tests one at a time (--test-threads=1),
# while the other test binaries still run beside it (it is not serialised against them): under load
# some of its lock tests saw a lock still held after its File was dropped (2026-10-31, also with the
# binary running alone): another test in the same process, in its fork-to-exec window (Command with
# pre_exec), had copied the descriptor. One test at a time leaves no other test in that process to
# fork meanwhile; other binaries are other processes and never hold its descriptors.
# VMMATE_XVOL_TESTS=required: the vmmate-volumes tests fail here instead of skipping on an external disk
tgate "tests" env VMMATE_XVOL_TESTS=required "${TP[@]}" --timeout 1800 --one-thread vmmate cargo test --workspace --exclude vmmate-gpu --exclude vmmate-metal --exclude vmmate-d3d9
tgate "tests d3d9 lib" cargo test -p vmmate-d3d9 --lib
# The app updater (docs/designs/updater.md, release blocker G3): its unit tests (hostile feeds and
# archives, swap/rollback on ad hoc bundles, loopback HTTP), then the end-to-end update, rollback and
# refusal scenarios against a loopback server with a throwaway key (Developer ID-signed test bundles
# when the identity is in the keychain; no network, nothing notarized or published).
tgate "tests updater" cargo test -p vmmate-update
# The URL broker core (docs/designs/url-broker.md): its test binary links every libSystem symbol the
# broker calls (pthread_fchdir_np, proc_pidinfo, LOCAL_PEERPID; connectat/bindat passed
# cargo check but are in no SDK), and its relay tests run the real peer check on this Mac.
tgate "tests urlbroker" cargo test -p vmmate-urlbroker
tgate "tests storestate" cargo test -p vmmate-storestate
# Store recipes and the "Add Steam" flow (docs/designs/store-steam1.md), against a scripted controller.
tgate "tests store" cargo test -p vmmate-store
# The installer pin's signature fallback: Authenticode on the host, Valve's real signature.
tgate "tests authenticode" cargo test -p vmmate-authenticode
gate "build updater e2e harness" cargo build -q -p vmmate-update --bin vmmate-update-test  # test-updater.sh's own build
rgate "updater e2e (loopback, test key)" scripts/test-updater.sh
# vmmate-gdi: the DIB primitives' oracle tests run in "tests" (Wine's primitives.c compiled
# from the reference tree); here the engine's dylib (scripts/gdi-lane-engine.sh dylib) must still build.
gate "build gdi dylib" cargo rustc -q --release -p vmmate-gdi --target aarch64-apple-darwin --crate-type cdylib
# The GPU gates' test binaries are built by normal gates first, so their deadline covers test
# execution only (compile time is not GPU time).
gate "build tests gpu" cargo test --no-run -p vmmate-gpu -p vmmate-metal -p vmmate-d3d9 -p vmmate-display -p vmmate-media -p vmmate
# d3d-wine-tests.py drives the release controller (scripts/compat.py: <target dir>/release/vmmate), which
# nothing above builds: a fresh worktree has none (2026-10-18 integ check failed on it).
gate "build controller release" cargo build -q --release -p vmmate --bin vmmate
# Rosetta engines (wine-cx26.3-*, frozen comparison baselines since the 2026-10-16 native-only
# directive): their x86_64-apple-darwin builds and tests run only with VMMATE_CHECK_ROSETTA=1.
# The x86 emulator's oracle and fuzz tests above still compare against Rosetta while it exists.
ROSETTA_GATES=${VMMATE_CHECK_ROSETTA:-0}
rosetta_skip() { [ "$PHASE" != run ] || [ "$RUN_PART" = gpu ] || echo "SKIP  $1 (Rosetta engines frozen: VMMATE_CHECK_ROSETTA=1 runs it)"; }
# winemagic.so (and so the executor and Metal backend) runs as x86_64 under Rosetta inside
# the Rosetta engines: the objc_msgSend ABI differs from arm64 (struct returns).
[ "$ROSETTA_GATES" = 1 ] && gate "build tests gpu x86_64" cargo test --no-run --target x86_64-apple-darwin -p vmmate-metal -p vmmate-gpu
# d3d-wine-tests.py builds its test binary (cargo test --no-run) before it runs it: build it here,
# under heavy-build, so nothing compiles inside the GPU section (lockprio review 2026-10-27)
gate "build tests d3d under wine" cargo test -q -p vmmate-d3d --lib --target x86_64-pc-windows-gnu --no-run
if LLVM_MINGW=$(engine/install-llvm-mingw.sh --verify 2>/dev/null); then
  gate "build tests d3d i686 under wine" env PATH="$LLVM_MINGW:$PATH" cargo test -q -p vmmate-d3d --lib --target i686-pc-windows-gnullvm --release --no-run
else
  [ "$PHASE" = build ] && { [ "$BUILD_PART" = all ] || [ "$BUILD_PART" = main ]; } && { echo "FAIL  build tests d3d i686 under wine (no verified llvm-mingw: run engine/install-llvm-mingw.sh)"; fail=1; }
fi
# d3d-native-fs-test.py loads the built libvmmate_d3d_ndll.dylib via VMMATE_X86_NDLL_D3D_LIB:
# build it here before the GPU section (same install_name as scripts/pgo.sh).
gate "build d3d-ndll dylib" cargo rustc -q --release -p vmmate-d3d-ndll --target aarch64-apple-darwin --crate-type cdylib -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_d3d_ndll.dylib
# --- the GPU section: gpu-tests held, heavy-build given back (see gpu_section_begin); nothing in it
# builds, every GPU gate goes in it ---
gpu_section_begin
# stream_output is back (2026-10-17): its appending reservation was a compare-and-swap loop that
# wedged the AGX driver twice that day; it is loop-free now (one atomic add, min and max per
# invocation; vmmate-dxbc gs.rs so_reserve_model proves it on the CPU), and the other loops
# these tests' MSL runs have constant bounds (their shaders have no data-dependent loops). The
# executor's tests run one at a time (one GPU test process, one test in flight).
gpu_gate "tests gpu" cargo test -p vmmate-gpu -- --test-threads=1
gpu_gate "tests metal d3d9" cargo test -p vmmate-metal -p vmmate-d3d9 -- --test-threads=1
# vmmate-display's OpenGL context tests (CGL; glcompat, gl): they skip unless the gpu-tests
# lock is held (crates/vmmate-gpulock, after the 2026-10-18 wedge), so they run here, not in "tests".
gpu_gate "tests display gl" cargo test -p vmmate-display -- --test-threads=1 glcompat:: gl::tests
# vmmate-vkdrv's MoltenVK picture test: skipped in "tests" without the lock (vmmate-gpulock), run here.
gpu_gate "tests vkdrv moltenvk" cargo test -p vmmate-vkdrv -- --test-threads=1 moltenvk_tests::
# vmmate-media's VideoToolbox decodes (IOSurface-backed buffers): skipped in "tests" without the
# lock (vmmate-gpulock), run here.
gpu_gate "tests media vt" cargo test -p vmmate-media --test vt_bitexact
# the controller's Metal GPU identity (MTLCopyAllDevices creates device clients)
gpu_gate "tests controller gpuid" cargo test -p vmmate --lib gpuid::tests::native_on_this_mac
# vmmate-display's GPU tests are out of the gate: on 2026-10-17 20:07 the binary hung in all 10 GPU
# tests and stayed stuck exiting (?E) in its GPU teardown until a reboot. They return once the
# display lane bounds them (each test alone, under the liveness probe, on a fresh boot).
# gpu_gate "tests display gpu" cargo test -p vmmate-display --features gpu -- gpu:: glpresent::
# FL1: the zero-blit default alone, a pure switch check with no GPU work (--exact keeps the
# GPU tests above out), so the default-on flip is gated
tgate "tests display fl1 zero-blit default" cargo test -p vmmate-display --features gpu --lib -- --exact glpresent::tests::zero_blit_is_on_by_default
# The executor thread's wake protocol (VMMATE_GPU_KICK_LEAN and the old path), host
# threads only (no session, no GPU work)
tgate "tests display kick wake" cargo test -p vmmate-display --features gpu --lib -- gpu::wake_tests::
# vmmate-d3d's Windows-only unit tests (reference counting under concurrency, the multithread
# lock, DXGI fullscreen) under Wine on the reference engine (they open the GPU executor)
gpu_gate "tests d3d under wine" python3 -I scripts/d3d-wine-tests.py --timeout 300 com:: d3d9::d3d8::tests
# i686: the native switch is off for the shared com:: tests, which would otherwise get the test-only mock
# provider's devices; the wow64face:: tests turn it on for themselves (tests686::Env)
gpu_gate "tests d3d i686 under wine" python3 -I scripts/d3d-wine-tests.py --release --arch i686 --timeout 300 --env VMMATE_D3D_WOW64_NATIVE=0 wow64face::fs_tests686 wow64face::tests686::the_mode_binding_rule_at_creation com::fullscreen_tests com::modes_tests d3d9::d3d8::tests
# DXGI fullscreen on the real native i386 provider route vs x86_64 (requires native mode, no fallback)
gpu_gate "tests d3d native fullscreen" python3 -I scripts/d3d-native-fs-test.py --timeout 180
if [ "$ROSETTA_GATES" = 1 ]; then
  gpu_gate "tests gpu x86_64" cargo test --target x86_64-apple-darwin -p vmmate-metal -p vmmate-gpu -- --test-threads=1
else
  rosetta_skip "tests gpu x86_64"
fi
gpu_section_end
# --- end of the GPU section: heavy-build taken again (priority), gpu-tests released ---
# vmmate-ntmem runs inside ntdll.so (x86_64, Rosetta): its tests on that arch, and the
# no_std staticlib engine/build-v2.sh links (patch 0014) must build.
if [ "$ROSETTA_GATES" = 1 ]; then
  tgate "tests ntmem x86_64" cargo test --target x86_64-apple-darwin -p vmmate-ntmem
  gate "build ntmem staticlib" cargo rustc -q --release -p vmmate-ntmem --target x86_64-apple-darwin --crate-type staticlib
else
  rosetta_skip "tests ntmem x86_64 / build ntmem staticlib x86_64"
fi
# ... and for the native arm64 engine (engine/build-arm64.sh rust): ntdll.so, wineserver and the
# native vmmate-server binary next to it.
tgate "tests ntmem server aarch64" cargo test -p vmmate-ntmem -p vmmate-server
gate "build ntmem staticlib aarch64" cargo rustc -q --release -p vmmate-ntmem --target aarch64-apple-darwin --crate-type staticlib
# winevulkan.so's recorder side (VMMATE_VK_BATCH, lane patch winevulkan-vmmate-vkrec) as engine/build-arm64.sh builds it
gate "build vkrec staticlib aarch64" cargo rustc -q --release -p vmmate-vkrec --target aarch64-apple-darwin --crate-type staticlib --features unix,panic-handler
gate "build vmmate-server aarch64" cargo build -q --release -p vmmate-server --bin vmmate-server --target aarch64-apple-darwin
# vmmate's NTLM helper (msv1_0's ntlm_auth, crates/vmmate-ntlm), installed next to wineserver
gate "build vmmate-ntlm-auth aarch64" cargo build -q --release -p vmmate-ntlm --bin vmmate-ntlm-auth --target aarch64-apple-darwin
# vmmate-nt (own runtime K1, patch 0059: the system-call dispatcher, docs/designs/vmmate-nt.md)
# rides in the ntmem staticlib above on both engines: its tests on x86_64 too (aarch64 runs with the
# workspace), and its served calls against the pinned Wine tables (engine/nt/pins.tsv).
if [ "$ROSETTA_GATES" = 1 ]; then
  tgate "tests vmmate-nt x86_64" cargo test --target x86_64-apple-darwin -p vmmate-nt
else
  rosetta_skip "tests vmmate-nt x86_64"
fi
sgate "nt pins" python3 -I scripts/nt-pin.py entries
# vmmate-warm runs under Rosetta (engine_warm): an x86_64 macOS build.
if [ "$ROSETTA_GATES" = 1 ]; then
  gate "build warm x86_64" cargo build -p vmmate-warm --release --target x86_64-apple-darwin
else
  rosetta_skip "build warm x86_64"
fi
# ... and natively for arm64 engines (engine_warm's GPU identity check only, no Rosetta).
gate "build warm aarch64" cargo build -p vmmate-warm --release --target aarch64-apple-darwin
gate "build release" cargo build -p vmmate --release
# vmmate-statusbar (menu-bar app, design item 3): AppKit through objc2, aarch64-apple-darwin
# only; the x86_64 and Windows gates above select crates with -p and never build it. Its state
# machine, copy and backend adapter are tested without AppKit.
gate "clippy statusbar" cargo clippy -p vmmate-statusbar --all-targets -- -D warnings
tgate "tests statusbar" cargo test -p vmmate-statusbar
gate "build statusbar release" cargo build -p vmmate-statusbar --release --target aarch64-apple-darwin
# vmmate-present (on-screen presenter, `present` tool): native arm64 AppKit, built next to
# VMMate (the controller finds it there); its mapping rules are tested with the workspace.
gate "build present release" cargo build -p vmmate-present --release
# the presenter's test hooks (VMMATE_PRESENT_ACTIONS / _SELFTEST) exist only in a test-hooks build,
# in its own target dir (never the shipped binary); lane and e2e drivers point VMMATE_PRESENT there
gate "clippy present test-hooks" cargo clippy -p vmmate-present --features test-hooks --all-targets -- -D warnings
gate "build present test-hooks" cargo build -p vmmate-present --release --features test-hooks --target-dir target/hooks
# Release scripts (T7/T10/T16/T17): syntax, the entitlements plist, every pinned dylib has a
# notices row, and the LGPL source drop builds vmmate-ntmem's staticlib from its own contents.
sgate "engine scripts syntax" bash -c 'for f in engine/build-v2.sh engine/build-arm64.sh engine/fetch-source.sh engine/patch-series.sh scripts/engine-patch-check.sh engine/install-llvm-mingw.sh engine/install-deps.sh engine/winemagic/build.sh engine/winemagic/build-glue.sh engine/winemagic/test-loader.sh engine/media/test-loader.sh engine/media/test-forwarders.sh engine/media/build-forwarders.sh engine/media/build.sh engine/media/ffmpeg/build.sh engine/media/ffmpeg/licence-gate.sh engine/media/ffmpeg/decoder-gate.sh engine/crypto/build.sh engine/media/build-ffmpeg-glue.sh scripts/sign-engine.sh scripts/engine-notices.sh scripts/engine-source-drop.sh scripts/build-engine-services.sh scripts/arm64-x18-audit.sh scripts/arm64-4k-fallback-test.sh engine/arm64/xarch-dev-sign.sh engine/arm64/loader-id.conf engine/arm64/carriers.sh scripts/package.sh engine/pe-shims/build.sh scripts/ndll-perf-gate.sh; do bash -n "$f" || exit 1; done; for f in scripts/engine-macho.py engine/arm64/gen-syscall-abi.py engine/arm64/pagezero.py engine/arm64/deps.py engine/arm64/engine-stamp.py engine/arm64/inf-time.py scripts/pkg-integrity.py scripts/rust-notices.py scripts/ntfiles.py scripts/nt-stats.py scripts/nt-trace.py scripts/nt-pin.py scripts/winetest.py scripts/winetest-board.py scripts/unitrun.py scripts/x86-coverage.py scripts/engine-probes.py engine/media/check-forwarder-imports.py; do python3 -I -c "import ast,sys; ast.parse(open(sys.argv[1]).read())" "$f" || exit 1; done'
# (plutil is macOS-only: elsewhere, scripts/linux-pregate.sh, Python's plistlib parses them)
sgate "engine entitlements" bash -c 'if command -v plutil >/dev/null; then plutil -lint "$@"; else python3 -I -c "import plistlib, sys; [print(f + \": OK\") for f in sys.argv[1:] if plistlib.load(open(f, \"rb\")) is not None]" "$@"; fi' _ engine/entitlements.plist engine/arm64/loader-entitlements.plist crates/vmmate/release-entitlements.plist
sgate "notices table" scripts/engine-notices.sh --check-table
sgate "engine stamp self-test" python3 -I engine/arm64/engine-stamp.py --self-test
sgate "wine.inf time self-test" python3 -I engine/arm64/inf-time.py --self-test
sgate "engine Mach-O load paths and deployment target" python3 -I engine/arm64/check-loads.py --selftest
sgate "engine dependency copy and search-path isolation" bash engine/arm64/test-build-deps.sh
sgate "package integrity self-test" python3 -I scripts/pkg-integrity.py --self-test
sgate "notice texts table" python3 -I scripts/pkg-integrity.py notices-check --check-table
sgate "sign-engine selftest (dry run)" scripts/sign-engine.sh --selftest
sgate "licence texts" python3 -I scripts/check-licences.py
# One crate type per shipped library (fat LTO), release lto = "fat", the M1 features on the arm64
# Windows faces (scripts/check-build-flags.py)
sgate "build flags self-test" python3 -I scripts/check-build-flags.py --self-test
sgate "arm64ec bridges self-test (exit thunks of compiler-made C runtime calls)" python3 -I scripts/arm64ec-bridges.py --selftest
sgate "private C runtime probe self-test" python3 -I scripts/private-crt-probe.py --selftest
sgate "macho_insn self-test (crypto instruction counter for the bundled GnuTLS/nettle)" python3 -I scripts/macho_insn.py --self-test
sgate "build flags (LTO crate types, arm64 Windows target features)" python3 -I scripts/check-build-flags.py
# The Wine patch series applies to a fresh crossover-sources-26.3.0 in both build scripts' orders
# (engine/patches, then patches-arm64, then patches-arm64ec for the native engine): a patch made
# against the wrong tree state fails here, not in lane A's next build. Skips without the
# cached CodeWeavers tarball (see the script's header).
# make_requests once read set_win32_error( value ) as an error name: a regenerated request_trace.h with that hunk does
# not compile (4e7e01ed); patches-arm64ec/0045 fixes the tool, this keeps the hunk from coming back
sgate "no variable as a server error name" bash -c '! grep -lE "^\+ +\{ \"[a-z][a-z_0-9]*\", +0xc0010000" engine/patches*/*.patch'
sgate "engine source pin (one tarball, one sha256)" bash -c 'engine/fetch-source.sh --self-test && engine/fetch-moltenvk.sh --self-test && bash -n engine/build-public.sh && bash -n scripts/mutation-demo.sh'
sgate "engine patch series" scripts/engine-patch-check.sh
sgate "engine patch series selftest (lane glue arm64-only)" scripts/patch-series-selftest.sh
sgate "wine protocol = vmmate-server" python3 -I scripts/check-protocol.py
# Wine conformance scoreboard (docs/designs/scoreboards.md): board schema, and the reference
# engine's newest board against its committed baseline (files only, no engine run).
rgate "winetest boards" python3 -I scripts/winetest-board.py check
# The loopback namespace is on and hides the Mac: a Windows program on the reference
# engine sees the environment's own name and interfaces, never the Mac's host name, interfaces, addresses
# or DNS servers. The probe sets the namespace itself: it proves the engine honours it (an engine whose
# namespace glue broke would make network modules look like improvements on the board). That the controller
# turns it on is the sandbox self-test's privacy probes (policy.rs) plus boards recording "netns".
rgate "namespace self-test (hostleak)" python3 -I scripts/engine-probes.py --only hostleak
# DF3's default-on in-process routes on the reference engine's defaults, every PE side: msgq takes posts between two
# threads (msgq.post > 0, no msgq.post_noarea), the hit-test cache serves WindowFromPoint (hit.hit > 0) and afdfast
# answers empty non-blocking receives (afd.fast_eagain > 0). Before this gate nothing failed when no thread got a msgq area.
rgate "msgq attach (posts, hit tests, empty receives in the process)" python3 -I scripts/engine-probes.py --only msgqattach
sgate "test summary checker" python3 -I scripts/test-summaries.py --selftest
sgate "env scrub (no secret reaches a detach.sh/with-lock.sh/queue-runner job; fail-safe)" scripts/envscrub-selftest.sh
sgate "gpu gate deadline selftest (a slow step that prints passes, a silent one is hung)" scripts/gpu-run-selftest.sh
sgate "build parts selftest (a failed, killed or missing build step fails the round)" scripts/build-parts-selftest.sh
sgate "d3d-wine-tests selftest (executor skips fail on the engine)" python3 -I scripts/d3d-wine-tests.py --selftest
sgate "d3d-native-fs-test selftest (native log and fallback guards)" python3 -I scripts/d3d-native-fs-test.py --selftest
sgate "updater e2e selftest (harness path follows CARGO_TARGET_DIR)" scripts/test-updater.sh --self-test
sgate "customer-path sim selftest (storestate path follows CARGO_TARGET_DIR)" python3 -I scripts/test-customer-path.py --selftest
rgate "diff-fuzz driver logic" python3 -I scripts/test-diff-fuzz.py
sgate "engine-probes --only names (unknown names exit 2 before the run; every caller's names known)" python3 -I scripts/test-engine-probes.py
sgate "check-times selftest" python3 -I scripts/check-times.py --selftest
sgate "affected crates selftest" python3 -I scripts/affected.py --selftest
sgate "compat-v1 selftest (panel, resume)" python3 -I scripts/compat-v1.py selftest
sgate "customer-path selftest (scoring, probes, config)" python3 -I scripts/customer-path.py selftest
sgate "agent recipe checker selftest (docs/agents/recipe-v1.md)" python3 -I scripts/recipe-check-inkscape.py --selftest
sgate "compat-v1 panel file" python3 -I scripts/compat-v1.py panel --size 25 --check
# Static so --static and precheck catch unforwarded engine switches early (VMMATE_D3D12_MTL4_TBDR, read by the executor but not forwarded, voided an A/B on 8 Dec; known misses in scripts/switch-allow.txt are the ratchet).
sgate "switch plumbing (every engine-side switch forwarded, set, allowed or a known miss)" python3 -I scripts/switch-plumbing.py gate
rgate "mac crash reports selftest" python3 -I scripts/mac-crashes.py --selftest
rgate "gpudump selftest (frame dump arm, collect without links, D3D12 vs D3D11 pass diff)" python3 -I scripts/gpudump.py selftest
rgate "d3d_evidence selftest (nyi, refusal classes, hostile logs, internal table)" python3 -I scripts/d3d_evidence.py selftest
rgate "engine-probes tzcache selftest (fixed instants)" python3 -I scripts/engine-probes.py --selftest
rgate "cpu-bench selftest" python3 -I scripts/cpu-bench.py --selftest
rgate "guestio selftest (host scripts never follow guest links or FIFOs)" python3 -I scripts/guestio.py --selftest
rgate "base-pro selftest" python3 -I scripts/base-pro.py --selftest
rgate "launchers selftest (classifier, PNG decode, results redaction)" python3 -I scripts/launchers.py selftest
rgate "hotspots selftest" python3 -I scripts/hotspots.py --selftest
rgate "wine-share selftest (module ownership, blocked-thread rules)" python3 -I scripts/wine-share.py --selftest
rgate "mem-floor selftest" python3 -I scripts/mem-floor.py --selftest
rgate "scoreboard selftest (frame files)" python3 -I scripts/scoreboard.py --selftest
rgate "unit run markers (interrupted runs)" python3 -I scripts/unitrun.py
rgate "winetest verdicts (a crashed or timed-out side is never PASS)" python3 -I scripts/winetest.py --selftest
rgate "host lock protocol (with-lock.sh, lock-lib.sh)" scripts/lock-selftest.sh
rgate "job registry (jobs.py: lock slots, deadlines, reap)" python3 -I scripts/jobs.py --selftest
rgate "jobs registry and detach.sh (no stale jobs)" scripts/jobs-selftest.sh
# Native-DLL perf rule (decided 2026-10-16: a native replacement is never slower than emulation,
# docs/designs/native-dlls.md 6.2): ndll_bench with bindings on vs off on a cached private copy of
# the reference native engine carrying this tree's i386 emulator (scripts/ndll-perf-gate.sh). The
# same copy runs the x86smc probe on this tree's x64 and i386 emulators.
gate "ndll perf (no native path slower)" scripts/ndll-perf-gate.sh
sgate "source drop LGPL glue rule" scripts/engine-source-drop.sh --self-test
sgate "whole-app source archive selftest (pins, carried paths, hostile archives)" python3 -I scripts/app-source.py --self-test
sgate "private text in the carried source (names, home paths, keys)" python3 -I scripts/app-source.py scan
sgate "pregate stamp selftest (written, honoured, refused)" python3 -I scripts/pregate-stamp.py --selftest
# The source drop's scratch (the whole LGPL tarball and its verify tree: 22 GB on the internal disk on
# 26 Nov) goes under <bulk root>/tmp (VMMATE_BULK_ROOT, else the X9; scripts/bulkroot.sh), and into TMPDIR only when
# that root is not mounted or takes no write within 20 s. The INFO line names the one used. Only when the gate runs
# The gate removes its scratch on exit and on INT, TERM or HUP; scratch dirs of this user older
# than 6 h (a SIGKILLed gate) are swept here. The gate's TMPDIR is its scratch, so the drop's STAGE tree goes there too.
ck_drop_runs() {
  [ "$PHASE" = build ] && [ "$CHECK_MODE" != precheck ] || return 1
  { [ "$BUILD_PART" = all ] || [ "$BUILD_PART" = drop ]; } || return 1
  [ "$CHECK_BUILD_ONLY" = 1 ] && [ -n "${VMM_LANE_PATCHES:-}" ] && return 1
  case "$NL$PS_PLAN$NL" in *"${NL}source drop$NL"*) return 1 ;; esac
  fast_ok "source drop" scripts/engine-source-drop.sh
}
if ck_drop_runs; then
  # shellcheck source=scripts/bulkroot.sh
  . scripts/bulkroot.sh
  ck_why=
  if ck_dr=$(br_lane_root 2>&1) && ck_why=$(br_ready "$ck_dr/tmp" 2>&1); then CK_DROP_TMP=$ck_dr/tmp
  else CK_DROP_TMP=${TMPDIR:-/tmp}; CK_DROP_TMP=${CK_DROP_TMP%/}; ck_why=${ck_why:-$ck_dr}; ck_why=" (bulk root not usable: ${ck_why%%;*})"; fi
  export CK_DROP_TMP
  echo "INFO  source drop scratch: $CK_DROP_TMP${ck_why}"
  timeout -k 5 60 find "$CK_DROP_TMP" -maxdepth 1 -type d -name 'source-drop.??????' -user "$(id -u)" -mmin +360 \
    -exec rm -rf {} + 2>/dev/null || :
fi
[ "$CHECK_BUILD_ONLY" = 1 ] && [ -n "${VMM_LANE_PATCHES:-}" ] \
  && { [ "$PHASE" != build ] || echo "SKIP  source drop (--build-only, VMM_LANE_PATCHES: engine/patches-lane is never a source drop)"; } ||
gate "source drop" bash -c 't=$(mktemp -d "${CK_DROP_TMP:-${TMPDIR:-/tmp}}/source-drop.XXXXXX") || exit 1
trap '\''rm -rf "$t"'\'' EXIT; trap '\''exit 129'\'' HUP; trap '\''exit 130'\'' INT; trap '\''exit 143'\'' TERM
export TMPDIR="$t" VMM_DROP_SAME_CHECKOUT=1
scripts/engine-source-drop.sh "$t/drop.tar.gz" && scripts/engine-source-drop.sh --verify "$t/drop.tar.gz" "$t/x" --trusted-build'
}
CHANGED= AFFECTED=ALL
if [ "$CHECK_MODE" = fast ] || [ "$CHECK_MODE" = precheck ]; then
  CHANGED=$(python3 -I scripts/affected.py --files) && AFFECTED=$(python3 -I scripts/affected.py) \
    || { echo "FAIL  affected crates (scripts/affected.py)"; echo "FAST GATES FAILED"; exit 1; }
  echo "INFO  --$CHECK_MODE against merge-base(main): $(printf '%s\n' "$CHANGED" | grep -c .) changed files; affected crates: ${AFFECTED:-none}"
fi
# a lane target on the bulk volume (see the X9 rule at the top): --fast runs no test binary of a crate that starts the
# app or the status bar (the CREW 11 Nov list), so a branch that affects one runs its check from an internal target
CK_BULK_APP="vmmate vmmate-xvol vmmate-statusbar vmmate-update vmmate-mcplaunch vmmate-present"
if [ -n "${CK_BULK:-}" ] && [ "$CHECK_MODE" = fast ]; then
  ck_hit=
  if [ "$AFFECTED" = ALL ]; then ck_hit=ALL; else
    for ck_c in $CK_BULK_APP; do case " $(echo $AFFECTED) " in *" $ck_c "*) ck_hit="$ck_hit $ck_c" ;; esac; done
  fi
  if [ -n "$ck_hit" ]; then
    echo "check.sh --fast: the branch affects$( [ "$ck_hit" = ALL ] && echo " every crate" || echo "$ck_hit"), whose tests start the app or the status bar: not run from the lane target on the bulk volume; set CARGO_TARGET_DIR to an internal path" >&2
    exit 78
  fi
fi
# bulk_skip <gate>: 0 (and a SKIP line) for a gate that drives the controller or the updater binary from the target
# dir, when that is a lane target on the bulk volume (the train's gate runs it)
bulk_skip() {
  [ -n "${CK_BULK:-}" ] || return 1
  case $1 in "tests d3d under wine"|"tests d3d i686 under wine"|"tests d3d native fullscreen"|"updater e2e"*) ;; *) return 1 ;; esac
  echo "SKIP  $1 (lane target on the bulk volume: it starts the controller or the updater from it; the train's gate runs it)"
  return 0
}
# the pregate stamp's plan (see the header): the gates it proves for this tree in this mode, one per line
if [ "$CHECK_MODE" = full ]; then
  git rev-parse --verify -q "refs/pregate/$(git rev-parse 'HEAD^{tree}' 2>/dev/null)" >/dev/null 2>&1 \
    && echo "INFO  pregate stamp: this tree has one; the merge gate never reads it and runs every gate"
elif [ "${VMMATE_PREGATE_STAMP:-1}" = 0 ]; then
  echo "INFO  pregate stamp: not read (VMMATE_PREGATE_STAMP=0)"
else
  PS_PLAN=$(python3 -I scripts/pregate-stamp.py check --mode "$CHECK_MODE") || PS_PLAN=
  [ -n "$PS_PLAN" ] && PS_TREE=$(git rev-parse --short=12 'HEAD^{tree}')
fi
# ps_report: the stamp's plan against what this run skipped (check_end)
ps_report() {
  local g n=0 m=0 miss=
  [ -n "$PS_PLAN" ] || return 0
  while IFS= read -r g; do
    [ -n "$g" ] || continue
    n=$((n + 1))
    case "$NL$PS_SKIPPED" in *"$NL$g$NL"*) m=$((m + 1)) ;; *) miss="$miss; $g" ;; esac
  done <<<"$PS_PLAN"
  echo "INFO  pregate stamp $PS_TREE: planned $n skips, skipped $m"
  [ -z "$miss" ] || echo "INFO  pregate stamp: planned but not reached in this run (no such gate, or its block did not run here; nothing skipped for it): ${miss#; }"
  return 0
}
check_end() {
  ps_report
  PHASE=total gate_time "check.sh" $(( $(date +%s) - CHECK_T0 )) "$fail" "$([ "$fail" = 0 ] && echo PASS || echo FAIL)"
  [ -s "$QUAR_FILE" ] && echo "QUARANTINED $(grep -c . "$QUAR_FILE") (quarantined tests retried alone; see the RETRY lines)"
  echo "INFO  check.sh --$CHECK_MODE wall time $(( $(date +%s) - CHECK_T0 )) s (per-gate times: ${CHECK_TIMES:-off})"
  if [ "$fail" = 0 ] && [ -s "$CK_PAUSED" ]; then  # Gates not run, nothing failed: try again later
    echo "GATES NOT RUN ($(sort -u "$CK_PAUSED" | tr '\n' ';' | sed 's/;$//')): exit 75"; exit 75
  fi
  if [ "$CHECK_BUILD_ONLY" = 1 ]; then [ "$fail" = 0 ] && echo "BUILD PHASE PASS" || echo "BUILD PHASE FAILED"
  elif [ "$CHECK_MODE" = full ]; then [ "$fail" = 0 ] && echo "ALL GATES PASS" || echo "GATES FAILED"
  else [ "$fail" = 0 ] && echo "FAST GATES PASS" || echo "FAST GATES FAILED"; fi
  exit "$fail"
}
PHASE=static; gates
PHASE=total gate_time "static phase" $(( $(date +%s) - CHECK_T0 )) - -
[ "$CHECK_MODE" = static ] && check_end
failfast "the static gates"
CHECK_TS=$(date +%s)
PHASE=build
if [ "$BUILD_PAR" = 1 ]; then
  CK_BD=$(mktemp -d "${TMPDIR:-/tmp}/vmmate-check-build.XXXXXX") || { echo "FAIL  build phase (no temp dir)"; echo "GATES FAILED"; exit 1; }
  : >"$CK_BD/seen"; : >"$CK_BD/ran"
  BUILD_PART=main; gates
  build_parts_wait
  before_run
  # "ndll perf" measures speed, so it runs alone after before_run raised the quiet marker
  BUILD_PART=solo; gates
  build_parts_check
  BUILD_PART=all
else
  [ "$CHECK_MODE" != full ] || [ "$CHECK_BUILD_ONLY" = 1 ] || before_run
  gates
fi
CHECK_TB=$(date +%s)
PHASE=total gate_time "build phase" $((CHECK_TB - CHECK_TS)) - -
{ [ "$CHECK_MODE" = precheck ] || [ "$CHECK_BUILD_ONLY" = 1 ]; } && check_end
hb_lend
PHASE=run
if [ "$CHECK_PAR" -gt 1 ] && [ -z "${HB_KEPT:-}" ]; then
  # parallel run phase (speed-infra 2026-11-03): the GPU section runs as one serial lane in the background
  # (gpu-tests held only there; its token in $CK_RD/gpu.tok for our exit trap), the other run gates go through
  # the pool (pool_gate) and print in list order; the GPU lane's lines follow at the end
  CK_RD=$(mktemp -d "${TMPDIR:-/tmp}/vmmate-check-run.XXXXXX")
  ( RUN_PART=gpu; fail=0; trap gpu_section_exit EXIT; gates; echo "$fail" >"$CK_RD/gpu.rc" ) >"$CK_RD/gpu.out" 2>&1 &
  GPU_LANE=$!
  RUN_PART=cpu; gates
  pool_wait 1
  pool_flush
  wait "$GPU_LANE"  # the lane's pid only: a GPU test gpu_run left running is not ours to wait for
  echo "INFO  GPU lane:"
  cat "$CK_RD/gpu.out"
  [ "$(cat "$CK_RD/gpu.rc" 2>/dev/null)" = 0 ] || { fail=1; [ -s "$CK_RD/gpu.rc" ] || echo "FAIL  GPU lane ended without a result"; }
  GPU_LANE=
  RUN_PART=all
else
  gates
fi
PHASE=total gate_time "run phase" $(( $(date +%s) - CHECK_TB )) - -
check_end
