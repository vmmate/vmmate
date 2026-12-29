#!/usr/bin/env bash
# Runs Wine's own d3dcompiler tests (reflection, blob; asm and hlsl_d3d9 for D3DPreprocess) against
# vmmate's Rust d3dcompiler (crates/vmmate-d3dcompiler, block B19, docs/designs/d3dcompiler-rust.md)
# under Linux Wine, for d3dcompiler_43 and d3dcompiler_47. Modelled on oleaut-linux-wt.sh:
# the Rust DLL is the x86_64-pc-windows-gnu (ARCH=i686: i686) cdylib built with
# VMMATE_BUILD_MODULE=<module>; a front <module>.dll forwards the served exports to it and the rest
# to Wine's own copy, renamed <module>_wine.dll, all beside the test programs
# (DllOverrides <module>=n,b).
#
#   scripts/d3dcompiler-linux-wt.sh <wine-source-dir> [out-dir] [tests...]
#
# Each test runs twice per module: VMMATE_D3DCOMPILER unset (every export declines: Wine's answers
# through the front) and VMMATE_D3DCOMPILER=1 (Rust). Logs: <out>/<module>/{off,on}_<test>.log.
# MODES_RUN="off on cold warm" adds the compile cache (block DC1): cold starts from an empty cache,
# warm reuses the one cold filled; both are compared with off.
# MODULES="43 47" by default. Needs: mingw-w64, wine, rustup target x86_64-pc-windows-gnu
# (and i686-pc-windows-gnu with wine32 for ARCH=i686).
# This is an oracle diff, not the engine: the Mac pass runs the same tests on its faces.
set -euo pipefail
WINE_SRC=${1:?usage: d3dcompiler-linux-wt.sh <wine-source-dir> [out-dir] [tests...]}
OUT=${2:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/b19/linux-wt}
shift $(( $# >= 2 ? 2 : 1 ))
TESTS=("${@:-reflection blob}")
read -r -a TESTS <<< "${TESTS[*]}"
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ARCH=${ARCH:-x86_64}
if [ "$ARCH" = i686 ]; then
    TRIPLE=i686-pc-windows-gnu ENTRY=_entry@12
    WINE64=${WINE64:-/usr/lib/wine/wine}
    WINE_LIB=${WINE_LIB:-/usr/lib/i386-linux-gnu/wine/i386-windows}
    CC=i686-w64-mingw32-gcc
    OUT=$OUT-i686
    RUSTFLAGS_EXTRA=(-- -C link-arg=-Wl,--allow-multiple-definition)
else
    TRIPLE=x86_64-pc-windows-gnu ENTRY=entry
    WINE64=${WINE64:-/usr/lib/wine/wine64}
    WINE_LIB=${WINE_LIB:-/usr/lib/x86_64-linux-gnu/wine/x86_64-windows}
    CC=x86_64-w64-mingw32-gcc
    RUSTFLAGS_EXTRA=()
fi
OBJDUMP=${CC%gcc}objdump
TGT=${CARGO_TARGET_DIR:-$ROOT/target}

for ver in ${MODULES:-43 47}; do
    m=d3dcompiler_$ver
    W=$OUT/$m
    mkdir -p "$W/inc/wine" "$W/bin"
    cd "$W"

    # 1. the Rust DLL for this module
    ( cd "$ROOT" && VMMATE_BUILD_MODULE=$m cargo rustc -q -p vmmate-d3dcompiler --release --target $TRIPLE \
        --crate-type cdylib "${RUSTFLAGS_EXTRA[@]}" )
    cp "$TGT/$TRIPLE/release/vmmate_d3dcompiler.dll" bin/vmmate_d3dcompiler.dll
    $OBJDUMP -p bin/vmmate_d3dcompiler.dll | awk '/Ordinal\/Name Pointer/ { on = 1; next } on && /^\t\[/ { print $3 } on && /^$/ { on = 0 }' \
        | sed 's/@.*//; s/^_//' | grep -v -x -e DllMain -e _Unwind_Resume > served.txt

    # 2. the front: Wine's export table, served names to the Rust DLL, the rest to <m>_wine.dll;
    #    Wine's stubs are kept only where Rust serves them (D3DCompressShaders, D3DSetBlobPart, ...)
    python3 -I - "$WINE_SRC/dlls/$m/$m.spec" served.txt "$m" > front.def <<'EOF'
import re, sys
served = set(open(sys.argv[2]).read().split())
m = sys.argv[3]
out = [f"LIBRARY {m}.dll", "EXPORTS"]
for line in open(sys.argv[1]):
    r = re.match(r"^(\d+|@)\s+(stdcall|cdecl|stub|varargs|extern)\s+((?:-\S+\s+)*)(\w+)", line)
    if not r:
        continue
    ordinal, kind, flags, name = r.groups()
    if kind == "stub" and name not in served:
        continue
    target = "vmmate_d3dcompiler" if name in served else f"{m}_wine"
    o = f" @{ordinal}" if ordinal != "@" else ""
    priv = " PRIVATE" if "-private" in flags else ""
    out.append(f"    {name}={target}.{name}{o}{priv}")
print("\n".join(out))
EOF
    printf 'int __stdcall entry(void *h, unsigned r, void *x) { (void)h; (void)r; (void)x; return 1; }\n' > front.c
    $CC -shared -nostdlib -Wl,-e,$ENTRY -o bin/$m.dll front.c front.def
    cp "$WINE_LIB/$m.dll" bin/${m}_wine.dll

    # 3. Wine's tests, built with mingw headers plus Wine's test.h/debug.h and a small prelude
    cp "$WINE_SRC/include/wine/test.h" "$WINE_SRC/include/wine/debug.h" inc/wine/
    cat > inc/vmm_pre.h <<'EOF'
#include <stddef.h>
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
    cat > compat.c <<'EOF'
#include <windows.h>
#include <string.h>
const char * __cdecl __wine_dbg_strdup( const char *str ) { return _strdup(str); }
const char *debugstr_a(const char *s) { return s ? s : "(null)"; }
EOF
    lib=-ld3dcompiler
    [ "$ver" = 43 ] && lib=-ld3dcompiler_43
    [ "$ver" = 46 ] && lib=-ld3dcompiler_46
    export WINEPREFIX=${WINEPREFIX:-$OUT/pfx} WINEDEBUG=${WINEDEBUG:--all}
    for t in "${TESTS[@]}"; do
        src="$WINE_SRC/dlls/d3dcompiler_43/tests/$t.c"
        printf '#define STANDALONE\n#include "wine/test.h"\nextern void func_%s(void);\nconst struct test winetest_testlist[] = { { "%s", func_%s }, { 0, 0 } };\n' "$t" "$t" "$t" > "tl_$t.c"
        $CC -O1 -w -Iinc -include vmm_pre.h -DCOBJMACROS -D_WIN32_WINNT=0x0a00 -DD3D_COMPILER_VERSION=$ver \
            -o "bin/$t.exe" "$src" "tl_$t.c" compat.c $lib -ld3d9 -ld3d11 -ldxguid -luuid -luser32 -lgdi32 -lole32
        rm -rf "cache_$t"
        for mode in ${MODES_RUN:-off on}; do
            rm -rf "stats_${mode}_$t" && mkdir -p "stats_${mode}_$t"
            # cold/warm (block DC1): the compile cache on, first with an empty cache, then with
            # the one the cold run filled
            sw=()
            case $mode in
                on) sw=(VMMATE_D3DCOMPILER=1) ;;
                cold|warm) sw=(VMMATE_D3DCOMPILER=1 VMMATE_D3DCOMPILER_CACHE=1 VMMATE_D3DCOMPILER_CACHE_STATS=1
                    "VMMATE_D3DCOMPILER_CACHE_DIR=Z:$(pwd | tr / '\\')\\cache_$t") ;;
            esac
            [ "$mode" = cold ] && rm -rf "cache_$t"
            ( cd bin && env "${sw[@]}" WINEDLLOVERRIDES="$m=n,b" \
                VMMATE_MODSTATS="Z:$(pwd | tr / '\\')\\..\\stats_${mode}_$t" \
                timeout 600 "$WINE64" "$t.exe" > "../${mode}_$t.log" 2>&1 ) || true
            sum=$(grep -a 'tests executed' "${mode}_$t.log" | tail -1 | tr -d '\r' || true)
            served=$(cat "stats_${mode}_$t"/* 2>/dev/null | awk '!/^#/ { r += $2; f += $3 } END { printf "rust %d fallback %d", r, f }' || true)
            echo "$m $t $mode: ${sum:-NO SUMMARY (crashed or timed out; see ${mode}_$t.log)} [${served:-no modstats}]"
        done
        # failure lines that only the Rust run has (the bar: none, or each triaged)
        grep -a -h -E ': Test (failed|succeeded inside todo block)' "off_$t.log" | sed 's/^[0-9a-f]*:\?//' | sort > "off_$t.fail" || true
        for mode in ${MODES_RUN:-off on}; do
            [ "$mode" = off ] && continue
            grep -a -h -E ': Test (failed|succeeded inside todo block)' "${mode}_$t.log" | sed 's/^[0-9a-f]*:\?//' | sort > "${mode}_$t.fail" || true
            echo "$m $t $mode: new failure lines with Rust: $(comm -13 "off_$t.fail" "${mode}_$t.fail" | grep -cv 'succeeded inside todo block'), new todo_wine passes (Rust matches Windows where Wine does not): $(comm -13 "off_$t.fail" "${mode}_$t.fail" | grep -c 'succeeded inside todo block'), gone: $(comm -23 "off_$t.fail" "${mode}_$t.fail" | wc -l)"
            grep -a -h '^d3dc-cache:' "${mode}_$t.log" | tail -1 || true
        done
    done
done
