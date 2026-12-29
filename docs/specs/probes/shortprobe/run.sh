#!/bin/sh
# shortprobe: the 8.3 names a Wine engine gives three folders of a fresh prefix, and whether
# Windows' usual short form PROGRA~1 resolves (controller-short-names.md SN-1, SN-2).
# Usage: run.sh <wine> <wineserver>   (a throwaway prefix under $TMPDIR; prints the probe record)
set -eu
WINE=$1
WINESERVER=$2
HERE=$(cd "$(dirname "$0")" && pwd)
P=$(mktemp -d "${TMPDIR:-/tmp}/shortprobe.XXXXXX")
unset TMPDIR
export WINEPREFIX="$P" WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml="
"$WINE" wineboot -i >/dev/null 2>&1 </dev/null
"$WINESERVER" -w
cp "$HERE/probe.bat" "$P/drive_c/probe.bat"
echo "# shortprobe 2; $("$WINE" --version 2>/dev/null </dev/null)"
"$WINE" cmd /c 'C:\probe.bat' 2>/dev/null </dev/null | tr -d '\r'
"$WINESERVER" -k 2>/dev/null || true
rm -rf "$P"
