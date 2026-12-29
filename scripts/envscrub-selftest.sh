#!/bin/bash
# check.sh static gate: a child of each job entry point never sees a planted secret, and a scrub that
# cannot be done starts nothing. scripts/envscrub.py (queue-runner.py's scrub) and the bash scrub
# (scripts/envscrub-lib.sh) under detach.sh and with-lock.sh, in a throwaway HOME; queue-runner.py's job
# wrapper is covered by its own selftest, the controller by the vmmate-envscrub and VMMate crate tests.
set -u
cd "$(dirname "$0")/.." || exit 1
command -v timeout >/dev/null 2>&1 || { echo "envscrub selftest: SKIPPED (no timeout command: brew install coreutils)"; exit 0; }
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
export HOME=$T LK_ADMIT=0 LK_NO_WAITLOG=1 LK_SLEEP=0.2
unset VMMATE_ENV_ALLOW LK_PRIORITY
fails=0
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; fails=$((fails + 1)); }
probe='echo "fake=${FAKE_API_KEY-unset} capy=${CAPY_API_KEY-unset} gh=${GH_TOKEN-unset} db=${GBRAIN_DATABASE_URL-unset} keep=${KEEP_ME-unset}"'
want="fake=unset capy=unset gh=unset db=unset keep=1"
allowed="fake=unset capy=unset gh=planted db=unset keep=1"
export FAKE_API_KEY=planted CAPY_API_KEY=planted GH_TOKEN=planted GBRAIN_DATABASE_URL=planted KEEP_ME=1
# detached <out file> <detach.sh args...>: run detach.sh, wait (<= 20 s) for its job to end; sets rc
detached() {
  local out=$1 r pid
  shift
  r=$(scripts/detach.sh --owner es1 --purpose selftest --max 20s --out "$out" "$@" 2>>"$T/detach.err"); rc=$?
  pid=${r#pid=}; pid=${pid%% *}
  for _ in $(seq 1 80); do case $pid in ''|*[!0-9]*) break ;; esac; kill -0 "$pid" 2>/dev/null || break; sleep 0.25; done
}

python3 -I scripts/envscrub.py --selftest >"$T/py.out" 2>&1 && ok "envscrub.py (queue-runner's scrub)" || { bad "envscrub.py"; cat "$T/py.out"; }

out=$(timeout 30 scripts/with-lock.sh es-a sh -c "$probe"); rc=$?
[ "$rc" = 0 ] && [ "$out" = "$want" ] && ok "with-lock.sh: the command sees no secret" || bad "with-lock.sh (rc $rc: $out)"
out=$(timeout 30 scripts/with-lock.sh es-a scripts/with-lock.sh es-a sh -c "$probe"); rc=$?
[ "$rc" = 0 ] && [ "$out" = "$want" ] && ok "with-lock.sh re-entered: none either" || bad "with-lock.sh nested (rc $rc: $out)"
out=$(VMMATE_ENV_ALLOW="GH_TOKEN" timeout 30 scripts/with-lock.sh es-a sh -c "$probe"); rc=$?
[ "$rc" = 0 ] && [ "$out" = "$allowed" ] && ok "with-lock.sh: VMMATE_ENV_ALLOW keeps one exact name" || bad "with-lock.sh allow (rc $rc: $out)"

detached "$T/d1.out" -- sh -c "$probe"
out=$(cat "$T/d1.out" 2>/dev/null)
[ "$rc" = 0 ] && [ "$out" = "$want" ] && ok "detach.sh: the job sees no secret" || bad "detach.sh (rc $rc: $out)"
detached "$T/d2.out" --allow-env GH_TOKEN -- sh -c "$probe"
out=$(cat "$T/d2.out" 2>/dev/null)
[ "$rc" = 0 ] && [ "$out" = "$allowed" ] && ok "detach.sh --allow-env keeps one exact name" || bad "detach.sh --allow-env (rc $rc: $out)"
detached "$T/d3.out" -- scripts/with-lock.sh es-a sh -c "$probe"
out=$(cat "$T/d3.out" 2>/dev/null)
[ "$rc" = 0 ] && [ "$out" = "$want" ] && ok "detach.sh -> with-lock.sh: none" || bad "detach.sh -> with-lock.sh (rc $rc: $out)"

# fail-safe: copies of the scripts without a denylist (then with one that holds no entry) start nothing
C=$T/copy
mkdir -p "$C/scripts" "$C/crates/vmmate-envscrub"
cp scripts/detach.sh scripts/with-lock.sh scripts/lock-lib.sh scripts/envscrub-lib.sh scripts/jobs.py "$C/scripts/"
for case in missing empty; do
  [ "$case" = empty ] && echo "# nothing" >"$C/crates/vmmate-envscrub/denylist.txt"
  rm -f "$T/ran"
  timeout 30 "$C/scripts/with-lock.sh" es-b sh -c "touch '$T/ran'" 2>"$T/err"; rc=$?
  if [ "$rc" = 78 ] && [ ! -e "$T/ran" ] && [ ! -e "$HOME/.vmmate/locks/es-b" ]; then ok "with-lock.sh, $case denylist: exit 78, not run, no lock"
  else bad "with-lock.sh $case denylist (rc $rc: $(cat "$T/err"))"; fi
  timeout 30 "$C/scripts/detach.sh" --owner es1 --purpose x --max 20s --out "$T/f.out" -- sh -c "touch '$T/ran'" >/dev/null 2>"$T/err"; rc=$?
  sleep 0.5
  if [ "$rc" = 78 ] && [ ! -e "$T/ran" ]; then ok "detach.sh, $case denylist: exit 78, not started"
  else bad "detach.sh $case denylist (rc $rc: $(cat "$T/err"))"; fi
done
# the bash matcher agrees with the list on the names that previously survived, and keeps AWS_PROFILE
out=$(env R2_SECRET_ACCESS_KEY=p DB_PASSWORD=p SENTRY_DSN=p GITHUB_TOKEN_RO=p SSH_AUTH_SOCK=p OPENAI_API_KEY_2=p \
  AWS_ACCESS_KEY_ID=p AWS_PROFILE=r2 bash -c '. scripts/envscrub-lib.sh && es_scrub && env' 2>&1 | grep -E '=p$|^AWS_PROFILE=' | sort | tr '\n' ' ')
[ "$out" = "AWS_PROFILE=r2 " ] && ok "bash scrub: review names removed, AWS_PROFILE kept" || bad "bash scrub review names (left: $out)"
# check.sh and linux-pregate.sh scrub themselves first
grep -q '^\. scripts/envscrub-lib.sh && es_scrub ||' scripts/check.sh && grep -q '^\. scripts/envscrub-lib.sh && es_scrub ||' scripts/linux-pregate.sh \
  && ok "check.sh and linux-pregate.sh scrub at the top" || bad "check.sh / linux-pregate.sh scrub call"
# a secret that cannot be removed (read-only) stops the job too
out=$(bash -c 'readonly SOME_TOKEN=x; export SOME_TOKEN; . scripts/envscrub-lib.sh; es_scrub' 2>&1); rc=$?
[ "$rc" = 78 ] && ok "a read-only secret: scrub fails (78)" || bad "read-only secret (rc $rc: $out)"
python3 -I scripts/jobs.py reap --owner es1 >/dev/null 2>&1
[ "$fails" = 0 ] && echo "envscrub selftest: ok" || { echo "envscrub selftest: $fails failed"; exit 1; }
