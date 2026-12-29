#!/usr/bin/env bash
# The W2 probe exe: builds vmmate_d3d.dll for i686 with --features w64-mock (the
# in-process stand-in for the native D3D provider, never in a shipped build) into its own target dir,
# builds tests/w64face-probe/probe.c with the i686 mingw gcc, and runs it under wine32 with
# VMMATE_D3D_WOW64_NATIVE=1: exports by name, a native device through D3D11CreateDevice, calls through
# the face vtables with esp measured, inline AddRef/Release, a Detours trampoline and a vtable swap.
# Prints the probe's "W64PROBE PASS checks=N fails=0" line; exit 0 on PASS.
# Usage: scripts/w64face-probe.sh [winprefix]
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
T="${CARGO_TARGET_DIR:-$ROOT/target}/w64probe"
PFX=${1:-$T/wineprefix}
# Linux's i686 mingw libgcc_eh is DWARF and defines _Unwind_Resume, which src/d3d9/mod.rs also stubs for
# the Mac's SJLJ toolchain: this test-only build allows the duplicate (the shipped DLL is built on the Mac).
(cd "$ROOT" && RUSTFLAGS="-C link-arg=-Wl,--allow-multiple-definition" CARGO_TARGET_DIR="$T" cargo build -q --release -p vmmate-d3d --target i686-pc-windows-gnu --features w64-mock 2>&1 \
  | { grep -v -e 'warning: resolving _' -e 'stdcall-fixup' -e 'linker stderr' -e 'linker_messages' -e '^ *|$' -e '^ *= note' >&2 || true; })
D="$T/probe"
mkdir -p "$D" "$PFX"
cp "$T/i686-pc-windows-gnu/release/vmmate_d3d.dll" "$D/"
i686-w64-mingw32-gcc -O1 -Wall -o "$D/probe.exe" "$ROOT/tests/w64face-probe/probe.c"
cd "$D"
WINEPREFIX="$PFX" WINEDEBUG=-all VMMATE_D3D_WOW64_NATIVE=1 timeout 300 wine probe.exe 2>"$D/stderr.log" | tee "$D/stdout.log"
grep -q '^W64PROBE PASS' "$D/stdout.log"
