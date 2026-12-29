#!/bin/bash
# Release candidate update test (release-v1 R1): the notarized <old> zip installed in a scratch
# Applications folder is updated to the notarized <new> zip through a signed feed on this Mac
# (file:// feed and archive: nothing is fetched from or sent to any host), under the shipped
# release policy (Developer ID, team FK4W6G9MQH, notarized + stapled ticket, hardened runtime,
# checked offline). The feed is made by `scripts/package.sh feed` with a throwaway P-256 key (made
# here, deleted at the end); the updater library is driven by its harness
# (crates/vmmate-update/src/bin/vmmate-update-test.rs, which plays the old app: check, download,
# verify, atomic swap, the real new controller's health check). The app is never started.
#
#   1. check: the new build is offered;
#   2. update: downloaded from the file:// URL, unpacked by vmmate's extractor, verified, swapped;
#      the installed app is the new build and verifies (codesign --deep --strict, spctl);
#   3. a replay of the same feed and a feed offering the old build are refused / not offered.
#
# Usage: scripts/test-update-rc.sh <old.zip> <new.zip>    (exit 0 only if all pass)
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OLD=${1:?old zip}; NEW=${2:?new zip}
TEAM=FK4W6G9MQH
BID=com.oleg.vmmate
OSSL=/usr/bin/openssl
W=$(mktemp -d "${TMPDIR:-/tmp}/vmmate-rc-update.XXXXXX")
W=$(cd "$W" && pwd -P)
fails=0
cleanup() { chmod -R u+w "$W" 2>/dev/null; rm -rf "$W"; }
trap cleanup EXIT
ok() { echo "PASS  $*"; }
bad() { echo "FAIL  $*"; fails=1; }

(cd "$ROOT" && cargo build -q -p vmmate-update --bin vmmate-update-test) || { echo "FAIL  build harness"; exit 1; }
H="$ROOT/target/debug/vmmate-update-test"
mkdir -m 700 "$W/key" "$W/feed" "$W/Applications" "$W/state" "$W/old-feed"
"$OSSL" ecparam -name prime256v1 -genkey -noout -out "$W/key/feed-test.pem" 2>/dev/null && chmod 600 "$W/key/feed-test.pem"
KEY=$("$OSSL" ec -in "$W/key/feed-test.pem" -pubout -outform DER 2>/dev/null | xxd -p | tr -d '\n')
[ -n "$KEY" ] || { echo "FAIL  test key"; exit 1; }

ditto -x -k "$OLD" "$W/Applications" || { echo "FAIL  unpack $OLD"; exit 1; }
A="$W/Applications/vmmate.app"
build_of() { plutil -extract CFBundleVersion raw "$1/Contents/Info.plist" 2>/dev/null; }
b_old=$(build_of "$A")
cp -c "$NEW" "$W/feed/$(basename "$NEW")"
ditto -x -k "$NEW" "$W/new-probe" && b_new=$(build_of "$W/new-probe/vmmate.app"); rm -rf "$W/new-probe"
echo "old build $b_old ($(basename "$OLD")), new build $b_new ($(basename "$NEW")), work $W"

mkfeed() {  # <zip in dir> <out> <sequence>
  VMM_PKG_OUT="$W/pkgout" VMM_PKG_FEED_KEY="$W/key/feed-test.pem" VMM_PKG_FEED_TEST=1 \
  VMM_PKG_FEED_ZIP="$1" VMM_PKG_FEED_SEQUENCE="$3" VMM_PKG_FEED_BUNDLE_ID="$BID" VMM_PKG_FEED_OUT="$2" \
    "$ROOT/scripts/package.sh" feed > "$W/feed-$3.log" 2>&1 || { tail -5 "$W/feed-$3.log"; return 1; }
}
SEQ=$(date +%s)
mkfeed "$W/feed/$(basename "$NEW")" "$W/feed/appcast.json" "$SEQ" && ok "package.sh feed: signed feed for build $b_new" || bad "package.sh feed"
FEED="file://$W/feed/appcast.json"
COMMON=(--feed "$FEED" --key "$KEY" --app "$A" --state "$W/state" --id "$BID" --team "$TEAM")

"$H" check "${COMMON[@]}" > "$W/check.json" 2>&1
grep -q '"available"' "$W/check.json" && ok "check over file://: $(cat "$W/check.json")" || bad "check: $(cat "$W/check.json")"

t0=$(date +%s)
"$H" update "${COMMON[@]}" --policy release --offline --no-relaunch > "$W/update.log" 2>&1
if grep -q '"step":"installed"' "$W/update.log" && [ "$(build_of "$A")" = "$b_new" ] \
   && codesign --verify --deep --strict "$A" 2>/dev/null; then
  ok "update $b_old -> $b_new: downloaded $(grep -o '"bytes":[0-9]*' "$W/update.log" | head -1), verified (release policy, offline), swapped, controller answered ($(( $(date +%s) - t0 )) s)"
else
  bad "update: $(tail -5 "$W/update.log")"
fi
spctl -a -vv -t exec "$A" > "$W/spctl.txt" 2>&1 && ok "Gatekeeper on the updated app: $(grep -o 'source=.*' "$W/spctl.txt")" || bad "spctl: $(cat "$W/spctl.txt")"
# without the relaunch, the old app stays as the rollback backup (the finisher removes it once the
# new app confirms its start): exactly one, holding the old build
bk=$(find "$W/Applications" -maxdepth 2 -path '*/.vmmate-update-*/vmmate.app' -type d)
[ "$(printf '%s\n' "$bk" | grep -c .)" = 1 ] && [ "$(build_of "$bk")" = "$b_old" ] \
  && ok "rollback backup kept: build $b_old" || bad "backup: ${bk:-none}"

# the same feed again: up to date now; an older sequence: a replay
"$H" check "${COMMON[@]}" > "$W/check2.json" 2>&1
grep -q '"up_to_date"' "$W/check2.json" && ok "after the update: up to date" || bad "re-check: $(cat "$W/check2.json")"
cp -c "$OLD" "$W/old-feed/$(basename "$OLD")"
mkfeed "$W/old-feed/$(basename "$OLD")" "$W/old-feed/appcast.json" $((SEQ + 1)) || bad "old feed"
"$H" check --feed "file://$W/old-feed/appcast.json" --key "$KEY" --app "$A" --state "$W/state" --id "$BID" --team "$TEAM" > "$W/down.json" 2>&1
grep -q '"up_to_date"' "$W/down.json" && ok "a feed offering the old build: not offered (downgrade)" || bad "downgrade: $(cat "$W/down.json")"
mkfeed "$W/feed/$(basename "$NEW")" "$W/feed/appcast.json" $((SEQ - 10)) || bad "replay feed"
"$H" check "${COMMON[@]}" > "$W/replay.json" 2>&1
grep -q "older than one already seen" "$W/replay.json" && ok "replayed older feed refused" || bad "replay: $(cat "$W/replay.json")"

[ "$fails" = 0 ] && echo "rc update: ALL PASS" || echo "rc update: FAILED"
exit "$fails"
