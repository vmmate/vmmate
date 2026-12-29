#!/usr/bin/env bash
# Builds the W4 engine probe into <dir> (default ~/.vmmate/ndll-probe, internal: an engine process loads the
# provider dylib, so it never lives on the X9): the slot-1 test provider (aarch64 dylib) and probe.exe + w4probe.dll
# (i686, llvm-mingw). Then: scripts/nocrash.sh python3 -I tests/ndll-probe/run.py <engine> <dir>
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
S=$(cd "$(dirname "$0")" && pwd)
O=${1:-$HOME/.vmmate/ndll-probe}
T=${LLVM_MINGW:-$HOME/.vmmate/toolchains/llvm-mingw-20261006}/bin
mkdir -p "$O"
clang -arch arm64 -O2 -Wall -Wextra -dynamiclib -o "$O/libw4probe_provider.dylib" "$S/provider.c"
"$T/i686-w64-mingw32-clang" -O1 -Wall -shared -Wl,--kill-at -o "$O/w4probe.dll" "$S/w4probe.c"
"$T/i686-w64-mingw32-clang" -O1 -Wall -o "$O/probe.exe" "$S/probe.c"
echo "built in $O"
