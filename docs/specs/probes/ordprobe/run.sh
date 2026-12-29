#!/usr/bin/env bash
# Override-order probe (LIC4-SPEC; registry-text-scan.md REG-33, REG-34): which load-order strings,
# given through WINEDLLOVERRIDES or the DllOverrides registry key, make Wine load a native DLL.
# Run with the engine's wine and wineserver first on PATH (on the Mac: the reference engine, under
# scripts/nocrash.sh once it is on main). Console programs only: nothing opens a window.
# Output: one line per case on standard output and in $ORDPROBE_DIR/ordprobe-out.txt.
set -u
D=$(cd "$(dirname "$0")" && pwd)
W=${ORDPROBE_DIR:-$HOME/ordprobe}
export WINEPREFIX=$W/pfx WINEDEBUG=-all DISPLAY=
mkdir -p "$W/app"
M=$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin
if [ -n "${PROBE_CC:-}" ]; then CC=$PROBE_CC; LD=
elif [ -x "$M/aarch64-w64-mingw32-clang" ]; then CC=$M/aarch64-w64-mingw32-clang; LD=-Wl,--section-alignment,0x10000
else CC=x86_64-w64-mingw32-gcc; LD=
fi
for n in vmmprobe version; do
    "$CC" -O1 -shared $LD -o "$W/app/$n.dll" "$D/vmmprobe.c" || exit 1
done
"$CC" -O1 $LD -o "$W/app/ordload.exe" "$D/ordload.c" || exit 1
if [ ! -f "$WINEPREFIX/user.reg" ]; then timeout 300 wineboot -i >/dev/null 2>&1; fi
timeout 60 wineserver -w
{
    echo "# wine $(wine --version 2>/dev/null) cc $(basename "$CC")"
    timeout 1800 python3 -I "$D/run.py" "$W"
} | tee "$W/ordprobe-out.txt"
timeout 60 wineserver -k
