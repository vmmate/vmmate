#!/usr/bin/env bash
# patches-arm64/0012's fallback: with VMMATE_PAGE_4K=1, a loader without the
# cross-architecture entitlement must stay at 16 KiB pages instead of re-executing into a 4 KiB
# exec that the kernel kills (exit 137). The test makes a `cp -c` copy of a native arm64 engine,
# re-signs the copy's loader bundle ad hoc (no entitlements, no profile), runs `wine --version`
# with the 4K key set, expects exit 0 and the one-line notice, then deletes the copy. The original
# engine is only read. With an entitled engine it also checks the key keeps working there.
#
# Usage: scripts/arm64-4k-fallback-test.sh <engine dir, e.g. ~/.vmmate/engines/wine-arm64x-wow-dev>
set -euo pipefail
E=$(cd "${1:?engine dir}" && pwd)
W="$E/Wine.app/Contents/Resources/wine"
[ -d "$W/lib/wine/aarch64-unix/wine.app" ] || { echo "no bundled arm64 loader in $E" >&2; exit 2; }
T=$(mktemp -d "${TMPDIR:-/tmp}/vmm-4k-fallback.XXXXXX")
trap 'rm -rf "$T"' EXIT
cp -cR "$E/Wine.app" "$T/Wine.app"
B="$T/Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine.app"
rm -f "$B/Contents/embedded.provisionprofile"
codesign -s - -f "$B" 2>/dev/null
fail=0
out=$(VMMATE_PAGE_4K=1 "$T/Wine.app/Contents/Resources/wine/bin/wine" --version 2>&1) && rc=0 || rc=$?
if [ "$rc" = 0 ] && grep -q "no cross-architecture entitlement, staying at 16 KiB pages" <<<"$out"; then
  echo "PASS  ad hoc loader with VMMATE_PAGE_4K=1: stays at 16 KiB ($(grep -v VMMATE <<<"$out" | head -1))"
else
  echo "FAIL  ad hoc loader with VMMATE_PAGE_4K=1: exit $rc: $out"; fail=1
fi
if codesign -d --entitlements - "$W/lib/wine/aarch64-unix/wine.app" 2>/dev/null | grep -q cross-architecture-support; then
  out=$(VMMATE_PAGE_4K=1 "$W/bin/wine" --version 2>&1) && rc=0 || rc=$?
  if [ "$rc" = 0 ] && ! grep -q "staying at 16 KiB" <<<"$out"; then
    echo "PASS  entitled loader with VMMATE_PAGE_4K=1: re-exec taken ($(head -1 <<<"$out"))"
  else
    echo "FAIL  entitled loader with VMMATE_PAGE_4K=1: exit $rc: $out"; fail=1
  fi
fi
exit $fail
