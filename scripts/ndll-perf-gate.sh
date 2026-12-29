#!/usr/bin/env bash
# ndll-perf-gate.sh: the native-DLL perf rule (a native replacement is never
# slower than emulation; docs/designs/native-dlls.md 6.2) on this tree's i386 emulator, plus the
# `x86smc` probe on this tree's x64 and i386 emulators.
#
# A gate-private copy of the reference native engine (cp -c of ~/.vmmate/engines/wine-arm64x-wow-ref1,
# override VMMATE_NDLL_PERF_REF) gets this tree's x64 and i386 emulators (PE shims + emulator) and
# the LGPL provider through crates/vmmate-xtajit/build.sh (wow and x64), and engine-probes'
# `ndllperf` and `x86smc` (rewritten code, FlushInstructionCache with size 0) run in a private home
# whose base is a copy of the reference base (win64-ref1, override VMMATE_NDLL_PERF_BASE) so an
# emulator crash fails the gate before an engine build. The engine copy is cached under
# ~/.vmmate/cache/ndll-gate, keyed by the hash of what was installed, so an unchanged emulator
# costs only the probes (~1 min).
#
# Needs the configured WoW64 Wine tree the shim links against (VMMATE_NDLL_PERF_WINE_BUILD /
# _WINE_SRC, default ~/.vmmate/wine-ref): without it, or without the reference engine
# or base, it says FAIL and exits 1.
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# real paths: ~/.vmmate may be a link, and the sandbox grants the paths it is given
DATA=$(cd "$HOME/.vmmate" 2>/dev/null && pwd -P) || DATA=$HOME/.vmmate
REF=${VMMATE_NDLL_PERF_REF:-$DATA/engines/${VMMATE_GATE_ENGINE:-wine-arm64x-wow-ref1}}
BASE=${VMMATE_NDLL_PERF_BASE:-${VMMATE_GATE_BASE:-win64-ref1}}
WB=${VMMATE_NDLL_PERF_WINE_BUILD:-$DATA/wine-ref/build}
WS=${VMMATE_NDLL_PERF_WINE_SRC:-$DATA/wine-ref/cx/sources/wine}
CACHE=$DATA/cache/ndll-gate
missing=0
for need in "$REF/Wine.app" "$DATA/bases/$BASE" "$WB/tools/winegcc/winegcc" "$WS/include"; do
  if [ ! -e "$need" ]; then echo "FAIL  ndll perf: $need missing"; missing=1; fi
done
if [ "$missing" -ne 0 ]; then
  echo "set VMMATE_NDLL_PERF_REF, VMMATE_NDLL_PERF_BASE, VMMATE_NDLL_PERF_WINE_BUILD, VMMATE_NDLL_PERF_WINE_SRC"
  exit 1
fi
mkdir -p "$CACHE"
# build into a scratch lib dir first: the key is the hash of what would be installed
stage=$(mktemp -d "$CACHE/stage.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/aarch64-windows" "$stage/aarch64-unix"
"$ROOT/crates/vmmate-xtajit/build.sh" wow "$WB" "$WS" "$stage" >/dev/null
"$ROOT/crates/vmmate-xtajit/build.sh" "$WB" "$WS" "$stage" >/dev/null
key=$( (echo "$REF"; cd "$stage" && find . -type f | sort | xargs shasum -a 256) | shasum -a 256 | cut -c1-16)
eng="$CACHE/engine-$key"
if [ ! -d "$eng/Wine.app" ]; then
  for old in "$CACHE"/engine-*; do [ -d "$old" ] && rm -rf "$old"; done
  cp -cR "$REF" "$eng.tmp"
  cp "$stage"/aarch64-windows/* "$eng.tmp/Wine.app/Contents/Resources/wine/lib/wine/aarch64-windows/"
  cp "$stage"/aarch64-unix/* "$eng.tmp/Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/"
  mv "$eng.tmp" "$eng"
fi
home="$CACHE/home"
if [ ! -d "$home/bases/$BASE" ]; then
  mkdir -p "$home/bases"
  cp -cR "$DATA/bases/$BASE" "$home/bases/$BASE"
fi
VMMATE_HOME="$home" VMMATE_WINE_APP="$eng/Wine.app" \
  python3 -I "$ROOT/scripts/engine-probes.py" --base "$BASE" --only ndllperf,x86smc
