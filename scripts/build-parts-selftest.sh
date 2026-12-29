#!/bin/bash
# check.sh static gate: tests check.sh's parallel build phase (VMMATE_CHECK_BUILD_PAR,
# build_parts_start/wait/check, before_run, tg_build_done, build_parts_exit) by running the
# real scripts/check.sh with a planted gate list and stub step commands in a throwaway HOME
# and tree (no cargo builds, no run phase). Proves: parallel overlap of main/x86/drop and solo
# ndll perf ordering; failure propagation in every part and solo under VMMATE_CHECK_KEEP_GOING=1;
# SIGKILL of x86 or drop parts detected ("ended without a result"); missing step caught by the
# seen/ran check; VMMATE_CHECK_BEFORE_RUN ordering and fail-stop; VMMATE_CHECK_BUILD_PAR=0 serial
# mode; LK_TRAIN=1 train-gate "light-build ok" line dropped before ndll perf and removed on exit;
# SIGTERM cleanup of background parts and build temp dir.
set -u
cd "$(dirname "$0")/.." || exit 1
REPO=$PWD
if ! command -v timeout >/dev/null 2>&1; then
  echo "build-parts selftest: SKIPPED (no timeout command: brew install coreutils)"; exit 0
fi

# Start from a clean caller environment (unset lock and check variables)
for v in $(compgen -e); do
  case $v in
    LK_TRAIN|LK_PRIORITY|VMMATE_LOCK_*|VMMATE_LANE|VMMATE_CHECK_*|CARGO_BUILD_TARGET_DIR) unset "$v" ;;
  esac
done

case ${TMPDIR:-/tmp} in
  /Volumes|/Volumes/*) T=$(TMPDIR=/tmp mktemp -d) ;;
  *) T=$(mktemp -d) ;;
esac
[ -n "${T:-}" ] && [ -d "$T" ] || { echo "FAIL  could not create temp dir" >&2; exit 1; }
BG12= CK12=
cleanup() {
  [ -n "${CK12:-}" ] && kill -TERM "$CK12" 2>/dev/null || true
  [ -n "${BG12:-}" ] && kill -TERM "$BG12" 2>/dev/null || true
  rm -rf "$T"
}
trap cleanup EXIT

mkdir -p "$T/tree/scripts" "$T/tree/crates/vmmate-envscrub" \
  "$T/home/.vmmate/locks" "$T/home/.vmmate/work" "$T/bin" "$T/target" "$T/tmp"
for f in "$REPO/scripts"/*; do
  b=${f##*/}
  [ "$b" = check.sh ] && continue
  ln -s "$f" "$T/tree/scripts/$b"
done
ln -s "$REPO/crates/vmmate-envscrub/denylist.txt" "$T/tree/crates/vmmate-envscrub/denylist.txt"
export HOME="$T/home"

# Build $T/tree/scripts/check.sh (and case 8's check-badpart.sh) from the real scripts/check.sh
python3 -I - "$REPO/scripts/check.sh" "$T/tree/scripts/check.sh" "$T/tree/scripts/check-badpart.sh" <<'PY' || exit 1
import re
import sys

src_path, dst_path, bad_path = sys.argv[1], sys.argv[2], sys.argv[3]
with open(src_path, "r") as f:
    lines = f.readlines()

out = []
i = 0
gates_hits = 0
while i < len(lines):
    if lines[i] == "gates() {\n":
        gates_hits += 1
        out.append("gates() {\n")
        out.append('  . "$PLANT"\n')
        depth = 1
        i += 1
        while i < len(lines) and depth > 0:
            if re.match(r"^[A-Za-z_][A-Za-z0-9_]*\(\)\s*\{\s*$", lines[i]):
                depth += 1
            elif lines[i] == "}\n" or lines[i] == "}":
                depth -= 1
            i += 1
        if depth != 0:
            sys.stderr.write("build-parts-selftest: unmatched closing brace for gates() in check.sh\n")
            sys.exit(1)
        out.append("}\n")
    else:
        out.append(lines[i])
        i += 1

if gates_hits != 1:
    sys.stderr.write("build-parts-selftest: expected 1 gates() definition in check.sh, found %d\n" % gates_hits)
    sys.exit(1)

out2 = []
bp_hits = 0
for line in out:
    out2.append(line)
    if line.startswith('PHASE=total gate_time "build phase"'):
        bp_hits += 1
        out2.append("check_end\n")

if bp_hits != 1:
    sys.stderr.write("build-parts-selftest: expected 1 build phase gate_time line in check.sh, found %d\n" % bp_hits)
    sys.exit(1)

text = "".join(out2)
with open(dst_path, "w") as f:
    f.write(text)

old = '"source drop") BP_NAME=drop'
new = '"source drop") BP_NAME=nowhere'
cnt = text.count(old)
if cnt != 1:
    sys.stderr.write("build-parts-selftest: expected 1 %r in check.sh, found %d\n" % (old, cnt))
    sys.exit(1)
with open(bad_path, "w") as f:
    f.write(text.replace(old, new, 1))
PY
chmod +x "$T/tree/scripts/check.sh" "$T/tree/scripts/check-badpart.sh"
bash -n "$T/tree/scripts/check.sh" || { echo "FAIL  generated check.sh has syntax errors" >&2; exit 1; }
bash -n "$T/tree/scripts/check-badpart.sh" || { echo "FAIL  generated check-badpart.sh has syntax errors" >&2; exit 1; }

cat >"$T/plant.sh" <<'EOF'
export CK_MAIN_PID=$$
[ "$PHASE" = static ] && [ -n "${CK_PID_FILE:-}" ] && printf '%s\n' "$$" >"$CK_PID_FILE"
gate "clippy host" "$STEP" clippy
after_clippy_host
tgate "tests x86 emulator release" env A=1 cargo test -p x86
gate "m1" "$STEP" m1
gate "m2" "$STEP" m2
gate "source drop" "$STEP" drop
gate "ndll perf (no native path slower)" "$STEP" ndll
EOF

cat >"$T/step.py" <<'PY'
import os
import shutil
import signal
import subprocess
import sys
import time

name = sys.argv[1]
trace = os.environ["TRACE"]
tdir = os.environ["STEP_T"]


def listed(fname):
    p = os.path.join(tdir, fname)
    if not os.path.isfile(p):
        return False
    with open(p, "r") as f:
        return any(line.strip() == name for line in f)


def log(ev):
    with open(trace, "a") as f:
        f.write("%s %s %.6f\n" % (name, ev, time.time()))


def find_part_pid(main_pid):
    p = os.getpid()
    seen = set()
    while p > 1 and p not in seen:
        seen.add(p)
        r = subprocess.run(["ps", "-o", "ppid=", "-p", str(p)], capture_output=True, text=True)
        if r.returncode != 0:
            return None
        s = r.stdout.strip()
        if not s.isdigit():
            return None
        pp = int(s)
        if pp == main_pid:
            return p
        p = pp
    return None


log("start")

copy_dir = os.environ.get("STEP_COPY_TG", "")
if copy_dir:
    os.makedirs(copy_dir, exist_ok=True)
    src = os.path.join(os.environ["HOME"], ".vmmate", "locks", "train-gate")
    if os.path.isfile(src):
        shutil.copyfile(src, os.path.join(copy_dir, name))

if listed("killpart"):
    main_pid = int(os.environ["CK_MAIN_PID"])
    part = find_part_pid(main_pid)
    if part is None or part == os.getpid() or part == main_pid:
        sys.stderr.write("step %s: could not find build part pid under %d (got %r)\n" % (name, main_pid, part))
        sys.exit(2)
    os.kill(part, signal.SIGKILL)
    sys.exit(0)

long_names = os.environ.get("STEP_LONG_NAMES", "").split()
if name in long_names:
    dur = float(os.environ.get("STEP_LONG_S", "30"))
else:
    dur = float(os.environ.get("STEP_S", "0.2"))
if dur > 0:
    time.sleep(dur)

log("end")

if listed("fail"):
    sys.stderr.write("planted failure in %s\n" % name)
    sys.exit(1)
sys.exit(0)
PY

cat >"$T/step" <<'EOF'
#!/bin/bash
exec python3 -I "$STEP_PY" "$@"
EOF
chmod +x "$T/step"

cat >"$T/bin/cargo" <<'EOF'
#!/bin/bash
has_norun=0
for a in "$@"; do [ "$a" = --no-run ] && has_norun=1; done
if [ "${1:-}" = test ] && [ "$has_norun" != 1 ]; then
  echo "cargo stub: expected --no-run from tgate, got: $*" >&2
  exit 2
fi
exec "$STEP" x86
EOF
chmod +x "$T/bin/cargo"

cat >"$T/before-run.py" <<'PY'
import os
import sys
import time

trace = os.environ["TRACE"]
tdir = os.environ["STEP_T"]
with open(trace, "a") as f:
    f.write("before-run start %.6f\n" % time.time())
time.sleep(0.05)
with open(trace, "a") as f:
    f.write("before-run end %.6f\n" % time.time())
if os.path.exists(os.path.join(tdir, "before-run-fail")):
    sys.stderr.write("planted before-run failure\n")
    sys.exit(1)
PY

cat >"$T/before-run" <<'EOF'
#!/bin/bash
exec python3 -I "$STEP_T/before-run.py"
EOF
chmod +x "$T/before-run"

cat >"$T/verify.py" <<'PY'
import os
import subprocess
import sys

ALL_STEPS = ("clippy", "x86", "m1", "m2", "drop", "ndll")
PRE_NDLL = ("clippy", "x86", "m1", "m2", "drop")
EXPECTED_TIMES = {
    "clippy host",
    "tests x86 emulator release (prebuild)",
    "m1",
    "m2",
    "source drop",
    "ndll perf (no native path slower)",
}


def parse_trace(path):
    starts, ends = {}, {}
    with open(path, "r") as f:
        for line in f:
            parts = line.split()
            if len(parts) != 3:
                continue
            name, ev, ts = parts[0], parts[1], float(parts[2])
            if ev == "start":
                if name in starts:
                    raise SystemExit("duplicate start for %s" % name)
                starts[name] = ts
            elif ev == "end":
                if name in ends:
                    raise SystemExit("duplicate end for %s" % name)
                ends[name] = ts
    return starts, ends


mode = sys.argv[1]

if mode == "case1":
    starts, ends = parse_trace(sys.argv[2])
    if set(starts) != set(ALL_STEPS) or set(ends) != set(ALL_STEPS):
        raise SystemExit("trace steps mismatch: starts=%s ends=%s" % (sorted(starts), sorted(ends)))
    if not (max(starts["x86"], starts["drop"], starts["m1"]) < min(ends["x86"], ends["drop"], ends["m1"])):
        raise SystemExit(
            "x86/drop/m1 did not overlap: x86=(%.3f,%.3f) drop=(%.3f,%.3f) m1=(%.3f,%.3f)"
            % (starts["x86"], ends["x86"], starts["drop"], ends["drop"], starts["m1"], ends["m1"])
        )
    for s in PRE_NDLL:
        if starts["ndll"] < ends[s]:
            raise SystemExit("ndll started (%.3f) before %s ended (%.3f)" % (starts["ndll"], s, ends[s]))
    seen = {}
    with open(sys.argv[3], "r") as f:
        for line in f:
            cols = line.rstrip("\n").split("\t")
            if len(cols) >= 8 and cols[3] == "build":
                seen[cols[4]] = seen.get(cols[4], []) + [cols[7]]
    if set(seen) != EXPECTED_TIMES:
        raise SystemExit("times.tsv build rows mismatch: got %s" % sorted(seen))
    for k, vals in seen.items():
        if vals != ["PASS"]:
            raise SystemExit("times.tsv row %r expected ['PASS'], got %r" % (k, vals))

elif mode == "all_ran":
    starts, ends = parse_trace(sys.argv[2])
    if set(starts) != set(ALL_STEPS) or set(ends) != set(ALL_STEPS):
        raise SystemExit("not all steps ran: starts=%s ends=%s" % (sorted(starts), sorted(ends)))

elif mode == "case9_pass":
    starts, ends = parse_trace(sys.argv[2])
    want = set(ALL_STEPS) | {"before-run"}
    if set(starts) != want or set(ends) != want:
        raise SystemExit("case9 pass steps mismatch: starts=%s ends=%s" % (sorted(starts), sorted(ends)))
    for s in PRE_NDLL:
        if starts["before-run"] < ends[s]:
            raise SystemExit("before-run started (%.3f) before %s ended (%.3f)" % (starts["before-run"], s, ends[s]))
    if starts["ndll"] < ends["before-run"]:
        raise SystemExit("ndll started (%.3f) before before-run ended (%.3f)" % (starts["ndll"], ends["before-run"]))

elif mode == "case9_fail":
    starts, ends = parse_trace(sys.argv[2])
    if "before-run" not in starts or "before-run" not in ends:
        raise SystemExit("before-run did not run: %s" % sorted(starts))
    if "ndll" in starts or "ndll" in ends:
        raise SystemExit("ndll started despite failing before-run")

elif mode == "case10":
    starts, ends = parse_trace(sys.argv[2])
    want = set(ALL_STEPS) | {"before-run"}
    if set(starts) != want or set(ends) != want:
        raise SystemExit("case10 steps mismatch: starts=%s ends=%s" % (sorted(starts), sorted(ends)))
    for s in ALL_STEPS:
        if ends["before-run"] > starts[s]:
            raise SystemExit("before-run ended (%.3f) after %s started (%.3f)" % (ends["before-run"], s, starts[s]))
    intervals = sorted((starts[k], ends[k], k) for k in want)
    for (s0, e0, k0), (s1, e1, k1) in zip(intervals, intervals[1:]):
        if e0 > s1:
            raise SystemExit("overlap in serial mode: %s ended %.3f > %s started %.3f" % (k0, e0, k1, s1))

elif mode == "case11":
    cdir = sys.argv[2]
    for k in ("m1", "x86", "drop"):
        p = os.path.join(cdir, k)
        if not os.path.isfile(p):
            raise SystemExit("missing train-gate copy for %s" % k)
        with open(p, "r") as f:
            lines = f.read().splitlines()
        if len(lines) != 3 or lines[2] != "light-build ok":
            raise SystemExit("%s saw train-gate %r, expected 3 lines ending 'light-build ok'" % (k, lines))
    p = os.path.join(cdir, "ndll")
    if not os.path.isfile(p):
        raise SystemExit("missing train-gate copy for ndll")
    with open(p, "r") as f:
        lines = f.read().splitlines()
    if len(lines) != 2 or not lines[0] or not lines[1]:
        raise SystemExit("ndll saw train-gate %r, expected 2 non-empty lines" % (lines,))

elif mode == "procs":
    t = os.environ["CHECK_T"]
    me = {os.getpid(), os.getppid()}
    out = subprocess.check_output(["ps", "-eo", "pid=,stat=,command="], text=True)
    for line in out.splitlines():
        parts = line.strip().split(None, 2)
        if len(parts) < 3:
            continue
        pid_s, stat, cmd = parts
        if stat.startswith("Z"):
            continue
        if pid_s.isdigit() and int(pid_s) not in me and t in cmd:
            print("%s %s" % (pid_s, cmd))

else:
    raise SystemExit("unknown verify mode: %s" % mode)
PY

fails=0
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; fails=$((fails + 1)); }

run_ck() {
  local script=$1; shift
  rm -f "$T/times.tsv" "$T/trace" "$T/out"
  timeout 60 env \
    VMMATE_NOCRASH=0 \
    VMMATE_CHECK_SLOT=0 \
    VMMATE_CHECK_TIMES="$T/times.tsv" \
    VMMATE_CHECK_LOGS= \
    CARGO_TARGET_DIR="$T/target" \
    PLANT="$T/plant.sh" \
    STEP="$T/step" \
    STEP_PY="$T/step.py" \
    STEP_T="$T" \
    TRACE="$T/trace" \
    PATH="$T/bin:$PATH" \
    ${1+"$@"} \
    "$script" >"$T/out" 2>&1
}

# 1. all pass: rc 0, last line "ALL GATES PASS", times.tsv rows, x86/drop/m1 overlap, ndll after all
rm -f "$T/fail" "$T/killpart" "$T/before-run-fail"
run_ck "$T/tree/scripts/check.sh" STEP_S=1.0; rc=$?
last=$(tail -1 "$T/out" 2>/dev/null)
v1=$(python3 -I "$T/verify.py" case1 "$T/trace" "$T/times.tsv" 2>&1); vrc=$?
if [ "$rc" = 0 ] && [ "$last" = "ALL GATES PASS" ] && [ "$vrc" = 0 ]; then
  ok "1 all pass (overlap x86/drop/m1, ndll solo after all, times.tsv rows)"
else
  bad "1 all pass (rc $rc, last '$last', verify: $v1)"
fi

# 2-5. planted failure in x86, source drop, m2, ndll perf (VMMATE_CHECK_KEEP_GOING=1)
run_fail_case() {
  local num=$1 step_name=$2 gate_name=$3 rc v vrc
  rm -f "$T/fail" "$T/killpart" "$T/before-run-fail"
  printf '%s\n' "$step_name" >"$T/fail"
  run_ck "$T/tree/scripts/check.sh" STEP_S=0.1 VMMATE_CHECK_KEEP_GOING=1; rc=$?
  v=$(python3 -I "$T/verify.py" all_ran "$T/trace" 2>&1); vrc=$?
  if [ "$rc" = 1 ] && grep -qxF "GATES FAILED" "$T/out" && ! grep -qF "ALL GATES PASS" "$T/out" \
    && grep -qF "FAIL  $gate_name" "$T/out" && [ "$vrc" = 0 ]; then
    ok "$num planted failure in $gate_name (rc 1, GATES FAILED, FAIL line, other steps ran)"
  else
    bad "$num planted failure in $gate_name (rc $rc, verify: $v, tail: $(tail -5 "$T/out" | tr '\n' '|'))"
  fi
}
run_fail_case 2 x86 "tests x86 emulator release"
run_fail_case 3 drop "source drop"
run_fail_case 4 m2 "m2"
run_fail_case 5 ndll "ndll perf (no native path slower)"

# 6-7. x86 part and drop part killed with SIGKILL
run_kill_case() {
  local num=$1 part=$2 rc
  rm -f "$T/fail" "$T/killpart" "$T/before-run-fail"
  printf '%s\n' "$part" >"$T/killpart"
  run_ck "$T/tree/scripts/check.sh" STEP_S=0.1; rc=$?
  if [ "$rc" = 1 ] && grep -qF "FAIL  build part $part ended without a result" "$T/out" \
    && grep -qxF "GATES FAILED" "$T/out" && ! grep -qF "ALL GATES PASS" "$T/out"; then
    ok "$num SIGKILL $part build part (ended without a result, rc 1)"
  else
    bad "$num SIGKILL $part build part (rc $rc, tail: $(tail -6 "$T/out" | tr '\n' '|'))"
  fi
}
run_kill_case 6 x86
run_kill_case 7 drop

# 8. step that no part runs ("source drop" -> BP_NAME=nowhere)
rm -f "$T/fail" "$T/killpart" "$T/before-run-fail"
run_ck "$T/tree/scripts/check-badpart.sh" STEP_S=0.1; rc=$?
if [ "$rc" = 1 ] && grep -qF "steps not run exactly once" "$T/out" \
  && grep -qxF "GATES FAILED" "$T/out" && ! grep -qF "ALL GATES PASS" "$T/out" \
  && ! grep -q '^drop start ' "$T/trace"; then
  ok "8 unowned step (BP_NAME=nowhere: steps not run exactly once, rc 1)"
else
  bad "8 unowned step (rc $rc, tail: $(tail -6 "$T/out" | tr '\n' '|'))"
fi

# 9. VMMATE_CHECK_BEFORE_RUN: passing runs after all parts and before ndll; failing exits 1, ndll never starts
rm -f "$T/fail" "$T/killpart" "$T/before-run-fail"
run_ck "$T/tree/scripts/check.sh" STEP_S=0.2 VMMATE_CHECK_BEFORE_RUN="$T/before-run"; rc9a=$?
last9a=$(tail -1 "$T/out" 2>/dev/null)
v9a=$(python3 -I "$T/verify.py" case9_pass "$T/trace" 2>&1); vrc9a=$?
touch "$T/before-run-fail"
run_ck "$T/tree/scripts/check.sh" STEP_S=0.1 VMMATE_CHECK_BEFORE_RUN="$T/before-run"; rc9b=$?
v9b=$(python3 -I "$T/verify.py" case9_fail "$T/trace" 2>&1); vrc9b=$?
rm -f "$T/before-run-fail"
if [ "$rc9a" = 0 ] && [ "$last9a" = "ALL GATES PASS" ] && [ "$vrc9a" = 0 ] \
  && [ "$rc9b" = 1 ] && grep -qxF "GATES FAILED" "$T/out" && ! grep -qF "ALL GATES PASS" "$T/out" \
  && [ "$vrc9b" = 0 ]; then
  ok "9 VMMATE_CHECK_BEFORE_RUN (after parts, before ndll; failing stops before ndll, rc 1)"
else
  bad "9 VMMATE_CHECK_BEFORE_RUN (pass rc $rc9a last '$last9a' v '$v9a'; fail rc $rc9b v '$v9b')"
fi

# 10. VMMATE_CHECK_BUILD_PAR=0: same steps, no overlap, before-run first, rc 0
rm -f "$T/fail" "$T/killpart" "$T/before-run-fail"
run_ck "$T/tree/scripts/check.sh" STEP_S=0.15 VMMATE_CHECK_BUILD_PAR=0 VMMATE_CHECK_BEFORE_RUN="$T/before-run"; rc=$?
last10=$(tail -1 "$T/out" 2>/dev/null)
v10=$(python3 -I "$T/verify.py" case10 "$T/trace" 2>&1); vrc10=$?
if [ "$rc" = 0 ] && [ "$last10" = "ALL GATES PASS" ] && [ "$vrc10" = 0 ]; then
  ok "10 VMMATE_CHECK_BUILD_PAR=0 (serial, no overlap, before-run first, rc 0)"
else
  bad "10 VMMATE_CHECK_BUILD_PAR=0 (rc $rc, last '$last10', verify: $v10)"
fi

# 11. LK_TRAIN=1: train-gate marker has "light-build ok" during parts, 2 lines in ndll, gone after run
rm -f "$T/fail" "$T/killpart" "$T/before-run-fail" "$HOME/.vmmate/locks/train-gate"
rm -rf "$T/tgcopy"
run_ck "$T/tree/scripts/check.sh" STEP_S=0.15 LK_TRAIN=1 STEP_COPY_TG="$T/tgcopy" VMMATE_CHECK_BEFORE_RUN="$T/before-run"; rc=$?
v11=$(python3 -I "$T/verify.py" case11 "$T/tgcopy" 2>&1); vrc11=$?
if [ "$rc" = 0 ] && [ "$vrc11" = 0 ] && [ ! -e "$HOME/.vmmate/locks/train-gate" ]; then
  ok "11 LK_TRAIN=1 (light-build ok during parts, 2 lines in ndll, marker gone on exit)"
else
  bad "11 LK_TRAIN=1 (rc $rc, verify: $v11, marker left: $([ -e "$HOME/.vmmate/locks/train-gate" ] && echo yes || echo no))"
fi

# 12. SIGTERM to check.sh while parts run: within 10 s no process containing $T and no build temp dir left
rm -f "$T/fail" "$T/killpart" "$T/before-run-fail" "$T/times.tsv" "$T/trace" "$T/out" "$T/ck12.pid"
rm -rf "$T/tmp" && mkdir -p "$T/tmp"
timeout 60 env \
  VMMATE_NOCRASH=0 \
  VMMATE_CHECK_SLOT=0 \
  VMMATE_CHECK_TIMES="$T/times.tsv" \
  VMMATE_CHECK_LOGS= \
  CARGO_TARGET_DIR="$T/target" \
  TMPDIR="$T/tmp" \
  PLANT="$T/plant.sh" \
  STEP="$T/step" \
  STEP_PY="$T/step.py" \
  STEP_T="$T" \
  TRACE="$T/trace" \
  CK_PID_FILE="$T/ck12.pid" \
  STEP_S=0.3 \
  STEP_LONG_NAMES="x86 drop" \
  STEP_LONG_S=30 \
  PATH="$T/bin:$PATH" \
  "$T/tree/scripts/check.sh" >"$T/out" 2>&1 &
BG12=$!

saw_parts=0 saw_bd=
for _ in $(seq 1 150); do
  bd12=$(ls -d "$T/tmp"/vmmate-check-build.* 2>/dev/null | head -1)
  if [ -s "$T/ck12.pid" ] && [ -n "$bd12" ] \
    && grep -q '^x86 start ' "$T/trace" 2>/dev/null \
    && grep -q '^drop start ' "$T/trace" 2>/dev/null \
    && grep -q '^m1 start ' "$T/trace" 2>/dev/null; then
    saw_parts=1 saw_bd=$bd12
    break
  fi
  kill -0 "$BG12" 2>/dev/null || break
  sleep 0.1
done

CK12=$(cat "$T/ck12.pid" 2>/dev/null)
if [ -n "$CK12" ]; then
  kill -TERM "$CK12" 2>/dev/null || true
else
  kill -TERM "$BG12" 2>/dev/null || true
fi

clean12=0 procs_left= bd_left=
for _ in $(seq 1 50); do
  procs_left=$(CHECK_T="$T" python3 -I "$T/verify.py" procs 2>/dev/null)
  bd_left=$(ls -d "$T/tmp"/vmmate-check-build.* 2>/dev/null)
  if [ -z "$procs_left" ] && [ -z "$bd_left" ]; then
    clean12=1
    break
  fi
  sleep 0.2
done
wait "$BG12" 2>/dev/null || true
BG12= CK12=

if [ "$clean12" != 1 ] && [ -n "$procs_left" ]; then
  while IFS= read -r line; do
    lp=${line%% *}
    case $lp in ''|*[!0-9]*) ;; *) kill -KILL "$lp" 2>/dev/null || true ;; esac
  done <<<"$procs_left"
fi

if [ "$saw_parts" = 1 ] && [ -n "$saw_bd" ] && [ "$clean12" = 1 ]; then
  ok "12 SIGTERM while parts run (no process with \$T and no vmmate-check-build.* left within 10 s)"
else
  bad "12 SIGTERM cleanup (saw_parts $saw_parts, saw_bd '$saw_bd', procs_left '$(printf '%s' "$procs_left" | tr '\n' ';')', bd_left '$bd_left')"
fi

# 13. a step that cannot be recorded (the results folder takes no write) fails the round, and still runs
rm -f "$T/fail" "$T/killpart" "$T/before-run-fail"
sed 's/^  : >"\$CK_BD\/seen"; : >"\$CK_BD\/ran"$/  mkdir "$CK_BD\/seen" "$CK_BD\/ran"/' "$T/tree/scripts/check.sh" >"$T/tree/scripts/check-norec.sh"
chmod +x "$T/tree/scripts/check-norec.sh"
run_ck "$T/tree/scripts/check-norec.sh" STEP_S=0.1 VMMATE_CHECK_KEEP_GOING=1; rc=$?
v13=$(python3 -I "$T/verify.py" all_ran "$T/trace" 2>&1); vrc13=$?
if [ "$rc" = 1 ] && [ "$vrc13" = 0 ] && grep -qF "FAIL  m2 (cannot record the step" "$T/out" \
  && grep -qF "FAIL  source drop (cannot record the step" "$T/out" && grep -qxF "GATES FAILED" "$T/out"; then
  ok "13 a step that cannot be recorded fails the round and still runs"
else
  bad "13 unrecorded step (rc $rc, verify: $v13, tail: $(tail -6 "$T/out" | tr '\n' '|'))"
fi

# 14. without VMMATE_CHECK_KEEP_GOING a step after clippy host fails: the round fails for that step, the rest still runs
rm -f "$T/fail"; echo m1 >"$T/fail"
run_ck "$T/tree/scripts/check.sh" STEP_S=0.1; rc=$?
v14=$(python3 -I "$T/verify.py" all_ran "$T/trace" 2>&1); vrc14=$?
if [ "$rc" = 1 ] && [ "$vrc14" = 0 ] && grep -qF "FAIL  m1" "$T/out" && ! grep -q "stopping after clippy host" "$T/out"; then
  ok "14 a later failure without KEEP_GOING is not reported as clippy host's"
else
  bad "14 later failure without KEEP_GOING (rc $rc, verify: $v14, tail: $(tail -6 "$T/out" | tr '\n' '|'))"
fi

# 15. stderr still reaches the log after the parts ended
rm -f "$T/fail"
printf '#!/bin/sh\necho before-run-stderr >&2\n' >"$T/hook15"; chmod +x "$T/hook15"
run_ck "$T/tree/scripts/check.sh" STEP_S=0.1 VMMATE_CHECK_BEFORE_RUN="$T/hook15"; rc=$?
if [ "$rc" = 0 ] && grep -qx before-run-stderr "$T/out"; then ok "15 stderr is kept after the parts ended"
else bad "15 stderr after the parts (rc $rc)"; fi

# 16. a part that ended while the main part still runs is not killed by the exit trap (its pid may be reused): the trap's
# own function, for an ended and a running job, with ck_kill_tree replaced by a line
awk '$0 == "build_parts_exit() {" {p=1} p {print} p && /^}$/ {exit}' scripts/check.sh >"$T/bpe.sh"
o16=$(bash -c '. "$0"; ck_kill_tree() { [ "$1" = "$BP_X86" ] && echo ended; [ "$1" = "$BP_DROP" ] && echo running; }
  CK_BD=; true & BP_X86=$!; sleep 20 & BP_DROP=$!; sleep 0.5
  trap "build_parts_exit; kill $BP_DROP" EXIT' "$T/bpe.sh" 2>&1)
if [ "$o16" = running ]; then ok "16 the exit trap stops a running part, never an ended part's pid"
else bad "16 exit trap ('$o16')"; fi

[ "$fails" = 0 ] && echo "build-parts selftest: ok" || { echo "build-parts selftest: $fails failed"; exit 1; }
