#!/usr/bin/env bash
# win-oracle-probes.sh: the spec probes block of scripts/win-oracle-build.sh (sets=probes only, WO_SETS=probes; the
# other sets never read the manifest): builds the C probes of the specification listed in the manifest
# (default tests/winoracle/probes.manifest) from WO_PROBES_DIR (default docs/specs/probes of this checkout; the
# workflow points it at the probes_ref checkout) and appends OUT/probes.txt, which tells win-oracle-run.ps1 what each
# one is:
#   probe <name> <answered-by> <limit> <done> <path> <sha256> <source commit>  |  missing <path>  |  failed <arch> <path>
#   |  skipped <arch> <path> <kept arch> (only=<kept arch>)  |  runner <label> <path> (runner=<label>)
# x86_64 and i686 by default: the spec author asks for x86-64 and x86 answers. Every manifest field is checked against
# an anchored pattern; only= and runner= may appear once per line. For each runner, the time limits of the probes it
# runs, once per architecture it runs them for, must fit that runner's budget: the workflow's probe_seconds, 2 minutes
# under its Run step (tests/winoracle/manifest-test.sh checks the two agree). The run script still gives a probe that
# no longer fits the time left an "incomplete: out of time" record.
#   scripts/win-oracle-probes.sh OUT_DIR [MANIFEST]
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$1
MANIFEST=${2:-$ROOT/tests/winoracle/probes.manifest}
BUDGET_X64=1380
BUDGET_ARM64=2280
PDIR=${WO_PROBES_DIR:-$ROOT/docs/specs/probes}
PSRC=${WO_PROBES_SOURCE:-$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)}
seen=" "
tx64=0
tarm64=0
n=0
bad() { echo "win-oracle-build: probes.manifest line $n: $1" >&2; exit 1; }
while IFS= read -r line; do
    n=$((n + 1))
    [[ $line =~ ^[[:space:]]*$ ]] && continue
    read -r -a f <<< "$line"
    case ${f[0]} in '#'*) continue ;; esac
    [ ${#f[@]} -ge 4 ] || bad "needs path, answered-by, limit, done and libraries"
    path=${f[0]} by=${f[1]} limit=${f[2]} done=${f[3]}
    [[ $path =~ ^[A-Za-z0-9_][A-Za-z0-9_/-]*\.c$ && $path != *..* && $path != *//* ]] || bad "path $path"
    [[ $by =~ ^(WIN|WARP|WIN\+WARP)$ ]] || bad "answered-by $by (WIN, WARP or WIN+WARP)"
    [[ $limit =~ ^[1-9][0-9]{0,3}$ ]] || bad "limit $limit (1-9999 seconds)"
    [[ $done =~ ^(yes|no)$ ]] || bad "done $done (yes or no)"
    l=()
    only=""
    runner=""
    for x in "${f[@]:4}"; do
        case $x in
        only=*)
            [ -z "$only" ] || bad "two only= tokens"
            [[ $x =~ ^only=(x86_64|i686)$ ]] || bad "$x (only=x86_64 or only=i686)"
            only=${x#only=} ;;
        runner=*)
            [ -z "$runner" ] || bad "two runner= tokens"
            [[ $x =~ ^runner=(x64|arm64)$ ]] || bad "$x (runner=x64 or runner=arm64)"
            runner=${x#runner=} ;;
        *)
            [[ $x =~ ^[A-Za-z0-9_]+$ ]] || bad "library $x"
            l+=("-l$x") ;;
        esac
    done
    arches=(x86_64 i686)
    [ -z "$only" ] || arches=("$only")
    name=$(basename "$path" .c)
    case $seen in *" $name "*) bad "two probes named $name" ;; esac
    seen="$seen$name "
    [ "$runner" = arm64 ] || tx64=$((tx64 + ${#arches[@]} * limit))
    [ "$runner" = x64 ] || tarm64=$((tarm64 + ${#arches[@]} * limit))
    if [ ! -f "$PDIR/$path" ]; then
        echo "missing $path" >> "$OUT/probes.txt"
        continue
    fi
    [ -z "$runner" ] || echo "runner $runner $path" >> "$OUT/probes.txt"
    for a in x86_64 i686; do
        case " ${arches[*]} " in *" $a "*) ;; *) echo "skipped $a $path $only" >> "$OUT/probes.txt"; continue ;; esac
        mkdir -p "$OUT/$a/probes"
        "$a-w64-mingw32-gcc" -O1 -w -static -D__USE_MINGW_ANSI_STDIO=1 -o "$OUT/$a/probes/$name.exe" "$PDIR/$path" ${l[@]+"${l[@]}"} \
            || echo "failed $a $path" >> "$OUT/probes.txt"
    done
    sum=$(sha256sum < "$PDIR/$path")
    echo "probe $name $by $limit $done $path ${sum%% *} $PSRC" >> "$OUT/probes.txt"
done < "$MANIFEST"
[ "$tx64" -le "$BUDGET_X64" ] || { echo "win-oracle-build: the probes' time limits add up to $tx64 s on the x64 runner, over its $BUDGET_X64 s" >&2; exit 1; }
[ "$tarm64" -le "$BUDGET_ARM64" ] || { echo "win-oracle-build: the probes' time limits add up to $tarm64 s on the arm64 runner, over its $BUDGET_ARM64 s" >&2; exit 1; }
echo "win-oracle-build: spec probes: $(grep -c '^probe ' "$OUT/probes.txt") built, $(grep -c '^missing ' "$OUT/probes.txt") missing, $(grep -c '^failed ' "$OUT/probes.txt") arch builds failed, limits x64 $tx64 of $BUDGET_X64 s, arm64 $tarm64 of $BUDGET_ARM64 s"
