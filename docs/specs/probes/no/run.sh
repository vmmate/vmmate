#!/bin/sh
# nprobe: the Windows probe for section N (d3d9-tables-n.md; windows-probes-no.md WP-40 to WP-44), built for x86-64
# and x86 and run once per architecture on an engine. Needs x86_64-w64-mingw32-gcc and i686-w64-mingw32-gcc, and
# a display for the engine. On Windows the two .exe files are run as they are: nprobe64.exe > nprobe-x86_64.txt.
# Usage: run.sh <wine> <wineserver> [out dir]      (NPROBE_LIMIT: seconds per architecture, default 1200)
set -eu
WINE=$1
WINESERVER=$2
HERE=$(cd "$(dirname "$0")" && pwd)
P=$(mktemp -d)
OUT=${3:-$P}
LIMIT=${NPROBE_LIMIT:-1200}
unset TMPDIR
export WINEPREFIX="$P/pfx" WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml="
for a in x86_64:64 i686:32; do
  t=${a%%:*} b=${a#*:}
  $t-w64-mingw32-gcc -Wall -O1 -static -o "$P/nprobe$b.exe" "$HERE/nprobe.c" -ld3d9 -lgdi32 -luser32 -lversion
done
"$WINE" wineboot -i >/dev/null 2>&1 </dev/null
"$WINESERVER" -w
for a in x86_64:64 i686:32; do
  t=${a%%:*} b=${a#*:}
  (cd "$P" && timeout "$LIMIT" "$WINE" "./nprobe$b.exe" 2>/dev/null </dev/null | tr -d '\r' > "$OUT/nprobe-$t.txt") || echo "nprobe$b exit $?"
  echo "nprobe$b: $(wc -l < "$OUT/nprobe-$t.txt") lines, last: $(tail -n 1 "$OUT/nprobe-$t.txt")"
done
"$WINESERVER" -k 2>/dev/null || true
[ "$OUT" = "$P" ] || rm -rf "$P"
