#!/usr/bin/env bash
# Compile-cache oracle under Linux Wine (block DC1): tools/cachecheck.c over tests/hlsl, run with
# the cache off (Wine's compiler through the front), cold (empty cache) and warm (the cache cold
# filled). The bar: every compile line identical in all three, and inval/threads PASS in each.
#
#   tools/cachecheck.sh <module dir>    a <out>/<module> dir that scripts/d3dcompiler-linux-wt.sh
#                                       made (bin/ holds the front, the Rust DLL and Wine's copy)
# ARCH=i686 for the 32-bit build (the module dir of an ARCH=i686 run).
set -euo pipefail
W=$(cd "${1:?usage: cachecheck.sh <module dir>}" && pwd)
HERE=$(cd "$(dirname "$0")" && pwd)
m=$(basename "$W")
if [ "${ARCH:-x86_64}" = i686 ]; then
    CC=i686-w64-mingw32-gcc WINE64=${WINE64:-/usr/lib/wine/wine}
else
    CC=x86_64-w64-mingw32-gcc WINE64=${WINE64:-/usr/lib/wine/wine64}
fi
lib=-ld3dcompiler
[ "$m" = d3dcompiler_43 ] && lib=-ld3dcompiler_43
$CC -O1 -DCOBJMACROS -o "$W/bin/cachecheck.exe" "$HERE/cachecheck.c" $lib
rm -rf "$W/cc" && mkdir -p "$W/cc" && cp "$HERE/../tests/hlsl/"* "$W/cc/"
winpath() { echo "Z:$1" | tr / '\\'; }
files=$(cd "$W/cc" && ls *.hlsl)
export WINEPREFIX=${WINEPREFIX:-$W/../pfx} WINEDEBUG=${WINEDEBUG:--all}
rm -rf "$W/cc-cache"
for mode in off cold warm; do
    sw=()
    [ "$mode" != off ] && sw=(VMMATE_D3DCOMPILER=1 VMMATE_D3DCOMPILER_CACHE=1 VMMATE_D3DCOMPILER_CACHE_STATS=1
        "VMMATE_D3DCOMPILER_CACHE_DIR=$(winpath "$W/cc-cache")")
    run() { ( cd "$W/bin" && env "${sw[@]}" WINEDLLOVERRIDES="$m=n,b" timeout 600 "$WINE64" cachecheck.exe "$@" ); }
    # shellcheck disable=SC2086
    run corpus "$(winpath "$W/cc")" $files > "$W/cc-$mode.txt" 2> "$W/cc-$mode.err" || true
    rm -rf "$W/cc-inval-$mode"
    run inval "$(winpath "$W/cc-inval-$mode")" > "$W/cc-inval-$mode.txt" 2>> "$W/cc-$mode.err" || true
    run threads "$(winpath "$W/cc")" ps_tex.hlsl > "$W/cc-threads-$mode.txt" 2>> "$W/cc-$mode.err" || true
    tr -d '\r' < "$W/cc-$mode.txt" > "$W/cc-$mode.lf"
    echo "$m $mode: $(grep -c . "$W/cc-$mode.lf") compiles, $(grep -c 'hr=00000000' "$W/cc-$mode.lf") ok;" \
        "inval $(grep -c PASS "$W/cc-inval-$mode.txt") pass $(grep -c FAIL "$W/cc-inval-$mode.txt") fail;" \
        "threads $(grep -c PASS "$W/cc-threads-$mode.txt") pass $(grep -c FAIL "$W/cc-threads-$mode.txt") fail;" \
        "$(grep -a '^d3dc-cache:' "$W/cc-$mode.err" | tail -1 | tr -d '\r')"
done
for mode in cold warm; do
    if cmp -s "$W/cc-off.lf" "$W/cc-$mode.lf"; then
        echo "$m $mode: identical to off"
    else
        echo "$m $mode: DIFFERS from off"
        diff "$W/cc-off.lf" "$W/cc-$mode.lf" | head -10
    fi
done
