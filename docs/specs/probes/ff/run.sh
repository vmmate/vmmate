#!/bin/sh
# ffprobe and resprobe: fixed-function choices (d3d9-tables.md section K, windows-probes.md WP-18 and WP-19),
# lock regions, ATI1N/ATI2N pitch and DirectDraw cube face sets (section L, WP-28). Needs
# x86_64-w64-mingw32-gcc and i686-w64-mingw32-gcc, and a display for the engine.
# Usage: run.sh <wine> <wineserver> [out dir]
set -eu
WINE=$1
WINESERVER=$2
HERE=$(cd "$(dirname "$0")" && pwd)
P=$(mktemp -d)
OUT=${3:-$P}
unset TMPDIR
export WINEPREFIX="$P/pfx" WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml="
for a in x86_64:64 i686:32; do
  t=${a%%:*} b=${a#*:}
  for p in ffprobe resprobe; do
    $t-w64-mingw32-gcc -O1 -static-libgcc -o "$P/$p$b.exe" "$HERE/$p.c" -ld3d9 -lddraw -ldxguid
  done
done
"$WINE" wineboot -i >/dev/null 2>&1 </dev/null
"$WINESERVER" -w
for b in 64 32; do
  for p in ffprobe resprobe; do
    (cd "$P" && "$WINE" "./$p$b.exe" 2>/dev/null </dev/null | tr -d '\r' > "$OUT/$p$b.txt") || echo "$p$b exit $?"
    echo "$p$b: $(wc -l < "$OUT/$p$b.txt") lines"
  done
done
"$WINESERVER" -k 2>/dev/null || true
[ "$OUT" = "$P" ] || rm -rf "$P"
