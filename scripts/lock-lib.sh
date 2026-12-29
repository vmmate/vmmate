# Host-wide VMMate locks, shared by scripts/with-lock.sh and scripts/check.sh's gpu_gate (sourced).
# scripts/unitrun.py (GpuLock) implements the same protocol in Python; keep the two in step.
#
# A lock is a directory ~/.vmmate/locks/<name> holding `pid` and `start` (the holder and its start
# time, ps lstart) and `token` (random). The holder exports the token as VMMATE_LOCK_<NAME> to what it
# runs. Rules:
#   - created atomically: the taker fills <lock>.new.<pid> and renames it onto <lock> (a rename onto an
#     existing, non-empty lock fails), so a live lock always has its pid and token;
#   - re-entered (not waited for, not released) by a process whose environment carries the lock's
#     current token AND whose ancestor is the holder (a nested with-lock.sh, gpu_gate or GpuLock);
#   - released only by its owner, and only while the token in it is still the owner's;
#   - taken over when its holder is dead (gone, or its pid now belongs to a process started at another
#     time), or when it has no pid for LK_NOPID_S seconds (a leftover of an older version of this
#     protocol). A takeover runs under the mutex <lock>.takeover (created the same way, holding its
#     taker's pid; stale when that pid is dead, or, without a pid, after LK_MUTEX_S seconds): under it
#     the lock is read again and removed only if it is still the same dead or pid-less lock;
#   - a holder counts as dead only when it is gone (ESRCH) or its start time changed; EPERM or a ps
#     failure counts as alive. The start time is `ps -o lstart=` under LC_ALL=C TZ=UTC0: its text
#     otherwise follows the caller's locale and time zone, and a waiter with another environment would
#     take a live holder for dead;
#   - a mutex is released only while it is still its taker's: renamed aside (<mutex>.dead.<pid>), its
#     pid checked, then removed; one that turns out to be another taker's is renamed back (if that
#     fails it stays at the aside name until the dead-pid cleanup takes it). A stale mutex is renamed
#     aside the same way after its pid is read again;
#   - leftovers of dead pids are removed: <lock>.new.<pid>, <lock>.takeover.new.<pid> and
#     <lock>.takeover.dead.<pid>.
#   - waiting is first come, first served (2026-10-25: a job re-taking gpu-tests in short holds
#     starved a queued waiter for 55+ minutes). A taker that finds the lock held, or other takers
#     queued, puts a ticket into the queue <locks>/.<name>.queue/ (a hidden name: vmmate-brand's
#     migration counts every visible entry of locks/ as work in progress) and creates the lock only
#     while no live ticket is ahead of its own. A ticket is a file named <unix s, 10 digits>.<ns, 9
#     digits>.<pid> (sorted by name = arrival order) holding the waiter's pid and start time, written
#     at a hidden .tmp.<pid> name and renamed in. A ticket ahead counts as gone (and is removed) when
#     its pid is dead by the same rule as a holder (gone, or started at another time), when it has no
#     pid for LK_NOPID_S seconds, or when its waiter has not touched it for LK_TICKET_S seconds (each
#     waiter touches its own ticket on every try, so a live process that stopped waiting cannot block
#     the queue for long). A waiter whose ticket was removed queues again at the back. A re-entering
#     taker (token and ancestor) never queues. The ticket is removed when the lock is taken, on a stop
#     of with-lock.sh or GpuLock, or by the next waiter once its pid is dead. Takeover of a dead lock
#     is done by any waiter (it only removes the dead lock); only the head creates;
#   - priority (2026-10-27: the merge gate waited an hour behind ~10 lane test runs): a taker whose
#     environment has LK_PRIORITY=1 (scripts/check.sh exports it, so its gpu_gate and the
#     with-lock.sh and GpuLock takers under it all inherit it) names its ticket "0" + the normal name
#     (0<unix s>.<ns>.<pid>). Normal names start with "1" (until 2033, then "2"), so every priority
#     ticket sorts ahead of every normal one, and priority tickets stay FIFO among themselves. The
#     holder is never pre-empted: priority only moves the ticket up the queue. Every other rule
#     (dead, pid-less and untouched tickets, touch, re-queue) is the same; a priority waiter whose
#     ticket was removed queues again at the back of the priority tickets. Copies without this rule
#     compare names the same way, so they wait behind priority tickets too;
#   - a rename that fails for another reason than a lock in the way (ENOTEMPTY/EEXIST, or the lock
#     present by the time it is checked) is retried: an error only after LK_ERR_TRIES failed tries in
#     a row (python3 missing fails at once).
#   - no stale waiters (2026-10-30: finished lanes' jobs sat in the gpu-tests queue for hours):
#     a waiter gives up after LK_MAX_WAIT seconds (default 7200 for gpu-tests, 5400 for heavy-build,
#     forever for other locks; LK_MAX_WAIT=0 = forever, explicit only) and at the absolute unix time
#     LK_DEADLINE, whichever is first: it removes its ticket and returns 75 (with-lock.sh exits 75,
#     GpuLock raises LockBusy). Only waiting is bounded; a re-entry or a taken lock never times out.
#   - slots (2026-10-30, build-infra: six lanes queued 2-3 h for one heavy-build lock on 8 cores): a
#     lock has N slots (lk_nslots: heavy-build 2, gpu-tests always 1, any other lock 1;
#     LK_NSLOTS_<NAME>, 1-9, overrides, e.g. LK_NSLOTS_HEAVY_BUILD=1 for a host that wants one build at
#     a time). Slot 0 is the lock directory <lock> itself (the old single-slot lock, so older copies
#     of this file keep using and respecting it), slot i>0 the directory <lock>.s<i>, each a whole
#     lock by the rules above (pid, start, token, atomic create, takeover, .new/.takeover leftovers).
#     A taker needs LK_SLOTS slots (default 1, at most N; a full check.sh or an engine build takes
#     them all, see with-lock.sh) and holds them all under ONE token, so re-entry, release and
#     suspend/resume treat them as one lock. Its ticket carries the need as a third line (no third
#     line = 1: older copies and unitrun.GpuLock). FIFO by slots: a waiter may create only while the
#     needs of the live tickets ahead of it plus its own fit into the free slots, so a 2-slot waiter
#     at the head is never starved by 1-slot waiters behind it (they wait until it has both). Slots
#     are taken one by one; a taker that loses a race for one gives back what it got (only dirs with
#     its token) and tries again. A nested taker re-enters what its ancestor holds, whatever its own
#     LK_SLOTS. Mixed versions: an older copy waits for and takes slot 0 only, so while one of its
#     tickets heads the queue with slot 0 busy, slot 1 idles behind it (no overlap, only less use).
#     Slot order: a taker always creates slot 0 first and falls back to s1.. only while slot 0 is
#     busy. An older copy re-enters only slot 0 (it knows no .s<i>), so a 1-slot holder on slot 0
#     lets a nested older with-lock.sh (a child running an older worktree's script) re-enter.
#     Residual cross-version deadlock: a 1-slot holder H that had to take s1 (slot 0 was busy then)
#     runs a child through an older copy; the child cannot re-enter, waits for slot 0 and queues; if a
#     2-slot waiter W is queued ahead of it, the older child waits for W, W waits for H's s1, H waits
#     for its child. Neither side times out before LK_MAX_WAIT (heavy-build 5400 s, exit 75). Avoid:
#     nest only the same worktree's scripts under a held lock, or run the outer take with
#     LK_NSLOTS_HEAVY_BUILD=1 while older copies are in use; it ends once every worktree rebases.
#   - lock classes (infra1 2026-11-02): heavy-build (2 slots: engine builds, release cargo of large
#     crates, check.sh), light-build (3 slots, CARGO_BUILD_JOBS=2: single-crate cargo test/clippy, so
#     light lanes never queue behind check.sh), apps (2 slots: compat-v1 units of apps that never render
#     through the GPU, headless; VMMATE_APPS_LOCK=0 in compat-v1 puts them back under gpu-tests),
#     gpu-tests (always 1). Default LK_MAX_WAIT: 7200 s gpu-tests and apps, 5400 s heavy-build and
#     light-build, forever for any other name.
#   - admission (infra1 2026-11-02; lk_admit, called by with-lock.sh and unitrun.SlotLock before an
#     outermost take of heavy-build, light-build or apps, never on re-entry): the taker first waits,
#     outside the queue, while the host is short of memory or busy: memory_pressure's free percentage
#     below LK_ADMIT_FREE (25), swap use grown by more than LK_ADMIT_SWAP_MB (512) within the last 60 s
#     (samples shared by all takers in <locks>/.swap-samples), or the 1-minute load above LK_ADMIT_LOAD
#     (12). It counts against LK_MAX_WAIT / LK_DEADLINE (exit 75 past them). LK_ADMIT=0 turns it off;
#     LK_PRIORITY=1 takers (the merge gate) skip it. A missing memory_pressure/sysctl answer admits.
#     For scripts/lock-selftest.sh only (FLK2: a loaded host failed its admission case): LK_FAKE_LOAD1,
#     LK_FAKE_MEMFREE and LK_FAKE_SWAPGROW, when set, replace the 1-minute load, the free percentage and the
#     swap growth (MB in 60 s) that admission and burst headroom read; set but empty = no answer.
#     LK_FAKE_LOAD1_FILE (same use): a file whose content is the 1-minute load, read at each look (a test
#     changes the load under a waiting taker); it wins over LK_FAKE_LOAD1.
#   - burst slots (infra3 2026-11-02: both heavy-build slots held, 5 takers queued, at load 3.7 and 27 %
#     memory free): heavy-build has N=2 base slots and up to LK_HEAVY_MAX_SLOTS (default 4, 1-9; = N, no
#     burst, when LK_NSLOTS_HEAVY_BUILD is set without it) slots in all (lk_maxslots). A burst slot
#     <lock>.s<i>, N <= i < max, is a whole lock like any slot (pid, start, token, takeover, release by
#     token, re-entry: every .s[1-9] is scanned). It is taken only by a taker that (a) needs 1 slot and
#     has no LK_PRIORITY=1 (so check.sh and engine builds, which take all N, never use one), (b) finds no
#     base slot it may take now, (c) is queued and has no burst-eligible ticket ahead (lk_ahead LK_AHEADB:
#     a normal 1-slot ticket with a fourth line), (d) is not an engine build (LK_KIND=engine: with-lock.sh
#     sets it for build-arm64.sh / build-v2.sh; its slots get a `kind` file "engine") while a slot is held
#     by one, and (e) finds headroom (lk_headroom: 1-minute load < LK_BURST_LOAD 8, memory free >=
#     LK_BURST_FREE 30 %, swap grown <= LK_BURST_SWAP_MB 64 MB in 60 s, no burst slot younger than
#     LK_BURST_GAP 60 s; any missing answer = no room). Base slots are never counted with burst ones, so
#     FIFO by slots and every 2-slot waiter are unaffected: burst is extra capacity only. Tickets carry the
#     taker's kind as a fourth line ("build"/"engine"); copies without it never take a burst slot and their
#     tickets (three lines) are not burst-eligible, so they cannot hold the burst queue; they see burst
#     slots as unrelated directories (not their lock) and keep their own mutual exclusion on slots 0..N-1.
#   - quiet window (2026-11-02; on demand for an FPS/gate run): while <locks>/quiet exists
#     (line 1 "<pid> <end unix s> <reason>", line 2 the pid's start time as lk_start prints it; written by
#     scripts/queue-runner.py, formerly night.sh) every new outermost heavy-build, light-build, apps or gpu-tests take
#     waits in lk_admit, also with LK_ADMIT=0, within LK_MAX_WAIT / LK_DEADLINE, and check.sh's gates wait before
#     they start (QR3, 11-11: a lane's check.sh skipped the window), within LK_MAX_WAIT / LK_DEADLINE (75 past
#     them). Only LK_TRAIN=1 passes, which with-lock.sh and check.sh export for the merge train's gate alone
#     (lk_train; never an owner name, LK_PRIORITY or a command named check.sh by itself), and the
#     window's own job (LK_QUIET_IGNORE=1). A
#     marker whose pid is dead or started at another time (a reused pid), or whose end time has passed, is
#     ignored (a killed night.sh cannot hold builds back). Holders are not interrupted.
# Mixed versions (until every lane worktree rebases): the lock directory itself is unchanged, so
# mutual exclusion, token re-entry, release and dead-holder takeover hold across all versions since
# f2ffe37. Copies without the queue never read or write it: they can still take a free lock ahead of
# queued waiters (as before this queue), and nobody waits for them in the queue; queued waiters stay
# in order among themselves. Old cleaners only match <lock>.new.* / <lock>.takeover.* and never touch
# the queue. So an old in-process re-taker (an old winetest-board.py or GpuLock lane releasing and
# re-taking at once) can still starve new queued waiters until that lane rebases: the new head only
# tries once a second. Order is lost after a pause longer than LK_TICKET_S (the Mac asleep, a
# SIGSTOP, a clock step): every ticket then looks untouched, the first waiter to look becomes head
# and the others queue again. A copy from c328eb5 (before 4e98d31) can still exit with "rename failed" when a holder
# releases in the instant between its failed rename and its check of the lock.
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
LK_NOPID_S=${LK_NOPID_S:-30}
LK_MUTEX_S=${LK_MUTEX_S:-60}
LK_TICKET_S=${LK_TICKET_S:-120}
LK_ERR_TRIES=${LK_ERR_TRIES:-5}
# bench-qos: _lk_clamp is set only by with-lock.sh after sourcing this file (an inherited copy must not skip the gate hold)
unset _lk_clamp
# stdin: every probe here reads </dev/null, so a caller's stdin stays whole for with-lock.sh's command
# QR-SEEK: _lk_park (a function name) and _lk_parked (seconds parked so far) are set only by with-lock.sh, for a
# queue-runner take that parks (lk_admit, lk_acquire); an inherited copy must not park another taker
unset _lk_park; _lk_parked=0

lk_var() { printf 'VMMATE_LOCK_%s' "$(printf '%s' "$1" | tr 'a-z-' 'A-Z_' | tr -cd 'A-Z0-9_')"; }
# lk_nslots <name>: the lock's slot count; lk_slot <lock dir> <i>: slot i's directory
lk_nslots() {
  local v n
  [ "$1" = gpu-tests ] && { echo 1; return 0; }
  v=LK_NSLOTS_$(printf '%s' "$1" | tr 'a-z-' 'A-Z_' | tr -cd 'A-Z0-9_')
  n=${!v:-}
  case $n in [1-9]) ;; *) case $1 in heavy-build|apps|lane-check) n=2 ;; light-build) n=3 ;; *) n=1 ;; esac ;; esac
  echo "$n"
}
lk_slot() { if [ "$2" = 0 ]; then printf '%s' "$1"; else printf '%s.s%s' "$1" "$2"; fi; }
lk_start() { LC_ALL=C TZ=UTC0 ps -o lstart= -p "$1" </dev/null 2>/dev/null | sed 's/  */ /g; s/^ //; s/ $//'; }
command -v python3 >/dev/null 2>&1 || echo "lock-lib: python3 not found: locks cannot be created" >&2
# lk_alive <pid> [<recorded start>]: dead only on ESRCH or a changed start time
lk_alive() {
  local err now
  if ! err=$(LC_ALL=C kill -0 "$1" 2>&1); then
    case $err in *"No such process"*) return 1 ;; esac
    return 0
  fi
  [ -n "${2:-}" ] || return 0
  now=$(lk_start "$1")
  [ -z "$now" ] || [ "$now" = "$2" ]
}
lk_age() { echo $(( $(date +%s) - $(stat -f %m "$1" 2>/dev/null || date +%s) )); }
# rename directory $1 onto $2 (rename(2): fails when $2 exists and is not empty; mv would move into it)
# exit 0 renamed, 1 the target exists (busy), anything else an error (127: python3 missing)
# (on another error the errno's name is printed)
lk_rename() {
  python3 -I -c '
import errno, os, sys
try:
    os.rename(sys.argv[1], sys.argv[2])
except OSError as e:
    if e.errno in (errno.ENOTEMPTY, errno.EEXIST):
        sys.exit(1)
    print(errno.errorcode.get(e.errno, e.errno))
    sys.exit(2)' "$1" "$2" </dev/null 2>/dev/null
}
# is pid $1 an ancestor of this shell? (ppid walk; false when ps fails)
lk_is_ancestor() {
  local p=$$ n=0
  while [ "$n" -lt 64 ]; do
    p=$(ps -o ppid= -p "$p" </dev/null 2>/dev/null | tr -d ' ')
    [ -n "$p" ] && [ "$p" -gt 1 ] || return 1
    [ "$p" = "$1" ] && return 0
    n=$((n + 1))
  done
  return 1
}
# lk_create <dir> [<token> [<kind>]]: atomically a <dir> holding this shell's pid, start time (and token;
# and `kind` when <kind> is given: "engine" marks an engine build's slot, see "burst")
lk_create() {
  local tmp="$1.new.$$"
  rm -rf "$tmp"
  mkdir -p "$tmp" && echo $$ > "$tmp/pid" && lk_start $$ > "$tmp/start" \
    && { [ -z "${2:-}" ] || echo "$2" > "$tmp/token"; } \
    && { [ -z "${3:-}" ] || echo "$3" > "$tmp/kind"; } || { rm -rf "$tmp"; return 2; }
  local err rc
  err=$(lk_rename "$tmp" "$1"); rc=$?
  case $rc in
    0) return 0 ;;
    1) rm -rf "$tmp"; return 1 ;;  # held
  esac
  rm -rf "$tmp"
  # another taker's lock in place by now: busy, not an error
  [ -e "$1" ] && return 1
  # any other failure (python3 missing or failing to start, permissions): 2; lk_acquire retries it
  # LK_ERR_TRIES times in a row before it gives up, so a transient one never ends a wait
  echo "lock: cannot create $1 (rename failed: ${err:-exit $rc}; python3: $(command -v python3 || echo missing))" >&2
  return 2
}
# remove leftovers whose pid is gone: <lock>.new.<pid>, <lock>.takeover.new.<pid>, <lock>.takeover.dead.<pid>
lk_clean_new() {
  local d p
  for d in "$1".new.* "$1".takeover.new.* "$1".takeover.dead.*; do
    [ -d "$d" ] || continue
    p=${d##*.}
    case $p in *[!0-9]*|'') continue ;; esac
    lk_alive "$p" || rm -rf "$d"
  done
}
# release a takeover mutex only if it is still ours: aside, check its pid, remove (else put it back)
lk_drop_mutex() {
  local n=0
  until lk_rename "$1" "$1.dead.$$"; do
    # an aside dir in the way (another releaser's) can clear in a moment: retry a few times
    n=$((n + 1))
    [ "$n" -lt 5 ] && ls -d "$1".dead.* >/dev/null 2>&1 || return 0
    sleep 0.1
  done
  if [ "$(cat "$1.dead.$$/pid" 2>/dev/null)" = "$$" ]; then rm -rf "$1.dead.$$"
  else lk_rename "$1.dead.$$" "$1"; fi  # not ours: back (else left aside for the dead-pid cleanup)
}
# remove lock $1 if it is still the dead or pid-less lock seen as holder "$2" with start "$3"
lk_takeover() {
  local lock=$1 seen=$2 seenst=$3 mutex="$1.takeover" mp now nowst
  if ! lk_create "$mutex"; then
    mp=$(cat "$mutex/pid" 2>/dev/null)
    if { [ -n "$mp" ] && ! lk_alive "$mp" "$(cat "$mutex/start" 2>/dev/null)"; } \
       || { [ -z "$mp" ] && [ -d "$mutex" ] && [ "$(lk_age "$mutex")" -gt "$LK_MUTEX_S" ]; }; then
      # aside first, then check it is still the stale one we judged (not a new taker's)
      if lk_rename "$mutex" "$mutex.dead.$$"; then
        if [ "$(cat "$mutex.dead.$$/pid" 2>/dev/null)" = "$mp" ]; then rm -rf "$mutex.dead.$$"
        else lk_rename "$mutex.dead.$$" "$mutex"; fi  # not the stale one: back (else left aside)
      fi
    fi
    return 1
  fi
  now=$(cat "$lock/pid" 2>/dev/null)
  nowst=$(cat "$lock/start" 2>/dev/null)
  if [ "$now" = "$seen" ] && [ "$nowst" = "$seenst" ] && { { [ -n "$now" ] && ! lk_alive "$now" "$nowst"; } \
       || { [ -z "$now" ] && [ -d "$lock" ] && [ "$(lk_age "$lock")" -gt "$LK_NOPID_S" ]; }; }; then
    echo "lock: $(basename "$lock") held by ${seen:-no pid} (dead), taking it over" >&2
    rm -rf "$lock"
  fi
  lk_drop_mutex "$mutex"
  return 0
}
# --- the FIFO queue of waiters (see the header) ---
lk_qdir() { printf '%s/.%s.queue' "$(dirname "$1")" "$(basename "$1")"; }
# lk_enqueue <queue dir> <pid>: a ticket at the back (with LK_PRIORITY=1: at the back of the priority
# tickets, ahead of every normal one); LK_TICKET is its path
lk_enqueue() {
  local name tmp="$1/.tmp.$2" prio=
  [ "${LK_PRIORITY:-0}" = 1 ] && prio=0
  rm -f "$tmp"
  # noclobber: the temporary name is created, never opened through something already there; the
  # rename (os.rename: fails onto a directory, never moves into one) stamps the arrival time
  # line 4: the taker's kind for burst slots ("build", or "engine"; only copies with burst slots write it)
  ( set -C; { echo "$2"; lk_start "$2"; echo "${LK_NEED:-1}"; echo "${LK_KIND:-build}"; } > "$tmp" ) 2>/dev/null \
    && name=$(python3 -I -c '
import os, sys, time
n = sys.argv[3] + "%010d.%09d.%s" % (divmod(time.time_ns(), 10**9) + (sys.argv[2],))
os.rename(sys.argv[1], os.path.join(os.path.dirname(sys.argv[1]), n))
print(n)' "$tmp" "$2" "$prio" </dev/null 2>/dev/null) && [ -n "$name" ] || { rm -f "$tmp"; return 1; }
  LK_TICKET="$1/$name"
}
lk_unticket() { [ -z "${LK_TICKET:-}" ] || rm -f "$LK_TICKET"; LK_TICKET=; }
# lk_ahead <queue dir> <own ticket name, or empty>: 0 when a live waiter's ticket is ahead of ours
# (without a ticket of ours: any live ticket); removes the gone tickets it passes, and temporary
# .tmp.<pid> files of dead pids. LK_AHEAD: the slots those live tickets ahead need (third line, else 1).
# LK_AHEADB: how many of them could take a burst slot (a normal 1-slot ticket with a fourth line: "build",
# or "engine" unless <engine held> ($3) is 1); a waiter takes a burst slot only with none ahead.
lk_ahead() {
  local LC_ALL=C t n p st w k found=1
  LK_AHEAD=0 LK_AHEADB=0
  for t in "$1"/.tmp.*; do
    [ -f "$t" ] || continue
    p=${t##*.}
    case $p in *[!0-9]*|'') continue ;; esac
    lk_alive "$p" || rm -f "$t"
  done
  for t in "$1"/[0-9]*; do
    [ -f "$t" ] || continue
    n=${t##*/}
    if [ -n "$2" ]; then [[ "$n" < "$2" ]] || break; fi
    p=$(sed -n 1p "$t" 2>/dev/null); st=$(sed -n 2p "$t" 2>/dev/null)
    # an older ticket of our own (a waiter that queued again) is never ahead of us: without this a
    # waiter whose ticket name changed waits behind itself forever (gpu-tests livelock 2026-10-27,
    # 537 priority tickets of one check.sh)
    # (by the pid in the name: a ticket written on a full disk has no content, 2026-10-27)
    if [ -n "$2" ] && { [ "${n##*.}" = "${2##*.}" ] || [ "$p" = "${2##*.}" ]; }; then rm -f "$t"; continue; fi
    case $p in
      ''|*[!0-9]*)
        if [ "$(lk_age "$t")" -gt "$LK_NOPID_S" ]; then rm -f "$t"; continue; fi
        found=0; LK_AHEAD=$((LK_AHEAD + 1)); continue ;;
    esac
    if ! lk_alive "$p" "$st" || [ "$(lk_age "$t")" -gt "$LK_TICKET_S" ]; then
      rm -f "$t"; continue
    fi
    w=$(sed -n 3p "$t" 2>/dev/null); k=$(sed -n 4p "$t" 2>/dev/null)
    if [ "$w" = 1 ]; then
      # normal (not "0" priority) tickets only: their names start with 1 until 2033, then 2
      case $n:$k in 0*) ;; *:build|*:engine) [ "$k" = engine ] && [ "${3:-0}" = 1 ] || LK_AHEADB=$((LK_AHEADB + 1)) ;; esac
    fi
    case $w in [1-9]) ;; *) w=1 ;; esac
    found=0; LK_AHEAD=$((LK_AHEAD + w))
  done
  return "$found"
}
# lk_acquire <lock dir> <name> <sleep s>: 0 taken (LK_TOKEN set; the caller exports it; LK_HELD: the
# slots taken), 10 re-entered (already ours), 2 could not write the lock, 75 gave up (LK_MAX_WAIT /
# LK_DEADLINE). First come, first served (the queue above); LK_SLOTS slots (the "slots" rule). A caller
# ended by a signal while it waits leaves its ticket (LK_TICKET) to the next waiter's dead-pid check
# unless it removes it itself (lk_unticket, as with-lock.sh does).
lk_acquire() {
  local lock=$1 var holder hst tok q self mine nap=$3 hnap rc errs=0 warned= head
  local n need i sd took free got m burst bfree eng kind hnext=0 tg tgw= p0
  var=$(lk_var "$2")
  n=$(lk_nslots "$2")
  need=${LK_SLOTS:-1}
  case $need in [1-9]) ;; *) need=1 ;; esac
  [ "$need" -gt "$n" ] && need=$n
  # burst slots n..m-1 (see "burst"): only for a normal (not LK_PRIORITY) 1-slot taker
  m=$(lk_maxslots "$2")
  kind=build; [ "${LK_KIND:-}" = engine ] && kind=engine
  burst=0; [ "$m" -gt "$n" ] && [ "$need" = 1 ] && [ "${LK_PRIORITY:-0}" != 1 ] && burst=1
  LK_BURST=0
  mkdir -p "$(dirname "$lock")"
  command -v python3 >/dev/null 2>&1 || { echo "lock: python3 not found" >&2; return 2; }
  q=$(lk_qdir "$lock")
  mkdir -p "$q" 2>/dev/null
  if [ -L "$q" ] || [ ! -d "$q" ]; then echo "lock: $q is not a directory" >&2; return 2; fi
  chmod 700 "$q" 2>/dev/null
  # this (sub)shell's own pid for the ticket ($$ is the parent's in a subshell; bash 3.2 has no
  # BASHPID): the command substitution's child execs sh, whose parent is this shell
  self=$(exec sh -c 'echo $PPID'); case $self in ''|*[!0-9]*) self=$$ ;; esac
  # a waiter touches its ticket at least every 30 s (LK_TICKET_S: 120); the head tries every second
  # (a non-number waits 5 s; a fraction is kept below 1 s, else whole seconds, at most 30)
  case $nap in
    0.[0-9]*|.[0-9]*) case $nap in *[!0-9.]*|*.*.*) nap=5 ;; esac ;;
    ''|*[!0-9.]*|*.*.*|.) nap=5 ;;
    *) nap=${nap%%.*}; nap=${nap:-0}; [ "${#nap}" -gt 2 ] && nap=30; [ "$nap" -gt 30 ] && nap=30; [ "$nap" -lt 1 ] && nap=1 ;;
  esac
  case $nap in *.*|0|1) hnap=$nap ;; *) hnap=1 ;; esac
  LK_TICKET= LK_HELD=0
  # the time a waiter gives up (unix s; empty = never): lk_until (defined below; called at run time)
  local until_t
  until_t=$(lk_until "$2")
  while :; do
    # re-entry: any slot (also one past our N: an ancestor with another LK_NSLOTS_*) holding our token
    for sd in "$lock" "$lock".s[1-9]; do
      [ -d "$sd" ] || continue
      tok=$(cat "$sd/token" 2>/dev/null)
      [ -n "$tok" ] && [ "${!var:-}" = "$tok" ] || continue
      holder=$(cat "$sd/pid" 2>/dev/null); hst=$(cat "$sd/start" 2>/dev/null)
      if [ -n "$holder" ] && lk_alive "$holder" "$hst" && lk_is_ancestor "$holder"; then
        lk_unticket
        LK_TOKEN=$tok
        return 10
      fi
    done
    # QR-SEEK: a queue-runner take that parks gets no slot while the quiet marker is on: it leaves the queue and waits
    # as parked.<pid> (with-lock.sh's _lk_park); the time parked moves until_t back
    if [ -n "${_lk_park:-}" ] && [ -n "$(lk_quiet)" ]; then
      lk_unticket
      p0=$_lk_parked; "$_lk_park"
      [ -n "$until_t" ] && until_t=$(( until_t + _lk_parked - p0 ))
      # the host may be busy once the window ends: admission again before a slot
      p0=$_lk_parked
      if ! lk_admit "$2" "$until_t"; then
        echo "lock: gave up waiting for $2 (admission after a quiet-window park: $LK_ADMIT_WHY; LK_MAX_WAIT/LK_DEADLINE reached); not run" >&2
        return 75
      fi
      [ -n "$until_t" ] && until_t=$(( until_t + _lk_parked - p0 ))
      continue
    fi
    # FLK2: no slot while the train's gate runs (lk_train_gate), also for a waiter queued before it started (lanes
    # took heavy-build when the gate lent it back after its build phase, and light-build slots as they freed). It
    # leaves the queue meanwhile, so the gate's own priority re-take never waits behind it; 75 at until_t.
    case $2 in heavy-build|light-build|lane-check)
      if [ "${LK_TRAIN:-0}" != 1 ] && [ -z "${_lk_clamp:-}" ] && tg=$(lk_train_gate "$2") && [ -n "$tg" ]; then
        lk_unticket
        [ -n "$tgw" ] || { tgw=1; echo "lock: $2: waiting ($tg)" >&2; }
        if [ -n "$until_t" ] && [ "$(date +%s)" -ge "$until_t" ]; then
          echo "lock: gave up waiting for $2 ($tg until LK_MAX_WAIT/LK_DEADLINE); not run" >&2; return 75
        fi
        sleep "$nap" & wait $! 2>/dev/null
        continue
      fi ;;
    esac
    took=0 free=0 bfree=0 eng=0
    for ((i = 0; i < m; i++)); do
      sd=$(lk_slot "$lock" "$i")
      lk_clean_new "$sd"
      if [ -d "$sd" ]; then
        holder=$(cat "$sd/pid" 2>/dev/null)
        hst=$(cat "$sd/start" 2>/dev/null)
        if [ -z "$holder" ]; then
          [ "$(lk_age "$sd")" -gt "$LK_NOPID_S" ] && lk_takeover "$sd" "" "" && took=1
        elif ! lk_alive "$holder" "$hst"; then
          lk_takeover "$sd" "$holder" "$hst" && took=1
        fi
      fi
      if [ -d "$sd" ]; then
        [ "$(cat "$sd/kind" 2>/dev/null)" = engine ] && eng=1
      elif [ "$i" -lt "$n" ]; then free=$((free + 1))
      else bfree=$((bfree + 1)); fi
    done
    [ "$took" = 1 ] && continue
    # our ticket: still there (touched: we still wait), else we queue again at the back
    if [ -n "$LK_TICKET" ] && [ ! -f "$LK_TICKET" ]; then LK_TICKET=; fi
    [ -z "$LK_TICKET" ] || touch -c "$LK_TICKET" 2>/dev/null
    mine=${LK_TICKET##*/}
    rc=1
    lk_ahead "$q" "$mine" "$eng"
    # 1: our turn as soon as slots free up (the needs ahead of us and ours fit into the N slots)
    head=0; [ $((LK_AHEAD + need)) -le "$n" ] && head=1
    if [ $((LK_AHEAD + need)) -le "$free" ]; then
      LK_TOKEN=$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
      [ -n "$LK_TOKEN" ] || { lk_unticket; return 2; }
      got=0
      # slot 0 first, then s1..: see "Slot order" above (older copies only know slot 0)
      for ((i = 0; i < n && got < need; i++)); do
        sd=$(lk_slot "$lock" "$i")
        [ -d "$sd" ] && continue
        lk_create "$sd" "$LK_TOKEN" "${kind#build}"; rc=$?
        case $rc in
          0) got=$((got + 1)) ;;
          2) break ;;
        esac
      done
      if [ "$got" -ge "$need" ]; then lk_unticket; LK_HELD=$got; return 0; fi
      # lost a race for a slot: give back what we got (only dirs with our token), try again
      [ "$got" -gt 0 ] && lk_release "$lock"
      [ "$rc" = 0 ] && rc=1
      case $rc in
        2) errs=$((errs + 1))
           [ "$errs" -lt "$LK_ERR_TRIES" ] || { lk_unticket; return 2; } ;;
        *) errs=0 ;;
      esac
    fi
    # a burst slot ("burst" in the header): no base slot for us now, we are queued (so two takers that
    # arrive together are ordered) with no burst-eligible ticket ahead, no engine build beside an engine
    # build, and the host has headroom (looked at every LK_BURST_STEP s, default 10)
    if [ "$burst" = 1 ] && [ "$rc" != 2 ] && [ -n "$LK_TICKET" ] && [ "$bfree" -gt 0 ] && [ "$LK_AHEADB" = 0 ] \
       && { [ "$kind" != engine ] || [ "$eng" = 0 ]; } && [ "$(date +%s)" -ge "$hnext" ]; then
      case ${LK_BURST_STEP:-10} in ''|*[!0-9]*) hnext=$(( $(date +%s) + 10 )) ;; *) hnext=$(( $(date +%s) + ${LK_BURST_STEP:-10} )) ;; esac
      if lk_headroom "$lock" "$n" "$m"; then
        LK_TOKEN=$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
        for ((i = n; i < m && ${#LK_TOKEN} > 0; i++)); do
          sd=$(lk_slot "$lock" "$i")
          [ -d "$sd" ] && continue
          if lk_create "$sd" "$LK_TOKEN" "${kind#build}"; then lk_unticket; LK_HELD=1 LK_BURST=1; return 0; fi
          break  # lost the race (or could not write): the next round looks again
        done
        hnext=0
      fi
    fi
    if [ -z "$LK_TICKET" ] && [ "$rc" != 2 ]; then
      if LK_NEED=$need LK_KIND=$kind lk_enqueue "$q" "$self"; then continue; fi
      [ -n "$warned" ] || echo "lock: could not queue in $q: waiting without a ticket" >&2
      warned=1
    fi
    if [ -n "$until_t" ] && [ "$(date +%s)" -ge "$until_t" ]; then
      lk_unticket
      echo "lock: gave up waiting for $2 (LK_MAX_WAIT=${LK_MAX_WAIT:-default} s / LK_DEADLINE=${LK_DEADLINE:-none} reached); not run" >&2
      return 75
    fi
    if [ "$rc" = 2 ] || [ "$head" = 0 ]; then sleep "$nap" & else sleep "$hnap" & fi
    wait $! 2>/dev/null
  done
}
# lk_until <name>: the unix time a waiter for lock <name> gives up (LK_MAX_WAIT or its class default,
# LK_DEADLINE, the earlier), empty = never (lk_acquire's rule)
lk_until() {
  local maxw=${LK_MAX_WAIT:-} u=
  case $maxw in
    ''|*[!0-9]*) case $1 in gpu-tests|apps|lane-check) maxw=7200 ;; heavy-build|light-build) maxw=5400 ;; *) maxw=0 ;; esac ;;
  esac
  [ "$maxw" -gt 0 ] && u=$(( $(date +%s) + maxw ))
  case ${LK_DEADLINE:-} in
    ''|*[!0-9]*) ;;
    *) if [ -z "$u" ] || [ "$LK_DEADLINE" -lt "$u" ]; then u=$LK_DEADLINE; fi ;;
  esac
  printf '%s' "$u"
}
# lk_swap_grown: swap growth in MB within the last 60 s, or nothing when sysctl gives no answer. Records a
# sample in <locks>/.swap-samples ("<unix s> <swap used MB>", the last 5 minutes kept), shared by all takers.
lk_swap_grown() {
  local swap now f="$HOME/.vmmate/locks/.swap-samples"
  [ -n "${LK_FAKE_SWAPGROW+x}" ] && { [ -z "$LK_FAKE_SWAPGROW" ] || echo "$LK_FAKE_SWAPGROW"; return 0; }
  now=$(date +%s)
  swap=$(sysctl -n vm.swapusage </dev/null 2>/dev/null | sed -n 's/.*used = *\([0-9.]*\)M.*/\1/p')
  swap=${swap%%.*}
  [ -n "$swap" ] || return 0
  mkdir -p "${f%/*}" 2>/dev/null
  printf '%s %s\n' "$now" "$swap" >>"$f" 2>/dev/null
  awk -v now="$now" -v cur="$swap" '$1 >= now - 60 && $1 <= now { if (min == "" || $2 < min) min = $2 } END { if (min != "") print cur - min; else print 0 }' "$f" 2>/dev/null
  # keep the file small: rewrite to the last 5 minutes now and then (a lost sample is harmless)
  if [ "$(wc -l <"$f" 2>/dev/null)" -gt 400 ]; then
    awk -v now="$now" '$1 >= now - 300' "$f" >"$f.tmp.$$" 2>/dev/null && mv "$f.tmp.$$" "$f" 2>/dev/null; rm -f "$f.tmp.$$"
  fi
  return 0
}
lk_memfree() {
  [ -n "${LK_FAKE_MEMFREE+x}" ] && { [ -z "$LK_FAKE_MEMFREE" ] || echo "$LK_FAKE_MEMFREE"; return 0; }
  memory_pressure -Q </dev/null 2>/dev/null | sed -n 's/.*free percentage: *\([0-9][0-9]*\)%.*/\1/p'
}
lk_load1() {
  [ -n "${LK_FAKE_LOAD1_FILE:-}" ] && { cat "$LK_FAKE_LOAD1_FILE" 2>/dev/null; return 0; }
  [ -n "${LK_FAKE_LOAD1+x}" ] && { [ -z "$LK_FAKE_LOAD1" ] || echo "$LK_FAKE_LOAD1"; return 0; }
  sysctl -n vm.loadavg </dev/null 2>/dev/null | awk '{print $2}'
}
# lk_pressure: why the host should not start another build/app now (one line), or nothing. Also records
# a swap sample (lk_swap_grown).
lk_pressure() {
  local free load grown
  free=$(lk_memfree)
  if [ -n "$free" ] && [ "$free" -lt "${LK_ADMIT_FREE:-25}" ]; then echo "memory free ${free}% < ${LK_ADMIT_FREE:-25}%"; return; fi
  grown=$(lk_swap_grown)
  if [ -n "$grown" ] && [ "$grown" -gt "${LK_ADMIT_SWAP_MB:-512}" ]; then echo "swap grew ${grown} MB in 60 s"; return; fi
  load=$(lk_load1)
  local lm=${LK_ADMIT_LOAD:-12}; [ -n "${_lk_clamp:-}" ] && lm=${LK_ADMIT_LOAD_QOS:-24}  # bench-qos: a clamped taker
  if [ -n "$load" ] && awk -v l="$load" -v m="$lm" 'BEGIN { exit !(l > m) }'; then echo "load ${load} > $lm"; return; fi
}
# lk_maxslots <name>: lock <name>'s slots including its burst slots ("burst" in the header): heavy-build
# LK_HEAVY_MAX_SLOTS (default 4; at least its N, at most 9; N when LK_NSLOTS_HEAVY_BUILD is set and
# LK_HEAVY_MAX_SLOTS is not), any other lock its N
lk_maxslots() {
  local n m
  n=$(lk_nslots "$1")
  if [ "$1" != heavy-build ] || { [ -n "${LK_NSLOTS_HEAVY_BUILD:-}" ] && [ -z "${LK_HEAVY_MAX_SLOTS:-}" ]; }; then
    echo "$n"; return 0
  fi
  m=${LK_HEAVY_MAX_SLOTS:-4}
  case $m in [1-9]) ;; *) m=4 ;; esac
  [ "$m" -lt "$n" ] && m=$n
  echo "$m"
}
# lk_headroom <lock dir> <N> <max>: 0 when the host has room for one more burst slot: 1-minute load below
# LK_BURST_LOAD (8), memory_pressure free at least LK_BURST_FREE (30) %, swap grown by at most
# LK_BURST_SWAP_MB (64) within 60 s, and no burst slot taken less than LK_BURST_GAP (60) s ago (the load
# average has not seen that build yet). A missing answer means no room (burst is only extra capacity).
# LK_HEADROOM_WHY: why not.
lk_headroom() {
  local free load grown i sd gap=${LK_BURST_GAP:-60}
  LK_HEADROOM_WHY=
  case $gap in ''|*[!0-9]*) gap=60 ;; esac
  for ((i = $2; i < $3; i++)); do
    sd=$(lk_slot "$1" "$i")
    if [ -d "$sd" ] && [ "$(lk_age "$sd")" -lt "$gap" ]; then LK_HEADROOM_WHY="burst slot $i taken < ${gap} s ago"; return 1; fi
  done
  load=$(lk_load1)
  if [ -z "$load" ] || ! awk -v l="$load" -v m="${LK_BURST_LOAD:-8}" 'BEGIN { exit !(l < m) }'; then LK_HEADROOM_WHY="load ${load:-?}"; return 1; fi
  free=$(lk_memfree)
  if [ -z "$free" ] || [ "$free" -lt "${LK_BURST_FREE:-30}" ]; then LK_HEADROOM_WHY="memory free ${free:-?}%"; return 1; fi
  grown=$(lk_swap_grown)
  if [ -z "$grown" ] || [ "$grown" -gt "${LK_BURST_SWAP_MB:-64}" ]; then LK_HEADROOM_WHY="swap grew ${grown:-?} MB"; return 1; fi
  return 0
}
# lk_lane: the lane of this process: VMMATE_LANE, else the owner of the nearest ancestor (this process
# included) registered in ~/.vmmate/jobs/<owner>-<pid>.json (scripts/jobs.py, detach.sh), else "-"
lk_lane() {
  local p=$$ i f
  if [ -n "${VMMATE_LANE:-}" ]; then printf '%s' "$VMMATE_LANE"; return; fi
  for ((i = 0; i < 40; i++)); do
    for f in "$HOME/.vmmate/jobs/"*-"$p".json; do
      [ -f "$f" ] || continue
      f=${f##*/}; printf '%s' "${f%-"$p".json}"; return
    done
    p=$(ps -o ppid= -p "$p" </dev/null 2>/dev/null | tr -d ' ')
    case $p in ''|*[!0-9]*|0|1) break ;; esac
  done
  printf -- -
}
# lk_train: 0 when a full check.sh about to start is the merge train's gate (the caller checks the full check.sh;
# with-lock.sh and check.sh then export LK_TRAIN=1 to it): LK_TRAIN=1 given, or main's train command
# `LK_PRIORITY=1 scripts/with-lock.sh heavy-build scripts/check.sh` started by an integ / integ-* owner
# (lk_lane). An owner name alone never counts, nor does LK_PRIORITY alone (M1)
lk_train() {
  [ "${LK_TRAIN:-0}" = 1 ] && return 0
  [ "${LK_PRIORITY:-0}" = 1 ] || return 1
  case $(lk_lane 2>/dev/null) in integ|integ-*) return 0 ;; esac
  return 1
}
# lk_quiet: the active quiet window as one line ("quiet window: <reason> until HH:MM"), or nothing; nothing for
# the window's own job (LK_QUIET_IGNORE=1) and for the merge train's gate and what it starts (LK_TRAIN=1)
lk_quiet() {
  local f="$HOME/.vmmate/locks/quiet" p e r st
  [ "${LK_QUIET_IGNORE:-0}" = 1 ] && return 0
  [ -f "$f" ] || return 0
  read -r p e r <"$f" 2>/dev/null
  st=$(sed -n 2p "$f" 2>/dev/null)
  case $p in ''|*[!0-9]*) p= ;; esac
  case $e in ''|*[!0-9]*) e= ;; esac
  [ -n "$e" ] && [ "$(date +%s)" -ge "$e" ] && return 0
  [ -n "$p" ] && ! lk_alive "$p" "$st" && return 0
  [ "${LK_TRAIN:-0}" = 1 ] && return 0
  echo "quiet window: ${r:-night FPS window}${e:+ until $(date -r "$e" +%H:%M)}"
}
# lk_train_gate [<lock>]: "train gate running (check.sh pid <pid>)" while <locks>/train-gate (line 1 "<pid> <start unix s>",
# line 2 the pid's start as lk_start prints it, optional line 3 "light-build ok" during check.sh's build phase;
# written by check.sh for the merge train's gate, LK_TRAIN=1, and removed by its exit trap) names a live pid, except
# nothing when <lock> is light-build and line 3 is "light-build ok"; nothing otherwise. A dead or reused pid's marker
# is stale: removed (put back when a new gate wrote its own meanwhile)
lk_train_gate() {
  local f="$HOME/.vmmate/locks/train-gate" c p st
  c=$(cat "$f" 2>/dev/null) || return 0
  read -r p _ <<<"$c"
  st=$(sed -n 2p <<<"$c")
  case $p in ''|*[!0-9]*) p= ;; esac
  if [ -n "$p" ] && lk_alive "$p" "$st"; then
    [ "${1:-}" = light-build ] && [ "$(sed -n 3p <<<"$c")" = "light-build ok" ] && return 0
    echo "train gate running (check.sh pid $p)"; return 0
  fi
  mv "$f" "$f.stale.$$" 2>/dev/null || return 0
  [ "$(cat "$f.stale.$$" 2>/dev/null)" = "$c" ] || mv "$f.stale.$$" "$f" 2>/dev/null
  rm -f "$f.stale.$$"
}
# lk_quiet_wait <what>: wait (LK_ADMIT_STEP s between looks) while lk_quiet names a window, for a taker that holds
# no lock (check.sh's gates, QR3); a WAIT line on stderr when it waited. 0 when the window is gone, 75 when it
# still holds at LK_MAX_WAIT (default 7200 s) or LK_DEADLINE, the earlier (lk_until lane-check).
lk_quiet_wait() {
  local why t0 until_t
  why=$(lk_quiet)
  [ -n "$why" ] || return 0
  t0=$(date +%s)
  until_t=$(lk_until lane-check)
  echo "WAIT  $1 ($why)" >&2
  while [ -n "$(lk_quiet)" ]; do
    if [ -n "$until_t" ] && [ "$(date +%s)" -ge "$until_t" ]; then
      echo "WAIT  $1 gave up after $(( $(date +%s) - t0 )) s of quiet window (LK_MAX_WAIT/LK_DEADLINE): not run" >&2
      return 75
    fi
    sleep "${LK_ADMIT_STEP:-10}" & wait $! 2>/dev/null
  done
  echo "INFO  $1 started after $(( $(date +%s) - t0 )) s of quiet window" >&2
}
# lk_admit <name> <until unix s or empty>: wait while lk_quiet or lk_pressure names a reason (LK_ADMIT_STEP s between
# looks, default 10). 0 admitted, 75 gave up at <until>. LK_ADMIT_S: seconds waited; LK_ADMIT_WHY: the
# first reason seen (empty when admitted at once).
lk_admit() {
  local why t0 u=${2:-} p0
  local press=1 gate=0
  LK_ADMIT_S=0 LK_ADMIT_WHY=
  case $1 in heavy-build|light-build|apps) ;; gpu-tests|lane-check) press=0 ;; *) return 0 ;; esac  # the quiet window only
  case $1 in heavy-build|light-build|lane-check) [ "${LK_TRAIN:-0}" = 1 ] || [ -n "${_lk_clamp:-}" ] || gate=1 ;; esac  # FLK2: wait while the train's gate runs
  # (bench-qos: _lk_clamp is with-lock.sh's own LK_QOS clamp, which it starts the command under; the taker stays off the P-cores)
  { [ "${LK_ADMIT:-1}" = 0 ] || [ "${LK_PRIORITY:-0}" = 1 ]; } && press=0
  t0=$(date +%s)
  while why=$(lk_quiet); { [ -z "$why" ] && [ "$gate" = 1 ] && why=$(lk_train_gate "$1"); }; { [ -z "$why" ] && [ "$press" = 1 ] && why=$(lk_pressure); }; [ -n "$why" ]; do
    # QR-SEEK: a queue-runner take that parks waits out the quiet marker as parked.<pid> (with-lock.sh's _lk_park), also
    # when the marker went up after its admission wait began; the time parked moves <until> back
    if [ -n "${_lk_park:-}" ] && [ -n "$(lk_quiet)" ]; then
      p0=$_lk_parked; "$_lk_park"
      [ -n "$u" ] && u=$(( u + _lk_parked - p0 ))
      continue
    fi
    [ -n "$LK_ADMIT_WHY" ] || { LK_ADMIT_WHY=$why; echo "lock: $1: waiting for admission ($why)" >&2; }
    LK_ADMIT_S=$(( $(date +%s) - t0 ))
    if [ -n "$u" ] && [ "$(date +%s)" -ge "$u" ]; then return 75; fi
    sleep "${LK_ADMIT_STEP:-10}" & wait $! 2>/dev/null
  done
  LK_ADMIT_S=$(( $(date +%s) - t0 ))
  return 0
}
# lk_reentrant <lock dir> <name>: 0 when this process may re-enter the lock (lk_acquire's rule: our
# environment carries the current token of one of its slots and that slot's holder, alive, is our
# ancestor)
lk_reentrant() {
  local var holder hst tok sd
  var=$(lk_var "$2")
  for sd in "$1" "$1".s[1-9]; do
    tok=$(cat "$sd/token" 2>/dev/null)
    [ -n "$tok" ] && [ "${!var:-}" = "$tok" ] || continue
    holder=$(cat "$sd/pid" 2>/dev/null); hst=$(cat "$sd/start" 2>/dev/null)
    [ -n "$holder" ] && lk_alive "$holder" "$hst" && lk_is_ancestor "$holder" && return 0
  done
  return 1
}
# Never hold one lock while waiting for another (2026-10-27: check.sh, run under with-lock.sh
# heavy-build, waited an hour in the gpu-tests queue and stalled 12 builders behind heavy-build).
# lk_suspend <lock dir> <name>: give back a lock an ancestor holds for us (re-entry: the with-lock.sh
# around us) before waiting for another one; 0 released (take it again with lk_resume), 1 not ours.
# Every slot carrying the token goes; LK_SUSP_SLOTS is how many, and lk_resume takes that many again.
# lk_resume <lock dir> <name> <sleep s>: take it again, queued like any taker (LK_PRIORITY applies),
# and export its new token as VMMATE_LOCK_<NAME> so nested takers re-enter it. The lock is then
# ours (this shell's pid; LK_TOKEN), so we release it ourselves (lk_release); the ancestor's own
# release finds another token and leaves it. lk_acquire's exit status.
lk_suspend() {
  local var sd c=0
  lk_reentrant "$1" "$2" || return 1
  var=$(lk_var "$2")
  for sd in "$1" "$1".s[1-9]; do [ "$(cat "$sd/token" 2>/dev/null)" = "${!var}" ] && c=$((c + 1)); done
  LK_SUSP_SLOTS=$c
  LK_TOKEN=${!var} lk_release "$1"
  return 0
}
lk_resume() {
  local var rc
  var=$(lk_var "$2")
  LK_SLOTS=${LK_SUSP_SLOTS:-1} lk_acquire "$1" "$2" "$3"; rc=$?
  [ "$rc" = 0 ] && export "$var=$LK_TOKEN"
  return "$rc"
}
# lk_release <lock dir>: remove each of its slots only while it still carries our token (LK_TOKEN)
lk_release() {
  local sd
  [ -n "${LK_TOKEN:-}" ] || return 0
  for sd in "$1" "$1".s[1-9]; do
    [ "$(cat "$sd/token" 2>/dev/null)" = "$LK_TOKEN" ] && rm -rf "$sd"
  done
  return 0
}
# lk_release_own <lock dir>: lk_release, limited to slots this shell created (pid $$): a stop between
# lk_acquire and the caller's own release trap must not give back an ancestor's re-entered lock
lk_release_own() {
  local sd
  [ -n "${LK_TOKEN:-}" ] || return 0
  for sd in "$1" "$1".s[1-9]; do
    [ "$(cat "$sd/pid" 2>/dev/null)" = "$$" ] && [ "$(cat "$sd/token" 2>/dev/null)" = "$LK_TOKEN" ] && rm -rf "$sd"
  done
  return 0
}
