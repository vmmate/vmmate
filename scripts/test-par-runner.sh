#!/bin/bash
# cargo's target runner under scripts/test-par.py (CARGO_TARGET_<HOST>_RUNNER): cargo test calls it once
# per test binary, in its usual order, with the environment and working directory it gives that binary.
# A workspace test binary (target/<profile>/deps/<name>-<hash>) is started in the background in a slot
# of $TEST_PAR_DIR and the runner returns 0 at once, so cargo goes on to the next binary while this one
# runs; at most $TEST_PAR_JOBS binaries run at a time (the runner waits for a free slot before it
# starts one). It prints a marker line where cargo's log would have had the binary's output;
# test-par.py replaces the marker with that output and fails the gate on any binary's failure.
# A binary named in $TEST_PAR_SERIAL (space-separated crate-target names, the part before the hash)
# runs alone: it waits until nothing runs, and nothing starts until it ends. One named in
# $TEST_PAR_ONE_THREAD gets --test-threads=1 (it still runs beside the other binaries).
# Anything else (a doctest binary in rustdoc's temp directory) runs in the foreground, unchanged.
# With TEST_PAR_ORDER=1 (test-par.py --order/--history) a non-serial binary is only queued (its slot gets 'queued',
# the monitor's pid in 'mpid') and the runner returns at once; test-par.py starts queued slots longest first by
# writing 'go' (at most $TEST_PAR_JOBS active). A serial binary still waits until no slot is queued or running,
# then runs alone with cargo waiting, as without the option. A queued monitor gives up (no rc: the gate fails)
# when test-par.py ($TEST_PAR_PID) or the directory is gone.
set -u
case "$1" in
  */deps/*) ;;
  *) exec "$@" ;;
esac
dir=${TEST_PAR_DIR:?test-par-runner.sh runs under scripts/test-par.py}
jobs=${TEST_PAR_JOBS:-4}
base=${1##*/}
name=${base%-*}
serial=0
case " ${TEST_PAR_SERIAL:-} " in *" $name "*) serial=1 ;; esac
# a binary named in $TEST_PAR_ONE_THREAD runs its tests one at a time (libtest --test-threads=1)
case " ${TEST_PAR_ONE_THREAD:-} " in *" $name "*) set -- "$@" --test-threads=1 ;; esac

# slots started or queued (ordered mode) that have no rc yet: one scan, so a queued slot that starts
# meanwhile is counted once either way (two scans could miss it and let a serial
# binary start beside it)
active() {
  local n=0 s
  for s in "$dir"/slot.*; do
    { [ -e "$s/start" ] || [ -e "$s/queued" ]; } && [ ! -e "$s/rc" ] && n=$((n + 1))
  done
  echo "$n"
}
# test-par.py still there (a SIGKILLed test-par.py leaves the directory behind)
alive_tp() { [ -d "$dir" ] && { [ -z "${TEST_PAR_PID:-}" ] || kill -0 "$TEST_PAR_PID" 2>/dev/null; }; }
# cargo calls the runner serially, so the counter needs no lock
n=$(($(cat "$dir/count" 2>/dev/null || echo 0) + 1))
echo "$n" >"$dir/count"
s="$dir/slot.$n"
mkdir "$s"
printf '%s\n' "$*" >"$s/cmd"
printf '%s\n' "$1" >"$s/bin"
pwd >"$s/cwd"
limit=$jobs
[ "$serial" = 1 ] && limit=1
ordered=0
[ "${TEST_PAR_ORDER:-0}" = 1 ] && [ "$serial" = 0 ] && ordered=1
if [ "$ordered" = 1 ]; then
  # the monitor waits on this fifo for test-par.py's 'go' (no polling fork per queued binary)
  mkfifo "$s/gofifo" || exit 1
  : >"$s/queued"
else
  # (the gate was stopped while cargo waited here: the directory is gone, or test-par.py is)
  while [ "$(active)" -ge "$limit" ] || [ -e "$dir/exclusive" ]; do
    alive_tp || exit 1; sleep 0.05
  done
  [ "$serial" = 1 ] && : >"$dir/exclusive"
  : >"$s/start"
fi
# The monitor subshell outlives this runner (reparented when cargo's runner call returns); it records
# the binary's pid and its exit status. The binary runs in its own process group (set -m: pgid = its
# pid, SIGINT/SIGQUIT not ignored as in a plain background job, SIGHUP back to the default), so
# test-par.py stops it and its children together. A watchdog reads the pipe whose only write end
# test-par.py holds ($TEST_PAR_WATCH_FD): at EOF (test-par.py exited, also by SIGKILL) it stops the
# binary's group; the monitor stops the watchdog once the binary has ended.
watch=${TEST_PAR_WATCH_FD:-}
# (job control for the monitor too: a plain background subshell starts with SIGINT/SIGQUIT ignored,
# and a signal ignored on entry stays ignored in everything it starts, whatever `trap` says)
set -m
(
  trap '' HUP
  if [ "$ordered" = 1 ]; then
    # (opened read-write per wait: the open never blocks, and test-par.py's write wakes the read at once;
    # the 1 s timeout only rechecks that test-par.py is still there. No fixed descriptor number: it could
    # be $TEST_PAR_WATCH_FD, and closing that fired the watchdog on every binary)
    while [ ! -e "$s/go" ]; do
      alive_tp || exit 1
      read -r -t 1 _ <>"$s/gofifo"
    done
  fi
  # (TERM ignored from 'start' until the pid file and the watchdog exist: test-par.py's stop_all re-scans
  # pid files after its kills, so a binary forked in that window is never left without both)
  trap '' TERM
  [ "$ordered" = 1 ] && : >"$s/start"
  set -m
  ( trap - HUP INT QUIT TERM; exec "$@" ) >"$s/out" 2>&1 </dev/null &
  pid=$!
  set +m
  echo "$pid" >"$s/pid"
  wd=
  if [ -n "$watch" ]; then
    # (bash's own read: no child process left blocked on the pipe when the watchdog is stopped)
    ( trap - TERM; while read -r -u "$watch" _; do :; done; kill -TERM -- "-$pid" 2>/dev/null ) &
    wd=$!
  fi
  trap - TERM
  wait "$pid"
  rc=$?
  [ -n "$wd" ] && kill "$wd" 2>/dev/null
  : >"$s/end"
  [ "$serial" = 1 ] && rm -f "$dir/exclusive"
  echo "$rc" >"$s/rc.tmp" && mv "$s/rc.tmp" "$s/rc"
) </dev/null >/dev/null 2>&1 &
echo "$!" >"$s/mpid"
set +m
# a serial binary keeps cargo waiting too (no later binary is even queued while it runs)
if [ "$serial" = 1 ]; then
  while [ ! -e "$s/rc" ]; do alive_tp || exit 1; sleep 0.05; done
fi
echo "@@test-par slot $n@@"
exit 0
