#!/usr/bin/env bash
# d3d-exports-test.sh: vmmate's Direct3D forwarders (d3d12, d3d11, dxgi, d3d9, d3d8, ddraw) under this
# machine's Wine as titles that import by ordinal see them:
#   1. scripts/check-d3d-exports.py on the built DLLs (Windows 11's ordinals and names)
#   2. tests/engine/d3dords.c: every ordinal of that table resolves to its name; the new exports called
#   3. tests/engine/d3d12ords.c: every d3d12 export called by ordinal (VMMATE_D3D12=vmmate)
# both built with mingw-w64 and run beside the forwarders, vmmate_d3d.dll and Wine's own d3d9/d3d8/ddraw
# copied in as *_wine.dll (what the controller does), WINEDLLOVERRIDES =n for the forwarders.
#   scripts/d3d-exports-test.sh [x86_64]   after scripts/build-d3d.sh; honours CARGO_TARGET_DIR
# Ends "D3D EXPORTS PASS" or "D3D EXPORTS FAIL". x86_64 only: Ubuntu's i686 mingw-w64 cannot link
# vmmate_d3d.dll (scripts/linux-pregate.sh); check.sh runs step 1 on the Mac's i686 build.
set -uo pipefail
ARCH=${1:-x86_64}
[ "$ARCH" = x86_64 ] || { echo "arch must be x86_64" >&2; exit 2; }
ROOT=$(cd "$(dirname "$0")/.." && pwd)
REL="${CARGO_TARGET_DIR:-$ROOT/target}/$ARCH-pc-windows-gnu/release"
FW="d3d12 d3d11 dxgi d3d9 d3d8 ddraw"
for f in $FW vmmate_d3d; do
  [ -f "$REL/$f.dll" ] || { echo "no $REL/$f.dll (run scripts/build-d3d.sh $ARCH)"; echo "D3D EXPORTS FAIL"; exit 1; }
done
WINEPE=$(dirname "$(command -v wine)")/../lib/x86_64-linux-gnu/wine/x86_64-windows
[ -d "$WINEPE" ] || WINEPE=/usr/lib/x86_64-linux-gnu/wine/x86_64-windows
T=$(mktemp -d "${TMPDIR:-/tmp}/d3d-exports.XXXXXX")
trap 'WINEPREFIX="$T/prefix" wineserver -k 2>/dev/null; rm -rf "$T"' EXIT
rc=0
python3 -I "$ROOT/scripts/check-d3d-exports.py" "$REL" || rc=1
mkdir -p "$T/app"
for f in $FW vmmate_d3d; do cp "$REL/$f.dll" "$T/app/"; done
for f in d3d9 d3d8 ddraw; do cp "$WINEPE/$f.dll" "$T/app/${f}_wine.dll" || rc=1; done
python3 -I "$ROOT/scripts/check-d3d-exports.py" --table >"$T/app/table.txt"
run_wine() {
  local label=$1 exe=$2 req=$3
  shift 3
  (
    cd "$T/app" || exit 1
    export WINEPREFIX="$T/prefix" WINEDEBUG=-all \
      WINEDLLOVERRIDES="d3d12,d3d11,dxgi,d3d9,d3d8,ddraw=n" VMMATE_D3D12=vmmate
    if [ "$req" = unset ]; then
      unset VMMATE_D3D11_REQUIRE_EXECUTOR
    elif [ -n "$req" ]; then
      export VMMATE_D3D11_REQUIRE_EXECUTOR="$req"
    fi
    timeout 300 wine "./$exe.exe" "$@"
  ) >"$T/$label.log" 2>&1
  local st=$?
  echo "$label: wine exit $st"
  grep -E '^(ok  |FAIL|SKIP|RESULT|[0-9]+ ordinals)' "$T/$label.log" | tr -d '\r'
  if [ "$st" -ne 0 ] || ! grep -q '^RESULT PASS' "$T/$label.log"; then
    rc=1
    tail -20 "$T/$label.log"
  fi
}
for p in d3dords d3d12ords; do
  "$ARCH-w64-mingw32-gcc" -O2 -Wall -Werror -o "$T/app/$p.exe" "$ROOT/tests/engine/$p.c" \
    || { echo "D3D EXPORTS FAIL"; exit 1; }
  if [ "$p" = d3d12ords ]; then
    # Plain Wine has no GPU executor; =0 keeps the S_FALSE probe check and unset
    # exercises the real release default without inheriting any host override.
    run_wine "$p" "$p" 0 table.txt
    run_wine "$p-no-executor" "$p" unset --no-executor
  else
    run_wine "$p" "$p" "" table.txt
  fi
done
[ "$rc" = 0 ] && echo "D3D EXPORTS PASS" || echo "D3D EXPORTS FAIL"
exit $rc
