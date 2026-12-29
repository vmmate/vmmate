#!/usr/bin/env bash
# End-to-end test of the app updater (docs/designs/updater.md) on this Mac, against a loopback
# HTTP server only: nothing is fetched from or sent to any other host.
#
# A throwaway P-256 feed key (made here, deleted at the end), small test bundles signed with the
# Developer ID like package.sh signs (hardened runtime; no secure timestamp: no network) or ad hoc
# when the identity is not in the keychain, feeds made by `scripts/package.sh feed` with that key,
# and the harness (crates/vmmate-update/src/bin/vmmate-update-test.rs) playing the running app:
#   A. 0.1.0 -> 0.1.1: check, download, verify, swap, relaunch, the new app confirms, backup removed
#   B. a build whose controller fails its health check: swapped back at once, 0.1.1 stays
#   C. a build that installs but never starts: the finisher swaps back and the old app reports it
#   D. replay of an older feed, a downgrade offer, a feed whose archive was swapped, a tampered
#      archive, an archive signed by someone else (ad hoc): all refused, the app unchanged
#   E. a build that hangs after beating: rolled back, stub stopped, unrelated process untouched
#   F. a build that reports a preflight failure: rolled back with its reason
#   G. a slow-starting build that keeps beating past hang_after: confirmed, backup removed
#   H. finisher killed before deciding: journal stays Swapped, rerun finisher rolls back
#   I. an unowned process from the new bundle postpones rollback until it exits, then rolls back
# Optional: VMM_UPDATER_RC_ZIP=<a notarized release zip> also unpacks it with vmmate's extractor and
# checks it under the shipped release policy (notarized, team, hardened runtime), offline.
#
# Usage: scripts/test-updater.sh            (prints PASS/FAIL lines; exit 0 only if all pass)
#        scripts/test-updater.sh --self-test   the harness path follows CARGO_TARGET_DIR (a stub cargo; no build)
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ID=${VMM_PKG_ID:-Developer ID Application: Oleg Kozynenko (FK4W6G9MQH)}
TEAM=${ID##*(}; TEAM=${TEAM%)}
BID=com.oleg.vmmate.updatetest   # never the real app's id: nothing here is the app
OSSL=/usr/bin/openssl

# Builds the harness and prints its path in cargo's target dir: CARGO_TARGET_DIR when set (a relative one from ROOT,
# where cargo runs here), else ROOT/target.
harness() {
  (cd "$ROOT" && cargo build -q -p vmmate-update --bin vmmate-update-test) || return 1
  local t=${CARGO_TARGET_DIR:-target}
  case $t in /*) ;; *) t=$ROOT/$t ;; esac
  echo "$t/debug/vmmate-update-test"
}

if [ "${1:-}" = --self-test ]; then
  # harness() from another directory, with an absolute and a relative CARGO_TARGET_DIR: a stub cargo on PATH writes
  # where cargo would, and the path must name that file.
  st=$(mktemp -d "${TMPDIR:-/tmp}/vmmate-updater-st.XXXXXX") && st=$(cd "$st" && pwd -P) || exit 1
  rel=target/updater-selftest-$$
  mkdir -p "$st/bin" "$st/cwd"
  printf '#!/bin/sh\nt=${CARGO_TARGET_DIR:-target}\nmkdir -p "$t/debug" && echo stub > "$t/debug/vmmate-update-test"\n' \
    > "$st/bin/cargo"
  chmod +x "$st/bin/cargo"
  rc=0
  for t in "$st/abs" "$rel"; do
    case $t in /*) want=$t ;; *) want=$ROOT/$t ;; esac
    want=$want/debug/vmmate-update-test
    got=$(cd "$st/cwd" && export PATH="$st/bin:$PATH" CARGO_TARGET_DIR="$t" && harness) || got="(build failed)"
    if [ "$got" = "$want" ] && [ -f "$got" ]; then echo "PASS  harness path, CARGO_TARGET_DIR=$t"
    else echo "FAIL  harness path, CARGO_TARGET_DIR=$t: $got, cargo wrote $want"; rc=1; fi
  done
  rm -rf "$st" "$ROOT/$rel"
  exit $rc
fi

W=$(mktemp -d "${TMPDIR:-/tmp}/vmmate-updater-e2e.XXXXXX")
W=$(cd "$W" && pwd -P)
SERVER_PID=
SENTINEL_PID=
H_FIN_PID=
LINGER_PID=
fails=0
cleanup() {
  for p in "$SERVER_PID" "$SENTINEL_PID" "$H_FIN_PID" "$LINGER_PID"; do
    [ -n "$p" ] && kill "$p" 2>/dev/null
  done
  chmod -R u+w "$W" 2>/dev/null; rm -rf "$W"
}
trap cleanup EXIT
ok() { echo "PASS  $*"; }
bad() { echo "FAIL  $*"; fails=1; }

H=$(harness) || { echo "FAIL  build harness"; exit 1; }

# Sign with the Developer ID when this Mac has it (routine gates may use it; no keychain prompt:
# codesign is already allowed to use it for package.sh), else ad hoc with the ad hoc policy. VMM_UPDATER_DEVID=0 forces
# ad hoc.
if [ "${VMM_UPDATER_DEVID:-1}" != 0 ] && security find-identity -v -p codesigning 2>/dev/null | grep -qF "\"$ID\""; then
  SIGN=("$ID"); POLICY=devid-test; echo "signing: $ID (hardened runtime, no timestamp)"
else
  SIGN=(-); POLICY=adhoc-test; echo "signing: ad hoc (no Developer ID identity here): team checks not covered"
fi
cs() { codesign --force --sign "${SIGN[0]}" --options runtime --timestamp=none "$@" >/dev/null 2>&1; }

# A test bundle: the harness as both executables, an Info.plist, optional marker files.
mkbundle() {  # <dir> <version> <build> [marker...]
  local d=$1 v=$2 b=$3 a; shift 3
  a="$d/vmmate.app"; mkdir -p "$a/Contents/MacOS" "$a/Contents/Resources"
  cp "$H" "$a/Contents/MacOS/vmmate"; cp "$H" "$a/Contents/MacOS/vmmate-statusbar"
  echo "test bundle $v ($b)" > "$a/Contents/Resources/README.txt"
  for m in "$@"; do : > "$a/Contents/Resources/$m"; done
  cat > "$a/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>vmmate-statusbar</string>
<key>CFBundleIdentifier</key><string>$BID</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$v</string>
<key>CFBundleVersion</key><string>$b</string>
<key>LSMinimumSystemVersion</key><string>15.0</string>
</dict></plist>
EOF
  cs "$a/Contents/MacOS/vmmate" && cs "$a"
}

mkdir -p "$W/key" "$W/www/u" "$W/src" "$W/Applications" "$W/home/update" "$W/pkgout"
chmod 700 "$W/key"
"$OSSL" ecparam -name prime256v1 -genkey -noout -out "$W/key/feed-test.pem" 2>/dev/null
chmod 600 "$W/key/feed-test.pem"
KEY=$("$OSSL" ec -in "$W/key/feed-test.pem" -pubout -outform DER 2>/dev/null | xxd -p | tr -d '\n')

for spec in "0.1.0 100" "0.1.1 200" "0.1.2 300 broken-controller" "0.1.3 400 no-start" "0.1.4 500" \
            "0.1.5 700 hang" "0.1.6 800 preflight-fail" "0.1.7 900 slow-ready" \
            "0.1.8 1000 hang" "0.1.9 1100 preflight-fail"; do
  set -- $spec
  mkdir -p "$W/src/$2"; mkbundle "$W/src/$2" "$@"
  ditto -c -k --sequesterRsrc --keepParent "$W/src/$2/vmmate.app" "$W/www/u/vmmate-$2.zip"
done
# 600: signed ad hoc although the feed is valid (someone else's signature)
mkdir -p "$W/src/600/vmmate.app"; ditto "$W/src/500/vmmate.app" "$W/src/600/vmmate.app"
plutil -replace CFBundleVersion -string 600 "$W/src/600/vmmate.app/Contents/Info.plist"
codesign --force --sign - --options runtime "$W/src/600/vmmate.app/Contents/MacOS/vmmate" >/dev/null 2>&1
codesign --force --sign - --options runtime "$W/src/600/vmmate.app" >/dev/null 2>&1
ditto -c -k --sequesterRsrc --keepParent "$W/src/600/vmmate.app" "$W/www/u/vmmate-600.zip"

# The loopback server (our own child; its port written once bound).
python3 -I -c '
import http.server, functools, sys, socketserver
d, portfile = sys.argv[1:3]
class Q(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *a): pass
srv = socketserver.TCPServer(("127.0.0.1", 0), functools.partial(Q, directory=d))
open(portfile, "w").write(str(srv.server_address[1]))
srv.serve_forever()
' "$W/www" "$W/port" 2>"$W/server.log" &
SERVER_PID=$!
for _ in $(seq 50); do [ -s "$W/port" ] && break; sleep 0.1; done
PORT=$(cat "$W/port" 2>/dev/null) || { echo "FAIL  loopback server"; exit 1; }
FEED="http://127.0.0.1:$PORT/u/appcast.json"
echo "loopback feed: $FEED (server pid $SERVER_PID)"

SEQ=1000
# release notes as an editor may save them (CRLF, a tab): the feed step normalises them
printf "Fixes:\r\n\t- the update path\r\n" > "$W/notes.txt"
# Publish a feed for build <b> (optionally naming another archive file) with the next sequence.
feed() {  # <build> [archive file name] [sequence]
  local b=$1 name=${2:-vmmate-$1.zip} seq=${3:-$((SEQ += 1))}
  VMM_PKG_OUT="$W/pkgout" VMM_PKG_FEED_KEY="$W/key/feed-test.pem" VMM_PKG_FEED_TEST=1 VMM_PKG_FEED_NOTES="$W/notes.txt" \
  VMM_PKG_FEED_ZIP="$W/www/u/vmmate-$b.zip" VMM_PKG_FEED_URL="$name" VMM_PKG_FEED_SEQUENCE="$seq" \
  VMM_PKG_FEED_BUNDLE_ID="$BID" VMM_PKG_FEED_OUT="$W/www/u/appcast.json" VMM_PKG_ID="$ID" \
    "$ROOT/scripts/package.sh" feed > "$W/feed-$b-$seq.log" 2>&1 || { cat "$W/feed-$b-$seq.log"; return 1; }
}
A="$W/Applications/vmmate.app"
COMMON=(--feed "$FEED" --key "$KEY" --app "$A" --state "$W/home/update" --policy "$POLICY" --id "$BID" --team "$TEAM")
build_of() { plutil -extract CFBundleVersion raw "$A/Contents/Info.plist" 2>/dev/null; }
staging() { find "$W/Applications" -maxdepth 1 -name '.vmmate-update-*' | wc -l | tr -d ' '; }
wait_finish() {  # the finisher is done when the journal and staging dir are gone
  local i
  for i in $(seq 600); do
    if [ ! -e "$W/home/update/journal.json" ] && [ "$(staging)" = 0 ]; then return 0; fi
    sleep 0.1
  done
  return 1
}
wait_log() {  # wait for starts.log evidence (journal may be removed slightly before the log write)
  local pat=$1 i
  for i in $(seq 200); do
    grep -q "$pat" "$W/home/update/starts.log" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}
# the package.sh feed step's own output, verified by the Rust verifier
feed 100 && "$H" feed-verify "$W/www/u/appcast.json" --key "$KEY" --feed-url "$FEED" --id "$BID" --team "$TEAM" --loopback > "$W/fv.json" \
  && grep -q '"feed_ok":"0.1.0 (100)"' "$W/fv.json" && ok "package.sh feed: signed feed verifies ($(cat "$W/fv.json"))" \
  || bad "package.sh feed: $(cat "$W/fv.json" 2>/dev/null)"

ditto "$W/src/100/vmmate.app" "$A"

# A. a normal update
feed 200
t0=$(date +%s)
"$H" update "${COMMON[@]}" > "$W/A.log" 2>&1
if wait_finish && wait_log "updated 0.1.0 -> 0.1.1" && [ "$(build_of)" = 200 ] && [ "$(staging)" = 0 ]; then
  ok "A update 0.1.0 (100) -> 0.1.1 (200): swapped, relaunched, confirmed, backup removed ($(( $(date +%s) - t0 )) s)"
else
  bad "A update: build $(build_of), staging $(staging)"; cat "$W/A.log" "$W/home/update/finish.log" "$W/home/update/starts.log" 2>/dev/null
fi

# B. the health check fails after the swap: rolled back in place
feed 300
"$H" update "${COMMON[@]}" > "$W/B.log" 2>&1
if grep -q "put back" "$W/B.log" && [ "$(build_of)" = 200 ] && [ "$(staging)" = 0 ] && [ ! -e "$W/home/update/journal.json" ]; then
  ok "B a build whose controller fails: rolled back, 0.1.1 (200) kept ($(grep -o '"error":"[^"]*' "$W/B.log" | cut -c10- | cut -c1-120))"
else
  bad "B rollback: build $(build_of)"; cat "$W/B.log"
fi

# C. installs but never starts: the finisher swaps back, the old app reports the rollback
feed 400
: > "$W/home/update/starts.log"
"$H" update "${COMMON[@]}" > "$W/C.log" 2>&1
if wait_finish && wait_log "rolled back to 0.1.1" && [ "$(build_of)" = 200 ] && [ "$(staging)" = 0 ]; then
  ok "C a build that never starts: the finisher put 0.1.1 back; the old app said: $(head -1 "$W/home/update/starts.log")"
else
  bad "C finisher rollback: build $(build_of), staging $(staging)"; cat "$W/C.log" "$W/home/update/finish.log" "$W/home/update/starts.log" 2>/dev/null
fi

# D. refusals
expect_error() {  # <label> <substring> <harness command...>
  local label=$1 want=$2 out; shift 2
  out=$("$H" "$@" 2>&1)
  if grep -q "$want" <<<"$out" && [ "$(build_of)" = 200 ] && [ "$(staging)" = 0 ]; then
    ok "D $label: refused ($(grep -o '"error":"[^"]*' <<<"$out" | cut -c10- | cut -c1-110))"
  else
    bad "D $label: $out (build $(build_of), staging $(staging))"
  fi
}
feed 500 "" 5000                                   # sequence 5000 seen ...
"$H" check "${COMMON[@]}" > /dev/null 2>&1
feed 500 "" 4000                                   # ... then an older valid feed is a replay
expect_error "replay of an older feed" "older than one already seen" update "${COMMON[@]}"
feed 100 "" 6000
out=$("$H" check "${COMMON[@]}" 2>&1)
grep -q '"up_to_date"' <<<"$out" && ok "D downgrade offer (feed names 0.1.0 (100), 0.1.1 (200) installed): not offered" || bad "D downgrade: $out"
feed 500 vmmate-300.zip 6100                       # the feed's hash is 500's, the file is 300's
expect_error "archive swapped on the host" "sha256\|bytes\|download failed" update "${COMMON[@]}"
cp "$W/www/u/vmmate-500.zip" "$W/www/u/vmmate-500.orig"
feed 500 "" 6200
python3 -I -c 'import sys; p=sys.argv[1]; b=bytearray(open(p,"rb").read()); b[len(b)//3]^=1; open(p,"wb").write(b)' "$W/www/u/vmmate-500.zip"
expect_error "tampered archive" "sha256" update "${COMMON[@]}"
mv "$W/www/u/vmmate-500.orig" "$W/www/u/vmmate-500.zip"
if [ "$POLICY" = devid-test ]; then
  feed 600 "" 6300
  expect_error "an archive signed by someone else (ad hoc)" "signature check failed" update "${COMMON[@]}"
fi
python3 -I -c 'import json,re,sys; p=sys.argv[1]; d=json.load(open(p)); d["payload"]=re.sub(r"\"size\":(\d+)", lambda m: "\"size\":%d" % (int(m.group(1)) + 1), d["payload"]); json.dump(d,open(p,"w"))' "$W/www/u/appcast.json"
expect_error "feed edited on the host" "signature is not valid" check "${COMMON[@]}"

# Protocol 2 (P3): short finisher timings for hang / failure / slow-ready / interrupted / postponed.
SEQ=7000
SHORT=(--hang-s 4 --gone-s 3 --settle-s 3 --cap-s 20)
journal_field() {
  python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get(sys.argv[2],""))' \
    "$W/home/update/journal.json" "$1" 2>/dev/null
}

# E. hangs after beating: rolled back via self-exit watcher, unrelated sentinel process untouched
sleep 300 &
SENTINEL_PID=$!
feed 700
: > "$W/home/update/starts.log"
"$H" update "${COMMON[@]}" "${SHORT[@]}" > "$W/E.log" 2>&1
if wait_finish && wait_log "rolled back to 0.1.1.*stopped responding" \
   && [ "$(build_of)" = 200 ] && [ "$(staging)" = 0 ] \
   && kill -0 "$SENTINEL_PID" 2>/dev/null; then
  ok "E hang: rolled back to 0.1.1 (200), sentinel $SENTINEL_PID alive"
else
  bad "E hang: build $(build_of), staging $(staging)"; cat "$W/E.log" "$W/home/update/finish.log" "$W/home/update/starts.log" 2>/dev/null
fi
kill "$SENTINEL_PID" 2>/dev/null; wait "$SENTINEL_PID" 2>/dev/null || true
SENTINEL_PID=

# F. reports a preflight failure: rolled back with its reason
feed 800
: > "$W/home/update/starts.log"
"$H" update "${COMMON[@]}" "${SHORT[@]}" > "$W/F.log" 2>&1
if wait_finish && wait_log "rolled back to 0.1.1.*it needs a newer macOS" \
   && [ "$(build_of)" = 200 ] && [ "$(staging)" = 0 ]; then
  ok "F preflight-fail: rolled back to 0.1.1 (200) with reason ($(grep 'rolled back' "$W/home/update/starts.log" | head -1))"
else
  bad "F preflight-fail: build $(build_of), staging $(staging)"; cat "$W/F.log" "$W/home/update/finish.log" "$W/home/update/starts.log" 2>/dev/null
fi

# G. slow-ready keeps beating past hang_after (8 s > 4 s), then commits: confirmed, backup removed
feed 900
: > "$W/home/update/starts.log"
"$H" update "${COMMON[@]}" "${SHORT[@]}" > "$W/G.log" 2>&1
if wait_finish && wait_log "updated 0.1.1 -> 0.1.7" \
   && [ "$(build_of)" = 900 ] && [ "$(staging)" = 0 ]; then
  ok "G slow-ready: confirmed 0.1.7 (900) after beating past hang_after, backup removed"
else
  bad "G slow-ready: build $(build_of), staging $(staging)"; cat "$W/G.log" "$W/home/update/finish.log" "$W/home/update/starts.log" 2>/dev/null
fi

# H. interrupted finisher: install with --no-relaunch, start our own finisher directly, kill only
#    that finisher before deciding; restart finisher with the same original txn and verify it
#    resumes watching the SAME live hung stub (no duplicate launch, one pending record)
feed 1000
: > "$W/home/update/starts.log"
"$H" update "${COMMON[@]}" --no-relaunch > "$W/H.log" 2>&1
H_TXN=$(journal_field txn)
H_FIN_PID=
if [ -n "${H_TXN:-}" ]; then
  "$H" finish "$W/home/update/journal.json" --txn "$H_TXN" --hang-s 10 --gone-s 3 --settle-s 3 --cap-s 20 > "$W/H1.log" 2>&1 &
  H_FIN_PID=$!
fi
h_orig_pid=0
h_orig_start=0
for _ in $(seq 100); do
  [ -e "$W/home/update/journal.json" ] || break
  h_orig_pid=$(journal_field app_pid)
  h_orig_start=$(journal_field app_start)
  [ "${h_orig_pid:-0}" -gt 0 ] 2>/dev/null && [ "${h_orig_start:-0}" -gt 0 ] 2>/dev/null && break
  sleep 0.1
done
if [ -n "${H_FIN_PID:-}" ]; then
  kill "$H_FIN_PID" 2>/dev/null
  wait "$H_FIN_PID" 2>/dev/null || true
  H_FIN_PID=
fi
h_mid_ok=0
if [ -n "${H_TXN:-}" ] && [ "${h_orig_pid:-0}" -gt 0 ] 2>/dev/null \
   && [ -e "$W/home/update/journal.json" ] && [ "$(journal_field state)" = "swapped" ] \
   && [ "$(journal_field rollback)" = "False" ] && [ "$(staging)" = 1 ] \
   && [ "$(journal_field app_pid)" = "$h_orig_pid" ] \
   && [ "$(journal_field app_start)" = "$h_orig_start" ]; then
  h_mid_ok=1
fi
"$H" finish "$W/home/update/journal.json" --txn "$H_TXN" "${SHORT[@]}" > "$W/H2.log" 2>&1
h_pending=$(grep -c "^pending " "$W/home/update/starts.log" 2>/dev/null || true)
if [ "$h_mid_ok" = 1 ] && wait_finish && wait_log "rolled back to 0.1.7" \
   && [ "$(build_of)" = 900 ] && [ "$(staging)" = 0 ] && [ "$h_pending" = 1 ]; then
  ok "H interrupted: journal stayed Swapped; rerun rolled back to 0.1.7 (900) with same hung stub (pending=$h_pending)"
else
  bad "H interrupted: mid_ok=$h_mid_ok, pending=$h_pending, build $(build_of), staging $(staging)"; cat "$W/H.log" "$W/H1.log" "$W/H2.log" "$W/home/update/starts.log" 2>/dev/null
fi

# I. unowned process from the new bundle does not block first launch, postpones rollback;
#    once it exits, rerun with the same original txn completes rollback
feed 1100
: > "$W/home/update/starts.log"
"$H" update "${COMMON[@]}" --no-relaunch > "$W/I.log" 2>&1
I_TXN=$(journal_field txn)
"$A/Contents/MacOS/vmmate-statusbar" linger >/dev/null 2>&1 &
LINGER_PID=$!
sleep 0.2
"$H" finish "$W/home/update/journal.json" --txn "$I_TXN" "${SHORT[@]}" > "$W/I1.log" 2>&1
i_mid_ok=0
if [ -n "${I_TXN:-}" ] && grep -q "rollback postponed" "$W/I1.log" 2>/dev/null \
   && [ "$(build_of)" = 1100 ] && [ "$(journal_field state)" = "swapped" ] \
   && [ "$(journal_field rollback)" = "True" ] && [ "$(staging)" = 1 ] \
   && kill -0 "$LINGER_PID" 2>/dev/null; then
  i_mid_ok=1
fi
i_linger_pid=$LINGER_PID
kill "$LINGER_PID" 2>/dev/null; wait "$LINGER_PID" 2>/dev/null || true
LINGER_PID=
"$H" finish "$W/home/update/journal.json" --txn "$I_TXN" "${SHORT[@]}" > "$W/I2.log" 2>&1
if [ "$i_mid_ok" = 1 ] && wait_finish && wait_log "rolled back to 0.1.7.*it needs a newer macOS" \
   && [ "$(build_of)" = 900 ] && [ "$(staging)" = 0 ]; then
  ok "I unowned process: rollback postponed while linger pid $i_linger_pid ran, then rolled back to 0.1.7 (900)"
else
  bad "I unowned process: mid_ok=$i_mid_ok, build $(build_of), staging $(staging)"; cat "$W/I.log" "$W/I1.log" "$W/I2.log" "$W/home/update/starts.log" 2>/dev/null
fi

# Optional: a real notarized release under the shipped policy, offline.
if [ -n "${VMM_UPDATER_RC_ZIP:-}" ]; then
  mkdir -p "$W/rc"
  if "$H" extract "$VMM_UPDATER_RC_ZIP" "$W/rc" > "$W/rc.json" 2>&1 \
     && "$H" verify-app "$W/rc/vmmate.app" --policy release --id com.oleg.vmmate --team "$TEAM" --offline > "$W/rcv.json" 2>&1; then
    ok "release zip $(basename "$VMM_UPDATER_RC_ZIP"): unpacked $(cat "$W/rc.json"); release policy: $(cut -c1-60 "$W/rcv.json")…"
  else
    bad "release zip: $(cat "$W/rc.json" "$W/rcv.json" 2>/dev/null)"
  fi
  # The release as the installed app, updated to a newer local build of itself (its build number
  # raised, the bundle re-signed with the Developer ID: not notarized, so the test policy), over
  # the loopback feed; the health check runs the real controller. Then the same update with the
  # install step failing after the swap: the release must be put back. The app is never started.
  if [ "$POLICY" = devid-test ] && [ -d "$W/rc/vmmate.app" ]; then
    R="$W/rcapps/vmmate.app"; mkdir -p "$W/rcapps" "$W/rcnew" "$W/www/r" "$W/home-rc/update"
    ditto "$W/rc/vmmate.app" "$R"
    ditto "$W/rc/vmmate.app" "$W/rcnew/vmmate.app"
    old=$(plutil -extract CFBundleVersion raw "$R/Contents/Info.plist"); new=$((old + 1))
    plutil -replace CFBundleVersion -string "$new" "$W/rcnew/vmmate.app/Contents/Info.plist"
    codesign --force --sign "$ID" --options runtime --timestamp=none "$W/rcnew/vmmate.app" >/dev/null 2>&1
    ditto -c -k --sequesterRsrc --keepParent "$W/rcnew/vmmate.app" "$W/www/r/vmmate-rc-new.zip"
    VMM_PKG_OUT="$W/pkgout" VMM_PKG_FEED_KEY="$W/key/feed-test.pem" VMM_PKG_FEED_TEST=1 \
    VMM_PKG_FEED_ZIP="$W/www/r/vmmate-rc-new.zip" VMM_PKG_FEED_SEQUENCE=1 VMM_PKG_FEED_BUNDLE_ID=com.oleg.vmmate \
    VMM_PKG_FEED_OUT="$W/www/r/appcast.json" VMM_PKG_ID="$ID" "$ROOT/scripts/package.sh" feed > "$W/rcfeed.log" 2>&1
    RC=(--feed "http://127.0.0.1:$PORT/r/appcast.json" --key "$KEY" --app "$R" --state "$W/home-rc/update"
        --policy devid-test --id com.oleg.vmmate --team "$TEAM" --no-relaunch)
    t0=$(date +%s)
    "$H" update "${RC[@]}" --fail-after-swap > "$W/rc-fail.log" 2>&1
    if grep -q "put back" "$W/rc-fail.log" && [ "$(plutil -extract CFBundleVersion raw "$R/Contents/Info.plist")" = "$old" ] \
       && [ -z "$(find "$W/rcapps" -maxdepth 1 -name '.vmmate-update-*')" ] && codesign --verify --deep --strict "$R" 2>/dev/null; then
      ok "release build $old: an install that fails after the swap is put back, signature intact ($(( $(date +%s) - t0 )) s)"
    else
      bad "release rollback: $(cat "$W/rc-fail.log")"
    fi
    t0=$(date +%s)
    "$H" update "${RC[@]}" > "$W/rc-ok.log" 2>&1
    if grep -q '"step":"installed"' "$W/rc-ok.log" && [ "$(plutil -extract CFBundleVersion raw "$R/Contents/Info.plist")" = "$new" ] \
       && codesign --verify --deep --strict "$R" 2>/dev/null; then
      ok "release build $old -> local build $new: downloaded $(grep -o '"bytes":[0-9]*' "$W/rc-ok.log"), verified, swapped, real controller answered ($(( $(date +%s) - t0 )) s)"
    else
      bad "release update: $(cat "$W/rcfeed.log" "$W/rc-ok.log")"
    fi
  fi
fi

[ "$fails" = 0 ] && echo "updater e2e: ALL PASS" || echo "updater e2e: FAILED"
exit "$fails"
