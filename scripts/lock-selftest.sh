#!/bin/bash
# check.sh gate: scripts/with-lock.sh and scripts/lock-lib.sh (the host-lock protocol) in a throwaway
# HOME: nesting, token re-entry, a wrong token or a non-ancestor waits, release on exit and only while
# the token is ours, pid-less, dead and pid-reused holders taken over, and five concurrent takers of one
# dead lock never overlapping, first-come-first-served waiting (FIFO across shell and Python takers, no
# starvation by short-hold re-takers, dead/stale tickets skipped, stops leave the queue, LK_PRIORITY
# waiters ahead of normal ones but after the holder), colliding and
# failing renames retried, slots (heavy-build 2, gpu-tests 1; LK_SLOTS, FIFO by slots, mixed versions, slot 0 first), burst slots (41) and check.sh's hb_lend (42). Needs `timeout` (coreutils); without it the gate is skipped.
set -u
cd "$(dirname "$0")/.." || exit 1
if ! command -v timeout >/dev/null 2>&1; then
  echo "lock selftest: SKIPPED (no timeout command: brew install coreutils)"; exit 0
fi
# FLK2 train-67 fix: start from a clean lock environment. A check.sh --fast running this gate exports its lane-check
# token (a wrapper its heavy-build token and LK_PRIORITY); case 43 read the inherited token as a slot of its own
for v in $(compgen -e); do case $v in LK_*|VMMATE_LOCK_*|VMMATE_CHECK_*) unset "$v" ;; esac; done
WL="$PWD/scripts/with-lock.sh"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
export HOME=$T LK_NOPID_S=10 LK_SLEEP=0.2
export LK_ADMIT=0  # host admission (load, memory) would make the timings below depend on the host; 38 tests it
# FLK2: a fake healthy host for every take (admission and burst headroom never read the live load, memory or
# swap: the gate failed 38 at load 25-43); 38 and 41 set exact fake values where they test them
export LK_FAKE_LOAD1=0 LK_FAKE_MEMFREE=100 LK_FAKE_SWAPGROW=0
unset LK_PRIORITY LK_TRAIN VMMATE_LANE  # check.sh exports them; the tests set them per taker (23, 40)
export LK_HEAVY_MAX_SLOTS=2  # burst slots depend on the host's load; 41 tests them with headroom pinned
unset LK_NSLOTS_HEAVY_BUILD LK_BURST_LOAD LK_BURST_FREE LK_BURST_SWAP_MB LK_BURST_GAP LK_BURST_STEP
L="$T/.vmmate/locks"
fails=0
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; fails=$((fails + 1)); }
. scripts/lock-lib.sh

# 1. nested with-lock.sh runs inside the held lock (no deadlock), the lock is released after
out=$(timeout 20 "$WL" t1 "$WL" t1 bash -c 'echo inner'); rc=$?
[ "$rc" = 0 ] && [ "$out" = inner ] && [ ! -e "$L/t1" ] && ok "nested with-lock" || bad "nested with-lock (rc $rc, out '$out')"

# 2. gpu_gate's lk_acquire under with-lock.sh re-enters (10) and leaves the wrapper's lock alone
rc=$(timeout 20 "$WL" gpu-tests bash -c '. scripts/lock-lib.sh; lk_acquire "$HOME/.vmmate/locks/gpu-tests" gpu-tests 0.2; echo $?')
[ "$rc" = 10 ] && [ ! -e "$L/gpu-tests" ] && ok "lk_acquire re-entry under with-lock" || bad "lk_acquire re-entry (got '$rc')"

# 3. a wrong token in the environment of a descendant waits
timeout 20 "$WL" t3 bash -c 'VMMATE_LOCK_T3=wrong timeout 1 "$0" t3 true' "$WL"; rc=$?
[ "$rc" = 124 ] && ok "wrong token waits" || bad "wrong token (rc $rc)"

# 4. the right token in a non-descendant (a sibling that copied it) waits
"$WL" t4 sleep 3 & h=$!
for _ in $(seq 1 30); do [ -s "$L/t4/token" ] && break; sleep 0.1; done
tok4=$(cat "$L/t4/token" 2>/dev/null)
if [ -z "$tok4" ]; then
  bad "copied token: the holder's lock has no token"
else
  VMMATE_LOCK_T4=$tok4 timeout 1 "$WL" t4 true; rc=$?
  [ "$rc" = 124 ] && ok "copied token in a non-descendant waits" || bad "non-descendant (rc $rc)"
fi
wait "$h"

# 5. released when the command fails; released only while the token is still ours
timeout 10 "$WL" t5 false; rc=$?
[ "$rc" = 1 ] && [ ! -e "$L/t5" ] && ok "released after a failing command" || bad "release on failure (rc $rc)"
timeout 10 "$WL" t5 bash -c 'echo someone-else > "$HOME/.vmmate/locks/t5/token"'
[ -d "$L/t5" ] && ok "a lock whose token changed is not released" || bad "released a lock that was no longer ours"
rm -rf "$L/t5"

# 6. a fresh pid-less lock (an older protocol's leftover) is waited for; older than LK_NOPID_S taken over
mkdir -p "$L/t6"; echo x > "$L/t6/token"
timeout 1 "$WL" t6 true; rc=$?
[ "$rc" = 124 ] && ok "fresh pid-less lock waits" || bad "fresh pid-less lock (rc $rc)"
touch -t 200001010000 "$L/t6"
timeout 15 "$WL" t6 true 2>/dev/null; rc=$?
[ "$rc" = 0 ] && ok "old pid-less lock taken over" || bad "pid-less takeover (rc $rc)"

# 7. a live pid with another start time (the holder's pid reused) is taken over
mkdir -p "$L/t7"; echo $$ > "$L/t7/pid"; echo "Thu Jan 1 00:00:00 1970" > "$L/t7/start"; echo x > "$L/t7/token"
timeout 15 "$WL" t7 true 2>/dev/null; rc=$?
[ "$rc" = 0 ] && ok "reused holder pid taken over" || bad "reused pid (rc $rc)"

# 7b. a holder in one locale and time zone is alive for a waiter in another (start time pinned to C/UTC)
LC_ALL=C TZ=UTC0 "$WL" t7b sleep 3 & h=$!
for _ in $(seq 1 30); do [ -s "$L/t7b/start" ] && break; sleep 0.1; done
LC_ALL=de_DE.UTF-8 LANG=de_DE.UTF-8 TZ=Pacific/Auckland timeout 1 "$WL" t7b true; rc=$?
wait "$h"
[ "$rc" = 124 ] && ok "holder in another locale/time zone is waited for" || bad "locale/TZ holder taken over (rc $rc)"

# 7c. <lock>.new.<pid> of a dead taker is cleaned up
gone=$(sh -c 'echo $$')  # a pid that has ended (killing a just-forked child could run our EXIT trap in it)
mkdir -p "$L/t7c.new.$gone" "$L/t7c.takeover.new.$gone" "$L/t7c.takeover.dead.$gone"
timeout 10 "$WL" t7c true; rc=$?
[ "$rc" = 0 ] && [ ! -e "$L/t7c.new.$gone" ] && [ ! -e "$L/t7c.takeover.new.$gone" ] && [ ! -e "$L/t7c.takeover.dead.$gone" ] \
  && ok "dead takers' .new/.takeover leftovers removed" || bad "leftovers (rc $rc)"

# 7d. dropping a takeover mutex that is another live taker's puts it back untouched
sleep 20 & other=$!
mkdir -p "$L/t9.takeover"; echo "$other" > "$L/t9.takeover/pid"
lk_drop_mutex "$L/t9.takeover"
[ "$(cat "$L/t9.takeover/pid" 2>/dev/null)" = "$other" ] && ! ls -d "$L"/t9.takeover.dead.* >/dev/null 2>&1 \
  && ok "another taker's mutex is put back" || bad "another taker's mutex was not put back"
kill "$other"; wait "$other" 2>/dev/null; rm -rf "$L/t9.takeover"

# 8. five concurrent takers of one dead lock: one at a time
sleep 60 & dead=$!; deadst=$(lk_start "$dead"); kill "$dead"; wait "$dead" 2>/dev/null
mkdir -p "$L/t8"; echo "$dead" > "$L/t8/pid"; echo "$deadst" > "$L/t8/start"; echo x > "$L/t8/token"
: > "$T/holders"
for _ in 1 2 3 4 5; do
  "$WL" t8 bash -c 'echo "in $$" >> "$0"; sleep 0.3; echo "out $$" >> "$0"' "$T/holders" 2>/dev/null &
done
wait
inside=0; max=0
while read -r ev _; do
  if [ "$ev" = in ]; then inside=$((inside + 1)); else inside=$((inside - 1)); fi
  [ "$inside" -gt "$max" ] && max=$inside
done < "$T/holders"
n=$(grep -c '^in ' "$T/holders")
[ "$max" = 1 ] && [ "$n" = 5 ] && ok "concurrent takeover of a dead lock: one holder at a time" \
  || bad "concurrent takeover (max holders $max, runs $n)"
ls "$L" | grep -E '\.(new|takeover)' && bad "temporary lock dirs left" || ok "no temporary lock dirs left"

# 9-12. bounded runs and stops (2026-10-17: a runner ignoring its stop held gpu-tests for 11 hours).
# Fake hung children only: nothing here touches the GPU. Pids recorded and stopped by pid.
cat > "$T/deaf.py" <<'EOF'
import os, signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
open(sys.argv[1], "w").write(str(os.getpid()))
time.sleep(60)
EOF
gone() { ! kill -0 "$1" 2>/dev/null; }
# 9. LK_TIMEOUT with a child that ignores SIGTERM under gpu-tests: not killed, host marked gpu-blocked,
#    lock released, with-lock ends after timeout + grace
rm -f "$L/gpu-blocked"
t0=$SECONDS
LK_TIMEOUT=2 LK_GRACE=2 timeout 30 "$WL" gpu-tests python3 -I "$T/deaf.py" "$T/deaf9.pid" 2>/dev/null; rc=$?
el=$((SECONDS - t0)); d9=$(cat "$T/deaf9.pid" 2>/dev/null)
[ "$rc" = 124 ] && [ "$el" -le 10 ] && [ ! -e "$L/gpu-tests" ] && [ -s "$L/gpu-blocked" ] && [ -n "$d9" ] && kill -0 "$d9" 2>/dev/null \
  && ok "LK_TIMEOUT: a deaf gpu-tests command is left running, host blocked, lock released (${el} s)" \
  || bad "LK_TIMEOUT deaf gpu command (rc $rc, ${el} s, lock $(ls "$L" | tr '\n' ' '), pid ${d9:-none})"
[ -n "$d9" ] && kill -KILL "$d9" 2>/dev/null
rm -f "$L/gpu-blocked"
# 10. LK_TIMEOUT with a child that ends on SIGTERM: ended, no block, lock released
"$WL" gpu-tests true  # warm
t0=$SECONDS
LK_TIMEOUT=1 LK_GRACE=5 timeout 30 "$WL" gpu-tests python3 -I -c 'import os,sys,time; open(sys.argv[1],"w").write(str(os.getpid())); time.sleep(60)' "$T/c10.pid" 2>/dev/null; rc=$?
el=$((SECONDS - t0)); c10=$(cat "$T/c10.pid" 2>/dev/null)
[ "$rc" = 124 ] && [ "$el" -le 6 ] && [ ! -e "$L/gpu-tests" ] && [ ! -e "$L/gpu-blocked" ] && [ -n "$c10" ] && gone "$c10" \
  && ok "LK_TIMEOUT: command stopped, lock released, no block (${el} s)" || bad "LK_TIMEOUT stop (rc $rc, ${el} s)"
# 11. SIGTERM to with-lock under another lock: forwarded, a deaf child is SIGKILLed after LK_GRACE
LK_GRACE=2 "$WL" t11 python3 -I "$T/deaf.py" "$T/deaf11.pid" 2>/dev/null & h=$!
for _ in $(seq 1 50); do [ -s "$T/deaf11.pid" ] && break; sleep 0.1; done
t0=$SECONDS; kill -TERM "$h"; wait "$h"; rc=$?; el=$((SECONDS - t0)); d11=$(cat "$T/deaf11.pid" 2>/dev/null)
sleep 0.3
[ "$rc" = 143 ] && [ "$el" -le 5 ] && [ ! -e "$L/t11" ] && [ -n "$d11" ] && gone "$d11" \
  && ok "SIGTERM: deaf command of a non-GPU lock killed after the grace (${el} s)" || bad "SIGTERM grace (rc $rc, ${el} s)"
[ -n "$d11" ] && kill -KILL "$d11" 2>/dev/null
# 12. the incident: a runner under with-lock gpu-tests re-enters GpuLock and blocks on a controller that
#     never answers; SIGTERM to with-lock ends it within seconds (bounded rpc, stop-aware), lock released
cat > "$T/mute-mcp.py" <<'EOF'
import json, sys, time
open(sys.argv[1], "w").write("up")
for line in sys.stdin:
    m = json.loads(line)
    if m["method"] == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": {}}), flush=True)
    else:
        time.sleep(3600)  # never answers (a hung env_create)
EOF
cat > "$T/runner.py" <<'EOF'
import os, sys
sys.path.insert(0, sys.argv[1])
import compat, unitrun
unitrun.install_handlers()
with unitrun.GpuLock(max_wait_s=10) as lk:
    s = compat.Session("openwine", os.devnull, timeout=600, stop=unitrun.stopping,
                       argv=[sys.executable, "-I", sys.argv[2], sys.argv[3]])
    try:
        s.call("env_create", base="x")
    except compat.SessionError as e:
        print("runner:", e)
    finally:
        s.close()
sys.exit(3 if unitrun.stopping() else 1)
EOF
rm -f "$T/mcp12.up"
"$WL" gpu-tests python3 -I "$T/runner.py" "$PWD/scripts" "$T/mute-mcp.py" "$T/mcp12.up" > "$T/runner12.out" 2>&1 & h=$!
for _ in $(seq 1 100); do [ -s "$T/mcp12.up" ] && break; sleep 0.1; done
sleep 1
t0=$SECONDS; kill -TERM "$h"; wait "$h"; rc=$?; el=$((SECONDS - t0))
mute=$(pgrep -f "$T/mute-mcp.py" 2>/dev/null)
[ "$rc" = 143 ] && [ "$el" -le 15 ] && [ ! -e "$L/gpu-tests" ] && [ ! -e "$L/gpu-blocked" ] && [ -z "$mute" ] \
  && grep -q 'stopped while waiting' "$T/runner12.out" \
  && ok "SIGTERM ends a runner blocked on its controller (${el} s), lock released" \
  || { bad "runner blocked on its controller (rc $rc, ${el} s, mcp left: ${mute:-none})"; cat "$T/runner12.out"; }
[ -n "$mute" ] && kill -KILL $mute 2>/dev/null

# 13. package.sh's gpu_lock/gpu_unlock follow the protocol (gpu-health.py stubbed: no GPU)
mkdir -p "$T/pkg/scripts"; cp scripts/lock-lib.sh "$T/pkg/scripts/"
printf 'import sys; sys.exit(0)\n' > "$T/pkg/scripts/gpu-health.py"
sed -n '/^gpu_lock() {/,/^gpu_unlock() {.*}$/p' scripts/package.sh > "$T/pkg/fns.sh"
out=$(timeout 20 bash -c 'die() { echo "die: $*"; exit 9; }; ROOT=$1; . "$1/fns.sh"
  gpu_lock >/dev/null; [ -s "$HOME/.vmmate/locks/gpu-tests/token" ] || exit 3
  [ "$(cat "$HOME/.vmmate/locks/gpu-tests/token")" = "$VMMATE_LOCK_GPU_TESTS" ] || exit 4
  gpu_unlock; [ ! -e "$HOME/.vmmate/locks/gpu-tests" ] || exit 5; echo fine' _ "$T/pkg"); rc=$?
[ "$rc" = 0 ] && [ "$out" = fine ] && ok "package.sh gpu_lock: token lock, released" || bad "package.sh gpu_lock (rc $rc, $out)"
out=$(timeout 20 "$WL" gpu-tests bash -c 'die() { echo "die: $*"; exit 9; }; ROOT=$1; . "$1/fns.sh"
  gpu_lock >/dev/null; gpu_unlock; [ -e "$HOME/.vmmate/locks/gpu-tests" ] && echo kept' _ "$T/pkg"); rc=$?
[ "$rc" = 0 ] && [ "$out" = kept ] && [ ! -e "$L/gpu-tests" ] && ok "package.sh gpu_lock re-enters under with-lock, leaves the wrapper's lock" \
  || bad "package.sh re-entry (rc $rc, $out)"
# 14. x86-coverage.py's gpu_locked: unitrun.GpuLock (re-entrant, token to fn), released; a live holder
#     we cannot signal (EPERM, launchd) is never taken for dead
cat > "$T/x86cov.py" <<'EOF'
import importlib.util, os, subprocess, sys
spec = importlib.util.spec_from_file_location("x86cov", sys.argv[1] + "/scripts/x86-coverage.py")
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
real = subprocess.run
m.subprocess.run = lambda argv, *a, **k: real(["true"]) if "gpu-health.py" in " ".join(argv) else real(argv, *a, **k)
lock = os.path.expanduser("~/.vmmate/locks/gpu-tests")
seen = m.gpu_locked(lambda: (os.path.isdir(lock), open(lock + "/token").read().strip() == os.environ.get("VMMATE_LOCK_GPU_TESTS")))
assert seen == (True, True), seen
assert not os.path.exists(lock) and "VMMATE_LOCK_GPU_TESTS" not in os.environ
os.makedirs(lock); open(lock + "/pid", "w").write("1\n"); open(lock + "/token", "w").write("x\n")
import unitrun
unitrun.GpuLock.__init__.__defaults__ = (2, 15, 0.2)  # bounded wait for the test
try:
    m.gpu_locked(lambda: None); raise SystemExit("took a live (EPERM) holder's lock")
except TimeoutError:
    pass
assert open(lock + "/pid").read().strip() == "1"
print("fine")
EOF
out=$(timeout 60 python3 -I "$T/x86cov.py" "$PWD" 2>&1 | tail -1); rm -rf "$L/gpu-tests"
[ "$out" = fine ] && ok "x86-coverage.py gpu_locked: shared protocol, EPERM holder waited for" || bad "x86-coverage gpu_locked ($out)"

# 15. SIGINT to with-lock reaches the command (sent as SIGTERM: a background command starts with
#     SIGINT ignored); 16. gpu-tests is refused while the host is marked gpu-blocked
# (with-lock.sh itself started with SIGINT at its default, as from a terminal: a background job of
# this script would inherit it ignored, and bash cannot trap a signal ignored on entry)
python3 -I -c 'import os,signal,sys; signal.signal(signal.SIGINT, signal.SIG_DFL); os.execv(sys.argv[1], sys.argv[1:])' \
  "$WL" t15 python3 -I -c 'import os,sys,time; open(sys.argv[1],"w").write(str(os.getpid())); time.sleep(60)' "$T/c15.pid" 2>/dev/null & h=$!
for _ in $(seq 1 50); do [ -s "$T/c15.pid" ] && break; sleep 0.1; done
t0=$SECONDS; kill -INT "$h"; wait "$h"; rc=$?; el=$((SECONDS - t0)); c15=$(cat "$T/c15.pid" 2>/dev/null)
[ "$rc" = 130 ] && [ "$el" -le 3 ] && [ -n "$c15" ] && gone "$c15" && [ ! -e "$L/t15" ] \
  && ok "SIGINT ends the command promptly (${el} s)" || bad "SIGINT (rc $rc, ${el} s)"
[ -n "$c15" ] && kill -KILL "$c15" 2>/dev/null
echo "test block" > "$L/gpu-blocked"
timeout 10 "$WL" gpu-tests true 2>/dev/null; rc=$?
LK_IGNORE_GPU_BLOCKED=1 timeout 10 "$WL" gpu-tests true 2>/dev/null; rc2=$?
timeout 10 "$WL" t16 true 2>/dev/null; rc3=$?
rm -f "$L/gpu-blocked"
[ "$rc" = 75 ] && [ "$rc2" = 0 ] && [ "$rc3" = 0 ] && ok "gpu-tests refused while gpu-blocked (override works, other locks unaffected)" \
  || bad "gpu-blocked refusal (rc $rc / $rc2 / $rc3)"

# 17-22. first come, first served (the ticket queue <locks>/.<name>.queue, lock-lib.sh header).
# Pids recorded and stopped by pid; nothing here touches the GPU (gpu-tests is only a name here).
qn() { ls "$L/.$1.queue" 2>/dev/null | grep -c '^[0-9]'; }
waitq() { for _ in $(seq 1 100); do [ "$(qn "$1")" -ge "$2" ] && return 0; sleep 0.05; done; return 1; }
held() { for _ in $(seq 1 100); do [ -s "$L/$1/token" ] && return 0; sleep 0.05; done; return 1; }
# sect_cut: check.sh's GPU section cut out of it (24, 47): its state and gpu_section_exit (above check.sh's EXIT trap),
# then gpu_section_begin and gpu_section_end
sect_cut() {
  awk '/^GPU_TOK= GPU_OWN=/{p=1} p{print} p&&/^gpu_section_exit\(\) \{/{e=1} e&&/^}/{exit}' scripts/check.sh
  awk '/^gpu_section_begin\(\) \{/{p=1} p{print} p&&/^gpu_section_end\(\) \{/{e=1} e&&/^}/{exit}' scripts/check.sh
}
cat > "$T/pywait.py" <<'EOF'
import os, sys, time
sys.path.insert(0, sys.argv[1])
import unitrun
with unitrun.GpuLock(max_wait_s=60, sleep_s=0.2):
    open(sys.argv[2], "a").write(sys.argv[3] + "\n")
    time.sleep(float(sys.argv[4]) if len(sys.argv) > 4 else 0.1)
EOF
# 17. FIFO under contention, shell and Python (GpuLock) waiters interleaved on one lock
: > "$T/order17"
"$WL" gpu-tests sleep 60 & h=$!  # ended by TERM once all are queued (passed on, lock released)
held gpu-tests
w17=
for i in 1 2 3 4 5; do
  if [ $((i % 2)) = 0 ]; then python3 -I "$T/pywait.py" "$PWD/scripts" "$T/order17" "$i" & else
    "$WL" gpu-tests bash -c 'echo "$1" >> "$0"; sleep 0.1' "$T/order17" "$i" & fi
  w17="$w17 $!"
  waitq gpu-tests "$i" || bad "FIFO: waiter $i never queued"
done
kill -TERM "$h"; wait "$h"; for p in $w17; do wait "$p"; done
got=$(tr '\n' ' ' < "$T/order17")
[ "$got" = "1 2 3 4 5 " ] && [ "$(qn gpu-tests)" = 0 ] && ok "FIFO: five queued waiters (shell and Python) served in arrival order" \
  || bad "FIFO order (got '$got', tickets left $(qn gpu-tests))"

# 18. a taker re-taking the lock in short holds cannot starve a waiter (2026-10-25: 55+ minutes):
#     a shell hammer, then a Python (GpuLock) hammer holding 0.3 s and re-taking at once; a waiter polling
#     every second gets the lock while the hammer still runs (before the queue it mostly timed out)
hammer_sh() { local end=$((SECONDS + 40)); while [ "$SECONDS" -lt "$end" ] && [ ! -e "$T/stop18" ]; do "$WL" "$1" sleep 0.3; done; }
cat > "$T/pyhammer.py" <<'EOF'
import os, sys, time
sys.path.insert(0, sys.argv[1])
import unitrun
end = time.monotonic() + 40
while time.monotonic() < end and not os.path.exists(sys.argv[2]):
    with unitrun.GpuLock(max_wait_s=60, sleep_s=0.2):
        time.sleep(0.3)  # re-taken at once after each release (in-process)
EOF
for kind in sh py; do
  if [ "$kind" = sh ]; then hammer_sh gpu-tests & hm=$!; else python3 -I "$T/pyhammer.py" "$PWD/scripts" "$T/stop18" & hm=$!; fi
  held gpu-tests; sleep 0.5
  t0=$SECONDS
  LK_SLEEP=1 timeout 6 "$WL" gpu-tests true; rc=$?
  el=$((SECONDS - t0)); kill -0 "$hm" 2>/dev/null; still=$?
  touch "$T/stop18"; wait "$hm"; rm -f "$T/stop18"
  [ "$rc" = 0 ] && [ "$still" = 0 ] && ok "a short-hold $kind hammer does not starve a waiter (${el} s)" \
    || bad "$kind hammer starved the waiter (rc $rc, ${el} s, hammer still running: $([ "$still" = 0 ] && echo yes || echo no))"
done

# 19. takers colliding in the same instant never exit (8 takers x 8 runs), and a transient rename
#     failure (python3 failing twice) is retried; a persistent one ends after LK_ERR_TRIES tries
: > "$T/err19"
for _ in 1 2 3 4 5 6 7 8; do
  ( for _ in 1 2 3 4 5 6 7 8; do "$WL" t19 true || echo "exit $?" >> "$T/err19"; done ) 2>>"$T/err19" &
done
wait
[ ! -s "$T/err19" ] && [ ! -e "$L/t19" ] && [ "$(qn t19)" = 0 ] && ok "64 colliding takes: none exited, nothing left" \
  || { bad "colliding takers"; head -5 "$T/err19"; }
mkdir -p "$T/fakebin"; real_py=$(command -v python3)
cat > "$T/fakebin/python3" <<EOF
#!/bin/bash
# fails a rename the first \$FAILS times (counted in $T/fails19), else the real python3
case "\$*" in *os.rename*)
  n=\$(cat "$T/fails19" 2>/dev/null || echo 0)
  if [ "\$n" -lt "\$FAILS" ]; then echo \$((n + 1)) > "$T/fails19"; exit 3; fi ;;
esac
exec "$real_py" "\$@"
EOF
chmod +x "$T/fakebin/python3"
rm -f "$T/fails19"; FAILS=2 PATH="$T/fakebin:$PATH" timeout 20 "$WL" t19b true 2>"$T/err19b"; rc=$?
rm -f "$T/fails19"; FAILS=999 LK_ERR_TRIES=3 PATH="$T/fakebin:$PATH" timeout 20 "$WL" t19c true 2>/dev/null; rc2=$?
[ "$rc" = 0 ] && [ "$(grep -c 'rename failed' "$T/err19b")" = 2 ] && [ "$rc2" = 1 ] && [ ! -e "$L/t19b" ] \
  && ok "a transient rename failure is retried, a persistent one ends the wait" \
  || bad "rename retry (rc $rc, persistent rc $rc2, $(cat "$T/err19b"))"

# 20. a SIGKILLed waiter does not block the queue; a dead, pid-reused, pid-less (old) or untouched
#     ticket ahead is skipped and removed, a fresh pid-less one is waited for
"$WL" t20 sleep 60 & h=$!
held t20
"$WL" t20 true & k=$!
waitq t20 1
"$WL" t20 true & w=$!
waitq t20 2
kill -KILL "$k"; wait "$k" 2>/dev/null
t0=$SECONDS; kill -TERM "$h"; wait "$h"; wait "$w"; rc=$?; el=$((SECONDS - t0))
[ "$rc" = 0 ] && [ "$el" -le 3 ] && [ "$(qn t20)" = 0 ] && ok "a killed waiter's ticket is skipped (${el} s)" \
  || bad "killed waiter blocked the queue (rc $rc, ${el} s, tickets $(qn t20))"
Q="$L/.t20.queue"
sleep 30 & live=$!; livest=$(lk_start "$live")
printf '%s\nThu Jan 1 00:00:00 1970\n' $$ > "$Q/0000000001.000000001.$$"           # pid reused
printf '%s\n%s\n' "$live" "$livest" > "$Q/0000000001.000000002.$live"; touch -t 200001010000 "$Q/0000000001.000000002.$live"  # untouched
: > "$Q/0000000001.000000003.1"; touch -t 200001010000 "$Q/0000000001.000000003.1"  # no pid, old
timeout 10 "$WL" t20 true; rc=$?
[ "$rc" = 0 ] && [ "$(qn t20)" = 0 ] && ok "pid-reused, untouched and old pid-less tickets skipped" \
  || bad "stale tickets (rc $rc, left: $(ls "$Q" | tr '\n' ' '))"
printf '%s\n%s\n' "$live" "$livest" > "$Q/0000000001.000000004.$live"            # live and touched
timeout 2 "$WL" t20 true; rc=$?
: > "$Q/0000000001.000000005.2"                                                     # no pid, fresh
rm -f "$Q/0000000001.000000004.$live"
timeout 2 "$WL" t20 true; rc2=$?
kill "$live"; wait "$live" 2>/dev/null; rm -f "$Q"/0*
[ "$rc" = 124 ] && [ "$rc2" = 124 ] && ok "a live waiter's ticket and a fresh pid-less one are waited for" \
  || bad "live/fresh tickets (rc $rc / $rc2)"
# 20b. malformed queue entries (an overlong pid, a non-file named like a ticket, a dead waiter's
#      .tmp.<pid>) neither crash nor block the shell and Python takers
gone=$(sh -c 'echo $$')  # a pid that has ended (killing a just-forked child could run our EXIT trap in it)
QG="$L/.gpu-tests.queue"; mkdir -p "$QG"
for side in sh py; do
  printf '99999999999999999999\nx\n' > "$QG/0000000001.000000001.9"; touch -t 200001010000 "$QG/0000000001.000000001.9"
  mkfifo "$QG/0000000001.000000002.9" 2>/dev/null
  : > "$QG/.tmp.$gone"
  if [ "$side" = sh ]; then timeout 10 "$WL" gpu-tests true; rc=$?
  else timeout 20 python3 -I "$T/pywait.py" "$PWD/scripts" "$T/out20b" py 0; rc=$?; fi
  [ "$rc" = 0 ] && [ ! -e "$QG/0000000001.000000001.9" ] && [ ! -e "$QG/.tmp.$gone" ] \
    && ok "malformed queue entries skipped ($side)" || bad "malformed queue entries ($side: rc $rc, left $(ls -A "$QG" | tr '\n' ' '))"
  rm -f "$QG"/0* "$QG/.tmp.$gone"
done

# 21. SIGTERM and SIGINT to a queued with-lock.sh: it ends at once (despite LK_SLEEP=5) and its ticket
#     goes; SIGTERM to a holder releases the lock to the next queued waiter
"$WL" t21 sleep 60 & h=$!
held t21
LK_SLEEP=5 "$WL" t21 true & w=$!
LK_SLEEP=5 python3 -I -c 'import os,signal,sys; signal.signal(signal.SIGINT, signal.SIG_DFL); os.execv(sys.argv[1], sys.argv[1:])' \
  "$WL" t21 true & wi=$!
waitq t21 2; sleep 0.3
t0=$SECONDS; kill -TERM "$w"; wait "$w"; rc=$?; kill -INT "$wi"; wait "$wi"; rci=$?; el=$((SECONDS - t0))
[ "$rc" = 143 ] && [ "$rci" = 130 ] && [ "$el" -le 2 ] && [ "$(qn t21)" = 0 ] && ok "SIGTERM/SIGINT end a queued waiter at once, ticket removed (${el} s)" \
  || bad "queued waiter stop (rc $rc / $rci, ${el} s, tickets $(qn t21))"
"$WL" t21 true & w=$!
waitq t21 1
t0=$SECONDS; kill -TERM "$h"; wait "$h"; rc=$?; wait "$w"; rc2=$?; el=$((SECONDS - t0))
[ "$rc" = 143 ] && [ "$rc2" = 0 ] && [ "$el" -le 3 ] && [ ! -e "$L/t21" ] && ok "SIGTERM to a holder hands the lock to the queued waiter (${el} s)" \
  || bad "holder SIGTERM hand-over (rc $rc / $rc2, ${el} s)"

# 23. priority (LK_PRIORITY=1, the merge gate): two normal waiters (shell, Python) queue first, then two
#     priority waiters (shell, Python); the holder keeps the lock until it ends (not pre-empted), then
#     the priority waiters go first in their own arrival order, then the normal ones in theirs
: > "$T/order23"
"$WL" gpu-tests sleep 60 & h=$!
held gpu-tests
w23=
"$WL" gpu-tests bash -c 'echo "$1" >> "$0"; sleep 0.1' "$T/order23" n1 & w23="$w23 $!"; waitq gpu-tests 1
python3 -I "$T/pywait.py" "$PWD/scripts" "$T/order23" n2 & w23="$w23 $!"; waitq gpu-tests 2
LK_PRIORITY=1 "$WL" gpu-tests bash -c 'echo "$1" >> "$0"; sleep 0.1' "$T/order23" p1 & w23="$w23 $!"; waitq gpu-tests 3
LK_PRIORITY=1 python3 -I "$T/pywait.py" "$PWD/scripts" "$T/order23" p2 & w23="$w23 $!"; waitq gpu-tests 4
np=$(ls "$L/.gpu-tests.queue" | grep -cE '^0[0-9]{10}\.[0-9]{9}\.[0-9]+$')
sleep 1  # every waiter has tried a few times: none may take a held lock
holder=$(cat "$L/gpu-tests/pid" 2>/dev/null)
kill -TERM "$h"; wait "$h"; for p in $w23; do wait "$p"; done
got=$(tr '\n' ' ' < "$T/order23")
[ "$np" = 2 ] && [ "$holder" = "$h" ] && [ "$got" = "p1 p2 n1 n2 " ] && [ "$(qn gpu-tests)" = 0 ] \
  && ok "priority waiters go after the holder, before older normal waiters, FIFO among themselves" \
  || bad "priority order (got '$got', priority tickets $np, holder ${holder:-none} vs $h, tickets left $(qn gpu-tests))"
# 23b. a priority waiter whose ticket was removed queues again as priority
"$WL" t23 sleep 60 & h=$!
held t23
LK_PRIORITY=1 "$WL" t23 true & w=$!
waitq t23 1
first=$(ls "$L/.t23.queue" | grep '^[0-9]')
rm -f "$L/.t23.queue/$first"
again=
for _ in $(seq 1 100); do again=$(ls "$L/.t23.queue" | grep '^[0-9]'); [ -n "$again" ] && break; sleep 0.05; done
kill -TERM "$h"; wait "$h"; wait "$w"; rc=$?
case $first in 0??????????.*) p1=1 ;; *) p1=0 ;; esac
case $again in 0??????????.*) p2=1 ;; *) p2=0 ;; esac
[ "$rc" = 0 ] && [ "$p1" = 1 ] && [ "$p2" = 1 ] && [ "$again" != "$first" ] && ok "a removed priority ticket re-queues as priority" \
  || bad "priority re-queue (rc $rc, first '$first', again '$again')"

# 24. check.sh's GPU section (its own functions, cut out of check.sh) under `with-lock.sh heavy-build`
#     with LK_PRIORITY=1: while it waits for a held gpu-tests it holds no heavy-build (a builder takes
#     it at once); at the section's end it takes heavy-build again ahead of an older normal waiter
#     (after the builder holding it), nested takers re-enter it, and nothing is left on exit
export LK_NSLOTS_HEAVY_BUILD=1 LK_HEAVY_MAX_SLOTS=1  # this test's order assumes one heavy-build slot (slots: 27-30)
# (and no burst slot: with the file-wide LK_HEAVY_MAX_SLOTS=2 a 1-slot lock bursts to 2 at host load < 8)
sect_cut >"$T/sect.sh"
: > "$T/order24"; rm -f "$T/s24.begun" "$T/s24.go" "$T/s24.res" "$T/b24"
"$WL" gpu-tests sleep 60 & g=$!
held gpu-tests
LK_PRIORITY=1 "$WL" heavy-build bash -c '. scripts/lock-lib.sh; fail=0; . "$0/sect.sh"; trap gpu_section_exit EXIT
  gpu_section_begin; [ "$GPU_OWN" = 1 ] && [ "$HB_SUSP" = 1 ] && touch "$0/s24.begun"
  for _ in $(seq 1 200); do [ -e "$0/s24.go" ] && break; sleep 0.05; done
  gpu_section_end; echo outer >> "$0/order24"
  timeout 5 "$1" heavy-build true || fail=$((fail + 10))
  [ -n "$HB_TOK" ] && [ "$(cat "$HOME/.vmmate/locks/heavy-build/token")" = "$VMMATE_LOCK_HEAVY_BUILD" ] || fail=$((fail + 100))
  echo "$fail" > "$0/s24.res"' "$T" "$WL" & o=$!
waitq gpu-tests 1
# the builder holds heavy-build until the section's priority re-take is queued (FLK2: a fixed 4 s hold ran out at load
# 49, so the older normal waiter c got it first); 30 s bound: a section that never queues fails the order
"$WL" heavy-build bash -c 'echo b >> "$0/order24"; touch "$0/b24"
  for _ in $(seq 1 600); do ls "$HOME/.vmmate/locks/.heavy-build.queue" | grep -q "^0[0-9]\{10\}\." && break; sleep 0.05; done' "$T" & b=$!
for _ in $(seq 1 60); do [ -e "$T/b24" ] && break; sleep 0.05; done
[ -e "$T/b24" ]; free=$?
"$WL" heavy-build bash -c 'echo c >> "$0/order24"' "$T" & c=$!
waitq heavy-build 1
kill -TERM "$g"; wait "$g"
for _ in $(seq 1 100); do [ -e "$T/s24.begun" ] && break; sleep 0.05; done
touch "$T/s24.go"
wait "$o"; rc=$?; wait "$b"; wait "$c"
got=$(tr '\n' ' ' < "$T/order24"); res=$(cat "$T/s24.res" 2>/dev/null)
[ "$free" = 0 ] && [ -e "$T/s24.begun" ] && [ "$rc" = 0 ] && [ "$res" = 0 ] && [ "$got" = "b outer c " ] \
  && [ ! -e "$L/heavy-build" ] && [ ! -e "$L/gpu-tests" ] && [ "$(qn heavy-build)" = 0 ] && [ "$(qn gpu-tests)" = 0 ] \
  && ok "GPU section: heavy-build given back while waiting for gpu-tests, re-taken with priority, nothing left" \
  || bad "GPU section (builder got heavy-build: $([ "$free" = 0 ] && echo yes || echo no), begun: $([ -e "$T/s24.begun" ] && echo yes || echo no), rc $rc, res '${res}', order '$got', left $(ls -A "$L" | tr '\n' ' '))"

unset LK_NSLOTS_HEAVY_BUILD; export LK_HEAVY_MAX_SLOTS=2

# 25. an older ticket of our own pid is never ahead of us (the 2026-10-27 livelock: a priority waiter
# that had queued again waited behind its own earlier tickets forever)
cat > "$T/own25.sh" <<'OWN'
. "$1"
q=$(lk_qdir "$2")
mkdir -p "$q"
self=$(exec sh -c 'echo $PPID')
printf '%s\n%s\n' "$self" "$(lk_start "$self")" > "$q/00000000001.000000000.$self"
: > "$q/00000000002.000000000.$self"  # an empty one (written on a full disk)
LK_PRIORITY=1 lk_acquire "$2" gpu-tests 1; rc=$?
[ "$rc" = 0 ] && LK_TOKEN=$LK_TOKEN lk_release "$2"
exit "$rc"
OWN
timeout 20 bash "$T/own25.sh" "$PWD/scripts/lock-lib.sh" "$L/gpu-tests"; rc=$?
[ "$rc" = 0 ] && [ "$(qn gpu-tests)" = 0 ] && [ ! -e "$L/gpu-tests" ] \
  && ok "an older ticket of our own pid does not block us" \
  || bad "own older ticket blocked the waiter (rc $rc, queue $(qn gpu-tests))"

# 26. no stale waiters (2026-10-30): LK_MAX_WAIT / LK_DEADLINE end a wait with exit 75 and no ticket left;
# LK_MAX_WAIT=0 waits on; the holder is untouched; Python GpuLock raises LockBusy by the same variables
"$WL" t26 sleep 60 & h26=$!
for _ in $(seq 1 30); do [ -s "$L/t26/token" ] && break; sleep 0.1; done
s0=$SECONDS; LK_MAX_WAIT=2 timeout 20 "$WL" t26 true; rc1=$?; d1=$((SECONDS - s0))
LK_DEADLINE=$(( $(date +%s) + 2 )) LK_MAX_WAIT=0 timeout 20 "$WL" t26 true; rc2=$?
LK_MAX_WAIT=0 timeout 2 "$WL" t26 true; rc3=$?
LK_DEADLINE=$(( $(date +%s) + 2 )) LK_MAX_WAIT=100 timeout 20 "$WL" t26 true; rc4=$?
live26=0; [ -s "$L/t26/token" ] && live26=1
"$WL" gpu-tests sleep 60 & g26=$!
for _ in $(seq 1 30); do [ -s "$L/gpu-tests/token" ] && break; sleep 0.1; done
py26=$(HOME=$T LK_MAX_WAIT=2 timeout 20 python3 -I -c '
import sys, time
sys.path.insert(0, "scripts")
import unitrun
import os
os.makedirs(unitrun.LOCKS, exist_ok=True)
t = time.monotonic()
try:
    with unitrun.GpuLock(sleep_s=0.2):
        print("took")
except unitrun.LockBusy:
    print("busy", round(time.monotonic() - t) < 8)
' 2>&1)
kill "$h26" "$g26" 2>/dev/null; wait "$h26" "$g26" 2>/dev/null
[ "$rc1" = 75 ] && [ "$d1" -le 6 ] && [ "$rc2" = 75 ] && [ "$rc3" = 124 ] && [ "$rc4" = 75 ] && [ "$live26" = 1 ] && [ "$py26" = "busy True" ] && [ "$(qn t26)" = 0 ] \
  && ok "LK_MAX_WAIT / LK_DEADLINE: waiter exits 75, no ticket, LK_MAX_WAIT=0 waits" \
  || bad "max wait (rc $rc1 ${d1}s / $rc2 / $rc3 / $rc4, holder alive $live26, py "$py26", queue $(qn t26))"

# 27. defaults: gpu-tests and apps 7200 s, heavy-build and light-build 5400 s, other locks none (lk_until,
# which lk_acquire uses); LK_DEADLINE earlier wins
dg=$(unset LK_MAX_WAIT LK_DEADLINE; n=$(date +%s); for k in gpu-tests apps heavy-build light-build t27; do u=$(lk_until $k); printf '%s ' $(( ${u:-$n} - n )); done
     LK_DEADLINE=$((n + 9)) lk_until gpu-tests | awk -v n="$n" '{ print $1 - n }')
# (a second may tick between the date calls: each value within 0..2 s of the expected one)
dg=$(echo "$dg" | awk '{ split("7200 7200 5400 5400 0 9", e, " "); ok = NF == 6; for (i = 1; i <= 6; i++) if ($i < e[i] || $i > e[i] + 2) ok = 0; print ok }')
dp=$(python3 -I -c '
import sys; sys.path.insert(0, "scripts")
import unitrun, os
os.environ.pop("LK_MAX_WAIT", None); os.environ.pop("LK_DEADLINE", None)
a = unitrun.lock_wait_limit("gpu-tests", 7200)
os.environ["LK_MAX_WAIT"] = "0"; b = unitrun.lock_wait_limit("gpu-tests", 7200)
os.environ["LK_MAX_WAIT"] = "50"; c = unitrun.lock_wait_limit("gpu-tests", 7200)
print(a, b, c)')
[ "$dg" = 1 ] && [ "$dp" = "7200.0 None 50.0" ] && ok "default max waits (gpu-tests/apps 7200, heavy-build/light-build 5400), 0 = forever" || bad "default max waits ($dg, '$dp')"

# 28-35. slots (2026-10-30, build-infra): heavy-build has 2, gpu-tests 1 (lock-lib.sh "slots")
# 28. two 1-slot heavy-build takers run at once (slot 0 = the old lock dir, slot 1 = <lock>.s1); a third waits
rm -f "$T/a28" "$T/b28"
"$WL" heavy-build bash -c 'touch "$0/a28"; sleep 3' "$T" & a=$!
"$WL" heavy-build bash -c 'touch "$0/b28"; sleep 3' "$T" & b=$!
for _ in $(seq 1 60); do [ -e "$T/a28" ] && [ -e "$T/b28" ] && break; sleep 0.05; done
both=0; [ -e "$T/a28" ] && [ -e "$T/b28" ] && [ -d "$L/heavy-build" ] && [ -d "$L/heavy-build.s1" ] && both=1
timeout 1 "$WL" heavy-build true; rc=$?
wait "$a" "$b"
[ "$both" = 1 ] && [ "$rc" = 124 ] && [ ! -e "$L/heavy-build" ] && [ ! -e "$L/heavy-build.s1" ] \
  && ok "heavy-build: two holders at once, a third waits, both slots released" || bad "two slots (both $both, third rc $rc)"

# 29. gpu-tests keeps one slot, whatever LK_NSLOTS_GPU_TESTS says
"$WL" gpu-tests sleep 3 & g=$!
held gpu-tests
LK_NSLOTS_GPU_TESTS=2 timeout 1 "$WL" gpu-tests true; rc=$?
wait "$g"
[ "$rc" = 124 ] && [ ! -e "$L/gpu-tests.s1" ] && ok "gpu-tests stays one slot" || bad "gpu-tests slots (rc $rc)"

# 30. LK_SLOTS=2 holds both slots under one token (VMMATE_LOCK_HEAVY_BUILD_SLOTS=2), a check.sh command
#     takes every slot by default, a nested taker re-enters, a 1-slot taker waits
mkdir -p "$T/c30"
printf '#!/bin/bash\nt0=$(cat "$HOME/.vmmate/locks/heavy-build/token"); t1=$(cat "$HOME/.vmmate/locks/heavy-build.s1/token")\n[ "$t0" = "$VMMATE_LOCK_HEAVY_BUILD" ] && [ "$t1" = "$t0" ] && [ "$VMMATE_LOCK_HEAVY_BUILD_SLOTS" = 2 ] && timeout 5 "$1" heavy-build true && echo both\n' > "$T/c30/check.sh"
chmod +x "$T/c30/check.sh"
r1=$(timeout 20 "$WL" heavy-build "$T/c30/check.sh" "$WL")
r2=$(LK_SLOTS=2 timeout 20 "$WL" heavy-build "$T/c30/check.sh" "$WL")
LK_SLOTS=2 "$WL" heavy-build sleep 3 & h=$!
held heavy-build; held heavy-build.s1
timeout 1 "$WL" heavy-build true; rc=$?
wait "$h"
[ "$r1" = both ] && [ "$r2" = both ] && [ "$rc" = 124 ] && [ ! -e "$L/heavy-build" ] && [ ! -e "$L/heavy-build.s1" ] \
  && ok "LK_SLOTS=2 / check.sh: both slots, one token, nested re-entry, others wait" || bad "LK_SLOTS=2 ('$r1' '$r2', 1-slot rc $rc)"

# 31. FIFO by slots: a queued 2-slot waiter is not overtaken by a later 1-slot waiter (a slot is free
#     meanwhile), runs once both are free, then the 1-slot waiter
: > "$T/order31"
"$WL" heavy-build bash -c 'echo a >> "$0/order31"; sleep 2' "$T" & a=$!
held heavy-build
LK_SLOTS=2 "$WL" heavy-build bash -c 'echo w >> "$0/order31"; sleep 1' "$T" & w=$!
waitq heavy-build 1
"$WL" heavy-build bash -c 'echo c >> "$0/order31"' "$T" & c=$!
wait "$a" "$w" "$c"
got=$(tr '\n' ' ' < "$T/order31")
[ "$got" = "a w c " ] && [ "$(qn heavy-build)" = 0 ] && ok "a 2-slot waiter keeps its place ahead of later 1-slot waiters" || bad "slot FIFO (order '$got')"

# 32. mixed versions: a holder of slot 0 in the old single-slot format (pid, start, token: what every
#     older copy writes) leaves slot 1 to a new 1-slot taker and blocks a 2-slot one; a ticket without
#     the slot line counts as one slot; with the pre-slot copy of with-lock.sh (from git, when present)
#     an old taker waits while a new taker holds slot 0
sleep 60 & s=$!
mkdir -p "$L/heavy-build"; echo "$s" > "$L/heavy-build/pid"; lk_start "$s" > "$L/heavy-build/start"; echo old > "$L/heavy-build/token"
timeout 20 "$WL" heavy-build true; r1=$?  # FLK2: the old holder lives until killed (a 4 s holder and a 2 s bound failed at load 20)
LK_SLOTS=2 timeout 1 "$WL" heavy-build true; r2=$?
kill "$s"; wait "$s" 2>/dev/null
timeout 10 "$WL" heavy-build true 2>/dev/null; r3=$?  # the old holder died: taken over
old=skip
if git cat-file -e b7470d57:scripts/with-lock.sh 2>/dev/null; then
  mkdir -p "$T/old/scripts"
  git show b7470d57:scripts/with-lock.sh > "$T/old/scripts/with-lock.sh"; git show b7470d57:scripts/lock-lib.sh > "$T/old/scripts/lock-lib.sh"
  chmod +x "$T/old/scripts/with-lock.sh"
  # the old copy locks under the data folder's old name (read from the copy): on a host with both names it is a link
  # to the same folder. Removed after this case: the token variable was renamed too, so an old copy nested under a
  # new holder of the same folder waits for its own parent (case 36 runs with the folders apart)
  od=$(sed -n 's|^lock="$HOME/\([^/]*\)/locks/.*|\1|p' "$T/old/scripts/with-lock.sh")
  [ -n "$od" ] && [ ! -e "$T/$od" ] && ln -s .vmmate "$T/$od"
  "$WL" heavy-build sleep 3 & h=$!
  held heavy-build
  timeout 1 "$T/old/scripts/with-lock.sh" heavy-build true; o1=$?
  wait "$h"
  timeout 10 "$T/old/scripts/with-lock.sh" heavy-build true; o2=$?
  old="$o1 $o2"
  [ -L "$T/$od" ] && rm "$T/$od"
fi
[ "$r1" = 0 ] && [ "$r2" = 124 ] && [ "$r3" = 0 ] && { [ "$old" = skip ] || [ "$old" = "124 0" ]; } && [ ! -e "$L/heavy-build" ] \
  && ok "old-format slot-0 holder: new 1-slot taker uses slot 1, 2-slot waits; old copy waits for a new holder ($old)" \
  || bad "mixed versions (1-slot $r1, 2-slot $r2, takeover $r3, old copy '$old')"

# 33. a dead holder of slot 1 is taken over; a stopped 2-slot holder releases both slots
mkdir -p "$L/heavy-build.s1"; echo "$gone" > "$L/heavy-build.s1/pid"; echo x > "$L/heavy-build.s1/start"; echo x > "$L/heavy-build.s1/token"
LK_SLOTS=2 timeout 10 "$WL" heavy-build true 2>/dev/null; r1=$?
LK_SLOTS=2 "$WL" heavy-build sleep 30 & h=$!
held heavy-build; held heavy-build.s1
kill -TERM "$h"; wait "$h"; r2=$?
[ "$r1" = 0 ] && [ "$r2" = 143 ] && [ ! -e "$L/heavy-build" ] && [ ! -e "$L/heavy-build.s1" ] \
  && ok "dead slot-1 holder taken over; a stopped 2-slot holder releases both" || bad "slot takeover/stop ($r1, $r2)"

# 34. lk_suspend / lk_resume (check.sh's GPU section) give back and take again every slot held
res=$(LK_SLOTS=2 timeout 20 "$WL" heavy-build bash -c '. scripts/lock-lib.sh; L=$HOME/.vmmate/locks/heavy-build
  lk_suspend "$L" heavy-build || exit 1
  s=$LK_SUSP_SLOTS; [ -e "$L" ] || [ -e "$L.s1" ] && exit 2
  lk_resume "$L" heavy-build 0.2 || exit 3
  [ "$(cat "$L/token")" = "$VMMATE_LOCK_HEAVY_BUILD" ] && [ "$(cat "$L.s1/token")" = "$VMMATE_LOCK_HEAVY_BUILD" ] || exit 4
  lk_release "$L"; [ -e "$L" ] || [ -e "$L.s1" ] && exit 5
  echo "$s"'); rc=$?
[ "$rc" = 0 ] && [ "$res" = 2 ] && [ ! -e "$L/heavy-build" ] && [ ! -e "$L/heavy-build.s1" ] \
  && ok "suspend/resume of a 2-slot hold" || bad "suspend/resume slots (rc $rc, '$res')"

# 35. a 2-slot waiter past LK_MAX_WAIT exits 75 and leaves no ticket; LK_NSLOTS_HEAVY_BUILD=1 = one slot
"$WL" heavy-build sleep 4 & h=$!
held heavy-build
LK_SLOTS=2 LK_MAX_WAIT=1 "$WL" heavy-build true 2>/dev/null; r1=$?
LK_NSLOTS_HEAVY_BUILD=1 LK_HEAVY_MAX_SLOTS=1 timeout 1 "$WL" heavy-build true; r2=$?  # no burst slot (host load < 8)
wait "$h"
[ "$r1" = 75 ] && [ "$r2" = 124 ] && [ "$(qn heavy-build)" = 0 ] && ok "2-slot max wait exits 75; LK_NSLOTS_HEAVY_BUILD=1 is one slot" \
  || bad "slot max wait / N override ($r1, $r2, queue $(qn heavy-build))"

# 36. slot order (cross-version nesting): with both slots free a 1-slot taker takes slot 0, not s1; with
#     slot 0 busy it falls back to s1; an older copy nested under a new slot-0 holder re-enters
"$WL" heavy-build bash -c 'touch "$0/a36"; sleep 2' "$T" & a=$!
for _ in $(seq 1 60); do [ -e "$T/a36" ] && break; sleep 0.05; done
s0=0; [ -d "$L/heavy-build" ] && [ ! -e "$L/heavy-build.s1" ] && s0=1
"$WL" heavy-build bash -c 'touch "$0/b36"; sleep 1' "$T" & b=$!
for _ in $(seq 1 60); do [ -e "$T/b36" ] && break; sleep 0.05; done
s1=0; [ -d "$L/heavy-build.s1" ] && s1=1
wait "$a" "$b"; rm -f "$T/a36" "$T/b36"
nest=skip
if [ -x "$T/old/scripts/with-lock.sh" ]; then
  nest=$(timeout 20 "$WL" heavy-build "$T/old/scripts/with-lock.sh" heavy-build echo in); nest=${nest:-rc$?}
fi
[ "$s0" = 1 ] && [ "$s1" = 1 ] && { [ "$nest" = skip ] || [ "$nest" = in ]; } && [ ! -e "$L/heavy-build" ] && [ ! -e "$L/heavy-build.s1" ] \
  && ok "1-slot taker prefers slot 0, s1 only while slot 0 is busy; older copy nested under it re-enters ($nest)" \
  || bad "slot order (slot0 $s0, s1 fallback $s1, nested old '$nest')"

# 37. wait log: a waiter's acq line carries its wait and lane, rel its hold, a give-up a giveup line;
#     the command's exit status is unchanged; nested re-entry logs nothing; LK_NO_WAITLOG=1 is silent
W="$L/waits.tsv"; rm -f "$W"
"$WL" t37 sleep 2 & a=$!
for _ in $(seq 1 60); do [ -d "$L/t37" ] && break; sleep 0.05; done
VMMATE_LANE=lane37 "$WL" t37 "$WL" t37 sh -c 'exit 7'; rc37=$?
wait "$a"
mkdir -p "$L/t37b"; echo $$ >"$L/t37b/pid"; lk_start $$ >"$L/t37b/start"; echo x >"$L/t37b/token"  # held by us (alive)
LK_MAX_WAIT=1 VMMATE_LANE=lane37 "$WL" t37b true; rcg=$?
rm -rf "$L/t37b"
LK_NO_WAITLOG=1 "$WL" t37 true
acq=$(awk -F'\t' '$3=="acq" && $6=="lane37" && $4=="t37" && $5=="0" && $8>=1 && $9=="-"' "$W" | wc -l | tr -d ' ')
rel=$(awk -F'\t' '$3=="rel" && $6=="lane37" && $8>=1 && $9>=0 && $10 ~ /with-lock.sh t37 sh -c exit 7/' "$W" | wc -l | tr -d ' ')
giv=$(awk -F'\t' '$3=="giveup" && $6=="lane37" && $4=="t37b"' "$W" | wc -l | tr -d ' ')
nf=$(awk -F'\t' 'NF!=10' "$W" | wc -l | tr -d ' ')
n37=$(awk -F'\t' '$4=="t37"' "$W" | wc -l | tr -d ' ')
sm=$(python3 -I scripts/lock-waits.py summary --since 1h 2>&1)
[ "$rc37" = 7 ] && [ "$rcg" = 75 ] && [ "$acq" = 1 ] && [ "$rel" = 1 ] && [ "$giv" -ge 1 ] && [ "$nf" = 0 ] && [ "$n37" = 4 ] \
  && echo "$sm" | grep -q '^t37 ' && echo "$sm" | grep -q 'lane37' \
  && ok "wait log: acq/rel/giveup lines with wait, hold and lane; exit status kept; re-entry and LK_NO_WAITLOG silent; lock-waits.py summary" \
  || bad "wait log (rc $rc37, giveup rc $rcg, acq $acq rel $rel giveup $giv badNF $nf t37 lines $n37; $(cat "$W"); summary: $sm)"

# 38. admission and lock classes (infra1): a host past LK_ADMIT_LOAD makes a heavy-build/apps/light-build
# taker wait and give up at LK_MAX_WAIT (exit 75, admit + giveup lines, command not run); gpu-tests and
# LK_PRIORITY=1 takers skip it; LK_ADMIT=0 off; light-build caps CARGO_BUILD_JOBS at 2 and has 3 slots,
# apps 2 (a fourth / third taker waits). The host is fake (LK_FAKE_*): lk_pressure admits at the limits and
# with no answers, and names load, memory or swap past them; a light-build refused on memory and a heavy-build
# refused on swap give up too, a healthy fake host admits a heavy-build at once
W38="$L/waits.tsv"
pr38="$(LK_FAKE_LOAD1=12 LK_FAKE_MEMFREE=25 LK_FAKE_SWAPGROW=512 lk_pressure)|$(LK_FAKE_LOAD1= LK_FAKE_MEMFREE= LK_FAKE_SWAPGROW= lk_pressure)"
pr38="$pr38|$(LK_FAKE_LOAD1=12.5 lk_pressure)|$(LK_FAKE_MEMFREE=24 lk_pressure)|$(LK_FAKE_SWAPGROW=513 lk_pressure)"
LK_ADMIT=1 LK_FAKE_MEMFREE=10 LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane38m timeout 20 "$WL" light-build touch "$T/ran38"; rcm=$?
LK_ADMIT=1 LK_FAKE_SWAPGROW=600 LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane38s timeout 20 "$WL" heavy-build touch "$T/ran38"; rcs=$?
LK_ADMIT=1 LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane38h timeout 20 "$WL" heavy-build true; rch=$?
why38=$(awk -F'\t' '$3=="admit" && ($6=="lane38m" || $6=="lane38s" || ($6=="lane38h" && $10 !~ /^admitted: /)) { print $6 ":" $10 }' "$W38" | cut -d' ' -f1-2 | tr '\n' '|')
LK_ADMIT=1 LK_FAKE_LOAD1=13 LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane38 timeout 20 "$WL" apps touch "$T/ran38"; rca=$?
LK_ADMIT=1 LK_FAKE_LOAD1=13 timeout 20 "$WL" gpu-tests true; rcg=$?
LK_ADMIT=1 LK_FAKE_LOAD1=13 LK_PRIORITY=1 timeout 20 "$WL" heavy-build true; rcp=$?
LK_ADMIT=0 LK_FAKE_LOAD1=13 timeout 20 "$WL" light-build true; rc0=$?
adm=$(awk -F'\t' '$3=="admit" && $4=="apps" && $6=="lane38" && $8>=1' "$W38" | wc -l | tr -d ' ')
gu=$(awk -F'\t' '$3=="giveup" && $4=="apps" && $6=="lane38" && $8>=1' "$W38" | wc -l | tr -d ' ')
jobs=$(CARGO_BUILD_JOBS=8 timeout 20 "$WL" light-build sh -c 'echo $CARGO_BUILD_JOBS')
# <lock> <n>: n takers that hold <lock> until $T/go38 exists, each adding a line to $T/in38.<lock> once inside;
# returns once n-1 are inside (FLK2: counting after a fixed 1 s sleep missed slow starts at load 16-43)
hold38() {
  for _ in $(seq 1 "$2"); do
    timeout 60 "$WL" "$1" bash -c 'echo in >>"$0"; until [ -e "$1" ]; do sleep 0.05; done' "$T/in38.$1" "$T/go38" &
  done
  timeout 30 bash -c 'until [ "$(cat "$0" 2>/dev/null | wc -l)" -ge "$1" ]; do sleep 0.05; done' "$T/in38.$1" $(($2 - 1))
  sleep 0.5
}
hold38 light-build 4; nl=$(wc -l <"$T/in38.light-build" | tr -d ' ')
hold38 apps 3; na=$(wc -l <"$T/in38.apps" | tr -d ' ')
touch "$T/go38"
wait
[ "$rca" = 75 ] && [ ! -e "$T/ran38" ] && [ "$rcg" = 0 ] && [ "$rcp" = 0 ] && [ "$rc0" = 0 ] && [ "$adm" = 1 ] && [ "$gu" = 1 ] \
  && [ "$jobs" = 2 ] && [ "$nl" = 3 ] && [ "$na" = 2 ] && [ ! -e "$L/apps" ] && [ ! -e "$L/light-build" ] \
  && [ "$pr38" = "||load 12.5 > 12|memory free 24% < 25%|swap grew 513 MB in 60 s" ] && [ "$rcm $rcs $rch" = "75 75 0" ] \
  && [ "$why38" = "lane38m:memory free|lane38s:swap grew|" ] \
  && ok "admission (fake host: limits, no answer, load/memory/swap refusals; wait, give up, skipped for gpu-tests/LK_PRIORITY/LK_ADMIT=0) and the light-build/apps classes" \
  || bad "admission/classes (rc apps $rca gpu $rcg prio $rcp off $rc0; admit lines $adm giveup $gu; jobs '$jobs'; light slots $nl apps slots $na; pressure '$pr38'; rc mem/swap/healthy $rcm $rcs $rch; why '$why38')"

# 39. unitrun.SlotLock (compat-v1's apps lock) shares the slots and the queue with with-lock.sh: three Python
# takers and one shell taker of apps (2 slots) never hold more than 2 at once, all finish; a SlotLock under
# with-lock.sh apps re-enters (holds no slot of its own)
py39='import os, sys, time; sys.path.insert(0, "scripts"); import unitrun
with unitrun.SlotLock("apps", sleep_s=0.2) as lk:
    n = sum(os.path.isdir(p) for p in (unitrun.LOCKS + "/apps", unitrun.LOCKS + "/apps.s1"))
    open(os.environ["HOME"] + "/n39", "a").write(f"{n} {lk.owned}\n"); time.sleep(1.5)'
rm -f "$T/n39"
for i in 1 2 3; do timeout 60 python3 -c "$py39" & done
timeout 60 "$WL" apps bash -c 'n=$(ls -d "$HOME"/.vmmate/locks/apps "$HOME"/.vmmate/locks/apps.s1 2>/dev/null | wc -l | tr -d " "); echo "$n shell" >>"$HOME/n39"; sleep 1.5' &
wait
re39=$(timeout 30 "$WL" apps python3 -c "$py39" && tail -1 "$T/n39")
max39=$(awk '$1 > m { m = $1 } END { print m + 0 }' "$T/n39"); c39=$(wc -l <"$T/n39" | tr -d ' ')
[ "$max39" -le 2 ] && [ "$c39" = 5 ] && [ "$re39" = "1 False" ] && [ ! -e "$L/apps" ] && [ ! -e "$L/apps.s1" ] \
  && ok "SlotLock: shared slots and queue with with-lock.sh (max 2 of 2), re-entry under with-lock.sh" \
  || bad "SlotLock (max $max39, lines $c39, re-entry '$re39'; $(cat "$T/n39" | tr '\n' ';'))"

# 40. quiet window (queue-runner fps/gate window): a live marker (pid + start time) holds new heavy-build,
# light-build, apps and (QR3) gpu-tests takes (also with LK_ADMIT=0; exit 75 at LK_MAX_WAIT), a full check.sh
# command and LK_PRIORITY=1 too (QR3, 11-11: lane check.sh runs skipped it); only the merge train's gate passes
# (LK_TRAIN=1, or main's train command: an integ-* owner's LK_PRIORITY=1 with-lock.sh heavy-build check.sh, which
# then gets LK_TRAIN=1) and LK_QUIET_IGNORE=1; an integ-* lane or owner alone does not, nor an
# integ-* owner's engine build; lk_quiet_wait gives up with 75 at LK_MAX_WAIT / LK_DEADLINE (M2); a marker with a
# dead pid, a reused pid (other start time) or a past end time is ignored
sleep 60 & qp=$!
{ echo "$qp $(( $(date +%s) + 600 )) selftest"; lk_start "$qp"; } >"$L/quiet"
export LK_ADMIT_STEP=0.2
LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build touch "$T/ran40"; q1=$?
LK_MAX_WAIT=1 timeout 20 "$WL" apps true; q2=$?
LK_MAX_WAIT=1 timeout 20 "$WL" gpu-tests touch "$T/ran40"; q3=$?
LK_QUIET_IGNORE=1 LK_MAX_WAIT=1 timeout 20 "$WL" light-build true; q4=$?
LK_PRIORITY=1 LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build touch "$T/ran40"; q7=$?
printf '#!/bin/sh\ntrue\n' >"$T/check.sh"; chmod +x "$T/check.sh"
LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build "$T/check.sh"; q8=$?
LK_MAX_WAIT=1 timeout 20 "$WL" light-build touch "$T/ran40"; t1=$?
LK_TRAIN=1 LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build "$T/check.sh"; t2=$?
VMMATE_LANE=integ-train60 LK_MAX_WAIT=1 timeout 20 "$WL" gpu-tests true; t3=$?
mkdir -p "$T/.vmmate/jobs"
LK_MAX_WAIT=1 timeout 20 bash -c ': >"$HOME/.vmmate/jobs/integ-train60-$$.json"; exec "$0" apps true' "$WL"; t4=$?
LK_MAX_WAIT=1 timeout 20 bash -c ': >"$HOME/.vmmate/jobs/df3-$$.json"; exec "$0" apps true' "$WL"; t5=$?
# M3: main's train command from an integ-* owner passes and hands LK_TRAIN=1 to check.sh; the same owner's engine
# build, or its check.sh without LK_PRIORITY, or LK_PRIORITY from a lane not named integ-*, waits (M1)
mkdir -p "$T/m40"
printf '#!/bin/sh\necho "train=${LK_TRAIN:-}" >"$HOME/m40.out"\n' >"$T/m40/check.sh"; chmod +x "$T/m40/check.sh"
cp "$T/m40/check.sh" "$T/m40/build-arm64.sh"
rm -f "$T/m40.out"
LK_PRIORITY=1 LK_MAX_WAIT=1 timeout 20 bash -c ': >"$HOME/.vmmate/jobs/integ-train61-$$.json"; exec "$0" heavy-build "$1"' "$WL" "$T/m40/check.sh"; t6=$?
m6=$(cat "$T/m40.out" 2>/dev/null); rm -f "$T/m40.out"
LK_PRIORITY=1 LK_MAX_WAIT=1 timeout 20 bash -c ': >"$HOME/.vmmate/jobs/integ-train61-$$.json"; exec "$0" heavy-build "$1"' "$WL" "$T/m40/build-arm64.sh"; t7=$?
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 bash -c ': >"$HOME/.vmmate/jobs/integ-train61-$$.json"; exec "$0" heavy-build "$1"' "$WL" "$T/m40/check.sh"; t8=$?
VMMATE_LANE=lane61 LK_PRIORITY=1 LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build "$T/m40/check.sh" 2>"$T/m40.err"; t9=$?
grep -q 'outside an integ-\* owner: not run' "$T/m40.err" || t9="$t9-noline"  # Fails at once, one line
LK_PRIORITY=1 LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 bash -c ': >"$HOME/.vmmate/jobs/integ-train61-$$.json"; exec "$0" heavy-build "$1" --fast' "$WL" "$T/m40/check.sh"; t10=$?
rm -f "$T"/.vmmate/jobs/*.json
# unitrun.GpuLock outside the runner (no QR_PARK) waits too: LockBusy at its wait limit; the train passes
py40='import sys, unitrun
try:
    with unitrun.GpuLock(max_wait_s=1, sleep_s=0.2): print("taken")
except unitrun.LockBusy: print("busy")'
g1=$(cd scripts && timeout 20 python3 -c "$py40" 2>/dev/null)
g2=$(cd scripts && LK_TRAIN=1 timeout 20 python3 -c "$py40" 2>/dev/null)
# check.sh's lock-free gates (QR3): lk_quiet_wait holds until the marker goes, passes a train at once
( sleep 1.5; rm -f "$L/quiet" ) & rmq=$!
s0=$SECONDS; w1=$(lk_quiet_wait "gate x" 2>&1); w1t=$((SECONDS - s0))
wait "$rmq"
{ echo "$qp $(( $(date +%s) + 600 )) selftest"; lk_start "$qp"; } >"$L/quiet"
w2=$(LK_TRAIN=1 timeout 5 bash -c '. scripts/lock-lib.sh; lk_quiet_wait "gate y" 2>&1; echo done')
w3=$(LK_MAX_WAIT=1 timeout 10 bash -c '. scripts/lock-lib.sh; lk_quiet_wait "gate z" 2>&1; echo "rc=$?"')
w4=$(LK_DEADLINE=$(( $(date +%s) + 1 )) timeout 10 bash -c '. scripts/lock-lib.sh; lk_quiet_wait "gate w" 2>&1; echo "rc=$?"')
w5=$(VMMATE_LANE=integ-train60 LK_MAX_WAIT=1 timeout 10 bash -c '. scripts/lock-lib.sh; lk_quiet_wait "gate v" 2>&1; echo "rc=$?"')
# M2: a GPU section that gives up reports 75, not FAIL; a run with gates not run and none failed exits 75;
# L3: every gate first checks that the lane-check slot of its with-lock.sh is still ours
ck75=$(grep -A1 '^    75) GPU_BUSY=1' scripts/check.sh | grep -c 'fail=1')
ckn=$(( $(grep -c 'GATES NOT RUN' scripts/check.sh) + $(grep -cF '[ -s "$CK_PAUSED" ] || ck_slot_lost' scripts/check.sh) ))
ckw=$(grep -c 'ck_quiet_wait "\$name"\|lk_admit gpu-tests "\$(lk_until gpu-tests)"' scripts/check.sh)
[ "$q1 $q2 $q3 $q7 $q8 $t1" = "75 75 75 75 75 75" ] && [ "$t2 $t3 $t4 $t5" = "0 75 75 75" ] && [ "$g1 $g2" = "busy taken" ] \
  && [ "$t6 $m6 $t7 $t8 $t9 $t10" = "0 train=1 75 75 64 75" ] \
  && [ "$w1t" -ge 1 ] && case $w1 in *"WAIT  gate x (quiet window: selftest"*) true ;; *) false ;; esac && [ "$w2" = done ] \
  && case $w3 in *"gate z gave up"*"rc=75") true ;; *) false ;; esac && case $w4 in *"gate w gave up"*"rc=75") true ;; *) false ;; esac \
  && case $w5 in *"rc=75") true ;; *) false ;; esac && [ "$ck75 $ckn" = "0 2" ] \
  && [ "$ckw" = 3 ] && ok "QR3: the quiet window holds gpu-tests, light-build, a full check.sh, LK_PRIORITY, integ-* lanes and GpuLock; check.sh's gates wait up to LK_MAX_WAIT/LK_DEADLINE (75); only the train's gate (LK_TRAIN, or an integ-* owner's LK_PRIORITY check.sh) passes" \
  || bad "QR3 quiet window (q $q1 $q2 $q3 $q7 $q8 $t1, train $t2 $t3 $t4 $t5, M3 $t6 '$m6' $t7 $t8 $t9 $t10, GpuLock '$g1' '$g2', wait $w1t s '$w1' '$w2' '$w3' '$w4' '$w5', check.sh hooks $ckw $ck75 $ckn)"
unset LK_ADMIT_STEP
{ echo "$qp $(( $(date +%s) + 600 )) selftest"; echo "Thu Jan  1 00:00:00 1970"; } >"$L/quiet"
LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build true; q9=$?
kill "$qp"; wait "$qp" 2>/dev/null
{ echo "$qp $(( $(date +%s) + 600 )) selftest"; } >"$L/quiet"
LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build true; q5=$?
echo "$$ 1 old" >"$L/quiet"
LK_MAX_WAIT=1 timeout 20 "$WL" light-build true; q6=$?
rm -f "$L/quiet"
[ "$q4 $q5 $q6 $q9" = "0 0 0 0" ] && [ ! -e "$T/ran40" ] \
  && ok "quiet window: override, dead/reused pid and past end pass" \
  || bad "quiet window (rc $q1 $q2 $q3 $q4 $q5 $q6 $q7 $q8 $q9)"

# 41. burst slots (infra3): lk_maxslots values; with headroom pinned (LK_BURST_*) a 1-slot taker that finds
# both base slots busy takes heavy-build.s2, then .s3, a fifth waits; no headroom, LK_PRIORITY=1, a 2-slot
# taker or LK_HEAVY_MAX_SLOTS=2 never burst; an engine build (build-arm64.sh word) waits while an engine
# holds a slot, a plain build does not; LK_BURST_GAP holds a second burst take back; a live 4-line ticket
# ahead holds the burst queue, a 3-line (older copy) one does not; a dead burst holder is taken over
mx=$(unset LK_HEAVY_MAX_SLOTS; lk_maxslots heavy-build; LK_HEAVY_MAX_SLOTS=3 lk_maxslots heavy-build; LK_HEAVY_MAX_SLOTS=1 lk_maxslots heavy-build
  LK_NSLOTS_HEAVY_BUILD=1 lk_maxslots heavy-build; LK_NSLOTS_HEAVY_BUILD=1 LK_HEAVY_MAX_SLOTS=3 lk_maxslots heavy-build; lk_maxslots light-build; lk_maxslots gpu-tests)
mx=$(echo $mx)
BR="LK_HEAVY_MAX_SLOTS=4 LK_BURST_LOAD=999 LK_BURST_FREE=0 LK_BURST_SWAP_MB=999999 LK_BURST_GAP=0 LK_BURST_STEP=0"
"$WL" heavy-build sleep 60 & a=$!; held heavy-build
"$WL" heavy-build sleep 60 & b=$!; held heavy-build.s1
# shellcheck disable=SC2086
env $BR LK_BURST_LOAD=-1 timeout 1.5 "$WL" heavy-build true; nb=$?                 # no headroom
env $BR LK_PRIORITY=1 timeout 1.5 "$WL" heavy-build true; np=$?                    # priority
env $BR LK_SLOTS=2 timeout 1.5 "$WL" heavy-build true; n2=$?                       # 2-slot
env $BR LK_HEAVY_MAX_SLOTS=2 timeout 1.5 "$WL" heavy-build true; nm=$?             # burst off
env $BR timeout 10 "$WL" heavy-build bash -c '[ -d "$HOME/.vmmate/locks/heavy-build.s2" ] && [ "$(cat "$HOME/.vmmate/locks/heavy-build.s2/token")" = "$VMMATE_LOCK_HEAVY_BUILD" ] && [ "$VMMATE_LOCK_HEAVY_BUILD_SLOTS" = 1 ]'; b1=$?
# two burst holders at once, a fifth taker waits; with LK_BURST_GAP a burst take right after another waits
env $BR "$WL" heavy-build sleep 30 & c=$!; held heavy-build.s2
env $BR LK_BURST_GAP=60 timeout 1.5 "$WL" heavy-build true; ng=$?
env $BR "$WL" heavy-build sleep 30 & d=$!; held heavy-build.s3
env $BR timeout 1.5 "$WL" heavy-build true; n5=$?
kill -TERM "$c" "$d"; wait "$c" "$d"
# an engine slot: a 1-slot engine taker waits, a plain one takes the burst slot
echo engine > "$L/heavy-build/kind"
mkdir -p "$T/e41"; printf '#!/bin/sh\nexit 0\n' > "$T/e41/build-arm64.sh"; chmod +x "$T/e41/build-arm64.sh"
env $BR LK_SLOTS=1 timeout 1.5 "$WL" heavy-build "$T/e41/build-arm64.sh"; ne=$?
env $BR timeout 10 "$WL" heavy-build true; pe=$?
# queue order: a live 4-line ticket ahead (another waiter's) holds the burst queue; a 3-line one does not
mkdir -p "$L/.heavy-build.queue"
sleep 30 & w=$!
tk="$L/.heavy-build.queue/1000000000.000000000.$w"
{ echo "$w"; lk_start "$w"; echo 1; echo build; } > "$tk"
env $BR timeout 1.5 "$WL" heavy-build true; nq=$?
{ echo "$w"; lk_start "$w"; echo 1; } > "$tk"
env $BR timeout 10 "$WL" heavy-build true; pq=$?
kill "$w"; wait "$w" 2>/dev/null; rm -f "$tk"
# a dead burst holder is taken over
mkdir -p "$L/heavy-build.s2"; echo "$gone" > "$L/heavy-build.s2/pid"; echo x > "$L/heavy-build.s2/start"; echo x > "$L/heavy-build.s2/token"
env $BR timeout 10 "$WL" heavy-build true 2>/dev/null; pd=$?
kill -TERM "$a" "$b"; wait "$a" "$b"
r41="$mx | $nb $np $n2 $nm $b1 | $ng $n5 | $ne $pe | $nq $pq | $pd"
[ "$r41" = "4 3 2 1 3 3 1 | 124 124 124 124 0 | 124 124 | 124 0 | 124 0 | 0" ] && [ "$(qn heavy-build)" = 0 ] \
  && [ -z "$(ls -d "$L"/heavy-build "$L"/heavy-build.s* 2>/dev/null)" ] \
  && ok "burst slots: maxslots, headroom/priority/2-slot/max=2 never burst, s2+s3, gap, engine rule, ticket queue, takeover" \
  || bad "burst slots ($r41; queue $(qn heavy-build); left $(ls -d "$L"/heavy-build* 2>/dev/null | tr '\n' ' '))"

# 42. check.sh's hb_lend (cut out of check.sh): run directly by with-lock.sh heavy-build (2 slots) it gives
# both slots back for the run phase (a lend line in waits.tsv, CARGO_BUILD_JOBS back to 4) and a waiter
# gets them at once; under a wrapper shell (with-lock.sh is not its parent) or VMMATE_CHECK_LEND=0 it keeps them
awk '/^hb_lend\(\) \{/{p=1} p{print} p&&/^}/{exit}' scripts/check.sh > "$T/lend.sh"
printf '#!/bin/bash\n. scripts/lock-lib.sh; . "%s/lend.sh"; HB_LOCK=$HOME/.vmmate/locks/heavy-build CHECK_T0=$(date +%%s) CB_RAISED=1 CARGO_BUILD_JOBS=8\nhb_lend\nn=0; for sd in "$HB_LOCK" "$HB_LOCK".s1; do [ -d "$sd" ] && n=$((n + 1)); done\necho "$n $CARGO_BUILD_JOBS"\n' "$T" > "$T/c42.sh"
chmod +x "$T/c42.sh"
W42="$L/waits.tsv"
l1=$(LK_SLOTS=2 timeout 20 "$WL" heavy-build "$T/c42.sh" | tail -1)
lend=$(awk -F'\t' '$3=="lend" && $4=="heavy-build" && $5==2' "$W42" 2>/dev/null | wc -l | tr -d ' ')
l2=$(LK_SLOTS=2 timeout 20 "$WL" heavy-build bash -c '"$0"; true' "$T/c42.sh" | tail -1)
l3=$(VMMATE_CHECK_LEND=0 LK_SLOTS=2 timeout 20 "$WL" heavy-build "$T/c42.sh" | tail -1)
[ "$l1 | $lend | $l2 | $l3" = "0 4 | 1 | 2 8 | 2 8" ] && [ -z "$(ls -d "$L"/heavy-build "$L"/heavy-build.s* 2>/dev/null)" ] \
  && ok "check.sh hb_lend: gives both slots back under with-lock.sh, keeps them under a wrapper or VMMATE_CHECK_LEND=0" \
  || bad "hb_lend ('$l1' lend lines $lend '$l2' '$l3')"

# 43. Lane checks are counted: with-lock.sh <lock> check.sh takes a lane-check slot first (2 on the
# host), so a third waits; none starts under the quiet marker (75 at LK_MAX_WAIT); the train's gate (LK_TRAIN=1)
# passes without a slot; a bare check.sh under the marker exits 75 before its first gate
mkdir -p "$T/c43"
printf '#!/bin/bash\nn=$(ls -d "$HOME"/.vmmate/locks/lane-check "$HOME"/.vmmate/locks/lane-check.s1 2>/dev/null | wc -l | tr -d " ")\necho "$n ${VMMATE_LOCK_LANE_CHECK:+slot}" >>"$HOME/n43"; sleep 1\n' >"$T/c43/check.sh"
chmod +x "$T/c43/check.sh"
rm -f "$T/n43"
for i in 1 2 3; do timeout 60 "$WL" light-build "$T/c43/check.sh" --fast & done
wait
max43=$(awk '$1 > m { m = $1 } END { print m + 0 }' "$T/n43"); slot43=$(grep -c ' slot$' "$T/n43")
sleep 60 & qp43=$!
{ echo "$qp43 $(( $(date +%s) + 600 )) selftest"; lk_start "$qp43"; } >"$L/quiet"
rm -f "$T/n43"
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" light-build "$T/c43/check.sh" --fast; m1=$?
LK_TRAIN=1 LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build "$T/c43/check.sh"; m2=$?
tr43=$(cat "$T/n43" 2>/dev/null)
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 60 env -u VMMATE_LOCK_HEAVY_BUILD -u VMMATE_LOCK_LIGHT_BUILD -u VMMATE_LOCK_GPU_TESTS -u VMMATE_LOCK_LANE_CHECK scripts/check.sh --static >"$T/c43/out" 2>&1; m3=$?
kill "$qp43"; wait "$qp43" 2>/dev/null; rm -f "$L/quiet"
[ "$max43" = 2 ] && [ "$slot43" = 3 ] && [ "$m1 $m2 $m3" = "75 0 75" ] && [ "$tr43" = "0 " ] \
  && grep -q 'no lane-check slot' "$T/c43/out" && [ -z "$(ls -d "$L"/lane-check "$L"/lane-check.s* 2>/dev/null)" ] \
  && ok "lane-check: at most 2 lane checks (lane-check slots), none under the marker, the train exempt, bare check.sh too" \
  || bad "lane-check (max $max43 slots-seen $slot43, rc $m1 $m2 $m3, train '$tr43'; $(tail -2 "$T/c43/out" | tr '\n' ' '))"

# 44. train-gate marker (FLK2): while <locks>/train-gate names a live pid (a fake gate: a sleep), new heavy-build
# and light-build takes wait (also with LK_ADMIT=0; admit + giveup lines naming it, exit 75 at LK_MAX_WAIT, command
# not run); LK_TRAIN=1, gpu-tests and apps pass; a dead pid's or a reused pid's marker is removed and the take runs
sleep 60 & tg=$!
{ echo "$tg $(date +%s)"; lk_start "$tg"; } >"$L/train-gate"
rm -f "$T/ran44"
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane44 timeout 20 "$WL" heavy-build touch "$T/ran44"; g1=$?
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane44 timeout 20 "$WL" light-build touch "$T/ran44"; g2=$?
LK_TRAIN=1 LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build true; g3=$?
LK_MAX_WAIT=1 timeout 20 "$WL" gpu-tests true; g4=$?
LK_MAX_WAIT=1 timeout 20 "$WL" apps true; g5=$?
adm44=$(awk -F'\t' '$3=="admit" && $6=="lane44" && $8>=1 && $10 ~ /^train gate running \(check.sh pid '"$tg"'\)/' "$W38" | wc -l | tr -d ' ')
gu44=$(awk -F'\t' '$3=="giveup" && $6=="lane44" && $8>=1' "$W38" | wc -l | tr -d ' ')
live44=$([ -f "$L/train-gate" ] && echo kept)
kill "$tg"; wait "$tg" 2>/dev/null
LK_MAX_WAIT=1 timeout 20 "$WL" light-build true; g6=$?
dead44=$([ -e "$L/train-gate" ] && echo left)
{ echo "$$ $(date +%s)"; echo "Thu Jan 1 00:00:00 1970"; } >"$L/train-gate"
LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build true; g7=$?
reuse44=$([ -e "$L/train-gate" ] && echo left)
# check.sh's own marker code, cut out of it as 24 does: with LK_TRAIN=1 it writes "<pid> <start>" and the
# pid's start time; train_gate_exit in a subshell leaves it; the shell's exit, and a SIGTERM to it, remove it
awk '$0 == "train_gate_exit() {" {p=1} p {print} p && /^}$/ {exit}' scripts/check.sh >"$T/tg44.sh"
awk -v s='if [ "${LK_TRAIN:-0}" = 1 ]; then' '$0 == s {p=1} p {print} p && /^fi$/ {exit}' scripts/check.sh >>"$T/tg44.sh"
ck44=$(LK_TRAIN=1 bash -c '. scripts/lock-lib.sh; . "$0"; trap train_gate_exit EXIT; ( train_gate_exit )
  f=$HOME/.vmmate/locks/train-gate
  [ "$(sed -n "1s/ .*//p" "$f")" = "$$" ] && [ "$(sed -n 2p "$f")" = "$(lk_start $$)" ] && echo written' "$T/tg44.sh")
ck44="$ck44 $([ -e "$L/train-gate" ] && echo left || echo gone)"
LK_TRAIN=1 bash -c '. scripts/lock-lib.sh; . "$0"; trap train_gate_exit EXIT; until false; do sleep 0.1; done' "$T/tg44.sh" & tp44=$!
timeout 30 bash -c 'until [ "$(sed -n "1s/ .*//p" "$0" 2>/dev/null)" = "$1" ]; do sleep 0.05; done' "$L/train-gate" "$tp44"
kill -TERM "$tp44"; wait "$tp44" 2>/dev/null
ck44="$ck44 $([ -e "$L/train-gate" ] && echo left || echo gone)"
[ "$g1 $g2 $g3 $g4 $g5 $g6 $g7" = "75 75 0 0 0 0 0" ] && [ ! -e "$T/ran44" ] && [ "$adm44" = 2 ] && [ "$gu44" = 2 ] \
  && [ "$live44" = kept ] && [ -z "$dead44$reuse44" ] && [ -z "$(ls "$L" | grep '^train-gate\.')" ] && [ "$ck44" = "written gone gone" ] \
  && ok "train-gate marker: heavy-build/light-build wait and give up (75, logged), LK_TRAIN/gpu-tests/apps pass, dead/reused pid marker removed; check.sh's code writes it and removes it on exit and SIGTERM" \
  || bad "train-gate marker (rc $g1 $g2 $g3 $g4 $g5 $g6 $g7; admit $adm44 giveup $gu44; live '$live44' dead '$dead44' reused '$reuse44'; check.sh code '$ck44')"

# 44c. train-gate marker ("light-build ok" on line 3 during check.sh's parallel build phase): a light-build take
# runs (rc 0) while heavy-build and lane-check give up (75); once line 3 is removed light-build gives up (75)
sleep 60 & tg44c=$!
{ echo "$tg44c $(date +%s)"; lk_start "$tg44c"; echo "light-build ok"; } >"$L/train-gate"
rm -f "$T/ran44c_hb" "$T/ran44c_lc" "$T/ran44c_lb"
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" light-build true; c1=$?
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build touch "$T/ran44c_hb"; c2=$?
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" lane-check touch "$T/ran44c_lc"; c3=$?
sed -n '1,2p' "$L/train-gate" >"$L/train-gate.$$" && mv -f "$L/train-gate.$$" "$L/train-gate"
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" light-build touch "$T/ran44c_lb"; c4=$?
kill "$tg44c"; wait "$tg44c" 2>/dev/null; rm -f "$L/train-gate"
[ "$c1 $c2 $c3 $c4" = "0 75 75 75" ] && [ ! -e "$T/ran44c_hb" ] && [ ! -e "$T/ran44c_lc" ] && [ ! -e "$T/ran44c_lb" ] \
  && ok "train-gate marker (light-build ok): light-build runs with line 3, heavy-build/lane-check give up (75); light-build gives up (75) without line 3" \
  || bad "train-gate marker light-build ok (rc $c1 $c2 $c3 $c4; ran $(ls "$T"/ran44c_* 2>/dev/null | tr '\n' ' '))"

# 44b. bench-qos (880 Q1/L1/L2): an explicit LK_QOS clamp passes the train-gate marker and starts its command under
# taskpolicy -c; an unclamped take, an inherited _lk_clamp and an unknown LK_QOS still wait; the train with LK_QOS and an app
# take are never clamped
if command -v taskpolicy >/dev/null; then
  sleep 60 & tg=$!
  { echo "$tg $(date +%s)"; lk_start "$tg"; } >"$L/train-gate"
  LK_QOS=background LK_MAX_WAIT=5 timeout 20 "$WL" light-build true 2>"$T/q44b"; q1=$?
  grep -q 'runs under taskpolicy -c background' "$T/q44b" && q1="$q1 clamped"
  _lk_clamp=background LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" light-build true 2>/dev/null; q2=$?
  LK_QOS=bogus LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 20 "$WL" light-build true 2>/dev/null; q3=$?
  LK_TRAIN=1 LK_QOS=background LK_MAX_WAIT=1 timeout 20 "$WL" heavy-build true 2>"$T/q44b"; q4=$?
  grep -q taskpolicy "$T/q44b" && q4="$q4 clamped"
  LK_QOS=background LK_MAX_WAIT=1 timeout 20 "$WL" apps true 2>"$T/q44b"; q5=$?
  grep -q taskpolicy "$T/q44b" && q5="$q5 clamped"
  kill "$tg"; wait "$tg" 2>/dev/null; rm -f "$L/train-gate"
  [ "$q1|$q2|$q3|$q4|$q5" = "0 clamped|75|75|0|0" ] \
    && ok "bench-qos: LK_QOS clamp passes the train gate and runs clamped; unclamped, inherited _lk_clamp and bad LK_QOS wait; train/apps never clamped" \
    || bad "bench-qos LK_QOS clamp ($q1|$q2|$q3|$q4|$q5)"
else
  ok "bench-qos LK_QOS clamp: no taskpolicy on this host, skipped"
fi


# 45. train-gate marker in the gate's test phase (FLK2: crate tests ran once the gate gave heavy-build
# back): the marker is up and the gate holds no heavy-build. A lane's light-build crate test (also LK_PRIORITY=1,
# LK_ADMIT=0), a heavy-build and a lane-check take give up with 75 (giveup lines, command not run); gpu-tests and apps
# run. Waiters queued before the gate started (heavy-build held by its build phase, light-build slots full) take no
# freed slot while the marker is up and run once the gate ends.
mkdir -p "$T/bin45"; printf '#!/bin/sh
touch "$HOME/ran45"
' >"$T/bin45/cargo"; chmod +x "$T/bin45/cargo"
rm -f "$T/ran45" "$T/go45" "$T/ran45h" "$T/ran45l"
LK_SLOTS=2 "$WL" heavy-build bash -c 'until [ -e "$0" ]; do sleep 0.05; done' "$T/go45" & hb45=$!
for _ in 1 2 3; do "$WL" light-build bash -c 'until [ -e "$0" ]; do sleep 0.05; done' "$T/go45" & done
timeout 30 bash -c 'until [ -d "$0/heavy-build.s1" ] && [ -d "$0/light-build.s2" ]; do sleep 0.05; done' "$L"
VMMATE_LANE=lane45q LK_MAX_WAIT=120 "$WL" heavy-build touch "$T/ran45h" 2>"$T/err45h" & w45h=$!
VMMATE_LANE=lane45q LK_MAX_WAIT=120 "$WL" light-build touch "$T/ran45l" 2>"$T/err45l" & w45l=$!
timeout 30 bash -c 'until ls "$0/.heavy-build.queue" | grep -q "\.$1$" && ls "$0/.light-build.queue" | grep -q "\.$2$"; do sleep 0.05; done' \
  "$L" "$w45h" "$w45l"
sleep 120 & tg45=$!
{ echo "$tg45 $(date +%s)"; lk_start "$tg45"; } >"$L/train-gate.w45" && mv "$L/train-gate.w45" "$L/train-gate"  # atomic, as check.sh
timeout 30 bash -c 'until grep -q "waiting (train gate" "$0" && grep -q "waiting (train gate" "$1"; do sleep 0.05; done' "$T/err45h" "$T/err45l"
q45=$?  # both saw the marker (a look begun just before it was written may still take a slot freed at once)
touch "$T/go45"; wait "$hb45"
timeout 30 bash -c 'until [ ! -e "$0/heavy-build" ] && [ ! -e "$0/light-build" ] && [ ! -e "$0/light-build.s1" ] && [ ! -e "$0/light-build.s2" ]; do sleep 0.05; done' "$L"
q45=$((q45 + $?))
sleep 1
q45="$q45 $(kill -0 "$w45h" 2>/dev/null && kill -0 "$w45l" 2>/dev/null && echo waiting) $(ls "$T" | grep -c '^ran45[hl]$')"
PATH="$T/bin45:$PATH" LK_PRIORITY=1 LK_ADMIT=0 LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane45 timeout 20 "$WL" light-build cargo test -p crate45; t1=$?
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane45 timeout 20 "$WL" heavy-build touch "$T/ran45"; t2=$?
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 VMMATE_LANE=lane45 timeout 20 "$WL" lane-check touch "$T/ran45"; t3=$?
LK_MAX_WAIT=1 timeout 20 "$WL" gpu-tests true; t4=$?
LK_MAX_WAIT=1 timeout 20 "$WL" apps true; t5=$?
gu45=$(awk -F'\t' '$3=="giveup" && $6=="lane45"' "$W38" | wc -l | tr -d ' ')
kill "$tg45"; wait "$tg45" 2>/dev/null
wait "$w45h"; r45h=$?; wait "$w45l"; r45l=$?
[ "$q45" = "0 waiting 0" ] && [ "$t1 $t2 $t3 $t4 $t5" = "75 75 75 0 0" ] && [ ! -e "$T/ran45" ] && [ "$gu45" = 3 ] \
  && [ "$r45h $r45l" = "0 0" ] && [ -e "$T/ran45h" ] && [ -e "$T/ran45l" ] && [ ! -e "$L/train-gate" ] \
  && ok "train gate's test phase: light-build crate test (LK_PRIORITY/LK_ADMIT=0), heavy-build, lane-check give up; gpu-tests/apps run; queued waiters take no freed slot until the gate ends" \
  || bad "train gate's test phase (queued '$q45'; rc $t1 $t2 $t3 $t4 $t5; giveup $gu45; queued rc $r45h $r45l)"

# 46. the real host probes (every other case fakes them, so a changed macOS output would admit every
# take unseen): on Darwin, with the fakes unset, lk_load1 prints a plain number below 1000, lk_memfree an integer
# 0-100 and lk_swap_grown a whole number or nothing; elsewhere a named skip
if [ "$(uname -s)" = Darwin ]; then
  rp46=$(unset LK_FAKE_LOAD1 LK_FAKE_MEMFREE LK_FAKE_SWAPGROW; echo "$(lk_load1)|$(lk_memfree)|$(lk_swap_grown)")
  IFS='|' read -r l46 m46 s46 <<<"$rp46"
  [[ $l46 =~ ^[0-9]+(\.[0-9]+)?$ ]] && awk -v l="$l46" 'BEGIN { exit !(l < 1000) }' && [[ $m46 =~ ^[0-9]+$ ]] && [ "$m46" -le 100 ] \
    && [[ $s46 =~ ^[0-9]*$ ]] && ok "real probes: load1 $l46, memory free $m46 %, swap grown '$s46' MB" \
    || bad "real probes (sysctl/memory_pressure output changed? load1 '$l46', memory free '$m46', swap grown '$s46')"
else
  echo "skip  real probes (sysctl vm.loadavg/vm.swapusage, memory_pressure: Darwin only)"
fi

# 47. a lane check.sh's heavy-build re-take after its GPU section while a train gate runs: heavy-build
# kept for a wrapper (HB_KEPT) is given back in the section, the gate's marker appears meanwhile, and the re-take gives
# up at LK_MAX_WAIT. check.sh's own functions (cut out as 24 does) pause the run: the next gate prints WAIT and does not
# run, check_end ends it 75 (GATES NOT RUN, no GATES FAILED), and no lock or ticket is left
{ sect_cut
  awk '$0 == "ck_quiet_wait() {" {p=1} p {print} p && /^}$/ {exit}' scripts/check.sh
  awk '$0 == "check_end() {" {p=1} p {print} p && /^}$/ {exit}' scripts/check.sh; } >"$T/sect47.sh"
sleep 60 & tg47=$!
out47=$(LK_MAX_WAIT=1 timeout 60 "$WL" heavy-build bash -c '. scripts/lock-lib.sh; . "$0/sect47.sh"; trap gpu_section_exit EXIT
  ps_report() { :; }; gate_time() { :; }
  fail=0 PHASE=run RUN_PART=all CHECK_MODE=full CHECK_T0=$(date +%s) QUAR_FILE=$0/quar47 CK_PAUSED=$0/paused47
  gpu_section_begin; [ "$GPU_OWN" = 1 ] && [ "$HB_SUSP" = 1 ] && echo begun
  { echo "$1 $(date +%s)"; lk_start "$1"; } >"$HOME/.vmmate/locks/train-gate.w47"
  mv "$HOME/.vmmate/locks/train-gate.w47" "$HOME/.vmmate/locks/train-gate"
  gpu_section_end
  ck_quiet_wait "next gate" || echo "next gate not run"
  check_end' "$T" "$tg47" 2>"$T/err47"); r47=$?
kill "$tg47"; wait "$tg47" 2>/dev/null
rm -f "$L/train-gate"
w47=$(grep -c '^WAIT  heavy-build re-take after the GPU section' <<<"$out47")
n47=$(grep -c '^WAIT  next gate (not run: heavy-build re-take' <<<"$out47")
[ "$r47" = 75 ] && grep -q '^begun$' <<<"$out47" && [ "$w47" = 1 ] && [ "$n47" = 1 ] && grep -q '^next gate not run$' <<<"$out47" \
  && grep -q '^GATES NOT RUN (heavy-build re-take' <<<"$out47" && ! grep -q 'GATES FAILED\|^FAIL' <<<"$out47" \
  && grep -q 'waiting (train gate running' "$T/err47" && [ ! -e "$L/heavy-build" ] && [ ! -e "$L/gpu-tests" ] \
  && [ "$(qn heavy-build)" = 0 ] && [ "$(qn gpu-tests)" = 0 ] \
  && ok "lane check's heavy-build re-take under a train gate gives up: paused (75, GATES NOT RUN), the next gate not run, nothing left" \
  || bad "re-take under a train gate (rc $r47, output '$(tr '\n' '|' <<<"$out47")', left $(ls -A "$L" | tr '\n' ' '))"

# 48. check.sh's functions are defined before they can first be called (FLK2 train-67 fix: its EXIT trap named
# gpu_section_exit, defined 90 lines below it, so the lane-check give-up's exit 75 printed "command not found"). Every
# top-level line of check.sh, the trap strings included, may use only functions defined above it in check.sh or in a
# script it sourced above it, and so may every function those call (transitively). Then a real early exit right
# after the trap (a bare check.sh --static giving up its lane-check slot under the quiet marker) runs the trap with
# no "command not found" and no "unbound variable"
cat >"$T/c48.py" <<'EOF'
import re, sys
DEF = re.compile(r'^([A-Za-z_][A-Za-z0-9_]*)\(\)\s*\{(.*)$')
SRC = re.compile(r'^(?:\.|source)\s+(scripts/[A-Za-z0-9_.-]+\.sh)\b')
def code(line):
    q = None
    for i, c in enumerate(line):
        if q:
            q = None if c == q else q
        elif c in '\'"':
            q = c
        elif c == '#' and (i == 0 or line[i - 1].isspace()):
            return line[:i]
    return line
def parse(path):
    top, defs, bodies, cur = [], {}, {}, None
    for n, line in enumerate(open(path), 1):
        if cur is None:
            m = DEF.match(line)
            if m:
                defs[m.group(1)] = n
                bodies[m.group(1)] = m.group(2)
                if not m.group(2).rstrip().endswith('}'):
                    cur = m.group(1)
                continue
            top.append((n, line))
        elif line.startswith('}'):
            cur = None
        else:
            bodies[cur] += '\n' + code(line)
    return top, defs, bodies
top, defs, bodies = parse(sys.argv[1])
libs = {}
for _, line in top:
    m = SRC.match(line.strip())
    if m and m.group(1) not in libs:
        libs[m.group(1)] = parse(m.group(1))
for _, ldefs, lbodies in libs.values():
    for k, v in lbodies.items():
        bodies.setdefault(k, v)
known = set(bodies)
CMD = re.compile(r'(?:^|[;&|({!)]|\$\(|trap\s+\'|\b(?:then|do|else|if|elif|while|until)\b)\s*'
                 r'(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*([A-Za-z_][A-Za-z0-9_]*)(?![\w=-])', re.M)
DQ = re.compile(r'"(?:[^"\\]|\\.)*"')
def uses(text):
    text = DQ.sub(lambda m: ';'.join(re.findall(r'\$\(([^()]*)\)', m.group(0))), text)
    return {w for w in CMD.findall(text) if w in known}
def closure(names):
    seen, todo = set(), list(names)
    while todo:
        f = todo.pop()
        if f in seen:
            continue
        seen.add(f)
        todo += uses(bodies.get(f, ''))
    return seen
defined, bad, checked = set(), [], 0
order = sorted([(n, 'def', name) for name, n in defs.items()] + [(n, 'top', line) for n, line in top])
for n, kind, x in order:
    if kind == 'def':
        defined.add(x)
        continue
    m = SRC.match(x.strip())
    if m:
        defined |= set(libs[m.group(1)][1])
    for f in sorted(closure(uses(code(x)))):
        checked += 1
        if f not in defined:
            bad.append('%s line %d' % (f, n))
print('checked %d' % checked if not bad else 'undefined: ' + ', '.join(bad[:8]))
EOF
ord48=$(python3 -I "$T/c48.py" scripts/check.sh)
sleep 60 & qp48=$!
{ echo "$qp48 $(( $(date +%s) + 600 )) selftest"; lk_start "$qp48"; } >"$L/quiet"
LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 timeout 60 scripts/check.sh --static >"$T/out48" 2>&1; r48=$?
kill "$qp48"; wait "$qp48" 2>/dev/null; rm -f "$L/quiet"
[[ $ord48 =~ ^checked\ [0-9]+$ ]] && [ "$r48" = 75 ] && grep -q 'no lane-check slot' "$T/out48" \
  && ! grep -q 'command not found\|unbound variable' "$T/out48" \
  && ok "check.sh: every function defined before its first call ($ord48 top-level uses); an early exit runs the trap cleanly" \
  || bad "check.sh definition order ($ord48; early exit rc $r48: $(grep 'command not found\|unbound variable\|no lane-check' "$T/out48" | tr '\n' ' '))"

# 49. QR-SEEK (11-25): a queue-runner job's outermost take (QR_PARK=1, QR_PARK_DIR) writes parkable.<pid> (its
#     start time) and removes it when it ends; under the quiet marker it parks before its wait clock starts (LK_MAX_WAIT=1
#     does not end it), shown as parked.<pid> (park time, then the start time), and runs once the marker goes; a stop
#     while parked removes both files; no file without QR_PARK=1, with LK_QR_PARK=0, or for a re-entered take; the
#     take's wait bound grows by QR_EXTEND_FILE (capped at QR_EXTEND_MAX) and the command's LK_DEADLINE stays as given
PD="$T/pd49"; mkdir -p "$PD"
dl49=$(( $(date +%s) + 100 ))
echo "5 0" >"$T/ext49"
o1=$(QR_PARK=1 QR_PARK_DIR=$PD LK_DEADLINE=$dl49 QR_EXTEND_FILE=$T/ext49 QR_EXTEND_MAX=60 timeout 20 "$WL" gpu-tests bash -c '
  . scripts/lock-lib.sh; p=$PPID
  [ "$(cat "$QR_PARK_DIR/parkable.$p")" = "$(lk_start "$p")" ] && [ ! -e "$QR_PARK_DIR/parked.$p" ] && echo "seen $LK_DEADLINE"'); r1=$?
l1=$(ls -A "$PD")
sleep 60 & qp49=$!
{ echo "$qp49 $(( $(date +%s) + 600 )) selftest"; lk_start "$qp49"; } >"$L/quiet"
QR_PARK=1 QR_PARK_DIR=$PD LK_ADMIT_STEP=0.2 LK_MAX_WAIT=1 "$WL" gpu-tests touch "$T/ran49" & w49=$!
for _ in $(seq 1 100); do [ -e "$PD/parked.$w49" ] && break; sleep 0.1; done
sleep 2
pk=$(cat "$PD/parked.$w49" 2>/dev/null | tr '\n' ' '); pkt=${pk%% *}; pa=$(cat "$PD/parkable.$w49" 2>/dev/null)
st49=$(lk_start "$w49"); ran_early=$([ -e "$T/ran49" ] && echo yes || echo no)
rm -f "$L/quiet"
timeout 20 bash -c "while kill -0 $w49 2>/dev/null; do sleep 0.1; done"; wait "$w49"; r2=$?
l2=$(ls -A "$PD")
{ echo "$qp49 $(( $(date +%s) + 600 )) selftest"; lk_start "$qp49"; } >"$L/quiet"
QR_PARK=1 QR_PARK_DIR=$PD LK_ADMIT_STEP=0.2 "$WL" gpu-tests touch "$T/ran49c" & w49c=$!
for _ in $(seq 1 100); do [ -e "$PD/parked.$w49c" ] && break; sleep 0.1; done
pk3=$([ -e "$PD/parked.$w49c" ] && [ -e "$PD/parkable.$w49c" ] && echo both)
kill -TERM "$w49c"; timeout 20 bash -c "while kill -0 $w49c 2>/dev/null; do sleep 0.1; done"; wait "$w49c"; r3=$?
l3=$(ls -A "$PD"); ran3=$([ -e "$T/ran49c" ] && echo yes || echo no)
kill "$qp49"; wait "$qp49" 2>/dev/null; rm -f "$L/quiet"
o4=$(QR_PARK_DIR=$PD timeout 20 "$WL" gpu-tests ls -A "$PD")
o5=$(QR_PARK=1 QR_PARK_DIR=$PD LK_QR_PARK=0 timeout 20 "$WL" gpu-tests ls -A "$PD")
o6=$(QR_PARK=1 QR_PARK_DIR=$PD timeout 20 "$WL" gpu-tests "$WL" gpu-tests ls -A "$PD" | grep -c '^parkable\.')
"$WL" gpu-tests sleep 8 & hp49=$!
for _ in $(seq 1 100); do [ -d "$L/gpu-tests" ] && break; sleep 0.1; done
s0=$SECONDS; LK_DEADLINE=$(( $(date +%s) + 1 )) LK_MAX_WAIT=0 timeout 20 "$WL" gpu-tests true; r7=$?; t7=$((SECONDS - s0))
echo "100 0" >"$T/ext49"
s0=$SECONDS; LK_DEADLINE=$(( $(date +%s) + 1 )) LK_MAX_WAIT=0 QR_EXTEND_FILE=$T/ext49 QR_EXTEND_MAX=3 timeout 20 "$WL" gpu-tests true; r8=$?; t8=$((SECONDS - s0))
kill "$hp49"; wait "$hp49" 2>/dev/null
l9=$(ls -A "$PD")
[ "$r1" = 0 ] && [ "$o1" = "seen $dl49" ] && [ -z "$l1" ] && [ "$ran_early" = no ] && [ -n "$st49" ] && [ "$pa" = "$st49" ] \
  && [ -n "$pkt" ] && [ -z "${pkt//[0-9]/}" ] && [ "$pk" = "$pkt $st49 " ] && [ "$r2" = 0 ] && [ -e "$T/ran49" ] && [ -z "$l2" ] && [ "$pk3" = both ] && [ "$r3" = 143 ] \
  && [ -z "$l3" ] && [ "$ran3" = no ] && [ -z "$o4" ] && [ -z "$o5" ] && [ "$o6" = 1 ] && [ "$r7" = 75 ] && [ "$r8" = 75 ] \
  && [ "$t7" -le 2 ] && [ "$t8" -ge 3 ] && [ "$t8" -le 6 ] && [ -z "$l9" ] \
  && ok "QR-SEEK: a QR_PARK=1 take writes parkable.<pid>, parks as parked.<pid> under the quiet marker (no wait clock), runs after it; files go on exit and on a stop; none without QR_PARK, with LK_QR_PARK=0 or on re-entry; the wait bound grows by QR_EXTEND_FILE" \
  || bad "QR-SEEK with-lock park (r1 $r1 '$o1' l1 '$l1' early $ran_early pa '$pa' st '$st49' pk '$pk' r2 $r2 l2 '$l2' pk3 '$pk3' r3 $r3 l3 '$l3' ran3 $ran3 o4 '$o4' o5 '$o5' o6 '$o6' r7 $r7 t7 $t7 r8 $r8 t8 $t8 l9 '$l9')"

# 49b. QR-SEEK: a QR_PARK=1 take that is already waiting when the quiet marker goes up parks too,
#     (a) in admission (here behind a train gate): parked.<pid> shows while the marker is on, the take stays out of
#     admission when the gate ends meanwhile, its wait bound (LK_MAX_WAIT=3) does not run while parked, and it runs
#     once the marker goes; (b) in the lock wait (a held gpu-tests slot): it leaves the queue and is granted no slot
#     when the holder ends during the window; a stop while parked there removes both files
PD="$T/pd49b"; mkdir -p "$PD"
sleep 60 & tg49=$!
{ echo "$tg49 $(date +%s)"; lk_start "$tg49"; } >"$L/train-gate"
QR_PARK=1 QR_PARK_DIR=$PD LK_ADMIT_STEP=0.2 LK_MAX_WAIT=3 "$WL" heavy-build touch "$T/ran49b" 2>"$T/err49b" & w49b=$!
for _ in $(seq 1 100); do grep -q 'waiting for admission' "$T/err49b" 2>/dev/null && break; sleep 0.1; done
a0=$([ -e "$PD/parkable.$w49b" ] && [ ! -e "$PD/parked.$w49b" ] && echo waiting)
sleep 60 & qp49b=$!
{ echo "$qp49b $(( $(date +%s) + 600 )) selftest"; lk_start "$qp49b"; } >"$L/quiet"
for _ in $(seq 1 100); do [ -e "$PD/parked.$w49b" ] && break; sleep 0.1; done
pkb=$(sed -n 2p "$PD/parked.$w49b" 2>/dev/null); stb=$(lk_start "$w49b")
kill "$tg49"; wait "$tg49" 2>/dev/null; rm -f "$L/train-gate"
sleep 4
a1=$([ -e "$PD/parked.$w49b" ] && [ ! -e "$T/ran49b" ] && [ ! -d "$L/heavy-build" ] && [ ! -d "$L/heavy-build.s1" ] && kill -0 "$w49b" 2>/dev/null && echo parked)
rm -f "$L/quiet"
timeout 20 bash -c "while kill -0 $w49b 2>/dev/null; do sleep 0.1; done"; wait "$w49b"; rb=$?
lb=$(ls -A "$PD")
"$WL" gpu-tests sleep 30 & hp49b=$!
for _ in $(seq 1 100); do [ -d "$L/gpu-tests" ] && break; sleep 0.1; done
QR_PARK=1 QR_PARK_DIR=$PD LK_ADMIT_STEP=0.2 LK_MAX_WAIT=3 "$WL" gpu-tests touch "$T/ran49c" & w49d=$!
for _ in $(seq 1 100); do [ -n "$(ls -A "$L/.gpu-tests.queue" 2>/dev/null)" ] && break; sleep 0.1; done
q0=$(ls -A "$L/.gpu-tests.queue" 2>/dev/null | wc -l | tr -d ' ')
{ echo "$qp49b $(( $(date +%s) + 600 )) selftest"; lk_start "$qp49b"; } >"$L/quiet"
for _ in $(seq 1 100); do [ -e "$PD/parked.$w49d" ] && break; sleep 0.1; done
q1=$(ls -A "$L/.gpu-tests.queue" 2>/dev/null | wc -l | tr -d ' ')
kill "$hp49b"; wait "$hp49b" 2>/dev/null
timeout 20 bash -c "while [ -d '$L/gpu-tests' ]; do sleep 0.1; done"
sleep 4
a2=$([ -e "$PD/parked.$w49d" ] && [ -e "$PD/parkable.$w49d" ] && [ ! -e "$T/ran49c" ] && [ ! -d "$L/gpu-tests" ] && kill -0 "$w49d" 2>/dev/null && echo parked)
kill -TERM "$w49d"; timeout 20 bash -c "while kill -0 $w49d 2>/dev/null; do sleep 0.1; done"; wait "$w49d"; rd=$?
ld=$(ls -A "$PD"); ran49c=$([ -e "$T/ran49c" ] && echo yes || echo no)
kill "$qp49b"; wait "$qp49b" 2>/dev/null; rm -f "$L/quiet"
[ "$a0" = waiting ] && [ -n "$stb" ] && [ "$pkb" = "$stb" ] && [ "$a1" = parked ] && [ "$rb" = 0 ] && [ -e "$T/ran49b" ] && [ -z "$lb" ] \
  && [ "$q0" = 1 ] && [ "$q1" = 0 ] && [ "$a2" = parked ] && [ "$rd" = 143 ] && [ -z "$ld" ] && [ "$ran49c" = no ] \
  && ok "QR-SEEK: a QR_PARK=1 take already waiting in admission or in the lock queue when the marker goes up parks (parked.<pid>, out of the queue), is admitted or granted nothing during the window, keeps its wait bound, runs after it; a stop while parked removes both files" \
  || bad "QR-SEEK park while waiting (a0 '$a0' pkb '$pkb' stb '$stb' a1 '$a1' rb $rb lb '$lb' q0 $q0 q1 $q1 a2 '$a2' rd $rd ld '$ld' ran $ran49c; $(tr '\n' ' ' <"$T/err49b"))"

# 49c. QR-SEEK: a take parked in the lock queue goes through admission again when the marker goes:
#     the slots free up during the window and the load is high once it ends, so it waits for admission (no slot), and
#     takes a slot and runs once the load drops
PD="$T/pd49c"; mkdir -p "$PD"; echo 0 >"$T/load49c"
LK_SLOTS=2 "$WL" heavy-build sleep 30 & hp49c=$!
for _ in $(seq 1 100); do [ -d "$L/heavy-build" ] && [ -d "$L/heavy-build.s1" ] && break; sleep 0.1; done
QR_PARK=1 QR_PARK_DIR=$PD LK_ADMIT=1 LK_FAKE_LOAD1_FILE=$T/load49c LK_ADMIT_STEP=0.2 LK_MAX_WAIT=20 \
  "$WL" heavy-build touch "$T/ran49e" 2>"$T/err49c" & w49e=$!
for _ in $(seq 1 100); do [ -n "$(ls -A "$L/.heavy-build.queue" 2>/dev/null)" ] && break; sleep 0.1; done
sleep 60 & qp49c=$!
{ echo "$qp49c $(( $(date +%s) + 600 )) selftest"; lk_start "$qp49c"; } >"$L/quiet"
for _ in $(seq 1 100); do [ -e "$PD/parked.$w49e" ] && break; sleep 0.1; done
c0=$([ -e "$PD/parked.$w49e" ] && echo parked)
kill "$hp49c"; wait "$hp49c" 2>/dev/null
timeout 20 bash -c "while [ -d '$L/heavy-build' ] || [ -d '$L/heavy-build.s1' ]; do sleep 0.1; done"
echo 50 >"$T/load49c"; rm -f "$L/quiet"
for _ in $(seq 1 100); do grep -q 'waiting for admission (load 50' "$T/err49c" 2>/dev/null && break; sleep 0.1; done
sleep 1
c1=$([ ! -e "$PD/parked.$w49e" ] && [ ! -e "$T/ran49e" ] && [ ! -d "$L/heavy-build" ] && [ ! -d "$L/heavy-build.s1" ] \
  && grep -q 'waiting for admission (load 50' "$T/err49c" && kill -0 "$w49e" 2>/dev/null && echo admission)
echo 0 >"$T/load49c"
timeout 20 bash -c "while kill -0 $w49e 2>/dev/null; do sleep 0.1; done"; wait "$w49e"; re=$?
le=$(ls -A "$PD")
kill "$qp49c"; wait "$qp49c" 2>/dev/null; rm -f "$L/quiet"
[ "$c0" = parked ] && [ "$c1" = admission ] && [ "$re" = 0 ] && [ -e "$T/ran49e" ] && [ -z "$le" ] \
  && ok "QR-SEEK: a take parked in the lock queue goes through admission again after the window (no slot at a high load, runs once it drops)" \
  || bad "QR-SEEK admission after a queue park (c0 '$c0' c1 '$c1' re $re le '$le'; $(tr '\n' ' ' <"$T/err49c"))"

# 50. stdin (a python reading its script from a heredoc under with-lock.sh apps ran nothing, rc 0): the
#     command keeps the caller's stdin after an admission wait (here behind a train gate), with no wait, under an LK_QOS
#     clamp and through scripts/nocrash.sh
sleep 60 & tg50=$!
{ echo "$tg50 $(date +%s)"; lk_start "$tg50"; } >"$L/train-gate"
( sleep 2; kill "$tg50" 2>/dev/null; rm -f "$L/train-gate" ) & k50=$!
s1=$(LK_ADMIT_STEP=0.2 timeout 30 "$WL" heavy-build bash -c 'cat' 2>"$T/err50" <<'EOF'
line one
line two
EOF
)
wait "$k50" 2>/dev/null; wait "$tg50" 2>/dev/null
w50=$(grep -c 'waiting for admission' "$T/err50")
s2=$(printf 'x\n' | timeout 20 "$WL" gpu-tests cat)
s3=y; command -v taskpolicy >/dev/null && s3=$(printf 'y\n' | LK_QOS=background timeout 20 "$WL" light-build cat 2>/dev/null)
s4=$(timeout 20 "$WL" gpu-tests scripts/nocrash.sh python3 -I - 2>/dev/null <<'EOF'
print("py ran")
EOF
)
[ "$s1" = "line one
line two" ] && [ "$w50" -ge 1 ] && [ "$s2" = x ] && [ "$s3" = y ] && [ "$s4" = "py ran" ] \
  && ok "stdin: the command keeps the caller's stdin after an admission wait, without one, under LK_QOS and through nocrash.sh" \
  || bad "stdin (s1 '$s1' w $w50 s2 '$s2' s3 '$s3' s4 '$s4')"

# 21b. a missing QR_EXTEND_FILE (a runner job with no extend file yet) prints nothing and keeps the bound as given: a stray
#     stderr line breaks every caller that checks a clean stderr (check.sh's env-scrub selftest via detach.sh)
dl21b=$(( $(date +%s) + 100 ))
e21b=$(LK_DEADLINE=$dl21b QR_EXTEND_FILE="$T/missing-ext21b" QR_EXTEND_MAX=60 timeout 20 "$WL" gpu-tests bash -c 'echo "seen $LK_DEADLINE"' 2>&1 >"$T/o21b"); r21b=$?
[ "$r21b" = 0 ] && [ -z "$e21b" ] && [ "$(cat "$T/o21b")" = "seen $dl21b" ] \
  && ok "QR-SEEK: a missing QR_EXTEND_FILE prints nothing on stderr and leaves LK_DEADLINE as given" \
  || bad "QR-SEEK missing QR_EXTEND_FILE (rc $r21b stderr '$e21b' out '$(cat "$T/o21b" 2>/dev/null)')"

# 22. no ticket or temporary file left in any queue; queues are mode 700
left=$(find "$L" -path '*.queue/*' 2>/dev/null)
modes=$(find "$L" -maxdepth 1 -name '.*.queue' -type d ! -perm 700 2>/dev/null)
[ -z "$left" ] && [ -z "$modes" ] && ok "queues empty and private" || bad "queue leftovers: $left $modes"

[ "$fails" = 0 ] && echo "lock selftest: ok" || { echo "lock selftest: $fails failed"; exit 1; }
