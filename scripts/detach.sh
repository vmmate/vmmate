#!/bin/bash
# Start a long job detached, time-limited and registered, in one step (no stale jobs):
#   scripts/detach.sh --owner <lane> --purpose <text> --max 3h [--out FILE [--append]] [--lock-wait SECONDS] -- cmd args...
# = nohup + timeout + scripts/jobs.py register. --max is a number with s/m/h/d (default seconds): the job is
# sent SIGTERM then, SIGKILL 5 minutes later (timeout -k 300; with-lock.sh children get their own grace).
# The job gets LK_DEADLINE = now + max, so a lock wait (scripts/lock-lib.sh, unitrun.GpuLock) ends by then;
# --lock-wait sets LK_MAX_WAIT; without it LK_MAX_WAIT=0, so a lock wait lasts until the deadline (a night pass
# must not give up after the lock's 7200 s / 5400 s default). Night pass:
#   scripts/detach.sh --owner night --purpose "compat-v1 pass" --max 8h -- python3 -I scripts/compat-v1.py ...
# --append adds to --out instead of overwriting it (a restarted daemon keeps its history).
# Prints "pid=<pid> out=<file>". Stop it early with: scripts/jobs.py reap --owner <lane>.
# The job never sees a secret variable (crates/vmmate-envscrub/denylist.txt, scripts/envscrub-lib.sh);
# --allow-env NAME (repeatable, exact names; = VMMATE_ENV_ALLOW) keeps one a job really needs. A scrub that
# fails (no denylist, a read-only variable) starts nothing: exit 78.
set -u
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
here=$(cd "$(dirname "$0")" && pwd)
owner= purpose= max= out= lockwait= allowenv= append=
while [ $# -gt 0 ]; do
  case $1 in
    --owner) [ $# -ge 2 ] || { echo "detach: --owner needs a value" >&2; exit 2; }; owner=$2; shift 2 ;;
    --purpose) [ $# -ge 2 ] || { echo "detach: --purpose needs a value" >&2; exit 2; }; purpose=$2; shift 2 ;;
    --max) [ $# -ge 2 ] || { echo "detach: --max needs a value" >&2; exit 2; }; max=$2; shift 2 ;;
    --out) [ $# -ge 2 ] || { echo "detach: --out needs a value" >&2; exit 2; }; out=$2; shift 2 ;;
    --append) append=1; shift ;;
    --lock-wait) [ $# -ge 2 ] || { echo "detach: --lock-wait needs a value" >&2; exit 2; }; lockwait=$2; shift 2 ;;
    --allow-env) [ $# -ge 2 ] || { echo "detach: --allow-env needs a value" >&2; exit 2; }; allowenv="$allowenv,$2"; shift 2 ;;
    --) shift; break ;;
    *) echo "detach: unknown option $1" >&2; exit 2 ;;
  esac
done
owner=$(printf '%s' "$owner" | tr -c 'A-Za-z0-9._-' '_')
if [ -z "$owner" ] || [ -z "$purpose" ] || [ -z "$max" ] || [ $# -eq 0 ]; then
  echo "usage: $0 --owner LANE --purpose TEXT --max 3h [--out FILE [--append]] [--lock-wait S] -- cmd args..." >&2; exit 2
fi
case $max in
  *[!0-9smhd]*|'') echo "detach: bad --max '$max' (e.g. 90m, 3h)" >&2; exit 2 ;;
esac
secs=$max
case $max in
  *s) secs=${max%s} ;; *m) secs=$(( ${max%m} * 60 )) ;; *h) secs=$(( ${max%h} * 3600 )) ;; *d) secs=$(( ${max%d} * 86400 )) ;;
esac
case $secs in ''|*[!0-9]*|0) echo "detach: bad --max '$max'" >&2; exit 2 ;; esac
if [ -n "$allowenv" ]; then export VMMATE_ENV_ALLOW="${VMMATE_ENV_ALLOW:-}$allowenv"; fi
# shellcheck source=scripts/envscrub-lib.sh
. "$here/envscrub-lib.sh" && es_scrub || { echo "detach: environment scrub failed: job not started" >&2; exit 78; }
tmo=$(command -v timeout || command -v gtimeout) || { echo "detach: no timeout command (brew install coreutils)" >&2; exit 2; }
[ -n "$out" ] || { mkdir -p "$HOME/.vmmate/jobs/logs"; out="$HOME/.vmmate/jobs/logs/$owner-$(date +%Y%m%d-%H%M%S)-$$.log"; }
export LK_DEADLINE=$(( $(date +%s) + secs ))
# a time-limited job waits for a lock until its own deadline, not the lock's 2 h default (night passes)
if [ -n "$lockwait" ]; then export LK_MAX_WAIT=$lockwait; else export LK_MAX_WAIT=0; fi
# under vmmate's crash handler: a crash of the job goes to our logs, never to a macOS dialog (TP1)
if [ -n "$append" ]; then
  nohup "$tmo" -k 300 "$secs" "$here/nocrash.sh" "$@" >>"$out" 2>&1 </dev/null &
else
  nohup "$tmo" -k 300 "$secs" "$here/nocrash.sh" "$@" >"$out" 2>&1 </dev/null &
fi
pid=$!
if ! python3 -I "$here/jobs.py" register --owner "$owner" --purpose "$purpose" --pid "$pid" --deadline "+${secs}s" --cmd "$*" >/dev/null; then
  echo "detach: could not register pid $pid (it is running, unregistered)" >&2
fi
echo "pid=$pid out=$out"
