#!/usr/bin/env bash
# Gate (check.sh): build the winegstreamer.dll forwarders (engine/media/build-forwarders.sh) into a
# temporary directory and check that every name an engine PE module imports from winegstreamer.dll is
# exported by them (engine/media/check-forwarder-imports.py; ir50_32's
# winegstreamer_create_video_decoder aborted every VfW user while the forwarder lacked it).
# Engine: $VMMATE_WINE_APP, else VMMATE_GATE_ENGINE (the train gate's; missing: FAIL), else the reference engine; without
# one the gate says SKIP (exit 0).
# Usage: engine/media/test-forwarders.sh   (needs x86_64/i686-w64-mingw32-gcc and python3)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
APP=${VMMATE_WINE_APP:-$HOME/.vmmate/engines/${VMMATE_GATE_ENGINE:-wine-arm64x-wow-ref1}/Wine.app}
LIB="$APP/Contents/Resources/wine/lib/wine"
[ -d "$LIB/i386-windows" ] || [ -z "${VMMATE_GATE_ENGINE:-}" ] || { echo "FAIL: no WoW64 engine at $APP (VMMATE_GATE_ENGINE)"; exit 1; }
[ -d "$LIB/i386-windows" ] || { echo "SKIP: no WoW64 engine at $APP"; exit 0; }
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
"$HERE/build-forwarders.sh" "$T/x86_64" "$T/i686" >/dev/null
python3 -I "$HERE/check-forwarder-imports.py" "$LIB" "$T/x86_64/winegstreamer.dll" "$T/i686/winegstreamer.dll"
