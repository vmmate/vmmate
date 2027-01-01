#!/usr/bin/env bash
# Build a Developer ID-signed, notarized, stapled vmmate.app (+ zip, optional dmg) from this
# tree and a native arm64 WoW64 engine, and test it as a download on a clean Mac would see it.
# Design: docs/designs/packaging.md. Local only: nothing is published; the
# only upload is to Apple's notary service (notarize step).
#
# Usage: scripts/package.sh [step...]
#   build      cargo builds of everything the bundle ships (controller, status-bar app, presenter,
#              Windows helpers/capture/D3D for aarch64, x86_64 and i686; the aarch64 D3D forwarders
#              are ARM64X images linked from VMM_PKG_WINE_BUILD)
#   check-inputs  verify the checkout (HEAD == VMM_PKG_FREEZE, clean, matching build-stamp.json),
#              the engine stamp and content canaries (engine/arm64/engine-stamp.py check), Wine tree
#              patch series digests, and VMM_PKG_SOURCE_OFFER (release refuses; dev warns except on
#              lane markers). Runs automatically at the start of stage
#   stage      $OUT/stage/vmmate.app: binaries (real files, no alias symlinks: the controller
#              Contents/MacOS/vmmate, the status-bar app vmmate-statusbar, the presenter
#              vmmate-present, docs/designs/branding-v1.md),
#              the app icon (assets/brand/vmmate.icns, scripts/build-icons.sh), recipes, Windows-side files, the engine (cp -c of
#              VMM_PKG_ENGINE, trimmed, PE debug info stripped, Mach-Os thinned to arm64), the
#              loader re-bundled with the Developer ID profile, NOTICES and licence texts
#   sign       every Mach-O inside-out with the Developer ID, hardened runtime, secure timestamp;
#              entitlements only on the Wine loader (engine/arm64/loader-entitlements.plist) and the
#              controller (crates/vmmate/release-entitlements.plist)
#   verify     codesign --verify --deep --strict, per-file checks (runtime, timestamp, team,
#              entitlements), no x86_64 code, profile/entitlement match
#   notarize   notarytool submit --wait (App Store Connect API key VMM_PKG_NOTARY_KEY*, else the
#              keychain profile VMM_PKG_NOTARY), log, staple, spctl
#   notary-check  the notary credentials work (notarytool history: nothing is uploaded)
#   archive    $OUT/vmmate-<version>.zip (ditto, stapled app; named vmmate-<version>.zip before
#              the rename, docs/designs/rename-vmmate.md), sha256, manifest.tsv (verified against
#              the zip), size report; VMM_PKG_DMG=1 also a signed, notarized, stapled .dmg
#   manifest-check  verify VMM_PKG_MANIFEST_TARGET (default the zip) against VMM_PKG_MANIFEST
#              (default ${ZIP%.zip}.manifest.tsv) using scripts/pkg-integrity.py manifest-check
#   simulate   a "downloaded" copy: zip with com.apple.quarantine in a fresh dir, unpacked,
#              quarantine on every file, made read-only; Gatekeeper (spctl, syspolicy_check),
#              then with a private VMMATE_HOME: the status-bar app's first launch (setup windows,
#              drive mode), and e2e fixture x86_64 + i686 on the bundled engine with hardware TSO
#              checked in the engine logs
#   feed       the signed update feed for the zip (docs/designs/updater.md): $OUT/appcast.json with
#              version, build, size, sha256 and unpacked size, signed with the release feed key
#              (VMM_PKG_FEED_KEY, P-256 PEM, read by /usr/bin/openssl only); skipped without a key
#   clean      remove $OUT/stage and simulation dirs (keeps the zip/dmg and reports)
#   --prewarm-feed-checker  build only the updater checker (aarch64-apple-darwin debug) and exit
#   default: build stage sign verify notarize archive feed simulate clean
#
# Environment:
#   VMM_PKG_ENGINE   engine dir holding Wine.app (default ~/.vmmate/engines/wine-arm64x-wow-dev);
#                    never modified: copied with cp -c, files replaced as new inodes in the copy
#   VMM_PKG_ID       signing identity (default "Developer ID Application: Oleg Kozynenko (FK4W6G9MQH)"). Any other
#                    identity makes a dev package: the local vmmate-dev identity (scripts/dev-sign.sh) or ad-hoc "-";
#                    stage, sign, verify and archive take it, notarize, notary-check and feed refuse it (see DEV below)
#   VMM_PKG_DEV=0    no dev packages: only a Developer ID Application identity is accepted
#   VMM_PKG_PROFILE  Developer ID provisioning profile for the loader's App ID (cross-architecture-support).
#                    Default from engine/arm64/loader-id.conf (com.oleg.vmmate.xarch)
#   VMM_PKG_GAME_LOADER=1  also ship Game Mode's loader bundle wine-game.app and its wine-game symlink (
#                    docs/designs/gm1-game-mode.md; the controller's VMMATE_GAMEMODE, on unless 0), and beside a
#                    stage-2 loader wine-low-game.app with its wine-low-game symlink. Default off: the package has
#                    neither (one a dev engine carries is removed in the stage) and Game Mode says so in the run log
#   VMM_PKG_LOADER_APP_ID  the App ID the profile must be for (default: LOADER_APP_ID; with
#                    VMM_PKG_PROFILE alone, any)
#   VMM_PKG_NOTARY   notarytool keychain profile (make your own with `xcrun notarytool store-credentials`)
#   VMM_PKG_NOTARY_KEY, VMM_PKG_NOTARY_KEY_ID, VMM_PKG_NOTARY_ISSUER  an App Store Connect API key instead of
#                    the keychain profile: the .p8 file's absolute path (a regular file owned by this user,
#                    not a symlink, no group/other access and no allow ACL, e.g. mode 600, in a directory of this
#                    user's that only they can write), its 10-character key id and the issuer UUID; all
#                    three or none. Only notarytool reads the key file; this script never reads, prints or copies it
#   VMM_PKG_OUT      output dir (default ~/.vmmate/dist)
#   VMM_PKG_BUNDLE_ID  the app's bundle id (default com.oleg.vmmate)
#   VMM_PKG_STRIP=0  keep the PE modules' DWARF (about 4x the engine size)
#   VMM_PKG_WINE_SRC Wine source tree for COPYING.LIB/LICENSE (default ~/.vmmate/wine-ref/cx/sources/wine)
#   VMM_PKG_WINE_BUILD the ARM64X Wine build tree of that source (default: <WINE_SRC>/../../../build), for
#                    the aarch64 Direct3D forwarders (scripts/build-d3d.sh aarch64, winegcc -marm64x)
#   VMM_PKG_SIM      simulation dir (default $OUT/clean-mac)
#   VMM_PKG_SIM_APP  simulate a signed, not yet notarized app (e.g. $OUT/stage/vmmate.app) without quarantine:
#                    the functional checks only (no Gatekeeper, no quarantine; never quarantine an unnotarized app)
#   VMM_PKG_TRIM     engine modules to leave out (default engine/package-trim.txt; empty = keep all)
#   VMM_PKG_OVERLAY_TREE  with VMM_PKG_OVERLAY: the work tree (engine/build-arm64.sh <work>) its files were
#                    built in; refused when it carries lane patch stamps (patched/lane-*)
#   VMM_PKG_FEED_KEY the feed signing key (P-256 private key, PEM; held outside the repo: a
#                    regular file owned by this user, mode 600, no allow ACL, in a directory only they can write).
#                    Its public half must be in crates/vmmate-update/src/keys.rs RELEASE_KEYS (VMM_PKG_FEED_TEST=1:
#                    a throwaway test key, not checked against the app)
#   VMM_PKG_FEED_KEY=- the key comes on stdin instead (DER or PEM, never a file; scripts/feed-sign.sh pipes
#                    it from the Keychain, or from the recovery image with --recovery-image): read once, by
#                    the openssl that signs; the signer is the RELEASE_KEYS key its signature verifies with
#   VMM_PKG_FEED_REVOKE key ids (16 hex, comma-separated) the feed revokes: signed into the payload; only a
#                    key in keys.rs REVOKER_KEYS may sign it (the recovery key: scripts/feed-sign.sh
#                    --recovery-image), never the key it revokes
#   VMM_PKG_FEED_PREVIOUS  the live appcast.json, or "none" for the very first feed (required, but optional with
#                    VMM_PKG_FEED_TEST=1): its signature is checked and its newest version (when this
#                    one is newer) and earlier versions are carried over into the feed's "earlier" list
#   VMM_PKG_FEED_SECURITY_BUILD  the newest build with a needed security fix, free for every license key; set
#                    it only for such a release: otherwise the previous feed's is carried over (0 = none)
#   VMM_PKG_FEED_ZIP the archive the feed names (default the archive step's zip); VMM_PKG_FEED_URL its URL in
#                    the feed (default its file name, next to the feed); VMM_PKG_FEED_SEQUENCE (default: Unix
#                    time, so each feed's is higher), VMM_PKG_FEED_DAYS validity (default 14, at most 45: the app refuses longer), VMM_PKG_FEED_NOTES a
#                    text file of release notes, VMM_PKG_FEED_OUT (default $OUT/appcast.json),
#                    VMM_PKG_FEED_BUNDLE_ID the bundle id the archive must carry (default VMM_PKG_BUNDLE_ID)
#   VMM_PKG_OVERLAY  a directory laid out like Contents/Resources/wine whose files replace the
#                    engine's in the staged copy (rm, then cp), e.g. lib/wine/aarch64-unix/ntdll.so
#                    rebuilt with a patch the source engine predates (patches-arm64/0011)
#   VMM_PKG_RELEASE  absolute path to the approved external release manifest JSON
#                    (keys: version, freeze, date, offer_url, offer_sha256).
#                    Single source of public release version; required for real release operations
#                    (build, check-inputs, stage, sign, verify, notarize, archive, non-test feed).
#   VMM_PKG_FREEZE   expected release commit SHA (default HEAD; in release mode must match HEAD
#                    and VMM_PKG_RELEASE freeze); release check-inputs refuses when HEAD differs,
#                    the checkout is dirty, build-stamp.json is stale, or any engine component is
#                    not tree-equal to VMM_PKG_FREEZE over its input_paths
#   VMM_PKG_SOURCE_OFFER  absolute path to the approved external LGPL source offer text file (validated by
#                    pkg-integrity.py offer-check, manifest offer_sha256, and exact offer_url token,
#                    and inserted verbatim into NOTICES). Required and never "unresolved" in release
#                    mode; always suppressed to unresolved in dev/NOTS packages.
#   VMM_PKG_MANIFEST, VMM_PKG_MANIFEST_TARGET  manifest TSV and app-or-zip target for the
#                    manifest-check step (defaults: ${ZIP%.zip}.manifest.tsv and $ZIP)
set -euo pipefail
export VMMATE_CALL_FORWARD=${VMMATE_CALL_FORWARD:-0}  # `call` in-process: no resident controller left behind
INVOCATION_PWD=$(pwd)
INVOCATION_PWD_PHYS=$(pwd -P)
ROOT=$(cd "$(dirname "$0")/.." && pwd)
HOST_TRIPLE=aarch64-apple-darwin
say() { printf '== %s\n' "$*"; }
die() { printf 'package.sh: %s\n' "$*" >&2; exit 1; }
resolve_invocation_path() {
  local raw=$1
  [ -n "$raw" ] || { printf ''; return 0; }
  case "$raw" in
    /*) ;;
    *) raw="${INVOCATION_PWD%/}/$raw" ;;
  esac
  python3 -I -c 'import os,sys; print(os.path.abspath(sys.argv[1]))' "$raw"
}
RAW_SOURCE_OFFER=${VMM_PKG_SOURCE_OFFER:-}
# Anchor a relative VMM_PKG_SOURCE_OFFER to the invocation cwd before step_build cds to $ROOT.
if [ -n "${VMM_PKG_SOURCE_OFFER:-}" ] && [ "$VMM_PKG_SOURCE_OFFER" != unresolved ]; then
  case "$VMM_PKG_SOURCE_OFFER" in
    /*) ;;
    *) VMM_PKG_SOURCE_OFFER="$INVOCATION_PWD/$VMM_PKG_SOURCE_OFFER" ;;
  esac
fi
# Reject unsupported Cargo output redirects and pin an absolute CARGO_TARGET_DIR for all child work.
[ -z "${CARGO_BUILD_BUILD_DIR:-}" ] || die "unsupported Cargo redirect CARGO_BUILD_BUILD_DIR is set"
[ -z "${CARGO_UNSTABLE_BUILD_DIR:-}" ] || die "unsupported Cargo redirect CARGO_UNSTABLE_BUILD_DIR is set"
[ -z "${CARGO_BUILD_OUT_DIR:-}" ] || die "unsupported Cargo redirect CARGO_BUILD_OUT_DIR is set"
[ -z "${CARGO_UNSTABLE_OUT_DIR:-}" ] || die "unsupported Cargo redirect CARGO_UNSTABLE_OUT_DIR is set"
[ -z "${CARGO_BUILD_ARTIFACT_DIR:-}" ] || die "unsupported Cargo redirect CARGO_BUILD_ARTIFACT_DIR is set"
[ -z "${CARGO_UNSTABLE_ARTIFACT_DIR:-}" ] || die "unsupported Cargo redirect CARGO_UNSTABLE_ARTIFACT_DIR is set"
pin_target_dir() {
  local raw=""
  if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    raw=$CARGO_TARGET_DIR
  elif [ -n "${CARGO_BUILD_TARGET_DIR:-}" ]; then
    raw=$CARGO_BUILD_TARGET_DIR
  else
    raw="$ROOT/target"
  fi
  case "$raw" in
    /*) ;;
    *) raw="$ROOT/$raw" ;;
  esac
  python3 -I -c 'import os,sys; print(os.path.abspath(sys.argv[1]))' "$raw"
}
TARGET_DIR=$(pin_target_dir) || die "could not resolve CARGO_TARGET_DIR"
export CARGO_TARGET_DIR="$TARGET_DIR"
unset CARGO_BUILD_TARGET_DIR CARGO_BUILD_TARGET
# The oldest macOS the app and the engine run on (crates/vmmate-statusbar/src/cli.rs MACOS_FLOOR:
# the engine's unix side is built for minos 27.0); the Info.plists say the same, and verify fails
# on any Mach-O whose LC_BUILD_VERSION minos is newer.
MACOS_FLOOR=$(sed -n 's/^pub const MACOS_FLOOR: &str = "\(.*\)";$/\1/p' "$ROOT/crates/vmmate-statusbar/src/cli.rs")
[ -n "$MACOS_FLOOR" ] || { echo "package.sh: no MACOS_FLOOR in crates/vmmate-statusbar/src/cli.rs" >&2; exit 1; }
# every Mach-O package.sh builds targets the floor too (release-v1 R0; the engine: engine/macos-floor.sh)
# engine/macos-floor.sh (sourced by the engine build scripts, self-contained for the LGPL drop) must agree
[ "$(sed -n 's/^MACOS_FLOOR=\(.*\)$/\1/p' "$ROOT/engine/macos-floor.sh")" = "$MACOS_FLOOR" ] \
  || { echo "package.sh: engine/macos-floor.sh MACOS_FLOOR differs from cli.rs ($MACOS_FLOOR)" >&2; exit 1; }
export MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"
build_feed_checker() {
  (cd "$ROOT" && cargo build -q --target "$HOST_TRIPLE" -p vmmate-update --bin vmmate-update-test) </dev/null \
    || { echo "package.sh: cannot build the updater's checker" >&2; return 1; }
}
if [ "$#" -eq 1 ] && [ "$1" = "--prewarm-feed-checker" ]; then
  build_feed_checker || exit 1
  exit 0
fi
SRC=$(resolve_invocation_path "${VMM_PKG_ENGINE:-$HOME/.vmmate/engines/wine-arm64x-wow-dev}") \
  || die "could not resolve VMM_PKG_ENGINE"
[ -z "${VMM_PKG_ENGINE:-}" ] || VMM_PKG_ENGINE=$SRC
if [ -n "${VMM_PKG_OVERLAY:-}" ]; then
  VMM_PKG_OVERLAY=$(resolve_invocation_path "$VMM_PKG_OVERLAY") \
    || die "could not resolve VMM_PKG_OVERLAY"
fi
if [ -n "${VMM_PKG_OVERLAY_TREE:-}" ]; then
  VMM_PKG_OVERLAY_TREE=$(resolve_invocation_path "$VMM_PKG_OVERLAY_TREE") \
    || die "could not resolve VMM_PKG_OVERLAY_TREE"
fi
# Never package a lane engine (engine/build-arm64.sh stamps engines built with engine/patches-lane)
# or the media lane's GStreamer oracle engine (lib/gstreamer-oracle): they are test engines.
if [ -e "$SRC/Wine.app/Contents/Resources/vmmate-lane-engine.txt" ]; then
  echo "package.sh: $SRC is a lane engine (Wine.app/Contents/Resources/vmmate-lane-engine.txt): refused" >&2; exit 1
fi
if [ -e "$SRC/NOTE-LANE.txt" ]; then
  echo "package.sh: $SRC is a lane engine (NOTE-LANE.txt): refused" >&2; exit 1
fi
if [ -n "$(find -H "$SRC" -maxdepth 8 -iname gstreamer-oracle -print -quit 2>/dev/null)" ]; then
  echo "package.sh: $SRC carries the GStreamer oracle (lib/gstreamer-oracle): refused" >&2; exit 1
fi
# A winegstreamer.so built against GStreamer (the oracle's: tests/media/gst-oracle.sh points its rpath at
# lib/gstreamer-oracle, its build tree is under /Users), in the engine or in the overlay
while IFS= read -r f; do
  lc=$(otool -lL "$f" 2>/dev/null) || { echo "package.sh: otool cannot read $f: refused" >&2; exit 1; }
  case "$lc" in *"Load command"*) ;; *) echo "package.sh: $f is not a Mach-O otool can read: refused" >&2; exit 1 ;; esac
  case "$lc" in
    *gstreamer-oracle*|*libgst*|*"path /Users/"*)
      echo "package.sh: $f links GStreamer or the oracle (rpath/libgst): refused" >&2; exit 1 ;;
  esac
done < <(find -H "$SRC" ${VMM_PKG_OVERLAY:+"$VMM_PKG_OVERLAY"} -maxdepth 8 -iname 'winegstreamer.so' 2>/dev/null)
# an overlay must not carry lane or oracle files either
if [ -n "${VMM_PKG_OVERLAY:-}" ] && [ -n "$(find -H "$VMM_PKG_OVERLAY" \( -iname vmmate-lane-engine.txt -o -iname NOTE-LANE.txt -o -iname gstreamer-oracle \) -print -quit 2>/dev/null)" ]; then
  echo "package.sh: VMM_PKG_OVERLAY carries lane or oracle files: refused (overlay files must come from a non-lane build)" >&2; exit 1
fi
ID=${VMM_PKG_ID:-Developer ID Application: Oleg Kozynenko (FK4W6G9MQH)}
NOTARY=${VMM_PKG_NOTARY:-}
OUT=$(python3 -I "$ROOT/scripts/pkg-scratch.py" resolve --kind out --cwd "$INVOCATION_PWD" --raw "${VMM_PKG_OUT:-$(cd "$HOME/.vmmate" 2>/dev/null && pwd -P || echo "$HOME/.vmmate")/dist}") \
  || die "unsafe VMM_PKG_OUT"
[ -z "${VMM_PKG_OUT:-}" ] || VMM_PKG_OUT=$OUT
BUNDLE_ID=${VMM_PKG_BUNDLE_ID:-com.oleg.vmmate}
WINE_SRC=$(resolve_invocation_path "${VMM_PKG_WINE_SRC:-$HOME/.vmmate/wine-ref/cx/sources/wine}") \
  || die "could not resolve VMM_PKG_WINE_SRC"
[ -z "${VMM_PKG_WINE_SRC:-}" ] || VMM_PKG_WINE_SRC=$WINE_SRC
WINE_BUILD=$(resolve_invocation_path "${VMM_PKG_WINE_BUILD:-$(dirname "$(dirname "$(dirname "$WINE_SRC")")")/build}") \
  || die "could not resolve VMM_PKG_WINE_BUILD"
[ -z "${VMM_PKG_WINE_BUILD:-}" ] || VMM_PKG_WINE_BUILD=$WINE_BUILD
# The Wine trees the package builds from (Direct3D forwarders, overlays) must not carry lane patches:
# engine/build-arm64.sh stamps every applied patch in <work>/patched (lane-* for engine/patches-lane).
# Names are matched case-insensitively (APFS is case-insensitive).
lane_tree() {  # <work dir>: refuse it when it carries lane patch stamps
  if [ -n "$(find -H "$1/patched" -maxdepth 1 -iname 'lane-*' -print -quit 2>/dev/null)" ]; then
    echo "package.sh: $1 has lane patches applied ($1/patched/lane-*): refused" >&2; exit 1
  fi
}
lane_tree "$(dirname "$(dirname "$(dirname "$WINE_SRC")")")"
lane_tree "$(dirname "$WINE_BUILD")"
# An overlay names the work tree its files were built in (VMM_PKG_OVERLAY_TREE), which must be lane-free.
if [ -n "${VMM_PKG_OVERLAY:-}" ]; then
  [ -n "${VMM_PKG_OVERLAY_TREE:-}" ] && [ -d "$VMM_PKG_OVERLAY_TREE/patched" ] \
    || { echo "package.sh: VMM_PKG_OVERLAY needs VMM_PKG_OVERLAY_TREE, the work tree its files were built in (with patched/)" >&2; exit 1; }
  lane_tree "$VMM_PKG_OVERLAY_TREE"
fi
if [ -n "${VMM_PKG_SIM:-}" ]; then
  SIM=$(python3 -I "$ROOT/scripts/pkg-scratch.py" resolve --kind sim --cwd "$INVOCATION_PWD" --raw "$VMM_PKG_SIM") \
    || die "unsafe VMM_PKG_SIM"
  VMM_PKG_SIM=$SIM
else
  SIM="$OUT/clean-mac"
fi
if [ -n "${VMM_PKG_SIM_APP:-}" ]; then
  VMM_PKG_SIM_APP=$(resolve_invocation_path "$VMM_PKG_SIM_APP") \
    || die "could not resolve VMM_PKG_SIM_APP"
fi
if [ -n "${VMM_PKG_TRIM:-}" ]; then
  VMM_PKG_TRIM=$(resolve_invocation_path "$VMM_PKG_TRIM") \
    || die "could not resolve VMM_PKG_TRIM"
fi
if [ -n "${VMM_PKG_MANIFEST:-}" ]; then
  VMM_PKG_MANIFEST=$(resolve_invocation_path "$VMM_PKG_MANIFEST") \
    || die "could not resolve VMM_PKG_MANIFEST"
fi
if [ -n "${VMM_PKG_MANIFEST_TARGET:-}" ]; then
  VMM_PKG_MANIFEST_TARGET=$(resolve_invocation_path "$VMM_PKG_MANIFEST_TARGET") \
    || die "could not resolve VMM_PKG_MANIFEST_TARGET"
fi
# The loader's App ID and profile (engine/arm64/loader-id.conf).
. "$ROOT/engine/arm64/loader-id.conf"
if [ -n "${VMM_PKG_PROFILE:-}" ]; then
  PROFILE=$VMM_PKG_PROFILE; LOADER_ID=${VMM_PKG_LOADER_APP_ID:-}
else
  PROFILE=$LOADER_PROFILE; LOADER_ID=${VMM_PKG_LOADER_APP_ID:-$LOADER_APP_ID}
fi
# Dev packages (RC1 dry run): an identity that is not a Developer ID Application one (vmmate-dev, ad-hoc "-")
# packages the same bundle for development use. Only a profile of the signing team keeps the loader's
# cross-architecture entitlement (a loader re-signed with vmmate-dev is killed at exec, 137), so a dev package ships the
# engine's own dev-signed loader bundles unchanged (engine/arm64/xarch-dev-sign.sh) and needs no Developer ID profile;
# everything else is signed with VMM_PKG_ID, without secure timestamps. Its zip is vmmate-<version>-dev.zip, unstapled,
# and it is never notarized or put in a feed. Apple identities other than a Developer ID are refused, as in dev-sign.sh.
TEAM=${ID##*(}; TEAM=${TEAM%)}
DEV=0
case "$ID" in
  "Developer ID Application:"*) ;;
  *Apple*|*apple*) die "VMM_PKG_ID '$ID': a release package needs a Developer ID Application identity, a dev package vmmate-dev or ad-hoc (-)" ;;
  *) [ "${VMM_PKG_DEV:-1}" = 0 ] && die "VMM_PKG_ID '$ID' is not a Developer ID Application identity and VMM_PKG_DEV=0"
     DEV=1; TEAM="" ;;
esac
TS=--timestamp
[ "$DEV" = 0 ] || TS=--timestamp=none
# VMM_PKG_TIMESTAMP=none: a local Developer ID test package (only when explicitly authorized):
# signatures without secure timestamps (no network request); it is never notarized, archived or put in a feed.
NOTS=0
if [ "${VMM_PKG_TIMESTAMP:-}" = none ]; then NOTS=1; TS=--timestamp=none; fi
# Release integrity mode: only a Developer ID package with secure timestamps enforces strict
# engine stamps, patch series digests, source offer, release manifest, and per-library licence
# texts; dev and NOTS=1 packages warn instead (lane markers are always refused).
PKG_MODE=dev
if [ "$DEV" = 0 ] && [ "$NOTS" != 1 ]; then PKG_MODE=release; fi

# Inspect requested steps early so real release operations validate VMM_PKG_RELEASE and VERSION
# before VERSION is ever used in paths (ZIP, DMG, symbols, manifests, Info.plists).
pkg_policy() {  # <subcmd> [extra args...]
  local cmd=$1; shift
  local args=()
  case "$cmd" in
    check-release-inputs|stage-legal|verify-app)
      args=(--root "$ROOT" --release "${VMM_PKG_RELEASE:-}" --offer "$RAW_SOURCE_OFFER" --version "$VERSION")
      [ -z "${VMM_PKG_FREEZE:-}" ] || args+=(--freeze "$VMM_PKG_FREEZE") ;;
  esac
  python3 -I -B "$ROOT/scripts/release/package_policy.py" "$cmd" ${args[@]+"${args[@]}"} ${1+"$@"} </dev/null
}

STEPS_RAW=${*:-build stage sign verify notarize archive feed simulate clean}
USE_RELEASE_MANIFEST=0
if [ "$PKG_MODE" = release ]; then
  for _step in $STEPS_RAW; do
    case "$_step" in
      build|check-inputs|stage|sign|verify|notarize|archive) USE_RELEASE_MANIFEST=1 ;;
      feed) [ "${VMM_PKG_FEED_TEST:-0}" = 1 ] || [ -z "${VMM_PKG_FEED_KEY:-}" ] || USE_RELEASE_MANIFEST=1 ;;
      simulate|manifest-check) [ -z "${VMM_PKG_RELEASE:-}" ] || USE_RELEASE_MANIFEST=1 ;;
    esac
  done
fi

if [ "$USE_RELEASE_MANIFEST" = 1 ]; then
  VERSION=$(pkg_policy resolve-version --mode release --root "$ROOT" --release "${VMM_PKG_RELEASE:-}") \
    || die "invalid or missing VMM_PKG_RELEASE (required for real release operations)"
else
  RAW_CARGO_VERSION=$(cd "$ROOT" && cargo pkgid -p vmmate </dev/null | sed 's/.*[#@]//')
  VERSION=$(pkg_policy resolve-version --mode dev --root "$ROOT" --cargo-version "$RAW_CARGO_VERSION") \
    || die "invalid package version ($RAW_CARGO_VERSION)"
fi

# vmmate.app; the controller is Contents/MacOS/vmmate (real file, no alias symlinks).
STAGE="$OUT/stage"; APP="$STAGE/vmmate.app"; C="$APP/Contents"
PRESIGN_MANIFEST="$STAGE/pre-sign.manifest.tsv"
BUILD_STATE_DIR="$(cd "$HOME/.vmmate" 2>/dev/null && pwd -P || echo "$HOME/.vmmate")/release-state"
E="$C/SharedSupport/engine"            # the engine root (openwine::BUNDLED_ENGINE)
W="$E/Contents/Resources/wine"; U="$W/lib/wine/aarch64-unix"; L="$U/wine.app"
LOADER_ENT="$ROOT/engine/arm64/loader-entitlements.plist"
CTL_ENT="$ROOT/crates/vmmate/release-entitlements.plist"
ZIP="$OUT/vmmate-$VERSION.zip"
[ "$DEV" = 0 ] || ZIP="$OUT/vmmate-$VERSION-dev.zip"
# the engine's shared-code carriers (OPT-LAUNCH, engine/arm64/carriers.sh): written again by the stage step from
# the trimmed, stripped PE modules, signed by step_sign like every other Mach-O, checked by step_verify
. "$ROOT/engine/arm64/carriers.sh"
CARRIER_TOOL="$TARGET_DIR/$HOST_TRIPLE/release/vmmate-carrier"
LLVM_MINGW=$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null || echo "$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin")

# Scratch-safety wrapper: validates paths, overlaps, APFS aliases, symlinks,
# mountpoints and private ownership markers before any recursive mutation or cleanup.
pkg_scratch() {
  local cmd=$1; shift
  local args=(
    --out "$OUT"
    --stage "$STAGE"
    --sim "$SIM"
    --root "$ROOT"
    --cwd "$INVOCATION_PWD"
    --cwd-phys "$INVOCATION_PWD_PHYS"
    --home "$HOME"
    --protect "$TARGET_DIR"
    --protect "$SRC"
    --protect "$WINE_SRC"
    --protect "$WINE_BUILD"
    --artifact "$ZIP"
    --artifact "${ZIP}.sha256"
    --artifact "${ZIP%.zip}.manifest.tsv"
    --artifact "$OUT/vmmate-$VERSION.dmg"
    --artifact "$OUT/vmmate-$VERSION.dmg.sha256"
    --artifact "$OUT/vmmate-$VERSION-symbols.tar.gz"
    --artifact "$OUT/vmmate-$VERSION-dev-symbols.tar.gz"
    --artifact "$OUT/appcast.json"
    --artifact "$OUT/build-stamp.json"
    --artifact "$OUT/modules-build"
    --artifact "$OUT/notarize-upload.zip"
    --artifact "$OUT/size.txt"
    --artifact "$OUT/spctl.txt"
    --artifact "$OUT/notary-id.txt"
    --artifact "$OUT/notary-receipt.sha256"
    --artifact "$OUT/notary-id-dmg.txt"
    --artifact "$OUT/notary-submit.json"
    --artifact "$OUT/notary-submit-dmg.json"
    --artifact "$OUT/notary-log.json"
    --artifact "$OUT/notary-log-dmg.json"
  )
  [ -z "${VMM_PKG_OVERLAY:-}" ] || args+=(--protect "$VMM_PKG_OVERLAY")
  [ -z "${VMM_PKG_OVERLAY_TREE:-}" ] || args+=(--protect "$VMM_PKG_OVERLAY_TREE")
  [ -z "${VMM_PKG_TRIM:-}" ] || args+=(--protect "$VMM_PKG_TRIM")
  [ -z "${PROFILE:-}" ] || args+=(--protect "$PROFILE")
  [ -z "${VMM_PKG_RELEASE:-}" ] || args+=(--protect "$VMM_PKG_RELEASE")
  [ -z "${BUILD_STATE_DIR:-}" ] || args+=(--protect "$BUILD_STATE_DIR")
  if [ -n "${VMM_PKG_SOURCE_OFFER:-}" ] && [ "$VMM_PKG_SOURCE_OFFER" != unresolved ]; then
    args+=(--protect "$VMM_PKG_SOURCE_OFFER")
  fi
  [ -z "${VMM_PKG_NOTARY_KEY:-}" ] || args+=(--protect "$VMM_PKG_NOTARY_KEY")
  if [ -n "${VMM_PKG_FEED_KEY:-}" ] && [ "$VMM_PKG_FEED_KEY" != - ]; then
    args+=(--protect "$VMM_PKG_FEED_KEY")
  fi
  [ -z "${VMM_PKG_FEED_NOTES:-}" ] || args+=(--protect "$VMM_PKG_FEED_NOTES")
  [ -z "${VMM_PKG_FEED_ZIP:-}" ] || args+=(--artifact "$VMM_PKG_FEED_ZIP")
  [ -z "${VMM_PKG_FEED_OUT:-}" ] || args+=(--artifact "$VMM_PKG_FEED_OUT")
  [ -z "${VMM_PKG_MANIFEST:-}" ] || args+=(--artifact "$VMM_PKG_MANIFEST")
  [ -z "${VMM_PKG_MANIFEST_TARGET:-}" ] || args+=(--artifact "$VMM_PKG_MANIFEST_TARGET")
  [ -z "${VMM_PKG_SIM_APP:-}" ] || args+=(--sim-app "$VMM_PKG_SIM_APP")
  python3 -I "$ROOT/scripts/pkg-scratch.py" "$cmd" "${args[@]}" ${1+"$@"}
}

# notarytool's credentials: an App Store Connect API key (VMM_PKG_NOTARY_KEY*) or the keychain profile.
# Sets NOTARY_ARGS and NOTARY_WHAT (a description without secrets). Only the key file's metadata is
# looked at here (stat); its contents are read by notarytool alone.
notary_auth() {
  local key=${VMM_PKG_NOTARY_KEY:-} kid=${VMM_PKG_NOTARY_KEY_ID:-} iss=${VMM_PKG_NOTARY_ISSUER:-} owner mode
  if [ -z "$key$kid$iss" ]; then
    [ -n "$NOTARY" ] || die "set VMM_PKG_NOTARY to your notarytool keychain profile, or give VMM_PKG_NOTARY_KEY*"
    NOTARY_ARGS=(--keychain-profile "$NOTARY"); NOTARY_WHAT="keychain profile $NOTARY"; return 0
  fi
  [ -n "$key" ] && [ -n "$kid" ] && [ -n "$iss" ] \
    || die "VMM_PKG_NOTARY_KEY, VMM_PKG_NOTARY_KEY_ID and VMM_PKG_NOTARY_ISSUER go together (all three or none)"
  [ -z "${VMM_PKG_NOTARY:-}" ] || die "both VMM_PKG_NOTARY and VMM_PKG_NOTARY_KEY are set: choose one"
  [[ "$kid" =~ ^[A-Z0-9]{10}$ ]] || die "VMM_PKG_NOTARY_KEY_ID is not a 10-character App Store Connect key id"
  [[ "$iss" =~ ^[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$ ]] || die "VMM_PKG_NOTARY_ISSUER is not an issuer UUID"
  case "$key" in /*.p8) ;; *) die "VMM_PKG_NOTARY_KEY must be the absolute path of the .p8 key file" ;; esac
  [ ! -L "$key" ] || die "VMM_PKG_NOTARY_KEY is a symlink: pass the key file itself"
  [ -f "$key" ] || die "VMM_PKG_NOTARY_KEY is not a regular file"
  owner=$(stat -f %u "$key"); mode=$(stat -f %Lp "$key")
  [ "$owner" = "$(id -u)" ] || die "VMM_PKG_NOTARY_KEY is not owned by this user"
  [ $((8#$mode & 8#077)) = 0 ] || die "VMM_PKG_NOTARY_KEY is open to group or others (mode $mode): chmod 600 it"
  # No ACL on the key (an "everyone allow read" entry passes the mode test), and a directory nobody
  # else can write (nobody can swap the file between this check and notarytool's open).
  # (deny-only ACLs, like ~/Downloads' "group:everyone deny delete", grant nothing)
  local acl; acl=$(ls -led "$key") || die "VMM_PKG_NOTARY_KEY: cannot list it"
  ! grep -q ' allow ' <<<"$(sed 1d <<<"$acl")" || die "VMM_PKG_NOTARY_KEY has an ACL that allows access: remove it (chmod -N)"
  local dir; dir=$(dirname "$key")
  [ ! -L "$dir" ] && [ "$(stat -f %u "$dir")" = "$(id -u)" ] \
    || die "the directory of VMM_PKG_NOTARY_KEY is not a directory owned by this user"
  mode=$(stat -f %Lp "$dir")
  acl=$(ls -led "$dir") || die "cannot list the directory of VMM_PKG_NOTARY_KEY"
  [ $((8#$mode & 8#022)) = 0 ] && ! grep -q ' allow ' <<<"$(sed 1d <<<"$acl")" \
    || die "the directory of VMM_PKG_NOTARY_KEY is writable by group or others or has an ACL that allows access"
  NOTARY_ARGS=(--key "$key" --key-id "$kid" --issuer "$iss")
  NOTARY_WHAT="API key $kid"
}
macho_list() { python3 -I "$ROOT/scripts/engine-macho.py" "$1"; }

# What the bundle ships from target/ (Resources/windows/<triple>/; the controller finds each
# helper there and copies its siblings into environments, crates/vmmate/src/lib.rs find_helpers).
# shellcheck source=scripts/d3d-forwarders.sh
. "$ROOT/scripts/d3d-forwarders.sh"
# Keep WIN_A64/WIN_X64/WIN_X86 as literal quoted strings (no $ or backticks): scripts/compat.py
# shipped_lists() parses them statically; step_stage verifies them against scripts/d3d-forwarders.sh.
WIN_A64="vmmate-helper.exe vmmate_capture.dll vmmate-svchost.exe vmmate-desktop.exe vmmate_d3d_arm64.dll vmmate_d3d_arm64ec.dll d3d11.dll dxgi.dll d3d9.dll d3d8.dll ddraw.dll d3d12.dll amd_fidelityfx_dx12.dll _nvngx.dll nvapi64.dll vmmate_marta_arm64x.dll vmmate_marta_arm64.dll vmmate_marta_ec.dll vmmate_ndrtl_arm64x.dll vmmate_ndrtl_arm64.dll vmmate_ndrtl_ec.dll vmmate_msiref_arm64x.dll vmmate_msiref_arm64.dll vmmate_msiref_ec.dll vmmate_cosec_arm64x.dll vmmate_cosec_arm64.dll vmmate_cosec_ec.dll vmmate_inputpane_arm64x.dll vmmate_inputpane_arm64.dll vmmate_inputpane_ec.dll vmmate_speech_arm64x.dll vmmate_speech_arm64.dll vmmate_speech_ec.dll vmmate_faudio_arm64x.dll vmmate_faudio_arm64.dll vmmate_faudio_ec.dll vmmate_kbdus_arm64x.dll vmmate_kbdus_arm64.dll vmmate_kbdus_ec.dll"
WIN_X64="vmmate-helper.exe vmmate_capture.dll vmmate_d3d.dll d3d11.dll dxgi.dll d3d9.dll d3d8.dll ddraw.dll d3d12.dll amd_fidelityfx_dx12.dll _nvngx.dll nvapi64.dll vmmate_media.dll winegstreamer.dll vmmate_mcicda.dll vmmate_coremessaging.dll vmmate_uianimation.dll vmmate_dcomp.dll"
WIN_X86="vmmate-helper.exe vmmate_capture.dll vmmate_d3d.dll d3d11.dll dxgi.dll d3d9.dll d3d8.dll ddraw.dll d3d12.dll vmmate_media.dll winegstreamer.dll vmmate_mcicda.dll vmmate_marta_i386.dll vmmate_marta_x86.dll vmmate_ndrtl_i386.dll vmmate_ndrtl_x86.dll vmmate_msiref_i386.dll vmmate_msiref_x86.dll vmmate_cosec_i386.dll vmmate_cosec_x86.dll vmmate_inputpane_i386.dll vmmate_inputpane_x86.dll vmmate_speech_i386.dll vmmate_speech_x86.dll vmmate_faudio_i386.dll vmmate_faudio_x86.dll vmmate_kbdus_i386.dll vmmate_kbdus_x86.dll"
# GLUE_MODULES: Rust modules Wine does not have, loaded by name by engine glue (vmmate_marta for advapi32,
# patch 0265, VMMATE_MARTA; vmmate_ndrtl for rpcrt4, patch 0266, VMMATE_NDRTL; vmmate_cosec for combase,
# patch 0267, VMMATE_COSEC; these three on unless =0; vmmate_msiref for msi's RemoveFiles,
# patch 0268, VMMATE_MSIREF, opt-in).
# scripts/build-module.py
# <module> --beside-helpers builds each with no Wine fallback (crates' [package.metadata.vmmate-module] fallback = false)
# and puts its files beside the helpers, in the lists above: beside the aarch64 helper the ARM64X front
# (<module>_arm64x.dll) and its aarch64 / ARM64EC implementations (<module>_arm64.dll, <module>_ec.dll), beside the i686
# helper the i386 front (<module>_i386.dll) and <module>_x86.dll. The controller installs them into system32 / syswow64
# with the fronts under <module>.dll (crates/vmmate/src/comcompat.rs). Our own code (GPL-3.0-or-later), no Wine code inside.
# vmmate_inputpane (CLSID_FrameworkInputPane, VMMATE_INPUTPANE) and vmmate_speech (the SpeechSynthesizer
# WinRT class, VMMATE_SPEECH) are built the same way but reached through their class registration, not by glue: the
# controller installs and registers them (crates/vmmate/src/winclasses.rs). Our own code (GPL-3.0-or-later), no Wine code.
# OPT-PLAT-RT item 7: vmmate_faudio for i386 FAudio's kernels (engine patch arm64ec/0082, VMMATE_FAUDIO_NATIVE, on by default, =0 off;
# docs/designs/faudio-native-i386.md). Its kernels port FAudio's scalar code (zlib, notice in vmmate-dsmix src/faudio.rs).
# vmmate_kbdus: the keyboard layout file GTK programs read (VMMATE_KBDLAYOUT, on by default), built the same way and
# registered by the controller (crates/vmmate/src/kbdlayout.rs). It ports Wine's US tables: a separate, replaceable
# LGPL-2.1-or-later file, in the engine's source drop.
GLUE_MODULES="vmmate_marta vmmate_ndrtl vmmate_msiref vmmate_cosec vmmate_inputpane vmmate_speech vmmate_faudio vmmate_kbdus"
# Partial Rust replacements of Windows modules (scripts/build-module.py sets, crates/vmmate/src/rustmods.rs):
# Resources/windows/modules/<module>/ with its faces (aarch64 + ARM64EC in system32, i386 in syswow64). A set's
# <module>_wine.dll must be the shipped engine's module byte for byte (the controller refuses the set otherwise), so
# the fronts are linked against the staged, stripped engine. gdi32: Uniscribe on crates/vmmate-text (VMMATE_TEXT);
# ucrtbase, msvcrt: the C runtime on crates/vmmate-crt (VMMATE_CRT), native faces only (the emulator binds i386 CRT
# calls natively: crates/vmmate-xtajit ndll).
# dsound: DirectSound on crates/vmmate-dsound (VMMATE_AUDIO); xinput*: XInput on crates/vmmate-xinput (VMMATE_INPUT);
# windowscodecs: the Windows Imaging Component's decode path on crates/vmmate-wic (VMMATE_WIC); bcrypt: CNG hashes,
# HMAC, PBKDF2 and AES on crates/vmmate-bcrypt (VMMATE_CRYPTO, a flip candidate: VMMATE_FLIPS=next), native faces only
# (the i386 face declines to Wine: translated Rust is slower there). comdlg32: Windows Open/Save dialogs
# through the Mac panel on crates/vmmate-comdlg32 (VMMATE_FILE_DIALOGS, default off: without the switch the set is
# not installed and every call is Wine's comdlg32; its broker's panel helper is Contents/MacOS/vmmate-filepanel).
# Each is a separate, replaceable set of LGPL files, except comdlg32's, which is our own GPL code (the front, vmmate_<module>_*.dll, Wine's own <module>_wine.dll).
# Each set's crate and faces: scripts/rust-modules.tsv (the engine's LGPL source drop carries it with
# scripts/build-module.py)
RUST_MODULES=$(awk '!/^#/ && NF {printf "%s%s", s, $1; s = " "}' "$ROOT/scripts/rust-modules.tsv")
module_crate() { awk -v m="$1" '!/^#/ && $1 == m {print $2}' "$ROOT/scripts/rust-modules.tsv"; }
module_faces() { awk -v m="$1" '!/^#/ && $1 == m {print $3}' "$ROOT/scripts/rust-modules.tsv"; }
# check_modules <app>: every set has exactly its faces (module_faces), each file matches its manifest's sha256, and
# its <module>_wine.dll is the bundled engine's module in each directory it has (what rustmods::install checks)
check_modules() {
  local m args=()
  for m in $RUST_MODULES; do args+=("$m=$(module_faces "$m")"); done
  python3 -I - "$1" "${args[@]}" <<'PY'
import hashlib, json, os, sys
app, mods = sys.argv[1], [a.split("=", 1) for a in sys.argv[2:]]
lib = os.path.join(app, "Contents/SharedSupport/engine/Contents/Resources/wine/lib/wine")
sub_lib = {"system32": "aarch64-windows", "syswow64": "i386-windows"}
h = lambda p: hashlib.sha256(open(p, "rb").read()).hexdigest()
bad = 0
for m, want_faces in mods:
    want_faces = sorted(want_faces.split(","))
    d = os.path.join(app, "Contents/Resources/windows/modules", m)
    try:
        man = json.load(open(os.path.join(d, "manifest.json")))
    except (OSError, ValueError) as e:
        print(f"BAD module set {m}: {e}"); bad = 1; continue
    faces, mbad = man.get("faces", {}), 0
    if sorted(faces) != want_faces:
        print(f"BAD module set {m}: faces {sorted(faces)}"); mbad = 1
    for face, f in faces.items():
        sub = "syswow64" if face == "i386" else "system32"
        for name, want in ((f.get("impl", ""), f.get("impl_sha256")), (f"{m}.dll", f.get("front_sha256"))):
            p = os.path.join(d, sub, name)
            if not name or not os.path.isfile(p) or h(p) != want:
                print(f"BAD module set {m}: {sub}/{name} missing or not the manifest's"); mbad = 1
    for sub, ld in sub_lib.items():
        if not any(("syswow64" if f == "i386" else "system32") == sub for f in want_faces):
            if os.path.exists(os.path.join(d, sub)):
                print(f"BAD module set {m}: {sub} but no face for it"); mbad = 1
            continue
        w, e = os.path.join(d, sub, f"{m}_wine.dll"), os.path.join(lib, ld, f"{m}.dll")
        if not (os.path.isfile(w) and os.path.isfile(e) and h(w) == h(e)):
            print(f"BAD module set {m}: {sub}/{m}_wine.dll is not the bundled engine's {ld}/{m}.dll"); mbad = 1
    if not mbad:
        print(f"module set {m}: {', '.join(sorted(faces))}; {m}_wine.dll = the bundled engine's")
    bad |= mbad
sys.exit(bad)
PY
}

resolve_target_dir() {
  printf '%s\n' "$TARGET_DIR"
}

validate_u64_decimal() {
  python3 -I -c 'import re,sys; s=sys.argv[1]; assert re.fullmatch(r"[0-9]+", s) and int(s) <= (1<<64)-1; print(int(s))' "$1" 2>/dev/null
}

stage_target_inputs() {
  local f
  for f in \
    "$HOST_TRIPLE/release/vmmate" \
    "$HOST_TRIPLE/release/vmmate-leader" \
    "$HOST_TRIPLE/release/vmmate-pads" \
    "$HOST_TRIPLE/release/vmmate-filepanel" \
    "$HOST_TRIPLE/release/vmmate-fontmetrics" \
    "$HOST_TRIPLE/release/vmmate-warm" \
    "$HOST_TRIPLE/release/vmmate-present" \
    "$HOST_TRIPLE/release/vmmate-carrier" \
    "$HOST_TRIPLE/release/vmmate-statusbar" \
    "$HOST_TRIPLE/release/libvmmate_gdi.dylib" \
    "$HOST_TRIPLE/release/libvmmate_vkdrv.dylib"; do
    printf '%s\n' "$f"
  done
  for f in $WIN_A64; do printf 'aarch64-pc-windows-gnullvm/release/%s\n' "$f"; done
  for f in $WIN_X64; do printf 'x86_64-pc-windows-gnu/release/%s\n' "$f"; done
  for f in $WIN_X86; do printf 'i686-pc-windows-gnu/release/%s\n' "$f"; done
}

git_head() {
  local h
  h=$(git -C "$ROOT" rev-parse --verify --quiet HEAD 2>/dev/null) || return 1
  case "$h" in
    ''|*[!0-9a-fA-F]*) return 1 ;;
  esac
  [ "${#h}" -eq 40 ] || [ "${#h}" -eq 64 ] || return 1
  printf '%s\n' "$h" | tr '[:upper:]' '[:lower:]'
}

git_is_clean() {
  local st
  st=$(git -C "$ROOT" status --porcelain --untracked-files=normal 2>/dev/null) || return 1
  [ -z "$st" ]
}

resolve_freeze() {
  local raw=$1 full low_raw
  case "$raw" in
    ''|*[!0-9a-fA-F]*) return 1 ;;
  esac
  [ "${#raw}" -ge 4 ] && [ "${#raw}" -le 64 ] || return 1
  full=$(git -C "$ROOT" rev-parse --verify --quiet "${raw}^{commit}" 2>/dev/null) || return 1
  full=$(printf '%s' "$full" | tr '[:upper:]' '[:lower:]')
  low_raw=$(printf '%s' "$raw" | tr '[:upper:]' '[:lower:]')
  case "$full" in
    "${low_raw}"*) ;;
    *) return 1 ;;
  esac
  [ "${#full}" -eq 40 ] || [ "${#full}" -eq 64 ] || return 1
  printf '%s\n' "$full"
}

trim_switch_value() {
  local t=$1
  if [ -z "$t" ]; then
    printf ''
    return 0
  fi
  case "$t" in
    "$ROOT"/*) printf '%s' "${t#"$ROOT/"}" ;;
    /*)
      if [ -f "$t" ] && [ ! -L "$t" ]; then
        printf 'external:%s:%s' "$(basename "$t")" "$(shasum -a 256 "$t" | cut -c1-16)"
      else
        printf 'external:%s' "$(basename "$t")"
      fi
      ;;
    *) printf '%s' "$t" ;;
  esac
}

step_build() {
(
  say "build ($VERSION)"
  local head_start="" build_freeze="" seq_floor=""
  if [ "$PKG_MODE" = release ]; then
    head_start=$(git_head) || die "git rev-parse HEAD failed (release build requires a valid git checkout)"
    if [ -n "${VMM_PKG_FREEZE:-}" ]; then
      build_freeze=$(resolve_freeze "$VMM_PKG_FREEZE") || die "invalid or ambiguous VMM_PKG_FREEZE ($VMM_PKG_FREEZE)"
    else
      build_freeze=$head_start
    fi
    [ "$head_start" = "$build_freeze" ] || die "HEAD ($head_start) != VMM_PKG_FREEZE ($build_freeze)"
    git_is_clean || die "working tree has modifications or untracked files (release build requires a clean checkout)"
    pkg_policy check-release-inputs || die "release policy input check failed before build"
  fi
  pkg_scratch reset --kind modules || die "unsafe modules-build scratch ($OUT/modules-build)"
  rm -f "$OUT/build-stamp.json"
  if [ -n "${VMM_PKG_SEQUENCE_FLOOR:-}" ]; then
    seq_floor=$(validate_u64_decimal "$VMM_PKG_SEQUENCE_FLOOR") \
      || die "VMM_PKG_SEQUENCE_FLOOR ($VMM_PKG_SEQUENCE_FLOOR) must be a valid decimal u64"
  else
    seq_floor=$(validate_u64_decimal "$(date +%s)") \
      || die "could not compute default decimal u64 sequence floor"
  fi
  cd "$ROOT"
  # Shipped and dev packages alike are built from the public source set: omit the optional
  # CrossOver comparison backend (crates/vmmate/build.rs).
  export VMMATE_SHIP=1
  # default features only: the controller's developer-only tools (crates/vmmate/Cargo.toml
  # [features]) never ship (mcp.rs release_catalogue_is_for_users checks this line)
  # a Developer ID package's controller never skips its helper signature gate
  # (crates/vmmate/src/helpersig.rs). Any other identity (ad-hoc "-", Apple Development, a
  # certificate hash) builds without the switch: the gate still enforces the team whenever the
  # running controller is Developer ID signed, and skips (one stderr line) when it is not
  case "$ID" in
    "Developer ID Application:"*) export VMMATE_HELPERSIG_REQUIRED=1 ;;
    *) unset VMMATE_HELPERSIG_REQUIRED ;;
  esac
  # a release build never adopts a development data folder (crates/vmmate-brand data_root)
  case "$ID" in
    "Developer ID Application:"*) export VMMATE_RELEASE_BUILD=1 ;;
    *) unset VMMATE_RELEASE_BUILD ;;
  esac
  # the trial and the licence key are only in our own release: a copy that somebody else builds from
  # the source has neither. The build fails while keys.rs lists no licence key (crates/vmmate-key store.rs)
  case "$ID" in
    "Developer ID Application:"*"(FK4W6G9MQH)") export VMMATE_LICENSED_BUILD=1 ;;
    *) unset VMMATE_LICENSED_BUILD ;;
  esac
  # the external-volume helper (crates/vmmate-xvol, XV1) runs programs only for its parent when that
  # is this package's controller: the requirement is compiled into it (docs/designs/xvol.md)
  case "$ID" in
    "Developer ID Application:"*)
      export VMMATE_XVOL_PARENT_REQUIREMENT="anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$TEAM\" and identifier \"$BUNDLE_ID.vmmate\"" ;;
    *) unset VMMATE_XVOL_PARENT_REQUIREMENT ;;
  esac
  # the update-signing keys this build trusts, checked as shipped: release profile, default features
  # (crates/vmmate-update/tests/release_keys.rs: exactly the release keys, no cfg in keys.rs, and the
  # scripts' text reading of keys.rs agrees with the compiler)
  cargo test -q --release --target "$HOST_TRIPLE" -p vmmate-update --test release_keys \
    || die "the update-key guard (crates/vmmate-update/tests/release_keys.rs) fails: not building"
  # Keep the default-features controller build line verbatim (checked by mcp.rs and testprofile.rs)
  # while forcing --target aarch64-apple-darwin.
  (
    cargo() { local sub=$1; shift; command cargo "$sub" --target "$HOST_TRIPLE" "$@"; }
    cargo build -q --release -p vmmate -p vmmate-present
  )
  python3 -I -c 'import sys; sys.exit(1 if b"VMMATE_CROSSOVER_BOTTLES" in open(sys.argv[1], "rb").read() else 0)' \
    "$TARGET_DIR/$HOST_TRIPLE/release/vmmate" \
    || die "controller binary ($TARGET_DIR/$HOST_TRIPLE/release/vmmate) contains VMMATE_CROSSOVER_BOTTLES or could not be checked (VMMATE_SHIP=1 must omit the private CrossOver comparison backend)"
  # vmmate-carrier: a build tool, never shipped (the stage step writes the engine's carriers with it)
  cargo build -q --release --target "$HOST_TRIPLE" -p vmmate-carrier-tool --bin vmmate-carrier
  # vmmate-pads: an environment's game controller service (crates/vmmate-input, started by the
  # controller with a controllers grant: crates/vmmate/src/pads.rs); found next to the controller
  cargo build -q --release --target "$HOST_TRIPLE" -p vmmate-input --bin vmmate-pads
  # vmmate-filepanel: the Mac Open/Save panel for Windows file dialogs (crates/vmmate-filepanel, started by an
  # environment's file dialog broker only with VMMATE_FILE_DIALOGS=1: crates/vmmate/src/filedialogs); found
  # next to the controller
  cargo build -q --release --target "$HOST_TRIPLE" -p vmmate-filepanel
  # vmmate-fontmetrics: the font metrics helper (crates/vmmate-fontmetrics, GPL-3.0-or-later), a separate program the
  # controller starts while it builds its font index (docs/specs/font-metrics-helper.md); found next to the
  # controller
  cargo build -q --release --target "$HOST_TRIPLE" -p vmmate-fontmetrics
  # vmmate-warm: engine_warm's GPU identity check (`--gpu`, crates/vmmate-warm/src/gpu.rs), found next to the
  # controller as vmmate-warm-arm64 (crates/vmmate/src/lib.rs, helpers warm_a64); without it a packaged
  # engine_warm reports no GPU match
  cargo build -q --release --target "$HOST_TRIPLE" -p vmmate-warm
  # the updater's compiled-in replay floor (keys.rs SEQUENCE_FLOOR): feeds made before this build
  # (sequences are Unix times, step_feed) are replays even after the Mac's update state is lost
  VMMATE_UPDATE_SEQUENCE_FLOOR="$seq_floor" \
    cargo build -q --release -p vmmate-statusbar --target "$HOST_TRIPLE"
  for t in x86_64-pc-windows-gnu i686-pc-windows-gnu; do
    # vmmate-fixture: not shipped, the simulation's e2e app.
    cargo build -q --release -p vmmate-helper -p vmmate-fixture --target "$t"
    # one crate type per build keeps fat LTO
    cargo rustc -q --release -p vmmate-capture --target "$t" --crate-type cdylib
    # vmmate's Media Foundation classes (one crate type per build keeps fat LTO)
    cargo rustc -q --release -p vmmate-media --target "$t" --crate-type cdylib
    # vmmate's virtual CD audio device (crates/vmmate-mci, docs/designs/mci-cdaudio.md)
    cargo rustc -q --release -p vmmate-mci --target "$t" --crate-type cdylib
  done
  # vmmate's CoreMessaging (crates/vmmate-coremsg): x64 apps' DispatcherQueue
  cargo rustc -q --release -p vmmate-coremsg --target x86_64-pc-windows-gnu --crate-type cdylib
  # vmmate's GDI engine (crates/vmmate-gdi, LGPL): libvmmate_gdi.dylib, which the engine's win32u.so
  # (engine/patches 0216/0217) dlopen()s from its own directory under VMMATE_GDI=1 / VMMATE_GDI_DC=1
  cargo rustc -q --release -p vmmate-gdi --target "$HOST_TRIPLE" --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_gdi.dylib
  # vmmate's Vulkan driver interposer (crates/vmmate-vkdrv, docs/designs/gl43-plan.md §5.1a): win32u.so opens it
  # in place of libMoltenVK.dylib when the controller sets CX_LIBVULKAN (every native launch by default; VMMATE_VK_LAYER=0 off)
  cargo rustc -q --release -p vmmate-vkdrv --target "$HOST_TRIPLE" --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_vkdrv.dylib
  # vmmate's Windows Animation Manager (crates/vmmate-uianimation): x64 apps' uianimation
  cargo rustc -q --release -p vmmate-uianimation --target x86_64-pc-windows-gnu --crate-type cdylib
  # vmmate's composition (crates/vmmate-dcomp): x64 apps' Windows.UI.Composition (default on; VMMATE_DCOMP=0 off)
  cargo rustc -q --release -p vmmate-dcomp --target x86_64-pc-windows-gnu --crate-type cdylib
  # winegstreamer.dll: a forwarder to vmmate_media.dll's WM sync reader (wmvcore imports it)
  engine/media/build-forwarders.sh "$TARGET_DIR/x86_64-pc-windows-gnu/release" "$TARGET_DIR/i686-pc-windows-gnu/release"
  PATH="$LLVM_MINGW:$PATH" cargo build -q --release --target aarch64-pc-windows-gnullvm -p vmmate-helper
  PATH="$LLVM_MINGW:$PATH" cargo rustc -q --release --target aarch64-pc-windows-gnullvm -p vmmate-capture --crate-type cdylib
  # the LGPL service host and desktop, built by the script the engine's source drop carries
  VMM_LLVM_MINGW_BIN="$LLVM_MINGW" "$ROOT/scripts/build-engine-services.sh"
  scripts/build-d3d.sh x86_64; scripts/build-d3d.sh i686
  # native ARM64 apps: the aarch64 build and the ARM64X forwarders (native-dlls.md section 2.9)
  scripts/build-d3d.sh aarch64  # + the ARM64EC build for x64 apps
  # the module sets' crates on every face (the stage step links their fronts against the packaged engine)
  local m
  for m in $RUST_MODULES; do
    python3 -I scripts/build-module.py "$m" --crate "$(module_crate "$m")" --faces "$(module_faces "$m")" \
      --engine "$SRC/Wine.app" --out "$OUT/modules-build/$m" | tail -1
  done
  # the glue modules beside the helpers (WIN_A64, WIN_X86; --engine: refused if the engine ships the module itself)
  for m in $GLUE_MODULES; do
    python3 -I scripts/build-module.py "$m" --engine "$SRC/Wine.app" --out "$OUT/modules-build/$m" --beside-helpers \
      | tail -1
  done
  if [ "$PKG_MODE" = release ]; then
    local head_end
    head_end=$(git_head) || die "git rev-parse HEAD failed at build end"
    [ "$head_start" = "$head_end" ] || die "HEAD changed during build ($head_start -> $head_end)"
    git_is_clean || die "working tree has modifications or untracked files at build end"
  fi
  local tdir
  tdir=$(resolve_target_dir)
  stage_target_inputs | python3 -I "$ROOT/scripts/pkg-integrity.py" build-stamp write \
    --root "$ROOT" --target-dir "$tdir" \
    --mode "$PKG_MODE" --bundle-id "$BUNDLE_ID" --team "$TEAM" \
    --sequence-floor "$seq_floor" \
    --out "$OUT/build-stamp.json" - \
    || die "could not write $OUT/build-stamp.json"
)
}

RESOLVED_OFFER=unresolved
resolve_source_offer() {
  local offer=${VMM_PKG_SOURCE_OFFER:-}
  if [ "$PKG_MODE" != release ]; then
    if [ -n "$offer" ] && [ "$offer" != unresolved ]; then
      echo "package.sh: dev/non-release mode suppresses VMM_PKG_SOURCE_OFFER (no public source offer in dev packages)" >&2
    fi
    RESOLVED_OFFER=unresolved
    return 0
  fi
  if [ -z "$offer" ] || [ "$offer" = unresolved ]; then
    die "release mode requires an approved VMM_PKG_SOURCE_OFFER file (never empty or 'unresolved')"
  fi
  python3 -I "$ROOT/scripts/pkg-integrity.py" offer-check "$offer" </dev/null \
    || die "VMM_PKG_SOURCE_OFFER '$offer' failed offer-check"
  RESOLVED_OFFER=$offer
}

step_check_inputs() {
  say "check-inputs ($PKG_MODE)"
  local head="" freeze="" expected_series="" got_series="" wt tdir
  tdir=$(resolve_target_dir)
  head=$(git_head) || die "git rev-parse HEAD failed (cannot verify checkout)"
  if [ -n "${VMM_PKG_FREEZE:-}" ]; then
    freeze=$(resolve_freeze "$VMM_PKG_FREEZE") || die "invalid or ambiguous VMM_PKG_FREEZE ($VMM_PKG_FREEZE)"
  else
    freeze=$head
  fi
  if [ "$PKG_MODE" = release ]; then
    [ "$head" = "$freeze" ] || die "HEAD ($head) != VMM_PKG_FREEZE ($freeze)"
    pkg_policy check-release-inputs || die "release policy input check failed before check-inputs"
    git_is_clean || die "working tree has modifications or untracked files (release requires a clean checkout)"
    [ -f "$OUT/build-stamp.json" ] && [ ! -L "$OUT/build-stamp.json" ] \
      || die "missing $OUT/build-stamp.json (run the build step first)"
    local sf_args=() sf_val=""
    if [ -n "${VMM_PKG_SEQUENCE_FLOOR:-}" ]; then
      sf_val=$(validate_u64_decimal "$VMM_PKG_SEQUENCE_FLOOR") \
        || die "VMM_PKG_SEQUENCE_FLOOR ($VMM_PKG_SEQUENCE_FLOOR) must be a valid decimal u64"
      sf_args=(--sequence-floor "$sf_val")
    fi
    stage_target_inputs | python3 -I "$ROOT/scripts/pkg-integrity.py" build-stamp check "$OUT/build-stamp.json" \
      --root "$ROOT" --freeze "$freeze" --target-dir "$tdir" \
      --mode "$PKG_MODE" --bundle-id "$BUNDLE_ID" --team "$TEAM" \
      ${sf_args[@]+"${sf_args[@]}"} - \
      || die "$OUT/build-stamp.json does not match HEAD/target inputs: rerun the build step"
  fi
  python3 -I "$ROOT/engine/arm64/engine-stamp.py" check "$SRC/Wine.app" \
    --root "$ROOT" --freeze "$freeze" --mode "$PKG_MODE" \
    --canary "$ROOT/engine/arm64/release-canary.tsv" --wow64 \
    || die "engine-stamp check failed for $SRC"
  python3 -I "$ROOT/engine/arm64/check-loads.py" "$SRC/Wine.app" \
    || die "engine load-path audit failed for $SRC/Wine.app"
  if ! expected_series=$(python3 -I "$ROOT/engine/arm64/engine-stamp.py" series-digest --engine-dir "$ROOT/engine"); then
    if [ "$PKG_MODE" = release ]; then
      die "could not compute expected patch series digest for $ROOT/engine"
    else
      echo "WARN could not compute expected patch series digest for $ROOT/engine" >&2
      expected_series=""
    fi
  fi
  if [ -n "${VMM_PKG_OVERLAY:-}" ]; then
    if got_series=$(python3 -I "$ROOT/engine/arm64/engine-stamp.py" series-digest --patched "$VMM_PKG_OVERLAY_TREE/patched"); then
      if [ -n "$expected_series" ] && [ "$got_series" != "$expected_series" ]; then
        if [ "$PKG_MODE" = release ]; then
          die "VMM_PKG_OVERLAY_TREE ($VMM_PKG_OVERLAY_TREE) patch series digest $got_series != expected $expected_series"
        else
          echo "WARN VMM_PKG_OVERLAY_TREE ($VMM_PKG_OVERLAY_TREE) patch series digest $got_series != expected $expected_series" >&2
        fi
      fi
    elif [ "$PKG_MODE" = release ]; then
      die "could not compute patch series digest for VMM_PKG_OVERLAY_TREE ($VMM_PKG_OVERLAY_TREE/patched)"
    else
      echo "WARN could not compute patch series digest for VMM_PKG_OVERLAY_TREE ($VMM_PKG_OVERLAY_TREE/patched)" >&2
    fi
    python3 -I "$ROOT/scripts/pkg-integrity.py" overlay-check "$VMM_PKG_OVERLAY" \
      --engine "$SRC/Wine.app" --mode "$PKG_MODE" \
      || die "VMM_PKG_OVERLAY check failed"
  fi
  local wine_src_tree wine_build_tree
  wine_src_tree=$(dirname "$(dirname "$(dirname "$WINE_SRC")")")
  wine_build_tree=$(dirname "$WINE_BUILD")
  local wine_trees=("$wine_src_tree")
  [ "$wine_build_tree" = "$wine_src_tree" ] || wine_trees+=("$wine_build_tree")
  for wt in "${wine_trees[@]}"; do
    if [ -d "$wt/patched" ]; then
      if got_series=$(python3 -I "$ROOT/engine/arm64/engine-stamp.py" series-digest --patched "$wt/patched"); then
        if [ -n "$expected_series" ] && [ "$got_series" != "$expected_series" ]; then
          if [ "$PKG_MODE" = release ]; then
            die "Wine tree $wt patch series digest $got_series != expected $expected_series"
          else
            echo "WARN Wine tree $wt patch series digest $got_series != expected $expected_series" >&2
          fi
        fi
      elif [ "$PKG_MODE" = release ]; then
        die "could not compute patch series digest for $wt/patched"
      else
        echo "WARN could not compute patch series digest for $wt/patched" >&2
      fi
    elif [ "$PKG_MODE" = release ]; then
      die "Wine tree $wt has no patched/ directory (cannot verify patch series for release)"
    else
      echo "WARN Wine tree $wt has no patched/ directory" >&2
    fi
  done
  resolve_source_offer
}

# Reject symlinked or missing clone root/parent directories traversed by destructive stage tools
# (and symlinked vmmate-engine.json before writes), without restricting legitimate wine file/loader symlinks.
check_engine_clone() {
  local ea=$1 d mf
  for d in \
    "$ea" \
    "$ea/Contents" \
    "$ea/Contents/Resources" \
    "$ea/Contents/Resources/wine" \
    "$ea/Contents/Resources/wine/bin" \
    "$ea/Contents/Resources/wine/share" \
    "$ea/Contents/Resources/wine/lib" \
    "$ea/Contents/Resources/wine/lib/wine" \
    "$ea/Contents/Resources/wine/lib/wine/aarch64-unix" \
    "$ea/Contents/Resources/wine/lib/wine/aarch64-windows" \
    "$ea/Contents/Resources/wine/lib/wine/i386-windows"; do
    [ ! -L "$d" ] && [ -d "$d" ] || die "unsafe or missing staged engine directory: $d"
  done
  mf="$ea/Contents/Resources/vmmate-engine.json"
  [ ! -L "$mf" ] && [ -f "$mf" ] || die "unsafe or missing staged engine manifest: $mf"
}

step_stage() {
  step_check_inputs
  say "stage $APP from $SRC"
  local prov_overrides=()
  [ -d "$SRC/Wine.app/Contents/Resources/wine" ] || die "no engine at $SRC"
  python3 -I - "$SRC/Wine.app/Contents/Resources/vmmate-engine.json" <<'PY' || die "$SRC is not a native arm64 WoW64 engine"
import json, sys
m = json.load(open(sys.argv[1]))
sys.exit(0 if m.get("arch") == "arm64" and "i386" in m.get("pe_archs", []) else 1)
PY
  # The loader: a dev-signed bundle (xarch-dev-sign.sh layout) or, fresh from build-arm64.sh, the
  # plain aarch64-unix/wine (patches-arm64/0003 lets it run from inside a bundle).
  [ -f "$SRC/Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine" ] ||
    [ -f "$SRC/Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine" ] ||
    die "$SRC has no arm64 loader"
  # A release ships PGO: the emulator and the D3D provider must have been built with the profile
  # (crates/vmmate-xtajit/build.sh records it per image in aarch64-unix/vmmate-pgo.txt; scripts/pgo.sh). Checked
  # here, where the engine is copied into the app: feed, clean and the other steps never read the engine
  # (scripts/test-updater.sh runs feed beside the default dev engine, which has no record)
  local pgom="$SRC/Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-pgo.txt" f
  for f in xtajit.so vmmate_x64.so libvmmate_d3d_ndll.dylib; do
    [ -L "$(dirname "$pgom")/$f" ] && continue  # a link to xtajit.so (scripts/pgo.sh engine) is checked as xtajit.so
    grep -q "^$f: use " "$pgom" 2>/dev/null ||
      die "$f in $SRC was not built with PGO ($(grep "^$f: " "$pgom" 2>/dev/null || echo "no record in $pgom")): rebuild it with crates/vmmate-xtajit/build.sh and VMMATE_PGO=use"
    python3 -I "$ROOT/scripts/check-build-flags.py" --no-pgo-dumper "$(dirname "$pgom")/$f" >/dev/null ||
      die "$f in $SRC carries the instrumented-build PGO dumper (a gen build)"
  done
  [ "$DEV" = 1 ] || [ -f "$PROFILE" ] || die "no provisioning profile at $PROFILE"
  pkg_scratch reset --kind stage || die "unsafe stage scratch ($STAGE)"
  mkdir -p "$C/MacOS" "$C/Resources/recipes" "$C/Resources/licenses" "$C/SharedSupport"
  local r; r=$(resolve_target_dir)
  # vmmate-leader: the freeze leader of every sandbox instance without a host (containment
  # Phase 2, crates/vmmate/src/leader_proc.rs); found next to the controller
  cp "$r/$HOST_TRIPLE/release/vmmate-leader" "$r/$HOST_TRIPLE/release/vmmate-pads" "$r/$HOST_TRIPLE/release/vmmate-filepanel" "$r/$HOST_TRIPLE/release/vmmate-fontmetrics" "$C/MacOS/"
  cp "$r/$HOST_TRIPLE/release/vmmate" "$C/MacOS/vmmate"
  cp "$r/$HOST_TRIPLE/release/vmmate-warm" "$C/MacOS/vmmate-warm-arm64"
  cp "$r/$HOST_TRIPLE/release/vmmate-statusbar" "$C/MacOS/vmmate-statusbar"
  cp "$r/$HOST_TRIPLE/release/vmmate-present" "$C/MacOS/vmmate-present"
  [ -s "$ROOT/assets/brand/vmmate.icns" ] || die "no assets/brand/vmmate.icns (scripts/build-icons.sh)"
  cp "$ROOT/assets/brand/vmmate.icns" "$C/Resources/vmmate.icns"
  # The icon macOS shows for .exe and .msi files where VMMate opens them (CFBundleDocumentTypes below)
  [ -s "$ROOT/assets/brand/windows-file.icns" ] || die "no assets/brand/windows-file.icns"
  cp "$ROOT/assets/brand/windows-file.icns" "$C/Resources/windows-file.icns"
  # The Liquid Glass app icon (CFBundleIconName vmmate; light/dark/tinted/clear), from build-icons.sh.
  # The flat first-round icons (build-icons.sh a/b/c) have none: then only the .icns ships.
  if [ -s "$ROOT/assets/brand/Assets.car" ]; then
    cp "$ROOT/assets/brand/Assets.car" "$C/Resources/Assets.car"
  else
    echo "package.sh: warning: no assets/brand/Assets.car (flat icon only, no Liquid Glass)" >&2
  fi
  # the repository ships no recipe today: copy whatever is there
  local rec
  for rec in "$ROOT"/recipes/*.toml; do
    if [ -f "$rec" ]; then cp "$rec" "$C/Resources/recipes/"; fi
  done
  # vmmate's Windows font set (crates/vmmate/src/winfonts.rs): fetched and verified
  # (sha256-pinned) by fetch-fonts.py, copied into every environment's C:\windows\Fonts
  python3 -I "$ROOT/scripts/fetch-fonts.py" --store "$C/Resources/fonts" >/dev/null || die "fetch-fonts.py failed"
  # Windows-named ICU libraries and forwarders (crates/vmmate/src/icu.rs): fetched and verified
  # (sha256-pinned) by fetch-icu.py, copied into every 64-bit environment's C:\windows\system32
  python3 -I "$ROOT/scripts/fetch-icu.py" --store "$C/Resources/icu" >/dev/null || die "fetch-icu.py failed"
  # Wine Mono's unchanged installer (crates/vmmate/src/monort.rs), sha256-pinned by fetch-mono.py
  python3 -I "$ROOT/scripts/fetch-mono.py" --store "$C/Resources/mono" >/dev/null || die "fetch-mono.py failed"
  local t f
  for spec in "aarch64-pc-windows-gnullvm:$WIN_A64" "x86_64-pc-windows-gnu:$WIN_X64" "i686-pc-windows-gnu:$WIN_X86"; do
    t=${spec%%:*}; mkdir -p "$C/Resources/windows/$t"
    for f in ${spec#*:}; do
      [ -f "$r/$t/release/$f" ] || die "missing $t/release/$f (run the build step)"
      # an rlib-only crate's library (vmmate-capture) left old by `cargo build -p`
      python3 -I "$ROOT/scripts/check-build-flags.py" --fresh "$r/$t/release/$f" >/dev/null || die "stale $t/release/$f (rebuild it with the build step)"
      cp "$r/$t/release/$f" "$C/Resources/windows/$t/"
    done
  done
  for t in aarch64-pc-windows-gnullvm x86_64-pc-windows-gnu i686-pc-windows-gnu; do
    vmm_verify_staged_d3d_forwarders "${t%%-*}" "$r/$t/release" "$C/Resources/windows/$t" \
      || die "staged D3D forwarder verification failed for $t"
  done

  # The engine: a clone of the source (never modified), trimmed in the copy. It is prepared
  # under its own name (NOTICES names the engine after its directory), then moved into place.
  local name; name="$(basename "$SRC")"
  case "$name" in .|..|/|'') die "invalid source engine directory" ;; esac
  local ew="$STAGE/engine/$name"; mkdir -p "$ew"
  cp -c -R "$SRC/Wine.app" "$ew/Wine.app"
  local ea="$ew/Wine.app" ww="$ew/Wine.app/Contents/Resources/wine"
  check_engine_clone "$ea"
  local stage_head stage_freeze stage_engine_stamp="$STAGE/source-engine-stamp.json"
  stage_head=$(git_head) || die "git rev-parse HEAD failed during stage"
  if [ -n "${VMM_PKG_FREEZE:-}" ]; then
    stage_freeze=$(resolve_freeze "$VMM_PKG_FREEZE") || die "invalid or ambiguous VMM_PKG_FREEZE ($VMM_PKG_FREEZE)"
  else
    stage_freeze=$stage_head
  fi
  if [ "$PKG_MODE" = release ]; then
    [ "$stage_head" = "$stage_freeze" ] || die "HEAD ($stage_head) != VMM_PKG_FREEZE ($stage_freeze)"
    pkg_policy check-release-inputs || die "release policy input check failed during stage"
    git_is_clean || die "working tree has modifications or untracked files during stage"
    python3 -I "$ROOT/engine/arm64/engine-stamp.py" check "$ea" \
      --root "$ROOT" --freeze "$stage_freeze" --mode release \
      --canary "$ROOT/engine/arm64/release-canary.tsv" --wow64 \
      || die "engine-stamp check failed on cloned engine $ea"
  fi
  name="${name%-pkg}-pkg"
  if [ "$ew" != "$STAGE/engine/$name" ]; then
    mv "$ew" "$STAGE/engine/$name"
    ew="$STAGE/engine/$name"
    ea="$ew/Wine.app"
    ww="$ea/Contents/Resources/wine"
  fi
  rm -f "$stage_engine_stamp"
  if [ -f "$ea/Contents/Resources/vmmate-engine-stamp.json" ] && [ ! -L "$ea/Contents/Resources/vmmate-engine-stamp.json" ]; then
    cp "$ea/Contents/Resources/vmmate-engine-stamp.json" "$stage_engine_stamp"
  elif [ "$PKG_MODE" = release ]; then
    die "cloned engine $ea is missing vmmate-engine-stamp.json"
  fi
  # Build-time only: headers, man pages, Wine's build tools, import libraries.
  rm -rf "$ww/include" "$ww/share/man"
  for f in function_grep.pl widl winebuild winecpp winedump wineg++ winegcc winemaker wmc wrc; do rm -f "$ww/bin/$f"; done
  find -P "$ww/lib/wine" -name '*.a' -type f -delete
  rm -f "$ea/Contents/Resources/NOTICES"
  if [ -n "${VMM_PKG_OVERLAY:-}" ]; then
    local ov_out o osha
    ov_out=$(python3 -I "$ROOT/scripts/pkg-integrity.py" overlay-check "$VMM_PKG_OVERLAY" \
      --engine "$ea" --mode "$PKG_MODE" --apply) || die "VMM_PKG_OVERLAY apply failed"
    while IFS=$'\t' read -r o osha; do
      [ -n "$o" ] || continue
      prov_overrides+=(--override "overlay=$o")
      echo "overlay: $o ($osha)"
    done <<<"$ov_out"
  fi
  find -P "$ea" -name .DS_Store -delete
  # vmmate's GDI engine, this tree's build (the engine's copy, if any, is replaced as a new file): only
  # next to a win32u.so with the vmmate-gdi hook (engine/patches/0216: its __DATA_CONST,__vmm_gdi tables).
  local gdi="$ww/lib/wine/aarch64-unix/libvmmate_gdi.dylib"
  rm -f "$gdi"
  # (grep reads all of otool's output: with pipefail, grep -q's early exit can SIGPIPE otool into a false "no")
  if otool -l "$ww/lib/wine/aarch64-unix/win32u.so" | grep 'sectname __vmm_gdi' > /dev/null; then
    [ -f "$r/aarch64-apple-darwin/release/libvmmate_gdi.dylib" ] || die "missing aarch64-apple-darwin/release/libvmmate_gdi.dylib (run the build step)"
    cp "$r/aarch64-apple-darwin/release/libvmmate_gdi.dylib" "$gdi"
    prov_overrides+=(--override "root-target=lib/wine/aarch64-unix/libvmmate_gdi.dylib")
    echo "libvmmate_gdi.dylib ($(shasum -a 256 "$gdi" | cut -c1-16)) next to win32u.so"
  else
    echo "win32u.so has no vmmate-gdi hook (engine/patches/0216): libvmmate_gdi.dylib left out"
  fi
  # vmmate's Vulkan driver interposer, this tree's build, beside the engine's MoltenVK (CrossOver's win32u reads
  # CX_LIBVULKAN; the controller sets it only when this file is there)
  local vkdrv="$ww/lib/wine/aarch64-unix/libvmmate_vkdrv.dylib"
  rm -f "$vkdrv"
  [ -f "$r/aarch64-apple-darwin/release/libvmmate_vkdrv.dylib" ] || die "missing aarch64-apple-darwin/release/libvmmate_vkdrv.dylib (run the build step)"
  cp "$r/aarch64-apple-darwin/release/libvmmate_vkdrv.dylib" "$vkdrv"
  prov_overrides+=(--override "root-target=lib/wine/aarch64-unix/libvmmate_vkdrv.dylib")
  echo "libvmmate_vkdrv.dylib ($(shasum -a 256 "$vkdrv" | cut -c1-16)) next to libMoltenVK.dylib"
  local build_num
  if [ "$PKG_MODE" = release ]; then
    build_num=$(pkg_policy allocate-build --state-dir "$BUILD_STATE_DIR") \
      || die "could not allocate monotonic build number in $BUILD_STATE_DIR"
  else
    build_num=$(date -u +%Y%m%d%H%M)
  fi
  echo "build number: $build_num (version $VERSION)"
  # The loader bundle, rebuilt for the Developer ID profile (bundle id = the profile's App ID).
  local uu="$ww/lib/wine/aarch64-unix" appid
  if [ "$DEV" = 1 ]; then
    # a dev package: the engine's dev-signed loader bundles as they are (their profile, their team)
    [ -f "$uu/wine.app/Contents/embedded.provisionprofile" ] && codesign --verify --strict "$uu/wine.app" 2>/dev/null \
      || die "a dev package ships the engine's dev-signed loader bundle, and $SRC has none (engine/arm64/xarch-dev-sign.sh)"
    if [ -d "$uu/wine-low.app" ]; then
      codesign --verify --strict "$uu/wine-low.app" 2>/dev/null || die "$SRC: wine-low.app is not validly signed"
    fi
    # GM1: Game Mode's loader bundle only when asked for (xarch-dev-sign.sh VMM_LOADER_GAME=1 made it)
    if [ "${VMM_PKG_GAME_LOADER:-}" = 1 ]; then
      [ -L "$uu/wine-game" ] && codesign --verify --strict "$uu/wine-game.app" 2>/dev/null \
        || die "VMM_PKG_GAME_LOADER=1: $SRC has no validly signed wine-game.app with its wine-game link (xarch-dev-sign.sh VMM_LOADER_GAME=1)"
      if [ -d "$uu/wine-low.app" ]; then
        [ -L "$uu/wine-low-game" ] && codesign --verify --strict "$uu/wine-low-game.app" 2>/dev/null \
          || die "VMM_PKG_GAME_LOADER=1: $SRC has wine-low.app but no validly signed wine-low-game.app with its wine-low-game link (xarch-dev-sign.sh)"
      fi
    else
      rm -rf "$uu/wine-game.app" "$uu/wine-game" "$uu/wine-low-game.app" "$uu/wine-low-game"
    fi
    echo "loader: the engine's dev-signed bundle(s), unchanged ($(codesign -dvv "$uu/wine.app" 2>&1 | sed -n 's/^Authority=//p' | head -1))"
  else
    appid=$(security cms -D -i "$PROFILE" | plutil -extract Entitlements.com\\.apple\\.application-identifier raw -o - -)
    [ "${appid%%.*}" = "$TEAM" ] || die "profile team ${appid%%.*} is not the identity's team $TEAM"
    [ -z "$LOADER_ID" ] || [ "${appid#*.}" = "$LOADER_ID" ] || die "profile $PROFILE is for ${appid#*.}, expected $LOADER_ID"
    echo "loader App ID ${appid#*.} (profile $(basename "$PROFILE"))"
    if [ -f "$uu/wine.app/Contents/MacOS/wine" ]; then cp "$uu/wine.app/Contents/MacOS/wine" "$STAGE/loader.bin"
    else cp "$uu/wine" "$STAGE/loader.bin"; fi
    rm -rf "$uu/wine.app"; mkdir -p "$uu/wine.app/Contents/MacOS"
    mv "$STAGE/loader.bin" "$uu/wine.app/Contents/MacOS/wine"
    cp "$PROFILE" "$uu/wine.app/Contents/embedded.provisionprofile"
    prov_overrides+=(--override "package.sh=lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine")
    cat > "$uu/wine.app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>wine</string>
<key>CFBundleIdentifier</key><string>${appid#*.}</string>
<key>CFBundleName</key><string>VMMate</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$VERSION</string>
<key>CFBundleVersion</key><string>$build_num</string>
<key>LSMinimumSystemVersion</key><string>$MACOS_FLOOR</string>
</dict></plist>
EOF
    # K7e (docs/designs/k7e-two-stage-loader.md): the stage-2 loader (8 GB page zero, entered from stage 1 with
    # VMMATE_NT_ON=low_image) is a second loader bundle: the same release profile, Info.plist and (step_sign)
    # entitlements, never the engine's dev profile. Without it stage 1 stays on the 4 GB layout.
    local low=""
    if [ -f "$uu/wine-low.app/Contents/MacOS/wine" ]; then low="$uu/wine-low.app/Contents/MacOS/wine"
    elif [ -f "$uu/wine-low" ]; then low="$uu/wine-low"; fi
    if [ -n "$low" ]; then
      cp "$low" "$STAGE/loader-low.bin"
      rm -rf "$uu/wine-low.app" "$uu/wine-low"; mkdir -p "$uu/wine-low.app/Contents/MacOS"
      mv "$STAGE/loader-low.bin" "$uu/wine-low.app/Contents/MacOS/wine"
      cp "$PROFILE" "$uu/wine-low.app/Contents/embedded.provisionprofile"
      cp "$uu/wine.app/Contents/Info.plist" "$uu/wine-low.app/Contents/Info.plist"
      prov_overrides+=(--override "package.sh=lib/wine/aarch64-unix/wine-low.app/Contents/MacOS/wine")
      echo "stage-2 loader bundle wine-low.app"
    fi
    # GM1 (docs/designs/gm1-game-mode.md): Game Mode's loader bundle, only with VMM_PKG_GAME_LOADER=1: the
    # same loader, release profile and (step_sign) entitlements; wine.app's Info.plist plus the games category.
    rm -rf "$uu/wine-game.app" "$uu/wine-game" "$uu/wine-low-game.app" "$uu/wine-low-game"
    if [ "${VMM_PKG_GAME_LOADER:-}" = 1 ] && [ -f "$uu/wine-low.app/Contents/MacOS/wine" ]; then
      # the stage-2 loader in a games-category bundle: a low_image program starts on it directly (the
      # stage-1 game loader never re-execs into stage 2, patch 0024)
      mkdir -p "$uu/wine-low-game.app/Contents/MacOS"
      cp "$uu/wine-low.app/Contents/MacOS/wine" "$uu/wine-low-game.app/Contents/MacOS/wine"
      cp "$PROFILE" "$uu/wine-low-game.app/Contents/embedded.provisionprofile"
      cp "$uu/wine.app/Contents/Info.plist" "$uu/wine-low-game.app/Contents/Info.plist"
      plutil -insert LSApplicationCategoryType -string public.app-category.games "$uu/wine-low-game.app/Contents/Info.plist"
      plutil -insert LSSupportsGameMode -bool YES "$uu/wine-low-game.app/Contents/Info.plist"
      ln -s wine-low-game.app/Contents/MacOS/wine "$uu/wine-low-game"
      prov_overrides+=(--override "package.sh=lib/wine/aarch64-unix/wine-low-game.app/Contents/MacOS/wine")
      echo "Game Mode stage-2 loader bundle wine-low-game.app"
    fi
    if [ "${VMM_PKG_GAME_LOADER:-}" = 1 ]; then
      mkdir -p "$uu/wine-game.app/Contents/MacOS"
      cp "$uu/wine.app/Contents/MacOS/wine" "$uu/wine-game.app/Contents/MacOS/wine"
      cp "$PROFILE" "$uu/wine-game.app/Contents/embedded.provisionprofile"
      cp "$uu/wine.app/Contents/Info.plist" "$uu/wine-game.app/Contents/Info.plist"
      plutil -insert LSApplicationCategoryType -string public.app-category.games "$uu/wine-game.app/Contents/Info.plist"
      plutil -insert LSSupportsGameMode -bool YES "$uu/wine-game.app/Contents/Info.plist"
      ln -s wine-game.app/Contents/MacOS/wine "$uu/wine-game"
      prov_overrides+=(--override "package.sh=lib/wine/aarch64-unix/wine-game.app/Contents/MacOS/wine")
      echo "Game Mode loader bundle wine-game.app"
    fi
  fi
  rm -f "$uu/wine" "$ww/bin/wine"
  ln -s wine.app/Contents/MacOS/wine "$uu/wine"
  ln -s ../lib/wine/aarch64-unix/wine "$ww/bin/wine"
  # Modules no target reaches (engine/package-trim.txt, scripts/pe-census.py).
  local trim=${VMM_PKG_TRIM-$ROOT/engine/package-trim.txt}
  if [ -n "$trim" ]; then
    python3 -I - "$ww/lib/wine" "$trim" <<'PY'
import fnmatch, os, sys
lib, manifest = sys.argv[1:3]
pats = [l.strip() for l in open(manifest) if l.strip() and not l.startswith("#")]
n = size = 0
for arch in ("aarch64-windows", "i386-windows"):
    d = os.path.join(lib, arch)
    for f in sorted(os.listdir(d)):
        if any(fnmatch.fnmatchcase(f.lower(), p) for p in pats):
            p = os.path.join(d, f)
            size += os.path.getsize(p)
            os.unlink(p)
            n += 1
print(f"trim ({os.path.basename(manifest)}): {n} modules left out, {size / 1e6:.0f} MB before stripping")
PY
  fi
  # Mach-Os: arm64 only (no Rosetta code in this bundle; an x86_64-only file fails here).
  local kind rel archs
  while IFS=$'\t' read -r kind rel; do
    archs=$(lipo -archs "$ww/$rel")
    [ "$archs" = arm64 ] && continue
    case " $archs " in *" arm64 "*) ;; *) die "no arm64 slice in $rel ($archs)" ;; esac
    lipo -thin arm64 -output "$ww/$rel.thin" "$ww/$rel"
    rm -f "$ww/$rel"; mv "$ww/$rel.thin" "$ww/$rel"
    echo "thinned to arm64: $rel ($archs)"
  done < <(macho_list "$ww")
  # PE modules: DWARF stripped (strip-engine.sh's reasoning), each as a new file.
  if [ "${VMM_PKG_STRIP:-1}" != 0 ]; then
    python3 -I - "$ww/lib/wine" "$LLVM_MINGW/llvm-strip" <<'PY'
import os, subprocess, sys
lib, strip = sys.argv[1:3]
n = bad = 0
before = after = 0
for sub in ("aarch64-windows", "i386-windows"):
    for d, _, files in os.walk(os.path.join(lib, sub)):
        for f in files:
            p = os.path.join(d, f)
            if os.path.islink(p):
                continue
            with open(p, "rb") as fh:
                if fh.read(2) != b"MZ":
                    continue
            size = os.path.getsize(p)
            before += size
            tmp = p + ".strip"
            if subprocess.run([strip, "--strip-debug", "-o", tmp, p], capture_output=True).returncode == 0:
                os.chmod(tmp, os.stat(p).st_mode & 0o777)
                os.unlink(p)
                os.rename(tmp, p)
                n += 1
            else:
                if os.path.exists(tmp):
                    os.unlink(tmp)
                bad += 1
            after += os.path.getsize(p)
print(f"PE modules: stripped {n}, kept {bad} unchanged; {before / 1e6:.0f} -> {after / 1e6:.0f} MB")
PY
  fi
  [ ! -L "$ea/Contents/Resources/vmmate-engine.json" ] && [ -f "$ea/Contents/Resources/vmmate-engine.json" ] \
    || die "unsafe or missing staged engine manifest: $ea/Contents/Resources/vmmate-engine.json"
  # A carrier stands for one exact PE file: written again from the modules as shipped (trimmed, stripped), unsigned
  local VMM_WRITTEN_CARRIERS
  if [ "$PKG_MODE" = release ]; then
    vmm_write_carriers "$ww/lib/wine" "$CARRIER_TOOL" "$MACOS_FLOOR" "$STAGE/carriers.log" unsigned \
      "$ea/Contents/Resources/vmmate-engine.json" release-inventory || die "carriers failed ($STAGE/carriers.log)"
  else
    vmm_write_carriers "$ww/lib/wine" "$CARRIER_TOOL" "$MACOS_FLOOR" "$STAGE/carriers.log" unsigned \
      "$ea/Contents/Resources/vmmate-engine.json" || die "carriers failed ($STAGE/carriers.log)"
  fi
  # The manifest names the packaged engine (run records, compat result files).
  python3 -I - "$ea/Contents/Resources/vmmate-engine.json" "$name" "$VERSION" <<'PY'
import json, sys
p, name, ver = sys.argv[1:4]
m = json.load(open(p))
m["packaged_from"] = m.get("name")
m["name"] = name
m["package"] = f"vmmate {ver} (scripts/package.sh)"
json.dump(m, open(p, "w"))
PY
  # Set share/wine/wine.inf's mtime for every package after overlay, trim, strip and carriers:
  # a clone from another volume or a freshly installed engine carries a build time, and the
  # trimmed module list is in the key so a module taken off the trim list reaches existing bases.
  python3 -I "$ROOT/engine/arm64/inf-time.py" set "$ww" || die "wine.inf time failed"
  "$ROOT/scripts/engine-notices.sh" "$ea"
  mv "$ea" "$E"; rm -rf "$STAGE/engine"
  # The module sets, linked against the engine as shipped (stripped: <module>_wine.dll is its copy).
  # The crates are the build step's (cargo has nothing left to do); the manifest names the bundled engine.
  local m md
  for m in $RUST_MODULES; do
    md="$C/Resources/windows/modules/$m"
    (cd "$ROOT" && python3 -I scripts/build-module.py "$m" --crate "$(module_crate "$m")" --faces "$(module_faces "$m")" \
      --engine "$E" --out "$md") | tail -1
    python3 -I - "$md/manifest.json" <<'PY'
import json, sys
p = sys.argv[1]
m = json.load(open(p))
m["engine"] = "Contents/SharedSupport/engine"  # not the staging path
json.dump(m, open(p, "w"), indent=1)
PY
  done
  check_modules "$APP" || die "module sets do not match the bundled engine"

  # Licence texts and NOTICES (the About box shows the first lines of Resources/NOTICES).
  [ -f "$WINE_SRC/COPYING.LIB" ] || die "no Wine source at $WINE_SRC (COPYING.LIB)"
  cp "$WINE_SRC/COPYING.LIB" "$C/Resources/licenses/Wine-LGPL-2.1.txt"
  cp "$WINE_SRC/LICENSE" "$C/Resources/licenses/Wine-LICENSE.txt"
  cp "$WINE_SRC/AUTHORS" "$C/Resources/licenses/Wine-AUTHORS.txt"
  # Vendored licence texts of the engine's third-party libraries (licenses/<name>-<version>: MoltenVK,
  # FreeType, libpng, GnuTLS and its closure), each with its SOURCES.tsv; the Rust crates' go into NOTICES.
  local lic
  for lic in "$ROOT"/licenses/*/; do
    [ "$(basename "$lic")" = rust ] && continue
    cp -R "$lic" "$C/Resources/licenses/$(basename "$lic")"
  done
  # How a user replaces an LGPL library (decision D4): a copy of the engine, re-signed ad
  # hoc by sign-engine.sh's arm64 mode, used through VMMATE_WINE_APP; what the copy loses.
  mkdir -p "$C/Resources/licenses/replace-a-library"
  cp "$ROOT/engine/user-copy/README.txt" "$ROOT/scripts/sign-engine.sh" "$ROOT/scripts/engine-macho.py" \
    "$C/Resources/licenses/replace-a-library/"
  # Third-party Rust crates for every workspace crate shipped in the app or engine: the list is
  # scripts/shipped-crates.tsv, and scripts/check-licences.py holds it to the build scripts.
  python3 -I "$ROOT/scripts/rust-notices.py" --check-compiler "$STAGE/NOTICES-rust"
  # Our own licence map beside its texts (licenses/vmmate, copied above); a release takes the checked copies.
  cp "$ROOT/LICENSE" "$ROOT/LICENSING.md" "$ROOT/NOTICE" "$C/Resources/licenses/vmmate/"
  if [ "$PKG_MODE" = release ]; then
    pkg_policy stage-legal --app "$APP" \
      || die "failed to stage approved release legal files under Resources/licenses/vmmate"
  fi
  {
    echo "VMMate $VERSION: licences"
    echo "VMMate is open-source software: its own code is under the GNU GPL, version 3 or later; its Windows"
    echo "engine is Wine with VMMate's patches, under the GNU LGPL, version 2.1 or later; the"
    echo "compatibility data is CC0-1.0 (anti-cheat statuses: AreWeAntiCheatYet, MIT). Copyright 2026"
    echo "Oleg Kozynenko and the VMMate contributors. The source code licenses give no warranty."
    echo "Rights you have from buying VMMate, or by law, stay as they are. The complete source of the"
    echo "whole app for this version is offered beside the download. Licence map:"
    echo "Resources/licenses/vmmate/LICENSING.md. Texts: Resources/licenses."
    if [ "$PKG_MODE" = release ] && [ "$RESOLVED_OFFER" != unresolved ]; then
      python3 -I -c 'import sys; t = open(sys.argv[1], "rb").read(); sys.stdout.buffer.write(t + (b"\n" if t.endswith(b"\n") else b"\n\n"))' "$RESOLVED_OFFER"
    fi
    if [ -d "$C/Resources/windows/modules/gdi32" ]; then
      echo "Resources/windows/modules/gdi32 (vmmate_gdi32_*.dll and gdi32.dll), VMMate's Uniscribe, is"
      echo "LGPL-2.1-or-later (the vmmate-gdi32, vmmate-text and vmmate-modrt crates); its source belongs"
      echo "to the corresponding engine source package. gdi32_wine.dll there is the engine's own Wine gdi32."
    fi
    if [ -d "$C/Resources/windows/modules/ucrtbase" ]; then
      echo "Resources/windows/modules/ucrtbase and msvcrt (vmmate_ucrtbase_*.dll, vmmate_msvcrt_*.dll and their"
      echo "ucrtbase.dll/msvcrt.dll fronts), VMMate's C runtime, are LGPL-2.1-or-later (the vmmate-ucrtbase,"
      echo "vmmate-msvcrt, vmmate-crt and vmmate-modrt crates; printf follows Wine's msvcrt); their source"
      echo "belongs to the corresponding engine source package. ucrtbase_wine.dll/msvcrt_wine.dll are the engine's own."
    fi
    if [ -d "$C/Resources/windows/modules/dsound" ]; then
      echo "Resources/windows/modules/dsound (vmmate_dsound_*.dll and dsound.dll), VMMate's DirectSound, is"
      echo "LGPL-2.1-or-later (the vmmate-dsound, vmmate-dsmix and vmmate-modrt crates); its source belongs"
      echo "to the corresponding engine source package. dsound_wine.dll there is the engine's own Wine dsound."
    fi
    if [ -d "$C/Resources/windows/modules/xinput1_4" ]; then
      echo "Resources/windows/modules/xinput* (vmmate_xinput*_*.dll and xinput*.dll), VMMate's XInput, is"
      echo "LGPL-2.1-or-later (the vmmate-xinput, vmmate-padtable and vmmate-modrt crates); its source"
      echo "belongs to the corresponding engine source package. xinput*_wine.dll there are the engine's own Wine modules."
    fi
    if [ -d "$C/Resources/windows/modules/windowscodecs" ]; then
      echo "Resources/windows/modules/windowscodecs (vmmate_windowscodecs_*.dll and windowscodecs.dll), VMMate's"
      echo "Windows Imaging Component, is LGPL-2.1-or-later (the vmmate-wic and vmmate-modrt crates; the third-party"
      echo "Rust crates it uses are in NOTICES-rust); its source belongs to the corresponding engine source package."
      echo "windowscodecs_wine.dll there is the engine's own Wine windowscodecs."
    fi
    if [ -d "$C/Resources/windows/modules/bcrypt" ]; then
      echo "Resources/windows/modules/bcrypt (vmmate_bcrypt_*.dll and bcrypt.dll), VMMate's CNG, is"
      echo "LGPL-2.1-or-later (the vmmate-bcrypt, vmmate-crypto and vmmate-modrt crates); its source"
      echo "belongs to the corresponding engine source package. bcrypt_wine.dll there is the engine's own Wine bcrypt."
    fi
    if [ -f "$E/Contents/Resources/wine/lib/wine/aarch64-unix/winecoreaudio_wine.so" ]; then
      echo "The engine's winecoreaudio.so is VMMate's audio driver (the vmmate-audio crate, LGPL-2.1-or-later;"
      echo "Wine's own driver beside it as winecoreaudio_wine.so); its source belongs to the corresponding engine source package."
    fi
    if [ -f "$U/libvmmate_gdi.dylib" ]; then
      echo "SharedSupport/engine/.../aarch64-unix/libvmmate_gdi.dylib, VMMate's GDI engine loaded by Wine's"
      echo "win32u.so, is LGPL-2.1-or-later (the vmmate-gdi crate); its source belongs to the corresponding"
      echo "engine source package."
    fi
    if [ -f "$C/MacOS/vmmate-fontmetrics" ]; then
      echo "Contents/MacOS/vmmate-fontmetrics, the font metrics helper VMMate starts while it builds its font"
      echo "index, is GPL-3.0-or-later (the vmmate-fontmetrics crate, which ports parts of Wine's win32u and"
      echo "FreeType's arithmetic); its source is in the whole-app source archive. It is a separate program: to use"
      echo "your own build, set VMMATE_FONT_METRICS_HELPER to its absolute path (replace-a-library/README.txt)."
    fi
    if [ -d "$U/vmmate-ffmpeg" ]; then
      echo "This software uses code of FFmpeg (https://ffmpeg.org) licensed under the LGPLv2.1"
      echo "(a decoder subset for Windows Media files, loaded at run time from"
      echo "SharedSupport/engine/.../vmmate-ffmpeg); its source belongs to the corresponding engine source package."
    fi
    if [ -d "$C/Resources/icu" ]; then
      echo "Resources/icu holds ICU 78.3 (icudt78.dll, icuin78.dll, icuuc78.dll), the Unicode"
      echo "project's official Windows build, unmodified, under Unicode-3.0 with the third-party"
      echo "notices in Resources/licenses/icu4c-78.3/LICENSE. Its source is in the whole-app"
      echo "source archive (upstream:"
      echo "https://github.com/unicode-org/icu/releases/tag/release-78.3, icu4c-78.3-sources.tgz)."
      echo "icu.dll, icuin.dll and icuuc.dll beside it are VMMate's own forwarders"
      echo "(GPL-3.0-or-later), built by scripts/build-icu-shim.py, and only forward Windows'"
      echo "names to it."
    fi
    if [ -d "$C/Resources/mono" ]; then
      echo "Resources/mono holds the installer of Wine Mono 10.4.1, unmodified. It runs programs that"
      echo "need .NET Framework. Its parts are under the LGPL, GPL with a linking exception, MIT, Ms-PL,"
      echo "zlib and other licenses: see Resources/licenses/wine-mono-10.4.1. They are separate works,"
      echo "not under VMMate's GPL. Their source is in the whole-app source archive (upstream:"
      echo "https://dl.winehq.org/wine/wine-mono/10.4.1/, wine-mono-10.4.1-src.tar.xz). The C# compiler"
      echo "in Wine Mono (Roslyn, MIT) is there as ready-made files; its source is at"
      echo "https://github.com/dotnet/roslyn."
    fi
    echo "Resources/windows/ D3D and upscaler forwarder DLLs (d3d11, dxgi, d3d9, d3d8, ddraw, d3d12; 64-bit"
    echo "also amd_fidelityfx_dx12, _nvngx, nvapi64) are VMMate-built forwarders (mingw/llvm-mingw tooling)"
    echo "routing to vmmate_d3d*.dll with Wine per-export fallback where used, not AMD or NVIDIA binaries."
    echo "Third-party libraries in the engine and Rust crates in VMMate's programs follow."
    echo
    cat "$E/Contents/Resources/NOTICES"
    echo
    cat "$STAGE/NOTICES-rust"
  } > "$C/Resources/NOTICES"
  rm -f "$STAGE/NOTICES-rust"

  cat > "$C/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleDevelopmentRegion</key><string>en</string>
<key>CFBundleExecutable</key><string>vmmate-statusbar</string>
<key>CFBundleIconFile</key><string>vmmate</string>
$([ -s "$ROOT/assets/brand/Assets.car" ] && echo '<key>CFBundleIconName</key><string>vmmate</string>')
<key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
<key>CFBundleName</key><string>VMMate</string>
<key>CFBundleDisplayName</key><string>VMMate</string>
<key>CFBundleDocumentTypes</key><array>
<dict>
<key>CFBundleTypeName</key><string>Windows program</string>
<key>CFBundleTypeRole</key><string>Viewer</string>
<key>CFBundleTypeIconFile</key><string>windows-file</string>
<key>LSHandlerRank</key><string>Alternate</string>
<key>LSItemContentTypes</key><array><string>com.microsoft.windows-executable</string></array>
</dict>
<dict>
<key>CFBundleTypeName</key><string>Windows installer package</string>
<key>CFBundleTypeRole</key><string>Viewer</string>
<key>CFBundleTypeIconFile</key><string>windows-file</string>
<key>LSHandlerRank</key><string>Alternate</string>
<key>LSItemContentTypes</key><array><string>com.microsoft.msi-installer</string></array>
</dict>
</array>
<key>UTImportedTypeDeclarations</key><array>
<dict>
<key>UTTypeIdentifier</key><string>com.microsoft.msi-installer</string>
<key>UTTypeDescription</key><string>Windows installer package</string>
<key>UTTypeConformsTo</key><array><string>public.data</string></array>
<key>UTTypeTagSpecification</key><dict>
<key>public.filename-extension</key><array><string>msi</string></array>
<key>public.mime-type</key><array><string>application/x-msi</string></array>
</dict>
</dict>
</array>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$VERSION</string>
<key>CFBundleVersion</key><string>$build_num</string>
<key>LSMinimumSystemVersion</key><string>$MACOS_FLOOR</string>
<key>LSArchitecturePriority</key><array><string>arm64</string></array>
<key>LSRequiresNativeExecution</key><true/>
<key>LSUIElement</key><true/>
<key>NSHighResolutionCapable</key><true/>
<key>NSDesktopFolderUsageDescription</key><string>VMMate reads the Windows program you choose here. It also looks at the files next to it, so it can ask whether to copy them too.</string>
<key>NSDocumentsFolderUsageDescription</key><string>VMMate reads the Windows program you choose here. It also looks at the files next to it, so it can ask whether to copy them too.</string>
<key>NSDownloadsFolderUsageDescription</key><string>VMMate reads the Windows program you choose here. It also looks at the files next to it, so it can ask whether to copy them too.</string>
<key>NSRemovableVolumesUsageDescription</key><string>VMMate reads the Windows program you choose here. It also looks at the files next to it, so it can ask whether to copy them too.</string>
<key>NSHumanReadableCopyright</key><string>© 2026 Oleg Kozynenko and the VMMate contributors. GPL-3.0-or-later. Licenses: About VMMate.</string>
</dict></plist>
EOF
  plutil -lint "$C/Info.plist" "$L/Contents/Info.plist" >/dev/null
  # every account of the Mac can read and start an app in /Applications, whatever this shell's umask was
  chmod -R a+rX "$APP" || die "could not open $APP for every account"
  python3 -I "$ROOT/engine/arm64/check-loads.py" "$E" || die "staged engine load-path audit failed"
  if [ "$PKG_MODE" = release ]; then
    python3 -I "$ROOT/scripts/pkg-integrity.py" notices-check "$APP" --root "$ROOT" --mode release \
      || die "incomplete release notices"
  fi
  local bstamp_args=() trim_sw prov_sha stage_inputs="$STAGE/target-inputs.txt" sf_val=""
  trim_sw=$(trim_switch_value "${VMM_PKG_TRIM-$ROOT/engine/package-trim.txt}")
  if [ -e "$OUT/build-stamp.json" ] || [ -L "$OUT/build-stamp.json" ]; then bstamp_args=(--build-stamp "$OUT/build-stamp.json"); fi
  if [ -n "${VMM_PKG_SEQUENCE_FLOOR:-}" ]; then
    sf_val=$(validate_u64_decimal "$VMM_PKG_SEQUENCE_FLOOR") \
      || die "VMM_PKG_SEQUENCE_FLOOR ($VMM_PKG_SEQUENCE_FLOOR) must be a valid decimal u64"
    bstamp_args+=(--sequence-floor "$sf_val")
  fi
  if [ "$PKG_MODE" = release ]; then
    stage_target_inputs > "$stage_inputs" || die "could not write $stage_inputs"
    [ "${VMM_WRITTEN_CARRIERS+set}" = set ] || die "release carrier inventory was not captured"
    bstamp_args+=(--target-inputs "$stage_inputs" --written-carriers "$VMM_WRITTEN_CARRIERS")
  fi
  python3 -I "$ROOT/scripts/pkg-integrity.py" provenance "$APP" \
    --root "$ROOT" --freeze "$stage_freeze" \
    --engine-stamp "$stage_engine_stamp" \
    --mode "$PKG_MODE" --offer "$RESOLVED_OFFER" \
    ${bstamp_args[@]+"${bstamp_args[@]}"} \
    ${prov_overrides[@]+"${prov_overrides[@]}"} \
    --switch "VMM_PKG_STRIP=${VMM_PKG_STRIP:-1}" \
    --switch "VMM_PKG_TRIM=$trim_sw" \
    --switch "VMM_PKG_GAME_LOADER=${VMM_PKG_GAME_LOADER:-0}" \
    --switch "VMM_PKG_TIMESTAMP=${VMM_PKG_TIMESTAMP:-}" \
    --out "$C/Resources/vmmate-provenance.json" \
    || die "could not write vmmate-provenance.json"
  rm -f "$stage_engine_stamp" "$stage_inputs"
  if [ "$PKG_MODE" = release ]; then
    pkg_policy verify-app --app "$APP" || die "release policy app check failed at stage"
    prov_sha=$(shasum -a 256 "$C/Resources/vmmate-provenance.json" | awk '{print $1}')
    python3 -I "$ROOT/scripts/pkg-integrity.py" manifest "$APP" --out "$PRESIGN_MANIFEST" \
      --header "mode=release" --header "commit=$stage_head" \
      --header "freeze=$stage_freeze" --header "provenance_sha256=$prov_sha" \
      || die "could not write pre-sign manifest $PRESIGN_MANIFEST"
  else
    rm -f "$PRESIGN_MANIFEST"
  fi
  say "staged: $(du -sh "$APP" | cut -f1)"
}

# codesign with the Developer ID: hardened runtime (plus library validation for the controller,
# which vmmate-volumes requires of its parent), secure timestamp (needs the network).
cs() { local o=$1; shift; codesign --force --sign "$ID" --options "$o" "$TS" --prefix "$BUNDLE_ID." "$@"; }

release_provenance_check() {  # <step name>
  local step=$1 cur_head cur_freeze sf_args=() sf_val=""
  cur_head=$(git_head) || die "git rev-parse HEAD failed before $step"
  git_is_clean || die "working tree has modifications or untracked files before $step"
  if [ -n "${VMM_PKG_FREEZE:-}" ]; then
    cur_freeze=$(resolve_freeze "$VMM_PKG_FREEZE") || die "invalid or ambiguous VMM_PKG_FREEZE ($VMM_PKG_FREEZE)"
  else
    cur_freeze=$cur_head
  fi
  [ "$cur_head" = "$cur_freeze" ] || die "HEAD ($cur_head) != VMM_PKG_FREEZE ($cur_freeze) before $step"
  if [ -n "${VMM_PKG_SEQUENCE_FLOOR:-}" ]; then
    sf_val=$(validate_u64_decimal "$VMM_PKG_SEQUENCE_FLOOR") \
      || die "VMM_PKG_SEQUENCE_FLOOR ($VMM_PKG_SEQUENCE_FLOOR) must be a valid decimal u64"
    sf_args=(--sequence-floor "$sf_val")
  fi
  python3 -I "$ROOT/scripts/pkg-integrity.py" provenance-check "$APP" \
    --root "$ROOT" --freeze "$cur_freeze" ${sf_args[@]+"${sf_args[@]}"} \
    || die "staged app failed release provenance check before $step"
  pkg_policy verify-app --app "$APP" || die "release policy app check failed before $step"
}

step_sign() {
  say "sign with $ID"
  [ -d "$APP" ] || die "stage first"
  if [ "$PKG_MODE" = release ]; then
    local sign_head sign_freeze sf_args=() sf_val=""
    sign_head=$(git_head) || die "git rev-parse HEAD failed before sign"
    git_is_clean || die "working tree has modifications or untracked files before sign"
    if [ -n "${VMM_PKG_FREEZE:-}" ]; then
      sign_freeze=$(resolve_freeze "$VMM_PKG_FREEZE") || die "invalid or ambiguous VMM_PKG_FREEZE ($VMM_PKG_FREEZE)"
    else
      sign_freeze=$sign_head
    fi
    [ "$sign_head" = "$sign_freeze" ] || die "HEAD ($sign_head) != VMM_PKG_FREEZE ($sign_freeze) before sign"
    if [ -n "${VMM_PKG_SEQUENCE_FLOOR:-}" ]; then
      sf_val=$(validate_u64_decimal "$VMM_PKG_SEQUENCE_FLOOR") \
        || die "VMM_PKG_SEQUENCE_FLOOR ($VMM_PKG_SEQUENCE_FLOOR) must be a valid decimal u64"
      sf_args=(--sequence-floor "$sf_val")
    fi
    [ -f "$PRESIGN_MANIFEST" ] && [ ! -L "$PRESIGN_MANIFEST" ] \
      || die "missing release pre-sign manifest $PRESIGN_MANIFEST (rerun release stage first)"
    python3 -I "$ROOT/scripts/pkg-integrity.py" sign-check "$APP" \
      --root "$ROOT" --freeze "$sign_freeze" --manifest "$PRESIGN_MANIFEST" \
      ${sf_args[@]+"${sf_args[@]}"} \
      || die "staged app failed release pre-sign check"
    pkg_policy verify-app --app "$APP" || die "release policy app check failed before sign"
  fi
  local kind rel n=0 ent="$STAGE/loader.entitlements" appid
  # 1. libraries (dylibs, Wine's unix .so modules), 2. executables other than the loader and
  # the app's main executable; only the controller has entitlements.
  for want in lib exe; do
    while IFS=$'\t' read -r kind rel; do
      [ "$kind" = "$want" ] || continue
      case "$rel" in Contents/MacOS/vmmate-statusbar|*/wine.app/Contents/MacOS/wine|*/wine-low.app/Contents/MacOS/wine|*/wine-game.app/Contents/MacOS/wine|*/wine-low-game.app/Contents/MacOS/wine) continue ;; esac
      local extra=() opts=runtime
      [ "$rel" = Contents/MacOS/vmmate ] && { extra=(--entitlements "$CTL_ENT"); opts=runtime,library; }
      cs "$opts" ${extra[@]+"${extra[@]}"} "$APP/$rel" 2>/dev/null || { cs "$opts" ${extra[@]+"${extra[@]}"} "$APP/$rel"; die "codesign failed: $rel"; }
      n=$((n + 1))
    done < <(macho_list "$APP")
  done
  # 3. the loader bundle: the profile's App ID and team plus engine/arm64/loader-entitlements.plist. A dev package
  # keeps the engine's dev-signed bundles (see DEV).
  if [ "$DEV" = 0 ]; then
    appid=$(security cms -D -i "$L/Contents/embedded.provisionprofile" | plutil -extract Entitlements.com\\.apple\\.application-identifier raw -o - -)
    cp "$LOADER_ENT" "$ent"
    plutil -insert com\\.apple\\.application-identifier -string "$appid" "$ent"
    plutil -insert com\\.apple\\.developer\\.team-identifier -string "$TEAM" "$ent"
    codesign --force --sign "$ID" --options runtime "$TS" --entitlements "$ent" "$L"
    # the stage-2 loader bundle (K7e), when the engine has one: the same entitlements
    if [ -d "$U/wine-low.app" ]; then codesign --force --sign "$ID" --options runtime "$TS" --entitlements "$ent" "$U/wine-low.app"; fi
    # Game Mode's loader bundle (GM1), only when the stage made it (VMM_PKG_GAME_LOADER=1)
    if [ -d "$U/wine-game.app" ]; then codesign --force --sign "$ID" --options runtime "$TS" --entitlements "$ent" "$U/wine-game.app"; fi
    if [ -d "$U/wine-low-game.app" ]; then codesign --force --sign "$ID" --options runtime "$TS" --entitlements "$ent" "$U/wine-low-game.app"; fi
  fi
  # 4. the app (seals Resources and SharedSupport, signs the main executable).
  codesign --force --sign "$ID" --options runtime "$TS" "$APP"
  rm -f "$ent"
  if [ "$DEV" = 1 ]; then say "signed $n Mach-O files + vmmate.app (the loader bundles keep the engine's dev signature)"
  else say "signed $n Mach-O files + the loader bundle + vmmate.app"; fi
}

# The signed app must hold neither the old product name nor (release) the build Mac's home path. Only after
# signing: the staged engine's loaders carry their development identity until then.
check_app_names() {
  local build_user
  build_user=$(id -un) || die "could not determine build user (id -un)"
  [ -n "$build_user" ] || die "could not determine build user (id -un)"
  if [ "$PKG_MODE" = release ]; then
    python3 -I "$ROOT/scripts/check-brand.py" --dir "$APP" --forbid-text "/Users/$build_user" \
      || die "the app holds the old product name or build home path (/Users/$build_user) (above)"
  else
    python3 -I "$ROOT/scripts/check-brand.py" --dir "$APP" || die "the app holds the old product name (above)"
    python3 -I "$ROOT/scripts/check-brand.py" --dir "$APP" --forbid-text "/Users/$build_user" \
      || echo "package.sh: warning: the app holds the build home path (/Users/$build_user) (above)" >&2
  fi
}

step_verify() {
  say "verify"
  if [ "$PKG_MODE" = release ]; then
    release_provenance_check verify
  fi
  codesign --verify --deep --strict --verbose=2 "$APP" 2>&1 | tail -3
  local kind rel f info bad=0 n=0 ents want_loader got minos loader
  python3 -I "$ROOT/engine/arm64/inf-time.py" check "$E/Contents/Resources/wine" || bad=1
  want_loader=$( (plutil -convert json -o - "$LOADER_ENT" | python3 -I -c 'import json,sys; print(" ".join(sorted(json.load(sys.stdin))))') )
  want_loader="com.apple.application-identifier com.apple.developer.team-identifier $want_loader"
  want_loader=$(tr ' ' '\n' <<<"$want_loader" | sort | xargs)
  local want_ctl
  want_ctl=$(plutil -convert json -o - "$CTL_ENT" | python3 -I -c 'import json,sys; print(" ".join(sorted(json.load(sys.stdin))))')
  while IFS=$'\t' read -r kind rel; do
    f="$APP/$rel"; n=$((n + 1))
    codesign --verify --strict "$f" 2>/dev/null || { echo "BAD signature: $rel"; bad=1; continue; }
    info=$(codesign -dvv "$f" 2>&1)
    loader=0
    case "$rel" in */wine.app/Contents/MacOS/wine|*/wine-low.app/Contents/MacOS/wine|*/wine-game.app/Contents/MacOS/wine|*/wine-low-game.app/Contents/MacOS/wine) loader=1 ;; esac
    if [ "$DEV" = 0 ]; then
      grep -q "^Authority=Developer ID Application: .*($TEAM)$" <<<"$info" || { echo "BAD authority: $rel"; bad=1; }
      [ "$NOTS" = 1 ] || grep -q "^Timestamp=" <<<"$info" || { echo "BAD no secure timestamp: $rel"; bad=1; }
    elif [ "$loader" = 0 ]; then
      # a dev package: our files carry VMM_PKG_ID's signature (the loaders keep the engine's, checked below)
      if [ "$ID" = - ]; then grep -qx "Signature=adhoc" <<<"$info"; else grep -qxF "Authority=$ID" <<<"$info"; fi \
        || { echo "BAD authority (not $ID): $rel"; bad=1; }
    fi
    if [ "$rel" = Contents/MacOS/vmmate ]; then
      grep -Eq "flags=0x12000\((library|library-validation),runtime\)" <<<"$info" || { echo "BAD no hardened runtime and library validation: $rel"; bad=1; }
    elif [ "$DEV" = 0 ] || [ "$loader" = 0 ]; then
      grep -q "flags=0x10000(runtime)" <<<"$info" || { echo "BAD no hardened runtime: $rel"; bad=1; }
    fi
    [ "$(lipo -archs "$f")" = arm64 ] || { echo "BAD not arm64-only: $rel"; bad=1; }
    minos=$(otool -l "$f" 2>/dev/null | awk '/LC_BUILD_VERSION/{b=1} b&&/minos/&&!p{print $2; p=1}') \
      || { echo "BAD otool: $rel"; bad=1; }
    if [ -n "$minos" ] && [ "$(printf '%s\n%s\n' "$minos" "$MACOS_FLOOR" | sort -V | tail -1)" != "$MACOS_FLOOR" ]; then
      echo "BAD minos $minos > MACOS_FLOOR $MACOS_FLOOR: $rel"; bad=1
    fi
    got=$(codesign -d --entitlements - --xml "$f" 2>/dev/null \
          | python3 -I -c 'import plistlib,sys; d=sys.stdin.buffer.read(); print(" ".join(sorted(plistlib.loads(d))) if d.strip() else "")')
    case "$rel" in
      */wine.app/Contents/MacOS/wine|*/wine-low.app/Contents/MacOS/wine|*/wine-game.app/Contents/MacOS/wine|*/wine-low-game.app/Contents/MacOS/wine)
        if [ "$DEV" = 1 ]; then
          grep -qw com.apple.developer.cross-architecture-support <<<"$got" \
            || { echo "BAD loader without the cross-architecture entitlement: $rel"; bad=1; }
        else
          [ "$got" = "$want_loader" ] || { echo "BAD loader entitlements on $rel: '$got'"; bad=1; }
        fi ;;
      Contents/MacOS/vmmate) [ "$got" = "$want_ctl" ] || { echo "BAD controller entitlements: '$got'"; bad=1; } ;;
      *) [ -z "$got" ] || { echo "BAD entitlements on $rel: '$got'"; bad=1; } ;;
    esac
  done < <(macho_list "$APP")
  # The loader's profile: this App ID, the cross-architecture entitlement, Developer ID (all devices), not expired.
  security cms -D -i "$L/Contents/embedded.provisionprofile" > "$STAGE/profile.plist"
  # the stage-2 loader bundle carries the same release profile (never the engine's dev profile)
  if [ -d "$U/wine-low.app" ]; then
    cmp -s "$L/Contents/embedded.provisionprofile" "$U/wine-low.app/Contents/embedded.provisionprofile" \
      || { echo "BAD wine-low.app profile is not the loader's"; bad=1; }
  fi
  # Game Mode's loader bundle (GM1): present only with VMM_PKG_GAME_LOADER=1; then the release profile and the games category
  if [ -d "$U/wine-game.app" ] || [ -e "$U/wine-game" ]; then
    if [ "${VMM_PKG_GAME_LOADER:-}" != 1 ]; then
      echo "BAD wine-game.app in a package staged without VMM_PKG_GAME_LOADER=1"; bad=1
    else
      [ "$DEV" = 1 ] || cmp -s "$L/Contents/embedded.provisionprofile" "$U/wine-game.app/Contents/embedded.provisionprofile" \
        || { echo "BAD wine-game.app profile is not the loader's"; bad=1; }
      [ "$(plutil -extract LSApplicationCategoryType raw -o - "$U/wine-game.app/Contents/Info.plist" 2>/dev/null)" = public.app-category.games ] \
        || { echo "BAD wine-game.app without the games category"; bad=1; }
      [ "$(readlink "$U/wine-game")" = wine-game.app/Contents/MacOS/wine ] || { echo "BAD wine-game link"; bad=1; }
    fi
  fi
  if [ -d "$U/wine-low-game.app" ] || [ -e "$U/wine-low-game" ]; then
    if [ "${VMM_PKG_GAME_LOADER:-}" != 1 ]; then
      echo "BAD wine-low-game.app in a package staged without VMM_PKG_GAME_LOADER=1"; bad=1
    else
      [ "$DEV" = 1 ] || cmp -s "$L/Contents/embedded.provisionprofile" "$U/wine-low-game.app/Contents/embedded.provisionprofile" \
        || { echo "BAD wine-low-game.app profile is not the loader's"; bad=1; }
      [ "$(plutil -extract LSApplicationCategoryType raw -o - "$U/wine-low-game.app/Contents/Info.plist" 2>/dev/null)" = public.app-category.games ] \
        || { echo "BAD wine-low-game.app without the games category"; bad=1; }
      [ "$(readlink "$U/wine-low-game")" = wine-low-game.app/Contents/MacOS/wine ] || { echo "BAD wine-low-game link"; bad=1; }
    fi
  fi
  python3 -I - "$STAGE/profile.plist" "$(codesign -d --entitlements - --xml "$L" 2>/dev/null | plutil -extract com\\.apple\\.application-identifier raw -o - -)" "$DEV" <<'PY' || bad=1
import datetime, plistlib, sys
p = plistlib.load(open(sys.argv[1], "rb"))
ent = p["Entitlements"]
# a dev package's loader profile is a development one: it lists devices instead of provisioning all
ok = (ent.get("com.apple.application-identifier") == sys.argv[2]
      and ent.get("com.apple.developer.cross-architecture-support") is True
      and (p.get("ProvisionsAllDevices") is True or sys.argv[3] == "1")
      and p["ExpirationDate"] > datetime.datetime.now())
print(f"loader profile {p['Name']!r} ({p['UUID']}): App ID {sys.argv[2]}, expires {p['ExpirationDate']:%Y-%m-%d}: {'ok' if ok else 'BAD'}")
sys.exit(0 if ok else 1)
PY
  rm -f "$STAGE/profile.plist"
  # Licences: NOTICES and Wine's texts; with the FFmpeg subset (vmmate-ffmpeg/), its LGPL texts and the
  # NOTICES line, and none of FFmpeg's GPL-heavy libraries (libpostproc, libavfilter; the licence gate
  # of engine/media/ffmpeg/build.sh checks the objects at build time).
  local res="$C/Resources" ff
  # Branding (docs/designs/branding-v1.md): the app icon, and the vmmate binaries as real executable files (no alias symlinks).
  [ -s "$res/vmmate.icns" ] && [ "$(plutil -extract CFBundleIconFile raw -o - "$C/Info.plist" 2>/dev/null)" = vmmate ] \
    || { echo "BAD app icon: Resources/vmmate.icns or CFBundleIconFile missing"; bad=1; }
  [ -s "$res/windows-file.icns" ] \
    && [ "$(plutil -extract CFBundleDocumentTypes.0.LSItemContentTypes.0 raw -o - "$C/Info.plist" 2>/dev/null)" = com.microsoft.windows-executable ] \
    && [ "$(plutil -extract CFBundleDocumentTypes.1.LSItemContentTypes.0 raw -o - "$C/Info.plist" 2>/dev/null)" = com.microsoft.msi-installer ] \
    || { echo "BAD document types: Resources/windows-file.icns or CFBundleDocumentTypes missing"; bad=1; }
  # Assets.car is optional (flat icons have none) but must come with CFBundleIconName and vice versa.
  if [ -e "$res/Assets.car" ] || plutil -extract CFBundleIconName raw -o - "$C/Info.plist" >/dev/null 2>&1; then
    [ -s "$res/Assets.car" ] && [ "$(plutil -extract CFBundleIconName raw -o - "$C/Info.plist" 2>/dev/null)" = vmmate ] \
      || { echo "BAD app icon: Resources/Assets.car and CFBundleIconName must come together"; bad=1; }
  fi
  for f in vmmate vmmate-statusbar vmmate-present; do
    [ ! -L "$C/MacOS/$f" ] && [ -f "$C/MacOS/$f" ] && [ -x "$C/MacOS/$f" ] \
      || { echo "BAD Contents/MacOS/$f is not a real executable file"; bad=1; }
  done
  [ -s "$res/NOTICES" ] && [ -s "$res/licenses/Wine-LGPL-2.1.txt" ] || { echo "BAD NOTICES or the Wine licence is missing"; bad=1; }
  if [ -d "$U/vmmate-ffmpeg" ]; then
    ff=$(find "$res/licenses" -maxdepth 2 -path '*/ffmpeg-*/COPYING.LGPLv2.1' 2>/dev/null | head -1 || true)
    if [ -n "$ff" ] && [ -s "$(dirname "$ff")/LICENSE.md" ]; then
      echo "licences: NOTICES, Wine LGPL, FFmpeg subset ($(ls "$U/vmmate-ffmpeg" | tr '\n' ' ')) with $(basename "$(dirname "$ff")") texts"
    else
      echo "BAD FFmpeg subset without its LGPL texts"; bad=1
    fi
    grep -q "uses code of FFmpeg" "$res/NOTICES" 2>/dev/null || { echo "BAD NOTICES does not name the FFmpeg code"; bad=1; }
    # by file name and by link: nothing in vmmate-ffmpeg/ is or loads libpostproc or libavfilter
    [ -z "$(find "$U/vmmate-ffmpeg" \( -iname 'libpostproc*' -o -iname 'libavfilter*' \) -print -quit)" ] \
      || { echo "BAD GPL-heavy FFmpeg library in vmmate-ffmpeg/"; bad=1; }
    for f in "$U"/vmmate-ffmpeg/*; do
      local links; links=$(otool -L "$f" 2>/dev/null || true)
      ! grep -Eqi 'libpostproc|libavfilter' <<<"$links" || { echo "BAD $f links libpostproc/libavfilter"; bad=1; }
    done
    "$ROOT/engine/media/ffmpeg/decoder-gate.sh" "$U/vmmate-ffmpeg" \
      || { echo "BAD FFmpeg subset failed decoder-gate.sh ($U/vmmate-ffmpeg)"; bad=1; }
  else
    echo "licences: NOTICES, Wine LGPL (no FFmpeg subset in this engine)"
  fi
  python3 -I "$ROOT/scripts/pkg-integrity.py" notices-check "$APP" \
    --table "$ROOT/engine/notices.tsv" --texts "$ROOT/engine/notice-texts.tsv" \
    --root "$ROOT" --mode "$PKG_MODE" || bad=1
  if [ -f "$res/vmmate-provenance.json" ] && [ ! -L "$res/vmmate-provenance.json" ]; then
    python3 -I - "$res/vmmate-provenance.json" "$PKG_MODE" <<'PY' || bad=1
import json, sys
p = json.load(open(sys.argv[1]))
pkg_mode = sys.argv[2]
if pkg_mode == "release" and p.get("mode") != "release":
    print("BAD Resources/vmmate-provenance.json mode is {!r}, expected 'release'".format(p.get("mode")))
    sys.exit(1)
so = p.get("source_offer") if isinstance(p.get("source_offer"), dict) else {}
if pkg_mode == "release" and p.get("publishable") is True and p.get("mode") == "release" and so.get("state") == "provided":
    print("PUBLISHABLE: yes")
else:
    reasons = []
    if p.get("mode") != "release":
        reasons.append("mode={}".format(p.get("mode")))
    if so.get("state") != "provided":
        reasons.append("source offer {}".format(so.get("state", "missing")))
    print("PUBLISHABLE: no ({})".format(", ".join(reasons) or "not publishable"))
PY
  elif [ "$PKG_MODE" = release ]; then
    echo "BAD missing Resources/vmmate-provenance.json"; bad=1
  else
    echo "PUBLISHABLE: no (missing Resources/vmmate-provenance.json, dev mode)"
  fi
  # The carriers (OPT-LAUNCH): signed and checked as Mach-Os above, and both checks again here as hard failures; each one still matches its PE module byte for
  # byte, with its signature at the end of __TEXT (vmmate-carrier check), and none is left without its module
  local car pe ncar=0
  for car in "$W/lib/wine/aarch64-carriers"/*.vmmcar; do
    [ -e "$car" ] || continue
    pe="$W/lib/wine/aarch64-windows/$(basename "$car" .vmmcar)"
    ncar=$((ncar + 1))
    if [ ! -f "$pe" ] || [ -L "$pe" ]; then echo "BAD carrier without its PE module: ${car#"$APP/"}"; bad=1; continue; fi
    # a page hash that does not match would SIGKILL every process mapping it (checked lazily, per page)
    codesign --verify --strict "$car" || { echo "BAD carrier signature: ${car#"$APP/"}"; bad=1; continue; }
    "$CARRIER_TOOL" check "$car" "$pe" || { echo "BAD carrier does not match its PE module: ${car#"$APP/"}"; bad=1; }
  done
  echo "carriers: $ncar checked against their PE modules"
  check_modules "$APP" || bad=1
  python3 -I "$ROOT/engine/arm64/check-loads.py" "$E" || bad=1
  local closed
  closed=$(find "$APP" ! -type l \( ! -perm -o=r -o -type d ! -perm -o=x -o -perm -u=x ! -perm -o=x \)) || bad=1
  if [ -n "$closed" ]; then echo "FAIL other accounts can't read or start: $closed"; bad=1; fi
  [ "$bad" = 0 ] || die "verification FAILED"
  spctl -a -vv -t exec "$APP" 2>&1 | sed 's/^/spctl: /' || true
  check_app_names
  if [ "$DEV" = 1 ]; then
    say "verified dev package, $n Mach-O files: $ID (the loaders: the engine's dev signature), hardened runtime, arm64 only; not for release"
  else
    say "verified $n Mach-O files: Developer ID ($TEAM), hardened runtime, timestamp, arm64 only; entitlements only on the loader and the controller"
  fi
}

# Fail-closed notarytool submit + log + JSON/SHA256 verification (app upload zip or optional dmg).
# Removes stale JSON artifacts safely before invoking notarytool, preserves diagnostics, and sets
# NOTARY_VERIFIED_ID only when submit + log + SHA256 all pass strictly.
NOTARY_VERIFIED_ID=""
NOTARY_VERIFIED_RECEIPT=""
notary_submit_and_verify() {  # <label> <file> <submit_json> <log_json> [app_dir]
  local label=$1 file=$2 submit_json=$3 log_json=$4 app_dir=${5:-}
  local submit_rc=0 log_rc=0 sub_id="" out="" receipt=""
  local extra=()
  NOTARY_VERIFIED_ID=""
  NOTARY_VERIFIED_RECEIPT=""
  pkg_scratch remove-file --path "$submit_json" || die "unsafe notary submit path ($submit_json)"
  pkg_scratch remove-file --path "$log_json" || die "unsafe notary log path ($log_json)"
  if xcrun notarytool submit "$file" "${NOTARY_ARGS[@]}" --wait --timeout 3h --output-format json \
    > "$submit_json" </dev/null; then
    submit_rc=0
  else
    submit_rc=$?
  fi
  if [ -f "$submit_json" ] && [ ! -L "$submit_json" ]; then
    cat "$submit_json"; echo
    sub_id=$(pkg_policy notary-id --submit "$submit_json" 2>/dev/null) || sub_id=""
  fi
  if [ -n "$sub_id" ]; then
    if xcrun notarytool log "$sub_id" "${NOTARY_ARGS[@]}" "$log_json" </dev/null; then
      log_rc=0
    else
      log_rc=$?
    fi
  else
    log_rc=1
  fi
  [ -z "$app_dir" ] || extra=(--app "$app_dir")
  out=$(pkg_policy notary-verify --submit "$submit_json" --log "$log_json" --file "$file" \
    --submit-rc "$submit_rc" --log-rc "$log_rc" ${extra[@]+"${extra[@]}"}) || return 1
  printf '%s\n' "$out"
  if [ -n "$app_dir" ]; then
    receipt=$(printf '%s\n' "$out" | sed -n 's/^notary-receipt: //p' | tail -1)
    [[ "$receipt" =~ ^[0-9a-f]{64}$ ]] || return 1
    NOTARY_VERIFIED_RECEIPT=$receipt
  fi
  NOTARY_VERIFIED_ID=$sub_id
}

step_notarize() {
  notary_auth
  release_provenance_check notarize
  say "notarize ($NOTARY_WHAT)"
  check_app_names
  local z="$OUT/notarize-upload.zip" verify_rc=0 receipt=""
  pkg_scratch remove-file --path "$z" || die "unsafe upload zip path ($z)"
  pkg_scratch remove-file --path "$OUT/notary-id.txt" || die "unsafe notary id path ($OUT/notary-id.txt)"
  pkg_scratch remove-file --path "$OUT/notary-receipt.sha256" || die "unsafe notary receipt path ($OUT/notary-receipt.sha256)"
  ditto -c -k --sequesterRsrc --keepParent "$APP" "$z"
  echo "upload: $(du -h "$z" | cut -f1)"
  if notary_submit_and_verify app "$z" "$OUT/notary-submit.json" "$OUT/notary-log.json" "$APP"; then
    verify_rc=0
  else
    verify_rc=$?
  fi
  pkg_scratch remove-file --path "$z" || die "unsafe upload zip path ($z)"
  [ "$verify_rc" = 0 ] || die "app notarization failed closed (see $OUT/notary-submit.json and $OUT/notary-log.json)"
  receipt=$NOTARY_VERIFIED_RECEIPT
  xcrun stapler staple "$APP"
  xcrun stapler validate "$APP"
  spctl -a -vv -t exec "$APP" 2>&1 | tee "$OUT/spctl.txt"
  grep -q "source=Notarized Developer ID" "$OUT/spctl.txt" || die "Gatekeeper does not report a notarized Developer ID app"
  pkg_policy notary-receipt record --dir "$OUT" --app "$APP" --digest "$receipt" \
    || die "could not persist notary completion ($OUT/notary-id.txt, $OUT/notary-receipt.sha256)"
}

# The notary credentials work, without an upload: notarytool lists the team's past submissions.
step_notary_check() {
  notary_auth
  say "notary credentials ($NOTARY_WHAT)"
  local out rc=0 err="$OUT/notary-check.err"
  out=$(xcrun notarytool history "${NOTARY_ARGS[@]}" --output-format json 2>"$err") || rc=$?
  [ "$rc" = 0 ] || { tail -3 "$err" >&2; rm -f "$err"; die "notarytool cannot sign in with the $NOTARY_WHAT"; }
  rm -f "$err"
  python3 -I - "$out" <<'PY'
import json, sys
h = json.loads(sys.argv[1]).get("history") or []
last = f", latest {h[0].get('status')} {h[0].get('createdDate')}" if h else ""
print(f"notary credentials ok: {len(h)} past submissions{last}")
PY
}

# The dmg: vmmate.app, an Applications link, the volume icon (assets/brand/vmmate.icns as
# .VolumeIcon.icns with the custom-icon flag set on the volume root), a HiDPI background TIFF
# (.background/background.tiff from assets/brand/dmg-background{,@2x}.png via tiffutil), and a
# Finder window layout (.DS_Store written by scripts/dmg-layout.py without scripting Finder).
dmg_make() {  # <out.dmg>
  local dmg="$1" src="$STAGE/dmg-src" rw="$STAGE/dmg-rw.dmg" mnt="$STAGE/dmg-mnt"
  local icns="$ROOT/assets/brand/vmmate.icns"
  local bg1="$ROOT/assets/brand/dmg-background.png"
  local bg2="$ROOT/assets/brand/dmg-background@2x.png"
  local layout="$ROOT/scripts/dmg-layout.py"
  [ -s "$icns" ] || die "dmg_make: missing $icns (run scripts/build-icons.sh)"
  [ -s "$bg1" ] || die "dmg_make: missing $bg1 (run scripts/build-icons.sh dmg-background)"
  [ -s "$bg2" ] || die "dmg_make: missing $bg2 (run scripts/build-icons.sh dmg-background)"
  [ -f "$layout" ] || die "dmg_make: missing $layout"
  command -v tiffutil >/dev/null || die "dmg_make: tiffutil not found"
  command -v hdiutil >/dev/null || die "dmg_make: hdiutil not found"

  pkg_scratch dmg-prep || die "unsafe stage scratch for dmg_make"
  ditto "$APP" "$src/vmmate.app" || die "dmg_make: failed to copy $APP into $src"
  ln -s /Applications "$src/Applications" || die "dmg_make: failed to create Applications symlink"
  cp "$icns" "$src/.VolumeIcon.icns" || die "dmg_make: failed to copy volume icon"
  mkdir -p "$src/.background" || die "dmg_make: failed to create .background directory"
  tiffutil -cathidpicheck "$bg1" "$bg2" -out "$src/.background/background.tiff" >/dev/null \
    || die "dmg_make: tiffutil -cathidpicheck failed for dmg-background PNGs"
  [ -s "$src/.background/background.tiff" ] || die "dmg_make: tiffutil produced empty background.tiff"

  hdiutil create -quiet -volname VMMate -srcfolder "$src" -fs APFS -format UDRW "$rw" \
    || die "dmg_make: hdiutil create failed for $rw"
  (
    mounted=1
    detach_mnt() {
      [ "$mounted" = 1 ] || return 0
      mounted=0
      sync || true
      hdiutil detach -quiet "$mnt" 2>/dev/null \
        || hdiutil detach -quiet -force "$mnt" 2>/dev/null \
        || true
    }
    trap detach_mnt EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    hdiutil attach -quiet -nobrowse -noautoopen -mountpoint "$mnt" "$rw" \
      || die "dmg_make: hdiutil attach failed for $rw"

    step_err=""
    detach_rc=0
    if ! python3 -I "$layout" --volname VMMate "$mnt"; then
      step_err="dmg_make: dmg-layout.py failed to write .DS_Store for $mnt"
    elif command -v SetFile >/dev/null; then
      SetFile -a C "$mnt" || step_err="dmg_make: SetFile -a C failed on $mnt"
    elif xcrun --find SetFile >/dev/null 2>&1; then
      xcrun SetFile -a C "$mnt" || step_err="dmg_make: xcrun SetFile -a C failed on $mnt"
    else
      step_err="dmg_make: SetFile not found (cannot set custom volume icon on $mnt)"
    fi

    sync || true
    hdiutil detach -quiet "$mnt" || hdiutil detach -quiet -force "$mnt" || detach_rc=$?
    mounted=0
    trap - EXIT INT TERM
    [ "$detach_rc" = 0 ] || die "dmg_make: could not detach $mnt${step_err:+ (after: $step_err)}"
    [ -z "$step_err" ] || die "$step_err"
  ) || {
    pkg_scratch dmg-clean || echo "package.sh: warning: dmg scratch left in $STAGE" >&2
    exit 1
  }

  hdiutil convert -quiet "$rw" -format ULFO -o "$dmg" \
    || die "dmg_make: hdiutil convert failed for $dmg"
  pkg_scratch dmg-clean || die "unsafe stage scratch cleanup after dmg_make"
}

step_archive() {
  say "archive"
  [ -d "$APP" ] || die "stage first"
  [ "$DEV" = 0 ] || [ "${VMM_PKG_DMG:-0}" != 1 ] || die "a dev package gets no dmg (VMM_PKG_DMG=1)"
  if [ "${VMM_PKG_DMG:-0}" = 1 ]; then notary_auth; fi  # bad credentials fail before the dmg is made
  if [ "$PKG_MODE" = release ]; then
    release_provenance_check archive
    pkg_policy notary-receipt verify --dir "$OUT" --app "$APP" \
      || die "release archive requires verified notary receipt matching $APP (rerun notarize)"
  fi
  [ "$DEV" = 1 ] || xcrun stapler validate "$APP" >/dev/null || die "the app is not stapled (notarize first)"
  local man="${ZIP%.zip}.manifest.tsv" mvals mmode mcommit mfreeze mprov_sha
  mvals=$(python3 -I - "$C/Resources/vmmate-provenance.json" <<'PY'
import hashlib, json, os, stat, sys
p = sys.argv[1]
if not os.path.lexists(p):
    sys.exit("missing vmmate-provenance.json")
st = os.lstat(p)
if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
    sys.exit("vmmate-provenance.json is not a regular file")
raw = open(p, "rb").read()
obj = json.loads(raw.decode("utf-8"))
if not isinstance(obj, dict):
    sys.exit("vmmate-provenance.json is not a JSON object")
src = obj.get("source") if isinstance(obj.get("source"), dict) else {}
mode = obj.get("mode") if isinstance(obj.get("mode"), str) else ""
commit = src.get("commit") if isinstance(src.get("commit"), str) else ""
freeze = obj.get("freeze") if isinstance(obj.get("freeze"), str) else ""
sha = hashlib.sha256(raw).hexdigest()
if not (mode and commit and freeze):
    sys.exit("vmmate-provenance.json missing mode/source.commit/freeze")
print("\t".join((mode, commit, freeze, sha)))
PY
  ) || die "could not read sealed provenance $C/Resources/vmmate-provenance.json before archive"
  IFS=$'\t' read -r mmode mcommit mfreeze mprov_sha <<<"$mvals"
  pkg_scratch remove-file --path "$ZIP" || die "unsafe zip path ($ZIP)"
  ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"
  (cd "$OUT" && shasum -a 256 "$(basename "$ZIP")" > "$(basename "$ZIP").sha256")
  # Record a post-staple manifest of the app and check the zip against it immediately so any
  # truncation, dropped symlink, or archive tamper fails before the archive leaves this step.
  python3 -I "$ROOT/scripts/pkg-integrity.py" manifest "$APP" --out "$man" \
    --header "mode=$mmode" --header "commit=$mcommit" \
    --header "freeze=$mfreeze" --header "provenance_sha256=$mprov_sha" \
    || die "could not write manifest $man"
  python3 -I "$ROOT/scripts/pkg-integrity.py" manifest-check "$ZIP" "$man" \
    || die "manifest-check failed for $ZIP against $man"
  # Symbols of our own hot code, never shipped (Cargo.toml's packed split): the .dSYMs of the macOS
  # artifacts and the PDBs of the ARM64EC DLLs this tree built, so a sample of a release build symbolicates.
  # (The engine's xtajit.so and libvmmate_display.dylib leave theirs in the tree that built the engine.)
  # They come from the target the build step used (CARGO_TARGET_DIR, else <checkout>/target), with paths in the tarball
  # relative to it (aarch64-apple-darwin/release/..., arm64ec-pc-windows-msvc/release/...). A dev package's symbols are
  # its own binaries' (built without the release requirements), so they never take the release tarball's name.
  local syms td=$TARGET_DIR symtar="$OUT/vmmate-$VERSION-symbols.tar.gz"
  [ "$DEV" = 0 ] || symtar="$OUT/vmmate-$VERSION-dev-symbols.tar.gz"
  syms=$(cd "$td" && ls -d "$HOST_TRIPLE"/release/*.dSYM arm64ec-pc-windows-msvc/release/*.pdb 2>/dev/null || true)
  [ -z "$syms" ] || (cd "$td" && tar -czf "$symtar" $syms)
  if [ "${VMM_PKG_DMG:-0}" = 1 ]; then
    local dmg="$OUT/vmmate-$VERSION.dmg"
    pkg_scratch remove-file --path "$dmg" || die "unsafe dmg path ($dmg)"
    pkg_scratch remove-file --path "${dmg}.sha256" || die "unsafe dmg sha256 path (${dmg}.sha256)"
    pkg_scratch remove-file --path "$OUT/notary-id-dmg.txt" || die "unsafe dmg notary id path ($OUT/notary-id-dmg.txt)"
    (
      set -e
      dmg_cleanup_on_exit() {
        local rc=$? dmg="$OUT/vmmate-$VERSION.dmg"
        set +e
        trap - EXIT
        if [ "$rc" != 0 ]; then
          pkg_scratch remove-file --path "$dmg" \
            || echo "package.sh: warning: failed to remove unverified dmg ($dmg)" >&2
          pkg_scratch remove-file --path "${dmg}.sha256" \
            || echo "package.sh: warning: failed to remove unverified dmg sha256 (${dmg}.sha256)" >&2
          pkg_scratch remove-file --path "$OUT/notary-id-dmg.txt" \
            || echo "package.sh: warning: failed to remove unverified dmg notary id ($OUT/notary-id-dmg.txt)" >&2
        fi
        exit "$rc"
      }
      trap dmg_cleanup_on_exit EXIT
      dmg_make "$dmg"
      codesign --force --sign "$ID" --timestamp "$dmg"
      notary_submit_and_verify dmg "$dmg" "$OUT/notary-submit-dmg.json" "$OUT/notary-log-dmg.json" \
        || die "dmg notarization failed closed (see $OUT/notary-submit-dmg.json and $OUT/notary-log-dmg.json)"
      xcrun stapler staple "$dmg"
      xcrun stapler validate "$dmg"
      echo "$NOTARY_VERIFIED_ID" > "$OUT/notary-id-dmg.txt"
      (cd "$OUT" && shasum -a 256 "$(basename "$dmg")" > "$(basename "$dmg").sha256")
      trap - EXIT
    )
  fi
  size_report | tee "$OUT/size.txt"
}

step_manifest_check() {
  local man="${VMM_PKG_MANIFEST:-${ZIP%.zip}.manifest.tsv}"
  local target="${VMM_PKG_MANIFEST_TARGET:-$ZIP}"
  say "manifest-check $target against $man"
  [ -f "$man" ] || die "no manifest at $man (set VMM_PKG_MANIFEST or run archive first)"
  [ -e "$target" ] || die "no manifest target at $target (set VMM_PKG_MANIFEST_TARGET)"
  python3 -I "$ROOT/scripts/pkg-integrity.py" manifest-check "$target" "$man" \
    || die "manifest-check FAILED"
}

size_report() {
  echo "vmmate.app: $(du -sh "$APP" | cut -f1) on disk; $(basename "$ZIP"): $(du -h "$ZIP" | cut -f1)"
  python3 -I - "$APP" <<'PY'
import os, sys
app = sys.argv[1]
parts = {
    "engine PE aarch64-windows (ARM64X/ARM64)": "Contents/SharedSupport/engine/Contents/Resources/wine/lib/wine/aarch64-windows",
    "engine PE i386-windows (WoW64)": "Contents/SharedSupport/engine/Contents/Resources/wine/lib/wine/i386-windows",
    "engine unix side (aarch64-unix)": "Contents/SharedSupport/engine/Contents/Resources/wine/lib/wine/aarch64-unix",
    "engine share (nls, fonts, wine.inf)": "Contents/SharedSupport/engine/Contents/Resources/wine/share",
    "engine bin (wineserver, vmmate-server, vmmate-ntlm-auth)": "Contents/SharedSupport/engine/Contents/Resources/wine/bin",
    "app binaries (Contents/MacOS)": "Contents/MacOS",
    "Windows helpers (Resources/windows)": "Contents/Resources/windows",
    "notices and licences": "Contents/Resources/licenses",
}
def size(p):
    t = 0
    for d, _, fs in os.walk(p):
        for f in fs:
            q = os.path.join(d, f)
            if not os.path.islink(q):
                t += os.path.getsize(q)
    return t
total = size(app)
for k, rel in parts.items():
    s = size(os.path.join(app, rel))
    print(f"  {s / 1e6:8.1f} MB  {k}")
print(f"  {total / 1e6:8.1f} MB  total (apparent size)")
big = []
for d, _, fs in os.walk(os.path.join(app, parts["engine PE aarch64-windows (ARM64X/ARM64)"])):
    big += [(os.path.getsize(os.path.join(d, f)), f) for f in fs]
print("  largest aarch64-windows modules: " + ", ".join(f"{n} {s / 1e6:.1f}" for s, n in sorted(big)[-8:][::-1]))
PY
}

# The host-wide GPU lock (scripts/lock-lib.sh's protocol, as with-lock.sh gpu-tests and check.sh's
# gpu_gate): taken, or re-entered under `with-lock.sh gpu-tests`; a dead holder's lock taken over;
# released only while it still carries our token, and never when it was our wrapper's.
gpu_lock() {
  local lock="$HOME/.vmmate/locks/gpu-tests" rc
  [ ! -f "$HOME/.vmmate/locks/gpu-blocked" ] || die "GPU blocked on this host: $(cat "$HOME/.vmmate/locks/gpu-blocked")"
  # shellcheck source=scripts/lock-lib.sh
  . "$ROOT/scripts/lock-lib.sh"
  echo "taking the GPU test lock"
  # (set -e: lk_acquire's 10, "our wrapper holds it", must not end the script)
  rc=0; lk_acquire "$lock" gpu-tests 10 || rc=$?
  case $rc in
    0) GPU_LOCK=$lock; export VMMATE_LOCK_GPU_TESTS=$LK_TOKEN ;;
    10) GPU_LOCK= ;;  # our wrapper holds it
    75) die "GPU busy: gave up waiting for the gpu-tests lock (LK_MAX_WAIT / LK_DEADLINE)" ;;
    *) die "could not write $lock" ;;
  esac
  python3 -I "$ROOT/scripts/gpu-health.py" || { gpu_unlock; die "gpu-health failed"; }
}
gpu_unlock() { [ -z "${GPU_LOCK:-}" ] || lk_release "$GPU_LOCK"; GPU_LOCK=; }

# Executable Mach-O files under <dir> that carry com.apple.quarantine, one per line.
quarantined_programs() {
  { find "$1" -type f -perm +111 2>/dev/null || true; } | while IFS= read -r f; do
    xattr -p com.apple.quarantine "$f" >/dev/null 2>&1 || continue
    case "$(file -b "$f")" in *Mach-O*) echo "quarantined program: $f" ;; esac
  done
  return 0
}

step_simulate() {
  # VMM_PKG_SIM_APP=<signed app> (functional mode, before notarization): that app is copied without
  # quarantine and Gatekeeper is not asked. A quarantined app that is not notarized would make
  # macOS show a Gatekeeper dialog for every program it starts, so this mode never sets quarantine
  # and its pass does not cover Gatekeeper or the quarantine of the copies vmmate makes.
  local func=${VMM_PKG_SIM_APP:-}
  say "clean-Mac simulation in $SIM${func:+ (functional: $func, no quarantine, Gatekeeper not checked)}"
  [ -n "$func" ] || [ -f "$ZIP" ] || die "no $ZIP (archive first)"
  local dl="$SIM/Downloads/$(basename "$ZIP")" q a="$SIM/Applications/vmmate.app" h="$SIM/home" bin eng fails=0
  if [ -n "$func" ]; then
    [ -d "$func/Contents" ] || die "VMM_PKG_SIM_APP: no app at $func"
    codesign --verify --deep --strict "$func" || die "VMM_PKG_SIM_APP: signature not valid"
    local csinfo; csinfo=$(codesign -dvv "$func" 2>&1) || die "VMM_PKG_SIM_APP: codesign cannot read its signature"
    grep -qx "TeamIdentifier=$TEAM" <<<"$csinfo" || die "VMM_PKG_SIM_APP is not signed by team $TEAM"
  fi
  pkg_scratch reset --kind sim || die "unsafe VMM_PKG_SIM ($SIM)"
  mkdir -p "$SIM/Downloads" "$SIM/Applications" "$SIM/home"
  if [ -n "$func" ]; then
    ditto --noqtn "$func" "$a"
    xattr -r -d com.apple.quarantine "$a" 2>/dev/null || true   # the copy only; never the source
    chmod -R a-w "$a"
    codesign --verify --deep --strict "$a" || die "the functional copy's signature is not valid"
    echo "codesign --verify --deep --strict: ok (Developer ID team $TEAM)"
    echo "FUNCTIONAL ONLY: $func, not notarized; no quarantine, Gatekeeper not checked" > "$SIM/FUNCTIONAL-ONLY.txt"
  else
  cp "$ZIP" "$dl"
  # What Safari writes on a download: flags 0083, time, agent, event id.
  q="0083;$(printf %x "$(date +%s)");Safari;$(uuidgen)"
  xattr -w com.apple.quarantine "$q" "$dl"
  ditto -x -k "$dl" "$SIM/Applications"
  # Archive Utility propagates the quarantine to every extracted file; ditto may not: set it.
  xattr -r -w com.apple.quarantine "$q" "$a"
  chmod -R a-w "$a"    # like /Applications (root-owned): the app must not write into itself
  echo "quarantine: $(xattr -p com.apple.quarantine "$a/Contents/SharedSupport/engine/Contents/Resources/wine/lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine")"
  spctl -a -vv -t exec "$a" 2>&1 | tee "$SIM/spctl.txt"
  grep -q "source=Notarized Developer ID" "$SIM/spctl.txt" || { echo "FAIL Gatekeeper"; fails=1; }
  xcrun stapler validate "$a" || fails=1
  codesign --verify --deep --strict "$a" && echo "codesign --verify --deep --strict: ok" || fails=1
  fi
  syspolicy_check distribution "$a" 2>&1 | tail -5 || true
  # The person's one "Open" in the Gatekeeper dialog, done the way LaunchServices records it: the
  # user-approved flag (0x40) on the app folder's quarantine only, every file inside keeps 0083.
  # Starting the app's executable without it showed that dialog on the screen of whoever sits at
  # this Mac (release-v1d: the extra Gatekeeper prompt seen during QA came from a test run). Our own
  # test copy, after spctl above assessed it as downloaded; a helper bundle vmmate makes or starts
  # outside this approval still asks, and the quarantined_programs check below catches its copy.
  if [ -z "$func" ]; then
    chmod u+w "$a"; xattr -w com.apple.quarantine "00c3;${q#0083;}" "$a"; chmod a-w "$a"
  fi
  bin="$a/Contents/MacOS/vmmate"; eng="$a/Contents/SharedSupport/engine"
  export VMMATE_HOME="$h"
  unset VMMATE_WINE_APP VMMATE_BIN

  gpu_lock; trap gpu_unlock EXIT
  # 1. The status-bar app's first launch, as a person would get it: the real backend runs
  #    `vmmate setup windows` (engine check with the bundled engine, base, warm-up, self-test);
  #    drive mode quits once the app is Ready and draws each state to shots/.
  local t0=$SECONDS rc=0
  VMMATE_STATUSBAR_DRIVE="wait:ready" VMMATE_STATUSBAR_SHOTS="$SIM/shots" VMMATE_STATUSBAR_BASE=win64-arm64 \
    "$a/Contents/MacOS/vmmate-statusbar" > "$SIM/statusbar.log" 2>&1 & local sb=$!
  echo "status-bar app pid $sb"
  # Drive mode quits at Ready; a failed setup waits for a person, so stop it (our own pid)
  # when the failure screen is drawn, or after 15 minutes.
  while kill -0 "$sb" 2>/dev/null; do
    if ls "$SIM/shots" 2>/dev/null | grep -q Failed || [ $((SECONDS - t0)) -gt 900 ]; then
      kill "$sb" 2>/dev/null || true; rc=99; break
    fi
    sleep 2
  done
  [ "$rc" = 99 ] || wait "$sb" || rc=$?
  echo "status-bar app: exit $rc after $((SECONDS - t0)) s; shots: $(ls "$SIM/shots" 2>/dev/null | tr '\n' ' ')"
  [ -d "$h/bases/win64-arm64" ] && [ "$rc" = 0 ] || { echo "FAIL status-bar first launch"; fails=1; }
  # The CLI's first-launch command again (base exists now): engine check, warm-up, self-test,
  # with the engine it picks by default (the bundled one).
  if "$bin" setup windows --json --base win64-arm64 > "$SIM/setup-windows.jsonl" 2>"$SIM/setup-windows.err"; then
    python3 -I - "$SIM/setup-windows.jsonl" <<'PY' || fails=1
import json, sys
lines = [json.loads(l) for l in open(sys.argv[1]) if l.strip().startswith("{")]
res = next((l["result"] for l in lines if "result" in l), None)
eng = next((l for l in lines if l.get("step") == "checking"), {})
print(f"setup windows: {json.dumps(res)[:400]}")
print(f"engine: {json.dumps(eng)[:300]}")
sys.exit(0 if res and res.get("passed") else 1)
PY
  else
    tail -5 "$SIM/setup-windows.jsonl" "$SIM/setup-windows.err"; echo "FAIL setup windows"; fails=1
  fi
  # 2. e2e with the bundled controller + engine (engine selected by default, the variable only
  #    tells e2e.py which arch it is), with the emulator's per-thread TSO trace.
  local fx
  for fx in x86_64-pc-windows-gnu i686-pc-windows-gnu; do
    # i686: the fixture's SuspendThread/GetThreadContext step hangs under the i386 emulator on the
    # unhardened dev engine too (emulator gap); skipped there, everything else asserted.
    local nosusp=0; [ "$fx" = i686-pc-windows-gnu ] && nosusp=1
    if VMMATE_BIN="$bin" VMMATE_WINE_APP="$eng" VMMATE_X86_TRACE=1 VMMATE_E2E_NO_SUSPEND=$nosusp \
       VMMATE_FIXTURE="$TARGET_DIR/$fx/release/vmmate-fixture.exe" \
       python3 -I "$ROOT/scripts/e2e.py" fixture win64-arm64 > "$SIM/e2e-$fx.log" 2>&1; then
      tail -1 "$SIM/e2e-$fx.log"
    else
      tail -15 "$SIM/e2e-$fx.log"; echo "FAIL e2e fixture $fx"; fails=1
    fi
  done
  python3 -I - "$h/runs" <<'PY' | tee "$SIM/tso.txt" || fails=1
import glob, os, re, sys
hw = refused = other = 0
for log in glob.glob(os.path.join(sys.argv[1], "*", "record", "engine.log")):
    for line in open(log, errors="replace"):
        if "thread init" in line and "tso" in line:
            if re.search(r"tso Hardware\b", line):
                hw += 1
            else:
                other += 1
        if "hardware TSO refused" in line:
            refused += 1
print(f"emulated guest threads: tso Hardware {hw}, other {other}, refused {refused}")
sys.exit(0 if hw and not other and not refused else 1)
PY
  # 2b. 4 KiB pages (patches-arm64/0012, manifest VMMATE_PAGE_4K=1): the notarized, hardened
  #     loader re-execs itself with 4 KiB pages. Checked on a clone of the base with ntdll's own
  #     trace ("host page size: 4k"), loader run directly (outside the sandbox, one launch).
  if grep -Eq '"VMMATE_PAGE_4K": ?"1"' "$eng/Contents/Resources/vmmate-engine.json"; then
    local pp="$SIM/p4k"; rm -rf "$pp"; cp -c -R "$h/bases/win64-arm64" "$pp"
    WINEPREFIX="$pp" WINEDEBUG=trace+virtual VMMATE_PAGE_4K=1 VMMATE_X86_TRACE=1 \
      "$eng/Contents/Resources/wine/bin/wine" cmd.exe /c exit > "$SIM/p4k.log" 2>&1 || true
    WINEPREFIX="$pp" "$eng/Contents/Resources/wine/bin/wineserver" -k 2>/dev/null || true
    local pages; pages=$(grep -o "host page size: [0-9]*k" "$SIM/p4k.log" | sort | uniq -c | tr '\n' ';')
    echo "4K pages: ${pages:-no trace line}"
    grep -q "host page size: 4k" "$SIM/p4k.log" && ! grep -q "host page size: 16k" "$SIM/p4k.log" \
      || { echo "FAIL 4 KiB pages under the hardened runtime"; fails=1; }
    rm -rf "$pp"
  fi
  # 2c. TLS (the bundled GnuTLS): one HTTPS fetch by curl for Windows (x64, pinned and
  #     logged in docs/compat/licences.md) in an environment with `egress: steam` (Valve hosts only,
  #     through the controller's logging proxy), certificates from the Windows store (crypt32).
  local cz="$HOME/.vmmate/cache/dl/curl-8.23.0_1-win64-mingw.zip"
  local csha=752ff19c45be64af5b5f8d5222dce64e0f7b03d740a7362a4055c220fa9637c6
  if [ ! -f "$cz" ]; then
    mkdir -p "$(dirname "$cz")"
    curl -fsSL --proto '=https' -o "$cz.part" https://curl.se/windows/dl-8.23.0_1/curl-8.23.0_1-win64-mingw.zip && mv "$cz.part" "$cz"
  fi
  if echo "$csha  $cz" | shasum -a 256 -c --quiet - && rm -rf "$SIM/curl" && mkdir -p "$SIM/curl" \
     && ditto -x -k "$cz" "$SIM/curl"; then
    local cexe tenv tout
    cexe=$(find "$SIM/curl" -name curl.exe -path '*/bin/*' | head -1)
    # Up to two attempts: once in five runs (2026-10-16) curl got exit 7 (no connection) while the
    # host's own fetch worked; every attempt is printed, so a retry stays visible.
    local try ok=0 cdos
    for try in 1 2; do
      tenv=$("$bin" call env_create '{"base":"win64-arm64","egress":"steam"}' | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["env"])')
      cdos=$("$bin" call install "{\"env\":\"$tenv\",\"path\":\"$cexe\"}" | python3 -I -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["dos_path"]))')
      tout=$("$bin" call run "{\"env\":\"$tenv\",\"exe\":$cdos,\"args\":[\"--ca-native\",\"-sS\",\"-o\",\"NUL\",\"-w\",\"%{http_code} %{ssl_verify_result}\",\"https://store.steampowered.com/\"],\"timeout_ms\":60000}")
      cp "$h/egress/$tenv/egress.jsonl" "$SIM/tls-egress-$try.jsonl" 2>/dev/null || true
      "$bin" call env_destroy "{\"env\":\"$tenv\"}" > /dev/null
      echo "$tout" > "$SIM/tls-$try.json"
      if python3 -I - "$SIM/tls-$try.json" "$try" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
out = (r.get("output") or "").strip()
print(f"TLS (attempt {sys.argv[2]}): curl.exe https://store.steampowered.com/ -> exit {r.get('exit_code')}, '{out}' (http code, cert verify result)")
sys.exit(0 if r.get("exit_code") == 0 and out.startswith("200 0") else 1)
PY
      then ok=1; break; fi
    done
    [ "$ok" = 1 ] || { echo "FAIL TLS"; fails=1; }
  else
    echo "FAIL TLS check: curl for Windows not available or hash mismatch"; fails=1
  fi
  gpu_unlock; trap - EXIT
  # No Gatekeeper first-open dialog for anything vmmate made: an executable outside the bundle
  # that still carries com.apple.quarantine (a copy of a downloaded file) would make macOS ask the
  # person about it as a separate download (release v1: vmmate-probe, envhost copies).
  quarantined_programs "$h" | tee "$SIM/quarantined-programs.txt"
  [ -s "$SIM/quarantined-programs.txt" ] && { echo "FAIL quarantined executables outside the app (Gatekeeper would ask)"; fails=1; }
  # Nothing was written into the app.
  codesign --verify --deep --strict "$a" && echo "after the runs: app unchanged (signature intact)" || fails=1
  [ "$fails" = 0 ] || die "simulation FAILED"
  if [ -n "$func" ]; then say "FUNCTIONAL ONLY, not a release simulation: functional checks ok; Gatekeeper and quarantine not covered (rerun simulate on the notarized zip)"
  else say "simulation passed"; fi
}

# A private key file only this user can read (the notary key's rules): only its metadata is looked at.
key_file_ok() {  # <what> <path>
  local what=$1 key=$2 owner mode acl dir
  case "$key" in /*) ;; *) die "$what must be an absolute path" ;; esac
  [ ! -L "$key" ] || die "$what is a symlink: pass the key file itself"
  [ -f "$key" ] || die "$what is not a regular file"
  owner=$(stat -f %u "$key"); mode=$(stat -f %Lp "$key")
  [ "$owner" = "$(id -u)" ] || die "$what is not owned by this user"
  [ $((8#$mode & 8#077)) = 0 ] || die "$what is open to group or others (mode $mode): chmod 600 it"
  acl=$(ls -led "$key") || die "$what: cannot list it"
  ! grep -q ' allow ' <<<"$(sed 1d <<<"$acl")" || die "$what has an ACL that allows access: remove it (chmod -N)"
  dir=$(dirname "$key")
  [ ! -L "$dir" ] && [ "$(stat -f %u "$dir")" = "$(id -u)" ] || die "the directory of $what is not a directory owned by this user"
  mode=$(stat -f %Lp "$dir"); acl=$(ls -led "$dir") || die "cannot list the directory of $what"
  [ $((8#$mode & 8#022)) = 0 ] && ! grep -q ' allow ' <<<"$(sed 1d <<<"$acl")" \
    || die "the directory of $what is writable by group or others or has an ACL that allows access"
}

# The signed update feed (crates/vmmate-update/src/feed.rs): payload = the release's version, build, URL,
# size, sha256 and unpacked size; signature = ECDSA P-256 / SHA-256 over "vmmate-update-feed-v1\n" + payload,
# made by /usr/bin/openssl from the key file (nothing else reads it).
step_feed() {
  local key=${VMM_PKG_FEED_KEY:-} zip=${VMM_PKG_FEED_ZIP:-$ZIP} out=${VMM_PKG_FEED_OUT:-$OUT/appcast.json}
  if [ -z "$key" ]; then say "feed: skipped (no VMM_PKG_FEED_KEY: the release feed key signs releases)"; return 0; fi
  say "feed for $(basename "$zip")"
  local prev=${VMM_PKG_FEED_PREVIOUS:-}
  if [ "${VMM_PKG_FEED_TEST:-0}" = 1 ]; then prev=${prev:-none}; fi
  [ -n "$prev" ] || die "set VMM_PKG_FEED_PREVIOUS to the live appcast.json (none only for the very first feed): its earlier versions stay listed"
  [ "$prev" = none ] || [ -f "$prev" ] || die "no previous feed at $prev"
  if [ "${VMM_PKG_FEED_TEST:-0}" != 1 ]; then
    pkg_policy check-release-inputs || die "release policy input check failed before feed"
  fi
  if [ "$key" = - ]; then
    [ ! -t 0 ] || die "VMM_PKG_FEED_KEY=-: the key comes on stdin (scripts/feed-sign.sh), not a terminal"
  else
    key_file_ok VMM_PKG_FEED_KEY "$key"
  fi
  [ -f "$zip" ] || die "no archive at $zip"
  local ossl=/usr/bin/openssl w rc=0
  w=$(mktemp -d "${TMPDIR:-/tmp}/vmmate-feed.XXXXXX")
  feed_make "$key" "$zip" "$out" "$w" "$ossl" "$prev" || rc=$?
  rm -rf "$w"
  [ "$rc" = 0 ] || die "feed failed"
}

feed_make() {  # <key> <zip> <out> <work dir> <openssl> <previous feed or none>
  local key=$1 zip=$2 out=$3 w=$4 ossl=$5 prev=$6 fzip="$4/release.zip"
  cp -c "$zip" "$fzip" </dev/null 2>/dev/null || cp "$zip" "$fzip" </dev/null \
    || { echo "package.sh: cannot copy archive $zip" >&2; return 1; }
  if [ "$key" != - ]; then
    "$ossl" ec -in "$key" -pubout -outform DER -out "$w/pub.der" </dev/null 2>/dev/null \
      || { echo "package.sh: VMM_PKG_FEED_KEY is not an EC private key openssl can read" >&2; return 1; }
  fi
  python3 -I - "$fzip" "$w" "$TEAM" "${VMM_PKG_FEED_BUNDLE_ID:-$BUNDLE_ID}" "$MACOS_FLOOR" \
      "${VMM_PKG_FEED_URL:-$(basename "$zip")}" "${VMM_PKG_FEED_SEQUENCE:-$(date +%s)}" "${VMM_PKG_FEED_DAYS:-14}" \
      "${VMM_PKG_FEED_NOTES:-}" "${VMM_PKG_FEED_TEST:-0}" "$ROOT/crates/vmmate-update/src/keys.rs" \
      "${VMM_PKG_FEED_REVOKE:-}" "$ossl" "$prev" "${VMM_PKG_FEED_SECURITY_BUILD:-}" <<'PY' || return 1
import datetime, hashlib, json, os, plistlib, re, subprocess, sys, time, zipfile
zp, w, team, bundle_id, floor, url, seq, days, notes, test, keys_rs, revoke, ossl, prev_path, security = sys.argv[1:16]
MAX_FEED, MAX_EARLIER = 64 * 1024, 48  # feed.rs MAX_FEED_BYTES, MAX_EARLIER
def previous_feed(path, trusted):
    raw = open(path, "rb").read(MAX_FEED + 1)
    if len(raw) > MAX_FEED:
        sys.exit("package.sh: VMM_PKG_FEED_PREVIOUS is larger than a feed can be")
    try:
        env = json.loads(raw)
        text, sig = env["payload"], bytes.fromhex(env["signature"])
        message = b"vmmate-update-feed-v1\n" + text.encode()
    except (ValueError, KeyError, TypeError, AttributeError):
        sys.exit("package.sh: VMM_PKG_FEED_PREVIOUS is not a signed feed")
    der, pem, sigf, msgf = (os.path.join(w, "prev." + n) for n in ("der", "pem", "sig", "msg"))
    open(sigf, "wb").write(sig)
    open(msgf, "wb").write(message)
    quiet = {"stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    for k in trusted:
        open(der, "wb").write(bytes.fromhex(k))
        if subprocess.run([ossl, "pkey", "-pubin", "-inform", "DER", "-in", der, "-out", pem], **quiet).returncode:
            continue
        if subprocess.run([ossl, "dgst", "-sha256", "-verify", pem, "-signature", sigf, msgf], **quiet).returncode == 0:
            p = json.loads(text)
            if p.get("format") != 1 or p.get("product") != "vmmate" or p.get("channel") != "release":
                sys.exit("package.sh: VMM_PKG_FEED_PREVIOUS is not a vmmate release feed")
            return p
    sys.exit("package.sh: VMM_PKG_FEED_PREVIOUS is not signed by one of the app's update keys")
spki = "3059301306072a8648ce3d020106082a8648ce3d030107034200"
# the one text reader of keys.rs (crates/vmmate-update/tests/release_keys.rs holds it to the compiler's list)
keys_in = __import__("runpy").run_path(
    os.path.normpath(os.path.join(os.path.dirname(keys_rs), "..", "..", "..", "scripts", "release", "keys_rs.py")))["keys_in"]
listed = [k.lower() for k in keys_in(keys_rs, "RELEASE_KEYS")]
real_keys = set(listed) | {k.lower() for k in keys_in(keys_rs, "REVOKER_KEYS")}
if test == "1":
    test_pub = os.environ.get("VMM_PKG_FEED_TEST_PUB", "").strip().lower()
    if test_pub:
        if len(test_pub) != 182 or not test_pub.startswith(spki) or not re.fullmatch(r"[0-9a-f]{182}", test_pub):
            sys.exit("package.sh: VMM_PKG_FEED_TEST_PUB is not a P-256 SPKI DER hex key")
        if test_pub in real_keys:
            sys.exit("package.sh: VMM_PKG_FEED_TEST=1 refuses keys in keys.rs RELEASE_KEYS/REVOKER_KEYS")
        listed = [test_pub]
    else:
        listed = []
open(os.path.join(w, "listed"), "w").write("\n".join(listed) + ("\n" if listed else ""))
if os.path.exists(os.path.join(w, "pub.der")):
    pub = open(os.path.join(w, "pub.der"), "rb").read()
    if len(pub) != 91 or pub.hex()[:52] != spki:
        sys.exit("package.sh: the feed key is not a P-256 (prime256v1) key")
    if test == "1":
        if pub.hex().lower() in real_keys:
            sys.exit("package.sh: VMM_PKG_FEED_TEST=1 refuses keys in keys.rs RELEASE_KEYS/REVOKER_KEYS")
    elif pub.hex().lower() not in listed:
        sys.exit(f"package.sh: the feed key's public half is not in {keys_rs} RELEASE_KEYS: the app would refuse this feed")
elif test == "1" and not listed:
    sys.exit("package.sh: VMM_PKG_FEED_TEST=1 with VMM_PKG_FEED_KEY=- requires VMM_PKG_FEED_TEST_PUB")
if not 1 <= int(days) <= 45:
    sys.exit("package.sh: VMM_PKG_FEED_DAYS must be 1-45 (the app refuses a feed valid longer)")
revoked = sorted({r.strip().lower() for r in revoke.split(",") if r.strip()})
if any(not re.fullmatch(r"[0-9a-f]{16}", r) for r in revoked) or len(revoked) > 8:
    sys.exit("package.sh: VMM_PKG_FEED_REVOKE: at most 8 key ids of 16 hex digits")
z = zipfile.ZipFile(zp)
names = [i.filename for i in z.infolist() if not i.filename.startswith("__MACOSX/")]
if not names or any(not n.startswith("vmmate.app/") for n in names):
    sys.exit("package.sh: the archive's top-level folder is not vmmate.app")
info = plistlib.loads(z.read("vmmate.app/Contents/Info.plist"))
if info.get("CFBundleIdentifier") != bundle_id:
    sys.exit(f"package.sh: the archive's bundle id {info.get('CFBundleIdentifier')} is not {bundle_id}")
h = hashlib.sha256()
with open(zp, "rb") as f:
    for b in iter(lambda: f.read(1 << 20), b""):
        h.update(b)
build = int(info["CFBundleVersion"])
if test != "1":
    # a license key includes a version by the UTC day in its build number (version.rs build_day)
    try:
        if len(str(build)) != 12:
            raise ValueError
        datetime.datetime.strptime(str(build), "%Y%m%d%H%M")
    except ValueError:
        sys.exit(f"package.sh: build {build} is not a UTC time YYYYMMDDHHMM")
earlier, prev_security = [], 0
if prev_path != "none":
    trusted = listed + ([open(os.path.join(w, "pub.der"), "rb").read().hex()] if os.path.exists(os.path.join(w, "pub.der")) else [])
    p = previous_feed(prev_path, trusted)
    last, earlier, prev_security = p["release"], p.get("earlier", []), p.get("security_build", 0)
    if build < last["build"]:
        sys.exit(f"package.sh: build {build} is older than the previous feed's {last['build']}")
    if build > last["build"]:
        # long notes would fill the feed; only the newest version keeps its own
        earlier = [{**last, "notes": ""}] + earlier
    elif last["sha256"] != h.hexdigest():
        sys.exit("package.sh: the previous feed names another archive for this build")
if len(earlier) > MAX_EARLIER:
    gone = earlier[MAX_EARLIER:]
    earlier = earlier[:MAX_EARLIER]
    print(f"feed: NOTE the list is full: {', '.join(e['version'] for e in gone)} dropped")
if security and not re.fullmatch(r"[0-9]{1,18}", security):
    sys.exit("package.sh: VMM_PKG_FEED_SECURITY_BUILD must be a build number")
security = int(security) if security else prev_security
if security < prev_security:
    sys.exit(f"package.sh: VMM_PKG_FEED_SECURITY_BUILD {security} is lower than the previous feed's {prev_security}")
if security not in {0, prev_security, build, *(e["build"] for e in earlier)}:
    sys.exit(f"package.sh: VMM_PKG_FEED_SECURITY_BUILD {security} is none of the versions in this feed")
now = int(time.time())
if not 0 < int(seq) <= now + 24 * 3600:
    sys.exit("package.sh: VMM_PKG_FEED_SEQUENCE must be a Unix time no later than now + 1 day (feed.rs MAX_SKEW_S refuses a later one)")
payload = {
    "format": 1, "product": "vmmate", "channel": "release", "sequence": int(seq),
    "issued_at": now, "expires_at": now + int(days) * 86400,
    **({"revoked_keys": revoked} if revoked else {}),
    "release": {
        "version": info["CFBundleShortVersionString"], "build": build,
        "url": url, "size": os.path.getsize(zp), "sha256": h.hexdigest(),
        "installed_size": sum(i.file_size for i in z.infolist()),
        "bundle_id": bundle_id, "team_id": team, "min_macos": info.get("LSMinimumSystemVersion", floor),
        "notes": "",
    },
    "security_build": security, "earlier": earlier,
}
if notes:
    # the app's parser allows newlines but no other control characters, at most 2000 characters
    t = open(notes).read().replace("\r\n", "\n").replace("\r", "\n").replace("\t", " ").strip()
    if len(t) > 2000 or any((ord(c) < 32 and c != "\n") or 127 <= ord(c) <= 159 for c in t):
        sys.exit("package.sh: VMM_PKG_FEED_NOTES: at most 2000 characters, no control characters")
    payload["release"]["notes"] = t
text = json.dumps(payload, separators=(",", ":"), sort_keys=True)
open(os.path.join(w, "payload.json"), "w").write(text)
open(os.path.join(w, "message"), "wb").write(b"vmmate-update-feed-v1\n" + text.encode())
r = payload["release"]
print(f"feed: vmmate {r['version']} build {r['build']}, sequence {seq}, {r['size']} bytes, "
      f"sha256 {r['sha256'][:16]}..., unpacked {r['installed_size']} bytes, valid {days} days")
print(f"feed: needed security fix: build {security or 'none'}; earlier versions: "
      f"{', '.join(e['version'] for e in earlier) or 'none'}")
PY
  build_feed_checker || return 1
  local chk pubhex bid=${VMM_PKG_FEED_BUNDLE_ID:-$BUNDLE_ID}
  chk="$TARGET_DIR/$HOST_TRIPLE/debug/vmmate-update-test"
  mkdir "$w/unpacked"
  "$chk" extract "$fzip" "$w/unpacked" </dev/null || { echo "package.sh: the app's extractor refuses this zip" >&2; return 1; }
  if [ "${VMM_PKG_FEED_TEST:-0}" != 1 ]; then
    python3 -I "$ROOT/scripts/pkg-integrity.py" feed-check "$w/unpacked/vmmate.app" --message "$w/message" </dev/null || return 1
    pkg_policy verify-app --app "$w/unpacked/vmmate.app" || return 1
    local zip_dir
    zip_dir=$(cd -- "$(dirname -- "$zip")" && pwd -P) || { echo "package.sh: cannot resolve directory of archive $zip" >&2; return 1; }
    pkg_policy notary-receipt verify --dir "$zip_dir" --app "$w/unpacked/vmmate.app" \
      || { echo "package.sh: release feed requires verified notary receipt next to $zip matching the extracted app" >&2; return 1; }
    "$chk" verify-app "$w/unpacked/vmmate.app" --policy release --id "$bid" --team "$TEAM" --offline </dev/null \
      || { echo "package.sh: the unpacked app fails the updater's signature policy (notarized, stapled, team $TEAM)" >&2; return 1; }
  fi
  if [ "$key" = - ]; then
    # the key's only read: stdin, by this openssl (DER from the Keychain, or PEM)
    "$ossl" dgst -sha256 -sign /dev/stdin -out "$w/sig.der" "$w/message" \
      || { echo "package.sh: openssl could not sign the feed with the key on stdin" >&2; return 1; }
    # the signer: the listed key the signature verifies with (its private half was never on disk)
    local k
    while read -r k; do
      [ -n "$k" ] || continue
      xxd -r -p <<<"$k" > "$w/try.der"
      "$ossl" pkey -pubin -inform DER -in "$w/try.der" -out "$w/try.pem" </dev/null 2>/dev/null || continue
      if "$ossl" dgst -sha256 -verify "$w/try.pem" -signature "$w/sig.der" "$w/message" </dev/null >/dev/null 2>&1; then
        mv "$w/try.der" "$w/pub.der"; mv "$w/try.pem" "$w/pub.pem"; break
      fi
    done < "$w/listed"
    [ -f "$w/pub.der" ] || { echo "package.sh: the key on stdin is none of keys.rs RELEASE_KEYS" >&2; return 1; }
  else
    "$ossl" ec -in "$key" -pubout -out "$w/pub.pem" </dev/null 2>/dev/null || return 1
    "$ossl" dgst -sha256 -sign "$key" -out "$w/sig.der" "$w/message" </dev/null \
      || { echo "package.sh: openssl could not sign the feed" >&2; return 1; }
    "$ossl" dgst -sha256 -verify "$w/pub.pem" -signature "$w/sig.der" "$w/message" </dev/null >/dev/null \
      || { echo "package.sh: the feed signature does not verify" >&2; return 1; }
  fi
  python3 -I -c 'import hashlib,sys; d=open(sys.argv[1],"rb").read(); open(sys.argv[2],"w").write(hashlib.sha256(d[26:]).hexdigest()[:16])' \
    "$w/pub.der" "$w/key_id" </dev/null || return 1
  python3 -I - "$w" <<'PY' || return 1
import json, os, sys
w = sys.argv[1]
env = {"vmmate_feed": 1, "key_id": open(os.path.join(w, "key_id")).read(),
       "signature": open(os.path.join(w, "sig.der"), "rb").read().hex(),
       "payload": open(os.path.join(w, "payload.json")).read()}
with open(os.path.join(w, "feed.json"), "w") as f:
    json.dump(env, f, indent=1)
    f.write("\n")
if os.path.getsize(os.path.join(w, "feed.json")) > 64 * 1024:
    sys.exit("package.sh: the feed is larger than the app accepts (64 KiB): shorten the notes")
PY
  # What the app will do with it, before it is written where it would be published: the app's own
  # feed verifier, then the app's extractor on the zip and (for a release) the shipped signature
  # policy, offline, on what it unpacked.
  pubhex=$(xxd -p "$w/pub.der" | tr -d '\n')
  "$chk" feed-verify "$w/feed.json" --key "$pubhex" --feed-url "https://feed.check.invalid/vmmate/appcast.json" \
      --id "$bid" --team "$TEAM" $([ "${VMM_PKG_FEED_TEST:-0}" = 1 ] && echo --loopback) </dev/null \
      || { echo "package.sh: the app's verifier refuses this feed" >&2; return 1; }
  cp "$w/feed.json" "$out.tmp" && mv "$out.tmp" "$out" || return 1
  echo "feed: $out (key id $(cat "$w/key_id"))"
}

step_clean() {
  say "clean staging"
  pkg_scratch clean || die "refusing unsafe scratch cleanup"
  [ -d "$OUT" ] && ls -la "$OUT" || true
}

steps=$STEPS_RAW
if [ "$DEV" = 1 ]; then
  case " $steps " in
    *" notarize "*|*" notary-check "*|*" feed "*)
      die "VMM_PKG_ID '$ID' makes a dev package, which is never notarized or put in a feed: name the steps (e.g. build stage sign verify archive)" ;;
  esac
fi
if [ "$NOTS" = 1 ]; then
  case " $steps " in
    *" notarize "*|*" notary-check "*|*" archive "*|*" feed "*)
      die "VMM_PKG_TIMESTAMP=none makes a local test package, which is never notarized, archived or put in a feed: name the steps (build stage sign verify)" ;;
  esac
fi
# The functional simulation (VMM_PKG_SIM_APP) only when asked for by name, never in a release run.
if [ -n "${VMM_PKG_SIM_APP:-}" ]; then
  [ $# -gt 0 ] || die "VMM_PKG_SIM_APP is set: name the steps (it is for an explicit 'simulate' before notarization)"
  case " $steps " in *" notarize "*|*" archive "*) die "VMM_PKG_SIM_APP is set with notarize/archive: unset it for a release run" ;; esac
fi
for s in $steps; do
  case "$s" in
    build) pkg_scratch ensure-out || die "unsafe VMM_PKG_OUT ($OUT)"; step_build ;;
    notarize|archive) pkg_scratch check-stage || die "unsafe stage scratch ($STAGE)"; pkg_scratch ensure-out || die "unsafe VMM_PKG_OUT ($OUT)"; "step_$s" ;;
    sign|verify) pkg_scratch check-stage || die "unsafe stage scratch ($STAGE)"; "step_$s" ;;
    notary-check) pkg_scratch ensure-out || die "unsafe VMM_PKG_OUT ($OUT)"; step_notary_check ;;
    feed) [ -z "${VMM_PKG_FEED_KEY:-}" ] || [ -n "${VMM_PKG_FEED_OUT:-}" ] || pkg_scratch ensure-out || die "unsafe VMM_PKG_OUT ($OUT)"; step_feed ;;
    stage|simulate|clean) "step_$s" ;;
    check-inputs) step_check_inputs ;;
    manifest-check) step_manifest_check ;;
    *) die "unknown step $s" ;;
  esac
done
