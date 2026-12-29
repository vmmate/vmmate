#!/bin/bash
# Run a command under a host-wide VMMate lock: scripts/with-lock.sh <name> <command...>
#
# The lock is ~/.vmmate/locks/<name> (protocol: scripts/lock-lib.sh; check.sh's gpu_gate and
# unitrun.GpuLock in winetest.py / winetest-board.py follow it too). It is released whatever way the
# command ends (only while it is still ours); a lock whose holder is dead is taken over, so a session
# restart or a killed job can't leave a lock that blocks every lane (2026-10-17: a dead d3d lane left
# gpu-tests held). Re-entrant: the command gets the lock's token as VMMATE_LOCK_<NAME>, and a nested
# taker under it runs inside the held lock (2026-10-17: winetest.py under with-lock.sh gpu-tests
# waited forever on its wrapper's lock). Waiters are served first come, first served (a ticket queue,
# lock-lib.sh), so a taker that re-takes the lock in short holds cannot starve one already waiting.
# LK_PRIORITY=1 (the merge gate: scripts/check.sh exports it) queues ahead of every normal waiter,
# FIFO among priority waiters; the current holder is never pre-empted.
# HOME decides the lock directory ($HOME/.vmmate/locks) for every taker and reader (the shell, Python
# and Rust sides alike): tests point HOME at a throwaway directory.
#   heavy-build: engine builds, release cargo of large crates, full check.sh
#                (also cap CARGO_BUILD_JOBS=4 and make -j4)
#   gpu-tests:   anything that opens Metal or IOSurface clients
#   light-build: single-crate cargo test/clippy/check (3 slots; CARGO_BUILD_JOBS is capped at 2, or
#                LK_LIGHT_JOBS), so light lanes never queue behind check.sh or an engine build; a lane's
#                (VMMATE_LANE) -p crate run without a target dir builds in <bulk>/targets/<lane> (below)
#   lane-check:  one per running check.sh that is not the train's gate (2 slots; with-lock.sh takes it
#                itself before <lock> when the command is check.sh)
#   apps:        compat-v1 units of apps that never render through the GPU (2 slots; compat-v1 takes it
#                itself through unitrun.SlotLock)
# Admission (lock-lib.sh lk_admit; infra1 2026-11-02): before an outermost take of heavy-build,
# light-build or apps the run waits, within the same LK_MAX_WAIT / LK_DEADLINE, while memory is short
# (memory_pressure free < 25 %), swap grew > 512 MB in the last minute or the 1-minute load is > 12;
# the wait is logged as an "admit" line in waits.tsv (wait column = admission seconds, command column
# starts with the reason). LK_ADMIT=0 turns it off; LK_PRIORITY=1 (check.sh) skips it.
# Quiet window (~/.vmmate/locks/quiet, queue-runner's fps/gate windows): every outermost take, gpu-tests
# included, waits while it is on, with LK_ADMIT=0 and LK_PRIORITY=1 too; only LK_TRAIN=1 passes (set for a full
# check.sh that is the merge train's gate: LK_TRAIN=1 given, or LK_PRIORITY=1 from an integ / integ-* owner in
# ~/.vmmate/jobs; lock-lib.sh lk_train), and the window's job.
# Slots: heavy-build has 2 (two lane builds at once, each CARGO_BUILD_JOBS=4); LK_SLOTS=2 takes both
# (default for check.sh and engine builds, see below); gpu-tests has 1. LK_NSLOTS_<NAME> overrides N.
# Burst (infra3): a 1-slot, non-priority heavy-build taker that finds both slots busy may take a 3rd/4th
# slot (heavy-build.s2/.s3, LK_HEAVY_MAX_SLOTS=4; 2 = none) while the host has headroom (1-min load < 8,
# memory free >= 30 %, swap not growing, last burst take >= 60 s ago); never an engine build beside
# another one (lock-lib.sh "burst"). Its waits.tsv slots column then reads "2" or "3".
# LK_MAX_WAIT (seconds; default 7200 for gpu-tests, 5400 for heavy-build; 0 = wait forever, explicit
# only) and LK_DEADLINE (absolute unix time) bound the WAIT for the lock: a waiter past either removes
# its ticket and exits 75 without running the command (no stale jobs).
# LK_SLEEP (default 5) is the wait between tries. LK_TIMEOUT (seconds, default 0 = none) bounds the
# command; LK_GRACE (default 420) is how long a stopped command gets to end (see stop() below). Both
# apply only to the outermost with-lock.sh of a lock: a nested one re-enters by exec (unbounded by
# its own LK_TIMEOUT; the outer one's bound covers it). gpu-tests is refused (exit 75) while
# ~/.vmmate/locks/gpu-blocked exists.
# Wait log (2026-10-31): every outermost take appends one line to ~/.vmmate/locks/waits.tsv
# when it gets the lock ("acq"), when it gives up ("giveup", exit 75) and when it releases ("rel").
# Columns (tab-separated, no header): unix time, local time, event, lock, slots held ("0", "0+1"),
# lane (VMMATE_LANE, else the owner of the nearest ancestor registered in ~/.vmmate/jobs, else "-"),
# pid, wait seconds, hold seconds ("-" until rel), command head (120 chars). One printf per line (a
# single O_APPEND write, so concurrent takers never interleave). LK_NO_WAITLOG=1 turns it off; a
# failing write never changes what with-lock.sh does. Read it with scripts/lock-waits.py summary.
# Secrets: the command never sees a variable crates/vmmate-envscrub/denylist.txt names (exact
# names keep through VMMATE_ENV_ALLOW=NAME[,NAME]); a scrub that fails runs nothing and takes no lock: exit 78.
set -u
[ $# -ge 2 ] || { echo "usage: $0 <lock-name> <command...>" >&2; exit 2; }
name=$1; shift
case $name in */*|.*|'') echo "with-lock: bad lock name '$name'" >&2; exit 2;; esac
# shellcheck source=scripts/lock-lib.sh
. "$(dirname "$0")/lock-lib.sh"
# shellcheck source=scripts/envscrub-lib.sh
. "$(dirname "$0")/envscrub-lib.sh" && es_scrub || { echo "with-lock: environment scrub failed: command not run" >&2; exit 78; }
lock="$HOME/.vmmate/locks/$name"
var=$(lk_var "$name")

# A host marked gpu-blocked (a GPU process may be stuck in the kernel, or one was left running after
# its stop: see stop() below) runs no GPU work until a person clears it (LK_IGNORE_GPU_BLOCKED=1
# overrides, e.g. for a liveness probe).
if [ "$name" = gpu-tests ] && [ -f "$HOME/.vmmate/locks/gpu-blocked" ] && [ "${LK_IGNORE_GPU_BLOCKED:-0}" != 1 ]; then
  echo "with-lock: GPU work is blocked on this host: $(cat "$HOME/.vmmate/locks/gpu-blocked")" >&2
  exit 75
fi
# QR4: a queue line's check: (queue-runner.py, QR_CHECK=1) is a fast guard that takes no lock: every take is refused.
if [ "${QR_CHECK:-0}" = 1 ]; then
  echo "with-lock: no lock takes inside a queue-runner check: ($name)" >&2
  exit 75
fi
# A stop while waiting leaves the queue at once (lk_acquire sleeps in a background sleep + wait, so
# the trap runs without waiting out the sleep): the ticket is removed, and a lock this process
# created just before the signal (before the EXIT trap below is set) is released: only one holding
# our pid and our token (a re-entered lock is our ancestor's, with its pid, and stays).
# A stop inside lk_enqueue (FLK2: a timeout's SIGTERM at load 20) can leave our .tmp.<pid> or a ticket not yet in
# LK_TICKET: every queue entry of our pid goes too.
unqueue() { lk_unticket; rm -f "$(lk_qdir "$lock")"/*."$$" "$(lk_qdir "$lock")/.tmp.$$"; lk_release_own "$lock"; exit "$1"; }
trap 'unqueue 130' INT
trap 'unqueue 143' TERM
trap 'unqueue 129' HUP
# Slots (lock-lib.sh): heavy-build has 2, each for one CARGO_BUILD_JOBS=4 / make -j4 build. A full
# check.sh or a Wine engine build takes every slot unless LK_SLOTS says otherwise, so the big jobs
# never run beside another build (memory: two 4-job builds plus the apps already reach swap).
# A lane's `check.sh --fast|--static|--precheck` (speed-infra 2026-11-03) is not the merge gate: one slot,
# admission and the quiet window apply, no priority (check.sh exports LK_PRIORITY only for a full run).
wl_gate=
for a in "$@"; do case ${a##*/} in check.sh) wl_gate=full ;; esac; done
if [ -n "$wl_gate" ]; then
  for a in "$@"; do case $a in --fast|--static|--precheck|--build-only) wl_gate=lane ;; esac; done
fi
# A check.sh that is not the merge train's gate first takes a lane-check slot (2 on the host, never
# under the quiet marker), then this lock, by running as `with-lock.sh lane-check with-lock.sh <name> ...`: the
# order is always lane-check before heavy-build, so no taker holds heavy-build while it waits for lane-check.
# VMMATE_CHECK_SLOT=0 turns it off.
# A full check.sh that is the merge train's gate (lk_train: LK_TRAIN=1, or an integ-* owner's
# LK_PRIORITY=1, i.e. main's train command) gets LK_TRAIN=1: it alone skips lane-check and passes the quiet window
if [ "$wl_gate" = full ] && lk_train; then export LK_TRAIN=1
elif [ "$wl_gate" = full ] && [ "${LK_PRIORITY:-0}" = 1 ]; then  # The train command from the wrong owner
  echo "with-lock: LK_PRIORITY=1 full check.sh outside an integ-* owner: not run. The merge train starts it under detach.sh --owner integ-trainNN (or with LK_TRAIN=1); a lane check runs without LK_PRIORITY" >&2
  exit 64
fi
if [ -n "$wl_gate" ] && [ "$name" != lane-check ] && [ "${VMMATE_CHECK_SLOT:-1}" != 0 ] && [ "${LK_TRAIN:-0}" != 1 ] \
  && ! lk_reentrant "$HOME/.vmmate/locks/lane-check" lane-check; then
  trap - INT TERM HUP
  exec "$0" lane-check "$0" "$name" "$@"
fi
if [ -z "${LK_SLOTS:-}" ] && [ "$name" = heavy-build ]; then
  # (any word of the command: `bash engine/build-arm64.sh`, `env X=1 scripts/check.sh` count too)
  for a in "$@"; do
    case ${a##*/} in check.sh) [ "$wl_gate" = full ] && { LK_SLOTS=9; break; } ;;
      build-arm64.sh|build-v2.sh) LK_SLOTS=9; break ;; esac  # = all (clamped to N)
  done
fi
# an engine build (memory-heavy) never takes a burst slot while another engine build holds a slot
# (lock-lib.sh "burst"); only for this take, not exported to the command
wl_kind=build
if [ "$name" = heavy-build ]; then
  for a in "$@"; do case ${a##*/} in build-arm64.sh|build-v2.sh) wl_kind=engine; break ;; esac; done
fi
# Lane targets on the bulk volume (CREW 11 Nov "Targets on the X9"): a light-build cargo run of a lane
# (VMMATE_LANE set) with no target dir of its own gets CARGO_TARGET_DIR=<lane bulk root>/targets/<lane>
# (scripts/bulkroot.sh: VMMATE_BULK_ROOT, else the X9). Only when every crate is named with -p/--package and none
# is one CREW keeps internal (VMMate, vmmate-xvol, vmmate-statusbar, vmmate-update, vmmate-mcplaunch,
# vmmate-present); never for --workspace/--all/--manifest-path/--target-dir, check.sh, the train (LK_TRAIN=1, an
# integ* lane) or a re-entry (the outer take decided). The volume must take a write within 20 s, else exit 75 before
# any lock: never a silent internal target. VMMATE_LANE_TARGET=internal keeps cargo's default.
# (a spec is a name, name@version or a glob: the version goes, a glob or an odd name stays internal)
wl_crate_bulk() {
  local c=${1%%@*}
  case $c in *[!A-Za-z0-9_-]*|'') return 1 ;; esac
  case $c in vmmate|vmmate-xvol|vmmate-statusbar|vmmate-update|vmmate-mcplaunch|vmmate-present|vmmate_xvol|vmmate_statusbar|vmmate_update|vmmate_mcplaunch|vmmate_present) return 1 ;; esac
}
wl_bulk_cmd() {
  local a nxt= cargo= pk=
  for a in "$@"; do
    if [ "$nxt" = p ]; then wl_crate_bulk "$a" || return 1; pk=1; nxt=; continue; fi
    case ${a##*/} in check.sh|.check-buildphase.sh) return 1 ;; cargo) cargo=1; continue ;; esac
    [ -n "$cargo" ] || continue
    case $a in
      --) break ;;
      --workspace|--all|--manifest-path|--manifest-path=*|--target-dir|--target-dir=*) return 1 ;;
      -p|--package) nxt=p ;;
      --package=*) wl_crate_bulk "${a#--package=}" || return 1; pk=1 ;;
      -p?*) wl_crate_bulk "${a#-p}" || return 1; pk=1 ;;
    esac
  done
  [ -n "$pk" ] && [ -z "$nxt" ]
}
if [ "$name" = light-build ] && [ -n "${VMMATE_LANE:-}" ] && [ -z "${CARGO_TARGET_DIR:-}${CARGO_BUILD_TARGET_DIR:-}" ] \
  && [ "${VMMATE_LANE_TARGET:-bulk}" != internal ] && [ "${LK_TRAIN:-0}" != 1 ] \
  && case $VMMATE_LANE in integ*) false ;; *) true ;; esac \
  && ! lk_reentrant "$lock" "$name" && wl_bulk_cmd "$@"; then
  # shellcheck source=scripts/bulkroot.sh
  . "$(dirname "$0")/bulkroot.sh"
  wl_lk=${VMMATE_LANE#lane/}; wl_lk=${wl_lk//[!A-Za-z0-9._-]/-}
  case $wl_lk in .*) wl_lk=-${wl_lk#.} ;; esac
  if [ -z "$wl_lk" ]; then  # VMMATE_LANE=lane/ would name the shared <root>/targets itself
    echo "with-lock: light-build: VMMATE_LANE '$VMMATE_LANE' names no lane: cargo's default target dir kept" >&2
  else
    wl_br=$(br_lane_root) && br_ready "$wl_br/targets/$wl_lk" \
      || { echo "with-lock: light-build: the lane target $wl_br/targets/$wl_lk is not usable now: command not run (exit 75)" >&2; exit 75; }
    export CARGO_TARGET_DIR="$wl_br/targets/$wl_lk"
    echo "with-lock: light-build: CARGO_TARGET_DIR=$CARGO_TARGET_DIR (lane $VMMATE_LANE; VMMATE_LANE_TARGET=internal keeps cargo's default)" >&2
  fi
fi
# the wait log (see the header): the lane of this run, the slots our token holds, one line per event
wl_lane() { lk_lane; }
wl_slots() {
  local sd s out=
  for sd in "$lock" "$lock".s[1-9]; do
    [ -d "$sd" ] && [ "$(cat "$sd/token" 2>/dev/null)" = "${LK_TOKEN:-}" ] || continue
    if [ "$sd" = "$lock" ]; then s=0; else s=${sd##*.s}; fi
    out=${out:+$out+}$s
  done
  printf '%s' "${out:--}"
}
wl_log() {  # <event> <slots> <wait s> <hold s> <command...>
  [ "${LK_NO_WAITLOG:-0}" = 1 ] && return 0
  local ev=$1 sl=$2 w=$3 h=$4 c now
  shift 4
  c="$*"; c=${c//[$'\t\n']/ }; c=${c:0:120}
  now=$(date +%s)
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$now" "$(date -r "$now" '+%Y-%m-%dT%H:%M:%S')" "$ev" "$name" \
    "$sl" "$wl_lane" "$$" "$w" "$h" "$c" 2>/dev/null >>"$HOME/.vmmate/locks/waits.tsv"
  return 0
}
wl_lane=-
wl_t0=$(date +%s)
wl_lane_now() {
  if [ "${LK_NO_WAITLOG:-0}" != 1 ] && [ "$wl_lane" = - ]; then wl_lane=$(wl_lane 2>/dev/null); wl_lane=${wl_lane//[$'\t\n ']/_}; fi
}
# admission first (outermost takes only: a re-entry runs inside a lock already held), counted against
# the same wait bound: lk_acquire gets the remaining time as its deadline
until_t=
# a full check.sh skips the load/memory admission (check.sh exports LK_PRIORITY only inside, after this take);
# the quiet window holds it like any taker unless it is the merge train's gate (LK_TRAIN=1, set above; QR3,
# 11-11: a lane's check.sh started a minute into a quiet window)
[ "$wl_gate" = full ] && LK_ADMIT=0
# bench-qos (880 Q1/Q4/L1/L2): LK_QOS=background|utility|maintenance runs this heavy-build, light-build or lane-check
# taker under taskpolicy -c <LK_QOS> (inherited by every child, for the command's whole life). It is the only clamp with-lock
# applies: benches isolate themselves through scripts/benchclamp.sh's reversible clamp. A clamped taker runs off the P-cores, so
# host admission lets it in up to load 24 (LK_ADMIT_LOAD_QOS) instead of LK_ADMIT_LOAD (12), and the merge train's gate does
# not hold it (memory and swap checks unchanged): a gate's test phase alone holds the load above 12, and unclamped takers gave
# up after 90 min (18 Nov waits.tsv). The clamp is picked once, here, and the same one starts the command, so nothing that
# passed the gate hold runs unclamped. _lk_clamp is a plain shell variable (lock-lib.sh unsets any inherited copy); the merge
# gate (LK_TRAIN=1 or LK_PRIORITY=1) is never clamped.
wl_clamp=
case $name in heavy-build|light-build|lane-check)
  if [ -n "${LK_QOS:-}" ] && [ "${LK_TRAIN:-0}" != 1 ] && [ "${LK_PRIORITY:-0}" != 1 ] && command -v taskpolicy >/dev/null; then
    case $LK_QOS in background|utility|maintenance) wl_clamp=$LK_QOS ;; *) echo "with-lock: LK_QOS=$LK_QOS ignored (background|utility|maintenance)" >&2 ;; esac
  fi ;;
esac
_lk_clamp=$wl_clamp
# QR-SEEK (11-25): a queue-runner job that parks (QR_PARK=1 and QR_PARK_DIR=<its job dir>: a park: lock
# line) parks at an outermost take as unitrun.qr_park does. <dir>/parkable.<pid> (this shell's start time) tells the
# runner the job can park; while the quiet marker is on the take waits before its wait clock starts, shown as
# <dir>/parked.<pid> (park time, then the start time; no lock of this take is held then). Both files go when this
# shell exits, is stopped or execs. The wait bound (LK_DEADLINE) grows by the job's parked time as unitrun's
# lk_deadline does (QR_EXTEND_FILE "<total s> <start of the current park or 0>", capped at QR_EXTEND_MAX).
# LK_QR_PARK=0 turns it off: the take then waits in lk_admit as before.
# A take that is already waiting when the marker goes up parks the same way (a take waiting in
# lk_admit never showed parked.<pid>, so every drain failed): lk_admit and lk_acquire call _lk_park (wl_park_wait) at
# each look while the marker is on, out of the lock queue and granted no slot; the time parked (_lk_parked) moves
# their wait bounds back.
wl_park=
wl_unpark() { [ -z "$wl_park" ] || rm -f "$wl_park/parkable.$$" "$wl_park/parked.$$" "$wl_park/parked.$$.tmp"; }
wl_park_wait() {
  local t0
  t0=$(date +%s)
  printf '%s\n%s\n' "$t0" "$wl_st" >"$wl_park/parked.$$.tmp" 2>/dev/null && mv -f "$wl_park/parked.$$.tmp" "$wl_park/parked.$$"
  echo "with-lock: $name: parked for the queue runner's $(lk_quiet)" >&2
  while [ -n "$(lk_quiet)" ]; do sleep "${LK_ADMIT_STEP:-10}" & wait $! 2>/dev/null; done
  rm -f "$wl_park/parked.$$"
  _lk_parked=$(( _lk_parked + $(date +%s) - t0 ))
}
if [ "${QR_PARK:-0}" = 1 ] && [ "${LK_QR_PARK:-1}" != 0 ] && [ -d "${QR_PARK_DIR:-}" ] && ! lk_reentrant "$lock" "$name"; then
  wl_park=$QR_PARK_DIR
  trap 'wl_unpark' EXIT
  wl_st=$(lk_start $$)
  printf '%s\n' "$wl_st" >"$wl_park/parkable.$$" 2>/dev/null
  [ -n "$(lk_quiet)" ] && wl_park_wait
  _lk_park=wl_park_wait
fi
wl_dl=${LK_DEADLINE:-}
if [ -n "$wl_dl" ] && [ -z "${wl_dl//[0-9]/}" ] && [ -n "${QR_EXTEND_FILE:-}" ] && [ -n "${QR_EXTEND_MAX:-}" ] \
  && [ -z "${QR_EXTEND_MAX//[0-9]/}" ] && { read -r wl_xt wl_xs _ <"$QR_EXTEND_FILE"; } 2>/dev/null \
  && [ -n "$wl_xt" ] && [ -z "${wl_xt//[0-9]/}" ] && [ -n "${wl_xs:-}" ] && [ -z "${wl_xs//[0-9]/}" ]; then
  [ "$wl_xs" -gt 0 ] && wl_xt=$((wl_xt + $(date +%s) - wl_xs))
  [ "$wl_xt" -gt "$QR_EXTEND_MAX" ] && wl_xt=$QR_EXTEND_MAX
  [ "$wl_xt" -gt 0 ] && wl_dl=$((wl_dl + wl_xt))
fi
if ! lk_reentrant "$lock" "$name"; then
  until_t=$(LK_DEADLINE=$wl_dl lk_until "$name")
  lk_admit "$name" "$until_t"; adm=$?
  # a give-up's wait counts from wl_t0, as lk_acquire's does: until_t was read before lk_admit's own clock, so
  # LK_ADMIT_S can show 0 s for a full LK_MAX_WAIT=1 (FLK2: 1-4 % of selftest 38 runs)
  [ "$adm" = 75 ] && LK_ADMIT_S=$(( $(date +%s) - wl_t0 ))
  if [ "$LK_ADMIT_S" -gt 0 ] || [ "$adm" != 0 ]; then
    wl_lane_now
    wl_log admit - "$LK_ADMIT_S" - "${LK_ADMIT_WHY:-admitted}: $*"
  fi
  if [ "$adm" = 75 ]; then
    wl_log giveup - "$LK_ADMIT_S" - "$@"
    echo "with-lock: $name: host stayed short of memory or busy ($LK_ADMIT_WHY) until LK_MAX_WAIT/LK_DEADLINE: command not run" >&2
    exit 75
  fi
fi
wl_need=${LK_SLOTS:-1}
[ "$name" = lane-check ] && wl_need=1  # one check, one slot (LK_SLOTS is meant for the heavy-build take after it)
if [ -n "$until_t" ]; then
  LK_DEADLINE=$until_t LK_SLOTS=$wl_need LK_KIND=$wl_kind lk_acquire "$lock" "$name" "${LK_SLEEP:-5}"
else
  LK_SLOTS=$wl_need LK_KIND=$wl_kind lk_acquire "$lock" "$name" "${LK_SLEEP:-5}"
fi
case $? in
  10) trap - INT TERM HUP; wl_unpark; exec "$@" ;;  # already ours (a with-lock.sh above us holds it)
  0) wl_t1=$(date +%s); wl_sl=$(wl_slots)  # read while the slots are ours
     # the lane lookup (an ancestor walk) only for a logged outermost take: not on re-entry or LK_NO_WAITLOG
     wl_lane_now
     wl_log acq "$wl_sl" $((wl_t1 - wl_t0)) - "$@"
     trap 'wl_t2=$(date +%s); lk_release "$lock"; wl_log rel "$wl_sl" $((wl_t1 - wl_t0)) $((wl_t2 - wl_t1)) "$@"; wl_unpark' EXIT ;;
  75) wl_lane_now
      wl_log giveup - $(($(date +%s) - wl_t0)) - "$@"
      echo "with-lock: $name: waited too long (LK_MAX_WAIT/LK_DEADLINE): command not run" >&2; exit 75 ;;
  *) echo "with-lock: could not write $lock" >&2; exit 1 ;;
esac
export "$var=$LK_TOKEN"
# how many slots this run holds (a 2-slot heavy-build holder may build with -j8)
export "${var}_SLOTS=$LK_HELD"
# light-build: at most LK_LIGHT_JOBS (2) cargo jobs per slot (3 slots x 2 beside heavy-build's 2 x 4)
if [ "$name" = light-build ]; then
  lj=${LK_LIGHT_JOBS:-2}
  case $lj in ''|*[!0-9]*|0) lj=2 ;; esac
  case ${CARGO_BUILD_JOBS:-} in ''|*[!0-9]*) export CARGO_BUILD_JOBS=$lj ;; *) [ "$CARGO_BUILD_JOBS" -le "$lj" ] || export CARGO_BUILD_JOBS=$lj ;; esac
fi
child=
# A stop (signal or LK_TIMEOUT) is forwarded to the command, which gets LK_GRACE seconds to end.
# One still running after that is NOT killed under gpu-tests (killing a process whose GPU work cannot
# complete wedges IOKit's client teardown): the host is marked gpu-blocked with
# the reason (no GPU work starts until a person clears it) and the lock is released, so a runner that
# ignores its stop can no longer hold gpu-tests forever (2026-10-17: 11 hours). Under any other lock
# the command (our own child) is SIGKILLed after the grace. Exit 130/143/129 on a signal, 124 on
# LK_TIMEOUT, else the command's status.
# 420 s: above winetest.py's worst-case stop of a GPU unit (gpu-health 180 s + wineserver -k 60 s +
# the wait 60 s + the controller close)
grace=${LK_GRACE:-420}
case $grace in ''|*[!0-9]*) grace=420 ;; esac
tmo=${LK_TIMEOUT:-0}
case $tmo in ''|*[!0-9]*) tmo=0 ;; esac
stop() {
  local sig=$1 code=$2 end
  shift 2
  trap '' INT TERM HUP  # one stop at a time; further signals do not restart the grace
  [ -n "$child" ] || exit "$code"
  kill -"$sig" "$child" 2>/dev/null
  end=$((SECONDS + grace))
  while kill -0 "$child" 2>/dev/null && [ "$SECONDS" -lt "$end" ]; do sleep 0.5; done
  if kill -0 "$child" 2>/dev/null; then
    if [ "$name" = gpu-tests ]; then
      echo "$(date '+%Y-%m-%d %H:%M') with-lock.sh gpu-tests: command pid $child ($*) still running ${grace} s after SIG$sig; not killed, lock released; inspect it, then remove this file" \
        >"$HOME/.vmmate/locks/gpu-blocked"
      echo "with-lock: pid $child did not end ${grace} s after SIG$sig: left running, GPU work blocked (~/.vmmate/locks/gpu-blocked)" >&2
    else
      echo "with-lock: pid $child did not end ${grace} s after SIG$sig: killed" >&2
      kill -KILL "$child" 2>/dev/null
    fi
  else
    wait "$child" 2>/dev/null
  fi
  exit "$code"
}
# SIGINT is forwarded as SIGTERM: a background command of a non-interactive shell starts with
# SIGINT ignored (and Python keeps an inherited SIG_IGN), so an INT would never reach it
trap 'stop TERM 130 "$@"' INT
trap 'stop TERM 143 "$@"' TERM
trap 'stop HUP 129 "$@"' HUP

# 0<&0: the command keeps the caller's stdin (an asynchronous command of a non-interactive shell gets /dev/null
# unless its stdin is redirected; a python reading its script from a heredoc ran nothing, rc 0)
if [ -n "$wl_clamp" ]; then
  echo "with-lock: $name command runs under taskpolicy -c $wl_clamp (LK_QOS)" >&2
  taskpolicy -c "$wl_clamp" "$@" 0<&0 &
else
  "$@" 0<&0 &
fi
child=$!
if [ "$tmo" -gt 0 ]; then
  # bash runs traps between commands: the wait loop sleeps in short steps so a signal is handled
  # within half a second
  end=$((SECONDS + tmo))
  while kill -0 "$child" 2>/dev/null; do
    if [ "$SECONDS" -ge "$end" ]; then
      echo "with-lock: command still running after LK_TIMEOUT=${tmo} s: stopping it" >&2
      stop TERM 124 "$@"
    fi
    sleep 0.5
  done
fi
wait "$child"
