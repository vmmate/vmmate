#!/usr/bin/env bash
# Runs Wine's own windowscodecs tests against vmmate's Rust windowscodecs (crates/vmmate-wic, blocks wic1 and
# B11, docs/designs/wic-rust.md) under Linux Wine (x86_64: Ubuntu's wine 9.0), the pattern of
# scripts/oleaut-linux-wt.sh. The Rust DLL is the x86_64-pc-windows-gnu cdylib; a front windowscodecs.dll
# forwards the served exports to it and the rest to Wine's own copy, renamed windowscodecs_wine.dll, all
# beside the test programs (DllOverrides windowscodecs=n,b).
#
#   scripts/wic-linux-wt.sh <wine-source-dir> [out-dir] [tests...]
#
# Units are Wine's tests, or ours under tests/engine/wic/ (metaswitch: Wine's registry after a wic2 run; encfallback: the encoder handoff to Wine's
# encoder, frame QueryInterface, streamed TIFF frames). Each test runs in four modes: kill (VMMATE_WINDOWSCODECS_WINE=*: every export Wine's), wic
# (VMMATE_WIC=1: our wic1 classes), wic2 (VMMATE_WIC=1 VMMATE_WIC2=1: B11's classes too) and guard (VMMATE_WIC_GUARD=1: the guard-only
# level). The module serves a process only when its switch reaches it, so each run must write the level
# its mode asks for into the VMMATE_MODSTATS directory (windowscodecs-<face>-<pid>.level), and wic and wic2 must also show Rust
# calls in their modstats ("rust 0" there means Wine was compared with Wine); otherwise the script exits 1. The guard mode
# needs no Rust call: a unit that never asks for the factory or a guarded class is Wine's at that level by design. Logs: <out-dir>/<mode>_<test>.log. Needs mingw-w64,
# wine64, rustup target x86_64-pc-windows-gnu. An oracle diff on x86_64, not the engine.
set -euo pipefail
WINE_SRC=${1:?usage: wic-linux-wt.sh <wine-source-dir> [out-dir] [tests...]}
OUT=${2:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/b11/linux-wt}
shift $(( $# >= 2 ? 2 : 1 ))
TESTS=("${@:-bitmap bmpformat converter gifformat icoformat info jpegformat metadata palette pngformat propertybag stream tiffformat encfallback metaswitch}")
read -r -a TESTS <<< "${TESTS[*]}"
read -r -a MODES <<< "${MODES:-kill wic wic2 guard}"
FAILED=0
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TRIPLE=x86_64-pc-windows-gnu
WINE64=${WINE64:-/usr/lib/wine/wine64}
WINE_DLL=${WINE_DLL:-/usr/lib/x86_64-linux-gnu/wine/x86_64-windows/windowscodecs.dll}
CC=x86_64-w64-mingw32-gcc
mkdir -p "$OUT/inc/wine" "$OUT/bin"
cd "$OUT"

( cd "$ROOT" && cargo rustc -q -p vmmate-wic --release --target $TRIPLE --crate-type cdylib )
cp "${CARGO_TARGET_DIR:-$ROOT/target}/$TRIPLE/release/vmmate_wic.dll" bin/vmmate_wic.dll

python3 -I - "$WINE_SRC/dlls/windowscodecs/windowscodecs.spec" > front.def <<'EOF'
import re, sys
served = {"DllGetClassObject", "WICCreateImagingFactory_Proxy", "DllRegisterServer", "DllUnregisterServer", "WICConvertBitmapSource"}
out = ["LIBRARY windowscodecs.dll", "EXPORTS"]
for line in open(sys.argv[1]):
    m = re.match(r"^(\d+|@)\s+(stdcall|cdecl|stub|varargs|extern)\s+((?:-\S+\s+)*)(\w+)", line)
    if not m:
        continue
    ordinal, kind, flags, name = m.groups()
    if kind == "stub":
        continue
    target = "vmmate_wic" if name in served else "windowscodecs_wine"
    o = f" @{ordinal}" if ordinal != "@" else ""
    priv = " PRIVATE" if "-private" in flags or name.startswith("Dll") else ""
    out.append(f"    {name}={target}.{name}{o}{priv}")
print("\n".join(out))
EOF
printf 'int __stdcall entry(void *h, unsigned r, void *x) { (void)h; (void)r; (void)x; return 1; }\n' > front.c
$CC -shared -nostdlib -Wl,-e,entry -o bin/windowscodecs.dll front.c front.def
cp "$WINE_DLL" bin/windowscodecs_wine.dll

cp "$WINE_SRC/include/wine/test.h" "$WINE_SRC/include/wine/debug.h" inc/wine/
cat > inc/vmm_pre.h <<'EOF'
#include <windows.h>
#ifndef DECLSPEC_HIDDEN
#define DECLSPEC_HIDDEN
#endif
#ifndef DECLSPEC_EXPORT
#define DECLSPEC_EXPORT
#endif
#ifndef ENABLE_PROCESSED_OUTPUT
#define ENABLE_PROCESSED_OUTPUT 1
#endif
#ifndef ENABLE_VIRTUAL_TERMINAL_PROCESSING
#define ENABLE_VIRTUAL_TERMINAL_PROCESSING 4
#endif
EOF
cat > guids.c <<'EOF'
#include <windows.h>
#include <initguid.h>
#include <wincodec.h>
#include <wincodecsdk.h>
EOF
grep -h "^DEFINE_GUID(IID_IMIL" "$WINE_SRC/dlls/windowscodecs/uuid.c" >> guids.c || true
cat > compat.c <<'EOF'
#include <windows.h>
#include <string.h>
const char * __cdecl __wine_dbg_strdup( const char *str ) { return _strdup(str); }
EOF
export WINEPREFIX=${WINEPREFIX:-$OUT/pfx} WINEDEBUG=${WINEDEBUG:--all}
# COM finds the class through InprocServer32 (system32\windowscodecs.dll): the front goes there, as the engine installs it
[ -d "$WINEPREFIX/drive_c/windows/system32" ] || "$WINE64" wineboot -i > /dev/null 2>&1 || true
cp bin/windowscodecs.dll bin/vmmate_wic.dll bin/windowscodecs_wine.dll "$WINEPREFIX/drive_c/windows/system32/"
for t in "${TESTS[@]}"; do
    printf '#define STANDALONE\n#include "wine/test.h"\nextern void func_%s(void);\nconst struct test winetest_testlist[] = { { "%s", func_%s }, { 0, 0 } };\n' "$t" "$t" "$t" > "tl_$t.c"
    src=$ROOT/tests/engine/wic/$t.c
    [ -f "$src" ] || src=$WINE_SRC/dlls/windowscodecs/tests/$t.c
    if ! $CC -O1 -w -Iinc -include vmm_pre.h -DCOBJMACROS -D_WIN32_WINNT=0x0a00 \
        -o "bin/$t.exe" "$src" "tl_$t.c" compat.c guids.c \
        -lwindowscodecs -loleaut32 -lole32 -luuid -luser32 -lgdi32 -lpropsys -lshlwapi > "build_$t.log" 2>&1; then
        echo "$t: BUILD FAILED (build_$t.log)"; continue
    fi
    for mode in "${MODES[@]}"; do
        case $mode in
            kill) sw=("VMMATE_WINDOWSCODECS_WINE=*"); want="wine (VMMATE_WINDOWSCODECS_WINE)" ;;
            wic) sw=("VMMATE_WIC=1"); want=full ;;
            wic2) sw=("VMMATE_WIC=1" "VMMATE_WIC2=1"); want=full+wic2 ;;
            guard) sw=("VMMATE_WIC_GUARD=1"); want=guard-only ;;
            *) echo "wic-linux-wt: unknown mode $mode" >&2; exit 64 ;;
        esac
        rm -rf "stats_${mode}_$t" && mkdir -p "stats_${mode}_$t"
        env "${sw[@]}" WINEDLLOVERRIDES="windowscodecs=n,b" \
            VMMATE_MODSTATS="Z:$(pwd | tr / '\\')\\stats_${mode}_$t" \
            timeout 600 "$WINE64" "bin/$t.exe" > "${mode}_$t.log" 2>&1 || true
        sum=$(grep -a 'tests executed' "${mode}_$t.log" | tail -1 | tr -d '\r' || true)
        served=$(cat "stats_${mode}_$t"/*.modstats 2>/dev/null | awk '!/^#/ { r += $2; f += $3 } END { printf "rust %d fallback %d", r, f }' || true)
        echo "$t $mode: ${sum:-NO SUMMARY (crashed or timed out; see ${mode}_$t.log)} [${served:-no modstats}]"
        # the unit's own process must run at the mode's level, and no process at level wine for want of a switch
        # (metaswitch's child adds VMMATE_WIC2=1 to what it inherits, so a second level there is expected)
        levels=$(cat "stats_${mode}_$t"/*.level 2>/dev/null | tr -d '\r' | sort -u | paste -sd ';' || true)
        if ! [[ ";$levels;" == *";level=$want;"* ]] || [[ "$levels" == *neither* ]]; then
            echo "FAIL $t $mode: the module ran at [${levels:-no level file}], not level=$want"
            FAILED=1
        fi
        if [[ $mode == wic* ]] && ! [[ "$served" =~ ^rust\ [1-9] ]]; then
            echo "FAIL $t $mode: the module served no call in Rust (${served:-no modstats}): Wine compared with Wine"
            FAILED=1
        fi
    done
done
exit $FAILED
