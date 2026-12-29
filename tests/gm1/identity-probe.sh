#!/usr/bin/env bash
# GM1 identity probe (docs/designs/gm1-game-mode.md): which exec layout makes macOS Game Mode
# turn on for a games-category bundle. LAB ONLY: it takes the screen with a fullscreen Space for ~10 s per
# layout, so it runs only as a queue line in an FPS slot (or when coordinated); never by hand on the desktop.
# Needs Xcode (clang, gamepolicyctl). Layouts, each a games-category bundle (ad-hoc signed):
#   symlink  exec through <dir>/probe -> probe-game.app/Contents/MacOS/probe (as Wine's loader is started)
#   real     exec by the bundle's real path
#   shared   symlink exec, plus a second bundle with the same identifier and no category (wine.app beside it)
# and two negative controls, run first (P0B, 17 Nov: P0 found Game Mode on for every layout, even where
# CoreFoundation saw no bundle, so the category's part was unproven):
#   bare     the binary alone in a directory, no bundle at all
#   plain    symlink exec into a bundle without the category (today's wine.app)
# Before each layout Game Mode must read off (up to 30 s wait; "before=on" marks a leftover, that line is void).
# Output: one "layout=<name> before=<on|off> cf=<main bundle> gamemode=<on|off>" line each; exit 0.
set -euo pipefail
OUT=${1:-${TMPDIR:-/tmp}/identity-probe}
GPC=/Applications/Xcode.app/Contents/Developer/usr/bin/gamepolicyctl
SECS=${PROBE_SECS:-8}
[ -x "$GPC" ] || { echo "no gamepolicyctl (Xcode)"; exit 2; }
rm -rf "$OUT"; mkdir -p "$OUT"
clang -fobjc-arc -framework AppKit -o "$OUT/probe.bin" "$(dirname "$0")/probe.m"
bundle() {  # bundle <dir> <id> <category or ->
  mkdir -p "$1/Contents/MacOS"; cp "$OUT/probe.bin" "$1/Contents/MacOS/probe"
  plutil -create xml1 "$1/Contents/Info.plist"
  plutil -insert CFBundleExecutable -string probe "$1/Contents/Info.plist"
  plutil -insert CFBundleIdentifier -string "$2" "$1/Contents/Info.plist"
  plutil -insert CFBundlePackageType -string APPL "$1/Contents/Info.plist"
  if [ "$3" != - ]; then
    plutil -insert LSApplicationCategoryType -string "$3" "$1/Contents/Info.plist"
    plutil -insert LSSupportsGameMode -bool YES "$1/Contents/Info.plist"
  fi
  codesign -s - -f "$1" >/dev/null 2>&1
}
status() { "$GPC" game-mode status 2>/dev/null | head -1 | sed 's/\x1b\[[0-9;]*m//g' | grep -qiE 'is on' && echo on || echo off; }
run() {  # run <layout> <exe>
  local log="$OUT/$1.log" pid gm
  "$2" "$SECS" > "$log" 2>&1 & pid=$!
  sleep $((SECS - 2)); gm=$(status)
  wait "$pid" || true  # the probe ends itself after SECS
  echo "layout=$1 before=$before cf=$(sed -n 's/^probe: //p' "$log") gamemode=$gm"
}
settle() {  # Game Mode off before the next layout (it can outlive the Space by a few seconds)
  local i
  for i in $(seq 30); do [ "$(status)" = off ] && { before=off; return; }; sleep 1; done
  before=on
}
for layout in ${PROBE_LAYOUTS:-bare plain symlink real shared}; do
  d="$OUT/$layout"; mkdir -p "$d"
  settle
  case $layout in
    bare) cp "$OUT/probe.bin" "$d/probe"; codesign -s - -f "$d/probe" >/dev/null 2>&1; run "$layout" "$d/probe"; continue ;;
    plain) bundle "$d/probe.app" "com.vmmate.gm1probe.$layout" -
      ln -s probe.app/Contents/MacOS/probe "$d/probe"; run "$layout" "$d/probe"; continue ;;
  esac
  bundle "$d/probe-game.app" "com.vmmate.gm1probe.$layout" public.app-category.games
  [ "$layout" = shared ] && bundle "$d/probe.app" "com.vmmate.gm1probe.$layout" -
  ln -s probe-game.app/Contents/MacOS/probe "$d/probe"
  case $layout in real) run "$layout" "$d/probe-game.app/Contents/MacOS/probe" ;; *) run "$layout" "$d/probe" ;; esac
done
