#!/usr/bin/env bash
# Runs Wine 9.0's own CRT conformance tests (msvcrt: string scanf printf time; ucrtbase: string
# printf scanf misc) against vmmate's Rust CRT faces (crates/vmmate-msvcrt, crates/vmmate-ucrtbase,
# docs/designs/crt-complete.md §5-6) under Linux Wine 9.0. Modelled on scripts/oleaut-linux-wt.sh (B6).
#
#   [ARCH=x86_64|i686] scripts/crt-linux-wt.sh <wine-source-dir> [out-dir] [module/test...]
#
# Tests are <module>/<test>, default: msvcrt/string msvcrt/scanf msvcrt/printf msvcrt/time
# ucrtbase/string ucrtbase/printf ucrtbase/scanf ucrtbase/misc. out-dir defaults to
# ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/crt2-i386/linux-wt (ARCH=i686 appends -i686). Wine source (tests and .spec only):
#   git clone --depth 1 -b wine-9.0 https://gitlab.winehq.org/wine/wine.git <wine-source-dir>
#
# Per module <m>: the Rust cdylib vmmate_<m>.dll; a front <m>.dll built from Wine's <m>.spec (the
# entries for this arch) whose exports go to vmmate_<m>.dll when the Rust DLL exports that name and
# to <m>_wine.dll (Wine's own copy) otherwise; <m>_wine.dll sits beside them (the Rust face also
# loads it at run time, vmmate_modrt). <out>/front_<m>.notes lists the spec/DLL mismatches. The test
# exe imports the front (msvcrt tests: msvcrt; ucrtbase tests: ucrtbase, as Wine's Makefile.in
# IMPORTS says). Each test runs three times: wine (WINEDLLOVERRIDES=<m>=b, Wine's builtin only), then
# with <m>=n,b VMMATE_CRT2 unset (off: every B3 export forwards to Wine; the always-on exports such as
# strcmp/strncmp stay Rust) and VMMATE_CRT2=1 (on). Logs: <out>/{wine,off,on}_<m>_<t>.log; the
# summary has the VMMATE_MODSTATS rust/fallback counts; then the failure lines ("Test failed", "Test
# succeeded inside todo", crash markers; thread ids and 8-16 digit hex addresses masked) of off and
# on are diffed. Bar: no failure line only in "on". Lines in off but not in wine are printed too
# (always-on exports, which the off/on diff cannot see).
#
# docs/designs/crt-complete.md §7: msvcr100, msvcr110, msvcr120 and vcruntime140 are
# one crate (vmmate-msvcr1x0, built per module through VMMATE_BUILD_MODULE) switched by VMMATE_VCRT
# instead of VMMATE_CRT2; their Wine tests are <m>/<m> (Wine's dlls/<m>/tests/<m>.c). <m>/vcrtdiff runs
# tests/engine/vcrtdiff.c (one line per call over the served families) against <m>: its off and on
# outputs are compared line by line with Wine's builtin's and the differing lines classified by
# scripts/vcrtdiff-classify.py (bar: 0 unexplained).
#
# Tests are built with the arch's mingw-w64 gcc, mingw's Windows headers plus Wine's test.h/debug.h and
# a prelude (inc/vmm_pre.h), with -fno-builtin as Wine builds them, so every CRT call reaches the DLL.
# The CRT headers are Wine's own (include/msvcrt), as Wine builds these tests: msvcrt tests with
# -D_MSVCR_VER=0, ucrtbase tests with -D_UCRT (UCRT fenv_t, _o_* declarations). Their dllimport
# declarations keep every call on the DLL: with mingw's headers libmingwex's own strtod etc. win.
# Linked -nodefaultlibs against mingw's libmsvcrt.a / libucrtbase.a (gcc 13 here has no -mcrtdll). Subtests dropped (sed on the
# START_TEST body):
#   ucrtbase/misc: test_call_exit, test_call_quick_exit, test_exit, test_quick_exit (child processes through
#     winetest's child machinery; process exit, which no Rust export serves).
#
# Needs: mingw-w64 (x86_64 and/or i686), wine 9.0 (wine64; i686: 32-bit wine and Wine's i386 DLLs),
# rustup targets x86_64-pc-windows-gnu / i686-pc-windows-gnu. This is an oracle diff on Linux Wine
# 9.0, not the engine (Wine 11.18 on the Mac).
set -euo pipefail
WINE_SRC=${1:?usage: crt-linux-wt.sh <wine-source-dir> [out-dir] [module/test...]}
WINE_SRC=$(cd "$WINE_SRC" && pwd)
OUT=${2:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/crt2-i386/linux-wt}
shift $(( $# >= 2 ? 2 : 1 ))
DEFAULT_TESTS="msvcrt/string msvcrt/scanf msvcrt/printf msvcrt/time ucrtbase/string ucrtbase/printf ucrtbase/scanf ucrtbase/misc"
read -r -a TESTS <<< "${*:-$DEFAULT_TESTS}"
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ARCH=${ARCH:-x86_64}
case $ARCH in
i686)
    TRIPLE=i686-pc-windows-gnu ENTRY=_entry@12 SPEC_ARCH=i386
    WINE=${WINE:-$( [ -x /usr/lib/wine/wine ] && echo /usr/lib/wine/wine || echo /usr/bin/wine )}
    WINE_DLLDIR=${WINE_DLLDIR:-/usr/lib/i386-linux-gnu/wine/i386-windows}
    CC=i686-w64-mingw32-gcc OBJDUMP=i686-w64-mingw32-objdump
    # vmmate-modrt defines _Unwind_Resume, which Ubuntu's mingw libgcc_eh also does
    RUST_EXTRA=(-C link-arg=-Wl,--allow-multiple-definition)
    OUT=$OUT-i686
    ;;
x86_64)
    TRIPLE=x86_64-pc-windows-gnu ENTRY=entry SPEC_ARCH=x86_64
    WINE=${WINE:-/usr/lib/wine/wine64}
    WINE_DLLDIR=${WINE_DLLDIR:-/usr/lib/x86_64-linux-gnu/wine/x86_64-windows}
    CC=x86_64-w64-mingw32-gcc OBJDUMP=x86_64-w64-mingw32-objdump
    RUST_EXTRA=()
    ;;
*) echo "ARCH must be x86_64 or i686" >&2; exit 2 ;;
esac
# on the Mac, Rust builds share the host's light-build slots (CLAUDE.md); Linux/cloud runs alone
LOCK=
[ "$(uname -s)" = Darwin ] && LOCK="$ROOT/scripts/with-lock.sh light-build"
mkdir -p "$OUT/inc/wine" "$OUT/bin"
cd "$OUT"

# msvcr100/110/120 and vcruntime140 are one crate built per module, switched by VMMATE_VCRT
is_vcrt() { case $1 in msvcr100|msvcr110|msvcr120|vcruntime140) return 0 ;; esac; return 1; }

exports_of() {
    "$OBJDUMP" -p "$1" | awk '/\[Ordinal\/Name Pointer\] Table/ { p = 1; next } p && NF == 0 { p = 0 } p { print $NF }'
}

# 1. per module: the Rust DLL, Wine's copy, the front
read -r -a MODULES <<< "$(printf '%s\n' "${TESTS[@]}" | cut -d/ -f1 | sort -u | tr '\n' ' ')"
for m in "${MODULES[@]}"; do
    crate=vmmate-$m lib=vmmate_$m
    is_vcrt "$m" && crate=vmmate-msvcr1x0 lib=vmmate_msvcr1x0
    ( cd "$ROOT" && VMMATE_BUILD_MODULE=$m $LOCK cargo rustc -q -p "$crate" --release --target $TRIPLE --crate-type cdylib -- \
        -C llvm-args=-disable-loop-idiom-all "${RUST_EXTRA[@]}" 2>&1 | grep -v -E 'resolving|stdcall-fixup|linker_messages|^ *\||^ *= note|^warning: linker stderr|^$' >&2 || true )
    cp "${CARGO_TARGET_DIR:-$ROOT/target}/$TRIPLE/release/$lib.dll" "bin/vmmate_$m.dll"
    cp "$WINE_DLLDIR/$m.dll" "bin/${m}_wine.dll"
    exports_of "bin/vmmate_$m.dll" > "rust_$m.txt"
    exports_of "bin/${m}_wine.dll" > "wine_$m.txt"
    python3 -I - "$WINE_SRC/dlls/$m/$m.spec" "rust_$m.txt" "wine_$m.txt" "$m" "$SPEC_ARCH" "front_$m.def" > "front_$m.notes" <<'EOF'
import re, sys
spec, rust, wine, mod, arch, deffile = sys.argv[1:]
served = set(open(rust).read().split()) - {"DllMain", "_Unwind_Resume"}
wine_names = set(open(wine).read().split())
alias = {"win32": {"i386", "arm"}, "win64": {"x86_64", "arm64"}}
def arch_ok(flags):
    for f in flags:
        if f.startswith("-arch="):
            val = f[len("-arch="):]
            names = set()
            for a in val.lstrip("!").split(","):
                names |= alias.get(a, {a})
            return (arch in names) != val.startswith("!")
    return True
out = [f"LIBRARY {mod}.dll", "EXPORTS"]
seen, rust_n = set(), 0
for line in open(spec):
    m = re.match(r"^(\d+|@)\s+(stdcall|cdecl|varargs|thiscall|extern|stub)\s+((?:-\S+\s+)*)([^\s(#]+)", line)
    if not m:
        continue
    ordinal, kind, flags, name = m.groups()
    flags = flags.split()
    if not arch_ok(flags) or name in seen:
        continue
    seen.add(name)
    if name not in wine_names and name not in served:
        print(f"{name} ({kind}): not exported by Wine's {mod}.dll, left out")
        continue
    target = f"vmmate_{mod}" if name in served else f"{mod}_wine"
    rust_n += name in served
    o = f" @{ordinal}" if ordinal != "@" else ""
    data = " DATA" if kind == "extern" else ""
    priv = " PRIVATE" if "-private" in flags else ""
    out.append(f'    "{name}" = "{target}.{name}"{o}{data}{priv}')
for n in sorted(served - seen):
    print(f"{n}: Rust export not in {mod}.spec for this arch, left out")
for n in sorted(wine_names - seen):
    print(f"{n}: Wine export not in the parsed spec, left out")
open(deffile, "w").write("\n".join(out) + "\n")
print(f"{len(out) - 2} exports, {rust_n} to vmmate_{mod}")
EOF
    printf 'int __stdcall entry(void *h, unsigned r, void *x) { (void)h; (void)r; (void)x; return 1; }\n' > front_entry.c
    $CC -shared -nostdlib -Wl,-e,$ENTRY -o "bin/$m.dll" front_entry.c "front_$m.def"
    echo "front $m.dll: $(tail -1 "front_$m.notes") (mismatches: $(( $(wc -l < "front_$m.notes") - 1 )), see front_$m.notes)"
done

# 2. Wine's tests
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
cat > compat.c <<'EOF'
#include <windows.h>
#include <string.h>
const char * __cdecl __wine_dbg_strdup( const char *str ) { return _strdup(str); }
const char *debugstr_a(const char *s) { static char b[8][1024]; static int i; char *o = b[i++ & 7]; int n = 0; if (!s) return "(null)"; o[n++] = '"'; while (*s && n < 1000) o[n++] = *s++; o[n++] = '"'; o[n] = 0; return o; }
EOF
export WINEPREFIX=${WINEPREFIX:-$OUT/pfx} WINEDEBUG=${WINEDEBUG:--all}
FAIL_RE='Test failed|Test succeeded inside todo|[Uu]nhandled exception|Backtrace|page fault|NO SUMMARY'
for mt in "${TESTS[@]}"; do
    m=${mt%/*} t=${mt#*/} n=${mt/\//_}
    src="$WINE_SRC/dlls/$m/tests/$t.c"
    switch=VMMATE_CRT2
    is_vcrt "$m" && switch=VMMATE_VCRT
    case $mt in
    */vcrtdiff) src=$ROOT/tests/engine/vcrtdiff.c ;;
    ucrtbase/misc) sed -E 's/^( *)(test_call_exit|test_call_quick_exit|test_exit|test_quick_exit)\(.*\);/\1;/' "$src" > "$n.c" ;;
    *) cp "$src" "$n.c" ;;
    esac
    printf '#define STANDALONE\n#include "wine/test.h"\nextern void func_%s(void);\nconst struct test winetest_testlist[] = { { "%s", func_%s }, { 0, 0 } };\n' "$t" "$t" "$t" > "tl_$n.c"
    extra=(-D_MSVCR_VER=0) libs=(-lmsvcrt -ladvapi32)
    [ "$m" = ucrtbase ] && extra=(-D_UCRT) libs=(-lucrtbase)
    if [ "$t" = vcrtdiff ]; then
        if ! $CC -O1 -w -fno-builtin -DMOD="\"$m\"" -o "bin/$n.exe" "$src" > "build_$n.log" 2>&1; then
            echo "$ARCH $mt: BUILD FAILED (see build_$n.log)"
            continue
        fi
    elif ! $CC -O1 -w -fno-builtin -Iinc -I"$WINE_SRC/dlls/$m/tests" -isystem "$WINE_SRC/include/msvcrt" -include vmm_pre.h -D_WIN32_WINNT=0x0a00 "${extra[@]}" -o "bin/$n.exe" "$n.c" "tl_$n.c" compat.c \
        -nodefaultlibs -lmingw32 -lgcc -lmingwex "${libs[@]}" -lkernel32 -luser32 > "build_$n.log" 2>&1; then
        echo "$ARCH $mt: BUILD FAILED (see build_$n.log)"
        continue
    fi
    for mode in wine off on; do
        rm -rf "stats_${mode}_$n" && mkdir -p "stats_${mode}_$n"
        ( cd bin && env $([ $mode = on ] && echo $switch=1) WINEDLLOVERRIDES="$m=$([ $mode = wine ] && echo b || echo n,b)" \
            VMMATE_MODSTATS="Z:$(cd .. && pwd | tr / '\\')\\stats_${mode}_$n" \
            timeout 600 "$WINE" "$n.exe" ) > "${mode}_$n.log" 2>&1 || true
        sum=$(grep -a -E 'tests executed|^vcrtdiff done' "${mode}_$n.log" | tail -1 | tr -d '\r' || true)
        [ -n "$sum" ] || echo "NO SUMMARY" >> "${mode}_$n.log"
        served=$(cat "stats_${mode}_$n"/* 2>/dev/null | awk '!/^#/ { r += $2; f += $3 } END { printf "rust %d fallback %d", r, f }' || true)
        echo "$ARCH $mt $mode: ${sum:-NO SUMMARY (crashed or timed out; see ${mode}_$n.log)} [${served:-no modstats}]"
        grep -a -E "$FAIL_RE" "${mode}_$n.log" | tr -d '\r' | sed -E 's/^[0-9a-f]{4}:/:/; s/\b(0x)?[0-9A-Fa-f]{8,16}\b/<addr>/g' | sort > "${mode}_$n.fail" || true
    done
    if [ "$t" = vcrtdiff ]; then
        for mode in off on; do
            echo "  $mt: $mode vs Wine's builtin ($(wc -l < "wine_$n.log") lines), differing lines by class:"
            x64=()
            [ "$ARCH" = i686 ] && [ -f "${OUT%-i686}/wine_$n.log" ] && x64=("${OUT%-i686}/wine_$n.log")
            python3 -I "$ROOT/scripts/vcrtdiff-classify.py" "wine_$n.log" "${mode}_$n.log" "${x64[@]}" | sed 's/^/    /' || true
        done
        continue
    fi
    new=$(comm -13 "off_$n.fail" "on_$n.fail")
    gone=$(comm -23 "off_$n.fail" "on_$n.fail")
    echo "  $mt: $(printf '%s' "$new" | grep -c . || true) failure lines only in on, $(printf '%s' "$gone" | grep -c . || true) only in off"
    [ -z "$new" ] || printf '%s\n' "$new" | sed 's/^/    + /'
    [ -z "$gone" ] || printf '%s\n' "$gone" | sed 's/^/    - /'
    vsw=$(comm -13 "wine_$n.fail" "off_$n.fail")
    echo "  $mt: $(printf '%s' "$vsw" | grep -c . || true) failure lines in off but not in Wine's builtin (always-on exports)"
    [ -z "$vsw" ] || printf '%s\n' "$vsw" | sed 's/^/    * /'
done
