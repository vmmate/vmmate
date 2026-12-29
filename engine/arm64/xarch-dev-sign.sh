#!/usr/bin/env bash
# Give a LOCAL DEV copy of a native arm64 engine the cross-architecture entitlement
# (com.apple.developer.cross-architecture-support: per-thread hardware TSO via
# thread_set_x86_64_compat, 4K-page children via posix_spawnattr_set_4k_page_size_np, mappings
# below 4 GB). App ID com.oleg.vmmate.xarch, configured in
# engine/arm64/loader-id.conf (VMM_LOADER_APP_ID overrides).
# Never for shipping; the signing identity stays in the keychain (codesign uses it in place).
#
# AMFI only honours a provisioning profile embedded in a bundle (a bare Mach-O with the
# entitlement is killed at exec, 137): the loader built with patches-arm64/0003 moves to
#   lib/wine/aarch64-unix/wine.app/Contents/{MacOS/wine, Info.plist, embedded.provisionprofile}
# with lib/wine/aarch64-unix/wine and bin/wine as symlinks to it (exec through a symlink is
# accepted). Every Wine process (wineserver children too) starts from that loader.
#
# Usage: engine/arm64/xarch-dev-sign.sh <engine-dir> <loader-binary> <identity> <profile|-> [dylib...]
#   <engine-dir>      ~/.vmmate/engines/<dev copy> (refuses vmm5 and release engines)
#   <loader-binary>   a loader built from the engine's tree with patches-arm64/0003
#   <identity>        e.g. "Apple Development: <name> (<id>)" (security find-identity -p codesigning)
#   <profile>         the team's .provisionprofile for the App ID (an Apple Development profile
#                     matching <identity>); "-" takes LOADER_DEV_PROFILE from loader-id.conf
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
ES="$HERE/engine-stamp.py"
. "$HERE/loader-id.conf"
E=$(cd "${1:?engine dir}" && pwd); LOADER=${2:?loader}; ID=${3:?identity}; PROF=${4:?profile}
if [ "$PROF" = - ]; then
  PROF=${LOADER_DEV_PROFILE:-}
  [ -n "$PROF" ] || { echo "no LOADER_DEV_PROFILE in engine/arm64/loader-id.conf: pass the profile" >&2; exit 1; }
fi
case "$E" in */wine-cx26.3-vmm5*|*release*) echo "refusing to sign $E (dev copies only)" >&2; exit 1 ;; esac
W="$E/Wine.app/Contents/Resources/wine"
U="$W/lib/wine/aarch64-unix"
APPID=$(security cms -D -i "$PROF" | plutil -extract Entitlements.com\\.apple\\.application-identifier raw -o - -)
TEAM=${APPID%%.*}; BUNDLE_ID=${APPID#*.}
case "$BUNDLE_ID" in
  "${VMM_LOADER_APP_ID:-$LOADER_APP_ID}") echo "loader App ID $BUNDLE_ID" ;;
  *) echo "profile $PROF is for $BUNDLE_ID, not ${VMM_LOADER_APP_ID:-$LOADER_APP_ID} (engine/arm64/loader-id.conf)" >&2; exit 1 ;;
esac
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
cat > "$TMP/ent.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.developer.cross-architecture-support</key><true/>
<key>com.apple.application-identifier</key><string>$APPID</string>
<key>com.apple.developer.team-identifier</key><string>$TEAM</string>
</dict></plist>
EOF
B="$U/wine.app/Contents"
cp "$LOADER" "$TMP/wine"
rm -rf "$U/wine.app"; mkdir -p "$B/MacOS"
cp "$TMP/wine" "$B/MacOS/wine"
cp "$PROF" "$B/embedded.provisionprofile"
cat > "$B/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>wine</string>
<key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
<key>CFBundleName</key><string>wine</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
EOF
codesign -s "$ID" -f --entitlements "$TMP/ent.plist" "$U/wine.app"
# K7e (docs/designs/k7e-two-stage-loader.md): the stage-2 loader (8 GB __PAGEZERO, entered from stage 1
# with VMMATE_NT_ON=low_image) gets its own bundle with the same profile, Info.plist and entitlements.
# Source: VMM_LOADER_LOW, else wine-low beside <loader-binary> (build-arm64.sh links it next to loader/wine;
# it is never installed bare, so packaging is unchanged), else a bare copy placed in the engine by hand.
LOW=${VMM_LOADER_LOW:-$(dirname "$LOADER")/wine-low}
[ -f "$LOW" ] || LOW="$U/wine-low"
if [ -f "$LOW" ]; then
  L="$U/wine-low.app/Contents"
  cp "$LOW" "$TMP/wine-low"
  rm -rf "$U/wine-low.app"; mkdir -p "$L/MacOS"
  cp "$TMP/wine-low" "$L/MacOS/wine"
  cp "$PROF" "$L/embedded.provisionprofile"
  cp "$B/Info.plist" "$L/Info.plist"
  codesign -s "$ID" -f --entitlements "$TMP/ent.plist" "$U/wine-low.app"
  rm -f "$U/wine-low"
  codesign -v --strict "$U/wine-low.app"
  echo "stage-2 loader wine-low.app signed"
else
  rm -rf "$U/wine-low.app"  # no stage-2 source: a stale bundle would run an old loader
fi
# GM1 (docs/designs/gm1-game-mode.md): Game Mode's loader bundle: the same loader, profile and
# entitlements, Info.plist plus the games category, and the symlink wine-game beside wine (the
# controller and ntdll start processes through it while Game Mode is on, the controller's default
# since the platform-defaults block). Built unless VMM_LOADER_GAME=0, which removes an earlier one
# (the engine is then the one it was before GM1). Beside a stage-2 loader the same is made of it:
# wine-low-game.app and its symlink wine-low-game, for programs on the stage-2 loader (K7e
# low_image), which the stage-1 game loader cannot enter (patch 0024 re-execs only from wine.app).
rm -rf "$U/wine-game.app" "$U/wine-game" "$U/wine-low-game.app" "$U/wine-low-game"
if [ "${VMM_LOADER_GAME:-1}" != 0 ] && [ -f "$U/wine-low.app/Contents/MacOS/wine" ]; then
  G="$U/wine-low-game.app/Contents"
  mkdir -p "$G/MacOS"
  cp "$U/wine-low.app/Contents/MacOS/wine" "$G/MacOS/wine"
  cp "$PROF" "$G/embedded.provisionprofile"
  cp "$B/Info.plist" "$G/Info.plist"
  plutil -insert LSApplicationCategoryType -string public.app-category.games "$G/Info.plist"
  plutil -insert LSSupportsGameMode -bool YES "$G/Info.plist"
  codesign -s "$ID" -f --entitlements "$TMP/ent.plist" "$U/wine-low-game.app"
  codesign -v --strict "$U/wine-low-game.app"
  ln -s wine-low-game.app/Contents/MacOS/wine "$U/wine-low-game"
  echo "Game Mode stage-2 loader wine-low-game.app signed"
fi
if [ "${VMM_LOADER_GAME:-1}" != 0 ]; then
  G="$U/wine-game.app/Contents"
  mkdir -p "$G/MacOS"
  cp "$TMP/wine" "$G/MacOS/wine"
  cp "$PROF" "$G/embedded.provisionprofile"
  cp "$B/Info.plist" "$G/Info.plist"
  plutil -insert LSApplicationCategoryType -string public.app-category.games "$G/Info.plist"
  plutil -insert LSSupportsGameMode -bool YES "$G/Info.plist"
  codesign -s "$ID" -f --entitlements "$TMP/ent.plist" "$U/wine-game.app"
  codesign -v --strict "$U/wine-game.app"
  ln -s wine-game.app/Contents/MacOS/wine "$U/wine-game"
  echo "Game Mode loader wine-game.app signed"
fi
rm -f "$U/wine" "$W/bin/wine"
ln -s wine.app/Contents/MacOS/wine "$U/wine"
ln -s ../lib/wine/aarch64-unix/wine "$W/bin/wine"
codesign -dvv "$U/wine.app" 2>&1 | grep -E "^Identifier=|^TeamIdentifier="
# Extra Mach-O libraries inside the engine (e.g. the deps step's thinned libMoltenVK.dylib):
# signed with the same identity (no entitlements) so library validation in the entitled process
# accepts them, then verified. Edit them only before this point: any later change invalidates
# the page hashes and dyld SIGKILLs the loader ("Code Signature Invalid ... Invalid Page").
for lib in "${@:5}"; do
  L=$(cd "$(dirname "$lib")" && pwd)/$(basename "$lib")
  case "$L" in "$E"/*) ;; *) echo "refusing to sign $L (not inside $E)" >&2; exit 1 ;; esac
  codesign -s "$ID" -f "$L"
  codesign -v --strict "$L"
  echo "signed $L"
done
codesign -v --strict "$U/wine.app"
loader_files=(lib/wine/aarch64-unix/wine.app lib/wine/aarch64-unix/wine bin/wine)
for p in lib/wine/aarch64-unix/wine-low.app lib/wine/aarch64-unix/wine-game.app \
         lib/wine/aarch64-unix/wine-game lib/wine/aarch64-unix/wine-low-game.app \
         lib/wine/aarch64-unix/wine-low-game; do
  if [ -e "$W/$p" ] || [ -L "$W/$p" ]; then loader_files+=("$p"); fi
done
loader_game=1
if [ "${VMM_LOADER_GAME:-1}" = 0 ]; then loader_game=0; fi
python3 -I "$ES" record "$E/Wine.app" --component loader --root "$ROOT" --remove-missing \
  --flag "VMM_LOADER_GAME=$loader_game" "${loader_files[@]}"
echo "entitled loader installed in $E (dev only)"
