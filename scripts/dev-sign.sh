#!/usr/bin/env bash
# dev-sign.sh: sign development builds with the stable code-signing identity "vmmate-dev", so the
# person's privacy (TCC) grants survive rebuilds (XV1,
# docs/designs/xvol.md). Each binary gets a FIXED identifier (ai.vmmate.dev.<binary name>), so its
# designated requirement is 'identifier "ai.vmmate.dev.<name>" and certificate leaf = H"<vmmate-dev>"'
# for every build. The entitlements and the hardened-runtime flag a binary already carries are
# kept exactly; vmmate-volumes always gets the hardened runtime and library validation (security
# The person's Removable Volumes grant is its, so no DYLD_ variable may load code
# into it), and so does the controller VMMate (ai.vmmate.dev.vmmate), with
# crates/vmmate/release-entitlements.plist when it carries no entitlements: the helper runs
# programs only for that parent, and only while it has the runtime and library validation and is
# not debuggable. allow-dyld-environment-variables stays on VMMate (the
# self-test and the environment host need DIRHELPER_USER_DIR_SUFFIX, see the plist); library
# validation is what keeps an injected dylib out: the vmmate-dev identity has no Team ID, so only
# platform libraries load. VMMate never gets get-task-allow unless --debuggable asks for it. Release
# signing (scripts/package.sh, Developer ID, notarized) is not touched: this script refuses
# Developer ID and Apple identities and any folder inside an .app bundle or dist/.
#
# Usage: scripts/dev-sign.sh [--check] [--debuggable] [dir...]
#   dirs default to the cargo target dirs of this tree (release, debug, aarch64-apple-darwin/release)
#   --check   sign nothing: print each binary's identifier, authority and designated requirement,
#             plus the controller's copies in VMMATE_HOME/libexec (envhost, envhost.leader, vmmate-volumes)
#   --debuggable  also give VMMate get-task-allow, so lldb can attach to the signed controller.
#             Such a controller gets SandboxUnavailable on the external-volume route (vmmate-volumes
#             refuses a debuggable parent); everything else works. A run without the flag
#             removes it again.
# Without the identity in the keychain it signs ad-hoc ("-") and warns: grants then follow the bytes.
# Never reads or exports the key; never touches the X9 (nothing here runs a signed binary).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ID_NAME=${VMMATE_DEV_SIGN_ID:-vmmate-dev}
PREFIX=ai.vmmate.dev
# the Mach-O programs of this tree that run on the Mac (cargo binary names; links are skipped)
BINS=(vmmate vmmate-present vmmate-statusbar vmmate-pads vmmate-filepanel vmmate-fontmetrics vmmate-volumes vmmate-mcplaunch vmmate-update)
TD=${CARGO_TARGET_DIR:-$ROOT/target}
CHECK=0
DEBUGGABLE=0
dirs=()
for a in "$@"; do
  case "$a" in
    --check) CHECK=1 ;;
    --debuggable) DEBUGGABLE=1 ;;
    -*) echo "usage: dev-sign.sh [--check] [--debuggable] [dir...]" >&2; exit 64 ;;
    *) dirs+=("$a") ;;
  esac
done
[ ${#dirs[@]} -gt 0 ] || dirs=("$TD/release" "$TD/debug" "$TD/aarch64-apple-darwin/release")

if [ $CHECK = 0 ]; then
  # development signing only: a release identity, or a packaged bundle re-signed here, would break
  # its notarization and could sign a binary into the helper's grant
  case "$ID_NAME" in
    *"Developer ID"* | *Apple* | *apple*)
      echo "dev-sign: refusing identity '$ID_NAME': development signing only (release signing is scripts/package.sh)" >&2
      exit 65 ;;
  esac
  for d in "${dirs[@]}"; do
    [ -e "$d" ] || continue
    real=$(cd "$d" && pwd -P) || exit 66
    case "$real/" in
      *.app/* | */dist/*)
        echo "dev-sign: refusing $d ($real): inside an .app bundle or dist/, never re-signed here" >&2
        exit 65 ;;
    esac
  done
fi

dr() { # name file: one line per binary
  local f=$2 info
  info=$(codesign -dvv "$f" 2>&1) || { echo "$1: unsigned ($f)"; return; }
  echo "$1: $(grep -m1 '^Identifier=' <<<"$info")  $(grep -m1 '^Authority=' <<<"$info" || echo 'Authority=(ad-hoc)')"
  echo "    $(codesign -d -r- "$f" 2>&1 | grep -m1 'designated =>' || echo 'designated => (none)')  [$f]"
}

if [ $CHECK = 1 ]; then
  for d in "${dirs[@]}"; do
    for b in "${BINS[@]}"; do [ -f "$d/$b" ] && [ ! -L "$d/$b" ] && dr "$b" "$d/$b"; done
  done
  H=${VMMATE_HOME:-$HOME/.vmmate}
  # the helper and the host copy with its leader (one path each, re-signed by the controller, TP1)
  for f in "$H"/libexec/vmmate-volumes "$H"/libexec/envhost "$H"/libexec/envhost.leader; do
    [ -f "$f" ] && [ ! -L "$f" ] && dr "libexec/$(basename "$f")" "$f"
  done
  exit 0
fi

if security find-identity -v -p codesigning 2>/dev/null | grep -q "\"$ID_NAME\""; then
  ID=$ID_NAME
else
  ID=-
  echo "dev-sign: WARNING: no code-signing identity \"$ID_NAME\" in the keychain: signing ad-hoc (TCC grants will not survive a rebuild)" >&2
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/dev-sign.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
n=0
for d in "${dirs[@]}"; do
  for b in "${BINS[@]}"; do
    f="$d/$b"
    [ -f "$f" ] && [ ! -L "$f" ] || continue
    args=(--force --sign "$ID" --identifier "$PREFIX.$b")
    # keep what the binary carries: hardened runtime and entitlements (linker-signed builds have none)
    # (the helper always, with library validation: its grant must not be reachable through
    # DYLD_INSERT_LIBRARIES; the controller always too: the helper runs only for a parent with this
    # identifier, the runtime and library validation, and it gets the
    # release entitlements when it carries none, as package.sh signs it)
    if [ "$b" = vmmate-volumes ] || [ "$b" = vmmate ]; then
      args+=(--options runtime,library)
    elif codesign -dvv "$f" 2>&1 | grep -q '^CodeDirectory .*flags=0x[0-9a-f]*(.*runtime'; then
      args+=(--options runtime)
    fi
    ent="$tmp/$b.plist"
    if codesign -d --entitlements - --xml "$f" 2>/dev/null > "$ent" && [ -s "$ent" ]; then
      :
    elif [ "$b" = vmmate ]; then
      cp "$ROOT/crates/vmmate/release-entitlements.plist" "$ent"
    else
      rm -f "$ent"
    fi
    if [ "$b" = vmmate ]; then
      # get-task-allow only on request: a debuggable controller can be taken over by any same-user
      # process (Developer Mode), and the helper trusts the controller
      plutil -remove com.apple.security.get-task-allow "$ent" 2>/dev/null || true
      [ $DEBUGGABLE = 0 ] || plutil -insert com.apple.security.get-task-allow -bool YES "$ent"
    fi
    [ -s "$ent" ] && args+=(--entitlements "$ent")
    codesign "${args[@]}" "$f"
    n=$((n + 1))
  done
done
echo "dev-sign: signed $n binaries with ${ID/#-/ad-hoc}"
[ $DEBUGGABLE = 0 ] || echo "dev-sign: vmmate is debuggable (get-task-allow): environments on an external volume (VMMATE_XVOL) are refused until a run without --debuggable" >&2
