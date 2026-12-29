#!/usr/bin/env bash
# Sign every Mach-O in an engine (design "Engine signing") with the hardened
# runtime. Libraries (third-party dylibs, Wine's unix .so modules, winemagic.so) are signed
# first, then the executables (wine loaders, build tools), which also get the
# entitlements in engine/entitlements.plist and nothing else:
#   com.apple.security.cs.allow-unsigned-executable-memory
#   com.apple.security.cs.disable-executable-page-protection
#   com.apple.security.cs.disable-library-validation
# Entitlements only take effect on a main executable, so libraries carry none. bin/wineserver gets
# the hardened runtime and no entitlements (the URL broker's strong pin, docs/designs/url-broker.md
# §14), so library validation stays on for it: it must link only /usr/lib and
# /System/Library libraries, which is checked before it is signed.
#
# Usage: scripts/sign-engine.sh <Wine.app> [identity]   sign (default identity "-" = ad-hoc;
#                                                         a Developer ID name also gets --timestamp)
#        scripts/sign-engine.sh --verify <Wine.app>      check every Mach-O: valid signature,
#                                                         flags=0x10000(runtime), executables with
#                                                         exactly the three entitlements
#                                                         (wineserver: none)
#        scripts/sign-engine.sh --selftest               dry run on a fake engine: records the
#                                                         codesign calls, signs nothing (its runs use
#                                                         the internal --selftest-run)
# Signing rewrites the files: run engine_warm on the engine afterwards (Rosetta cache).
# Native arm64 engines (a user copy of vmmate.app's engine) take the ad hoc mode below instead.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ENT="$ROOT/engine/entitlements.plist"
# the selftest's dry run: codesign calls are appended to this file, never run; each Mach-O's
# libraries come from <file>.deps instead of otool -L (verification is skipped). Honoured only for the
# selftest's own runs (--selftest-run): anywhere else it is refused, so a stray
# variable can never turn a release signing into a no-op.
DRY=${SIGN_ENGINE_DRY_RUN:-}
if [ -n "$DRY" ] || [ "${1:-}" = "--selftest-run" ]; then
  [ -n "$DRY" ] && [ "${1:-}" = "--selftest-run" ] || { echo "SIGN_ENGINE_DRY_RUN is for --selftest only" >&2; exit 2; }
  shift
fi
cs() { if [ -n "$DRY" ]; then echo "codesign $*" >> "$DRY"; else codesign "$@"; fi; }
deps() { if [ -n "$DRY" ]; then cat "$1.deps"; else otool -L "$1" | tail -n +2 | awk '{print $1}'; fi; }
is_wineserver() { case "$1" in */bin/wineserver) return 0 ;; *) return 1 ;; esac; }

if [ "${1:-}" = "--selftest" ]; then
  T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
  W="$T/Wine.app/Contents/Resources/wine"
  mkdir -p "$W/bin" "$W/lib/wine/aarch64-unix"
  # thin 64-bit Mach-O headers: arm64, filetype 2 (MH_EXECUTE) or 6 (MH_DYLIB)
  macho() { printf '\xcf\xfa\xed\xfe\x0c\x00\x00\x01\x00\x00\x00\x00'"$2"'\x00\x00\x00' > "$1"; }
  macho "$W/bin/wineserver" '\x02'; macho "$W/bin/wine" '\x02'; macho "$W/lib/wine/aarch64-unix/ntdll.so" '\x06'
  printf '/usr/lib/libSystem.B.dylib\n/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation\n' > "$W/bin/wineserver.deps"
  fail() { echo "sign-engine selftest FAILED: $*" >&2; exit 1; }
  # the dry-run variable outside the selftest is refused, and nothing is signed
  if SIGN_ENGINE_DRY_RUN="$T/log" "$0" "$T/Wine.app" > /dev/null 2>&1; then fail "SIGN_ENGINE_DRY_RUN honoured outside --selftest"; fi
  [ ! -s "$T/log" ] || fail "a refused dry run recorded codesign calls"
  if "$0" --selftest-run "$T/Wine.app" > /dev/null 2>&1; then fail "--selftest-run accepted without its log"; fi
  SIGN_ENGINE_DRY_RUN="$T/log" "$0" --selftest-run "$T/Wine.app" > /dev/null || fail "dry run exited $?"
  ws=$(grep '/bin/wineserver$' "$T/log") || fail "wineserver not signed"
  case "$ws" in *"--options runtime"*) ;; *) fail "wineserver without the hardened runtime: $ws" ;; esac
  case "$ws" in *--entitlements*) fail "wineserver with entitlements: $ws" ;; esac
  grep '/bin/wine$' "$T/log" | grep -q -- "--options runtime .*--entitlements $ENT" || fail "wine without its entitlements"
  [ "$(grep -n 'ntdll.so$' "$T/log" | cut -d: -f1)" -lt "$(grep -n '/bin/wine$' "$T/log" | cut -d: -f1)" ] || fail "a library signed after an executable"
  # a wineserver that links a non-system library is refused before anything signs it
  echo /opt/homebrew/lib/libintl.8.dylib >> "$W/bin/wineserver.deps"
  : > "$T/log"
  if SIGN_ENGINE_DRY_RUN="$T/log" "$0" --selftest-run "$T/Wine.app" > /dev/null 2>&1; then fail "a non-system library was accepted"; fi
  ! grep -q '/bin/wineserver$' "$T/log" || fail "wineserver signed despite a non-system library"
  # ... and so is one whose libraries cannot be listed
  rm "$W/bin/wineserver.deps"
  : > "$T/log"
  if SIGN_ENGINE_DRY_RUN="$T/log" "$0" --selftest-run "$T/Wine.app" > /dev/null 2>&1; then fail "an unlisted wineserver was accepted"; fi
  ! grep -q '/bin/wineserver$' "$T/log" || fail "wineserver signed without its library list"
  echo "sign-engine selftest ok"
  exit 0
fi

VERIFY=0
if [ "${1:-}" = "--verify" ]; then VERIFY=1; shift; fi
APP=${1:?usage: sign-engine.sh [--verify] <Wine.app> [identity]}
ID=${2:--}
[ -d "$APP/Contents/Resources/wine" ] || { echo "not an engine: $APP" >&2; exit 2; }
APP=$(cd "$APP" && pwd)

LIST=$(mktemp); trap 'rm -f "$LIST"' EXIT
python3 -I "$(dirname "$0")/engine-macho.py" "$APP" > "$LIST"   # next to this script (repo, source drop, app)
n=$(wc -l < "$LIST" | tr -d ' ')
[ "$n" -gt 0 ] || { echo "no Mach-O files under $APP" >&2; exit 1; }

# Native arm64 engines (manifest "arch": "arm64"): the user-copy mode
# (docs/designs/packaging.md "Replacing a library in the engine"). A copy of vmmate.app's
# engine with a library replaced by the user is re-signed ad hoc, without the hardened runtime
# (so library validation does not reject the user's library and Windows code runs from file
# mappings) and without entitlements: an ad hoc signature cannot carry the loader's
# cross-architecture entitlement, so the loader bundle's provisioning profile is removed too.
# Such an engine runs native arm64 and x86-64 programs; it has no hardware TSO, no 4 KiB pages
# and no 32-bit (WoW64) programs.
if grep -Eq '"arch": ?"arm64"' "$APP/Contents/Resources/vmmate-engine.json" 2>/dev/null; then
  LOADER="$APP/Contents/Resources/wine/lib/wine/aarch64-unix/wine.app"
  if [ "$VERIFY" = 0 ]; then
    [ "$ID" = "-" ] || { echo "arm64 engines are re-signed ad hoc only (identity '-'): the Developer ID path is scripts/package.sh" >&2; exit 2; }
    rm -f "$LOADER/Contents/embedded.provisionprofile"
    # Without the entitlement a 4 KiB-page re-exec (patches-arm64/0012) is SIGKILLed at exec
    # instead of falling back (measured 2026-10-16), so the copy's manifest drops VMMATE_PAGE_4K.
    python3 -I - "$APP/Contents/Resources/vmmate-engine.json" <<'PY'
import json, sys
p = sys.argv[1]
m = json.load(open(p))
if (m.get("env") or {}).pop("VMMATE_PAGE_4K", None) is not None:
    m["user_copy"] = "ad hoc re-signed by sign-engine.sh: no cross-architecture entitlement (16 KiB pages, no hardware TSO, no 32-bit programs)"
    json.dump(m, open(p, "w"))
    print("manifest: VMMATE_PAGE_4K removed (needs the entitlement)")
PY
    for kind in lib exe; do
      while IFS=$'\t' read -r k rel; do
        [ "$k" = "$kind" ] || continue
        case "$rel" in */wine.app/Contents/MacOS/wine) continue ;; esac
        codesign --force --sign - --timestamp=none "$APP/$rel" 2>/dev/null \
          || { echo "codesign failed: $rel" >&2; codesign --force --sign - --timestamp=none "$APP/$rel"; exit 1; }
      done < "$LIST"
    done
    [ -d "$LOADER" ] && codesign --force --sign - --timestamp=none "$LOADER"
    echo "signed $n Mach-O files ad hoc (arm64 user copy: no hardened runtime, no entitlements)"
  fi
  bad=0
  while IFS=$'\t' read -r k rel; do
    f="$APP/$rel"
    codesign --verify --strict "$f" 2>/dev/null || { echo "BAD signature: $rel" >&2; bad=1; continue; }
    got=$(codesign -d --entitlements - --xml "$f" 2>/dev/null \
          | python3 -I -c 'import plistlib,sys; d=sys.stdin.buffer.read(); print(" ".join(sorted(plistlib.loads(d))) if d.strip() else "")')
    [ -z "$got" ] || { echo "BAD entitlements on $rel (an ad hoc copy must have none): '$got'" >&2; bad=1; }
  done < "$LIST"
  if [ -d "$LOADER" ]; then
    codesign --verify --strict "$LOADER" 2>/dev/null || { echo "BAD loader bundle signature" >&2; bad=1; }
    [ ! -e "$LOADER/Contents/embedded.provisionprofile" ] || { echo "BAD loader bundle still embeds a provisioning profile" >&2; bad=1; }
  fi
  [ "$bad" = 0 ] || { echo "engine signature check FAILED" >&2; exit 1; }
  echo "verified $n Mach-O files: ad hoc, no entitlements (no hardware TSO, 16 KiB pages, no 32-bit programs)"
  exit 0
fi

if [ "$VERIFY" = 0 ]; then
  ts=(--timestamp=none); [ "$ID" = "-" ] || ts=(--timestamp)
  # Inside-out: every library before any executable.
  for kind in lib exe; do
    while IFS=$'\t' read -r k rel; do
      [ "$k" = "$kind" ] || continue
      extra=(); [ "$kind" = exe ] && extra=(--entitlements "$ENT")
      if is_wineserver "$rel"; then
        extra=()
        libs=$(deps "$APP/$rel") || { echo "cannot list the libraries of $rel" >&2; exit 1; }
        if printf '%s\n' "$libs" | grep -Ev '^/(usr/lib|System/Library)/' >&2; then
          echo "$rel links a non-system library (above): library validation would refuse it" >&2
          exit 1
        fi
      fi
      cs --force --sign "$ID" --options runtime "${ts[@]}" ${extra[@]+"${extra[@]}"} "$APP/$rel" 2>/dev/null \
        || { echo "codesign failed: $rel" >&2; cs --force --sign "$ID" --options runtime "${ts[@]}" ${extra[@]+"${extra[@]}"} "$APP/$rel"; exit 1; }
    done < "$LIST"
  done
  echo "signed $n Mach-O files ($(grep -c '^exe' "$LIST") executables) with identity '$ID'"
  [ -z "$DRY" ] || { echo "dry run: nothing signed, verification skipped"; exit 0; }
fi

# Verify (always, after signing too).
want=$(plutil -convert json -o - "$ENT" | python3 -I -c 'import json,sys; print(" ".join(sorted(json.load(sys.stdin))))')
bad=0
while IFS=$'\t' read -r k rel; do
  f="$APP/$rel"
  if ! codesign --verify --strict "$f" 2>/dev/null; then echo "BAD signature: $rel" >&2; bad=1; continue; fi
  # flags=0x10000(runtime) with a Developer ID, 0x10002(adhoc,runtime) ad-hoc: the runtime bit.
  flags=$(codesign -dv "$f" 2>&1 | sed -n 's/.*flags=\(0x[0-9a-f]*\).*/\1/p' | head -1)
  (( ${flags:-0} & 0x10000 )) || { echo "BAD no hardened runtime (flags=${flags:-none}): $rel" >&2; bad=1; }
  got=$(codesign -d --entitlements - --xml "$f" 2>/dev/null \
        | python3 -I -c 'import plistlib,sys; d=sys.stdin.buffer.read(); print(" ".join(sorted(plistlib.loads(d))) if d.strip() else "")')
  if is_wineserver "$rel"; then
    [ -z "$got" ] || { echo "BAD wineserver with entitlements (it must have none): '$got'" >&2; bad=1; }
  elif [ "$k" = exe ]; then
    [ "$got" = "$want" ] || { echo "BAD entitlements on $rel: '$got'" >&2; bad=1; }
  else
    [ -z "$got" ] || { echo "BAD library with entitlements: $rel: '$got'" >&2; bad=1; }
  fi
done < "$LIST"
[ "$bad" = 0 ] || { echo "engine signature check FAILED" >&2; exit 1; }
echo "verified $n Mach-O files: hardened runtime; executables carry exactly: $want (wineserver: none)"
