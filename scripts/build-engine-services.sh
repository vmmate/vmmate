#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Build vmmate's LGPL Windows services for the native arm64 engine (aarch64-pc-windows-gnullvm, the
# pinned llvm-mingw): vmmate-svchost.exe (the service host, crates/vmmate-svchost) and
# vmmate-desktop.exe (the desktop and tray, crates/vmmate-desktop). scripts/package.sh calls it,
# and the engine's LGPL source drop (scripts/engine-source-drop.sh) carries it, so both rebuild
# from the drop the way the release builds them.
# Usage: scripts/build-engine-services.sh    (out: target/aarch64-pc-windows-gnullvm/release/)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${VMM_LLVM_MINGW_BIN:-$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null)} \
  || { echo "build-engine-services: no verified llvm-mingw (engine/install-llvm-mingw.sh)" >&2; exit 1; }
cd "$ROOT"
PATH="$BIN:$PATH" cargo build -q --release --target aarch64-pc-windows-gnullvm -p vmmate-svchost -p vmmate-desktop
