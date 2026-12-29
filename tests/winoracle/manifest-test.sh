#!/usr/bin/env bash
# manifest-test.sh: drives scripts/win-oracle-probes.sh (the spec probes block of win-oracle-build.sh) with stub
# mingw compilers and small manifests: default architectures, only=, runner=, refused tokens, a missing source and
# each runner's own time budget. It also checks that the script's budgets equal the workflow's probe_seconds.
# Run by scripts/check.sh's "workflow files" gate.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
P=$ROOT/scripts/win-oracle-probes.sh
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin" "$T/src/x"
for a in x86_64 i686; do
    printf '#!/bin/sh\nwhile [ $# -gt 0 ]; do [ "$1" = -o ] && : > "$2"; shift; done\n' > "$T/bin/$a-w64-mingw32-gcc"
    chmod +x "$T/bin/$a-w64-mingw32-gcc"
done
for s in a b r; do echo "int main(void) { return 0; }" > "$T/src/x/$s.c"; done
fails=0
fail() { echo "manifest-test: FAIL $1" >&2; fails=$((fails + 1)); }
# run <name> <manifest text>: sets rc, out (probes.txt) and err
run() {
    rm -rf "$T/out" && mkdir -p "$T/out" && : > "$T/out/probes.txt"
    printf '%s\n' "$2" > "$T/m"
    PATH=$T/bin:$PATH WO_PROBES_DIR=$T/src WO_PROBES_SOURCE=c1 "$P" "$T/out" "$T/m" > "$T/stdout" 2> "$T/err"
    rc=$?
    out=$(cat "$T/out/probes.txt")
    err=$(cat "$T/err")
}
has() { grep -qxF -- "$2" <<< "$out" || fail "$1: probes.txt has no line '$2'"; }
refused() { [ "$rc" -ne 0 ] || fail "$1: accepted"; grep -qF -- "$2" <<< "$err" || fail "$1: message '$err' does not name '$2'"; }

run default "
# a comment, then blank and space-only lines
   
x/a.c WARP 10 yes d3d9"
[ "$rc" -eq 0 ] || fail "default: exit $rc ($err)"
[ -f "$T/out/x86_64/probes/a.exe" ] && [ -f "$T/out/i686/probes/a.exe" ] || fail "default: not built for both architectures"
grep -q '^probe a WARP 10 yes x/a.c [0-9a-f]\{64\} c1$' <<< "$out" || fail "default: no probe line"
grep -q '^skipped\|^runner' <<< "$out" && fail "default: skipped or runner line"

run only "x/b.c WARP 10 yes d3d9 only=i686"
[ "$rc" -eq 0 ] || fail "only: exit $rc ($err)"
[ -f "$T/out/i686/probes/b.exe" ] || fail "only: not built for i686"
[ -e "$T/out/x86_64/probes/b.exe" ] && fail "only: built for x86_64"
has only "skipped x86_64 x/b.c i686"

run runner "x/r.c WARP 10 yes runner=arm64"
[ "$rc" -eq 0 ] || fail "runner: exit $rc ($err)"
has runner "runner arm64 x/r.c"

run missing "x/gone.c WARP 10 yes only=i686 runner=x64"
[ "$rc" -eq 0 ] || fail "missing: exit $rc ($err)"
has missing "missing x/gone.c"
grep -q '^skipped\|^runner\|^probe' <<< "$out" && fail "missing: lines other than missing"

run only-unknown "x/b.c WARP 10 yes only=arm64"
refused only-unknown "only=arm64 (only=x86_64 or only=i686)"
run only-twice "x/b.c WARP 10 yes only=i686 only=x86_64"
refused only-twice "two only= tokens"
run runner-unknown "x/r.c WARP 10 yes runner=arm"
refused runner-unknown "runner=arm (runner=x64 or runner=arm64)"
run runner-twice "x/r.c WARP 10 yes runner=x64 runner=arm64"
refused runner-twice "two runner= tokens"
run library "x/a.c WARP 10 yes d3d9;x"
refused library "library d3d9;x"

# budgets: x64 1380 s, arm64 2280 s, counting each architecture a probe runs for
run x64-over "x/a.c WARP 700 yes"
refused x64-over "1400 s on the x64 runner, over its 1380 s"
run arm64-only "x/a.c WARP 900 yes runner=arm64"
[ "$rc" -eq 0 ] || fail "arm64-only: 1800 s on arm64 refused ($err)"
run arm64-over "x/a.c WARP 900 yes runner=arm64
x/b.c WARP 300 yes runner=arm64"
refused arm64-over "2400 s on the arm64 runner, over its 2280 s"
run one-arch "x/a.c WARP 1380 yes only=i686"
[ "$rc" -eq 0 ] || fail "one-arch: 1380 s once refused ($err)"
run x64-only "x/a.c WARP 540 yes runner=x64
x/b.c WARP 900 yes runner=arm64"
[ "$rc" -eq 0 ] || fail "x64-only: refused ($err)"

wf=$ROOT/.github/workflows/win-oracle.yml
for r in x64:X64 arm64:ARM64; do
    w=$(awk -v l="${r%%:*}" '$0 ~ "- label: "l"$" {f=1} f && /probe_seconds:/ {print $2; exit}' "$wf")
    s=$(sed -n "s/^BUDGET_${r#*:}=//p" "$P")
    [ -n "$w" ] && [ "$w" = "$s" ] || fail "budget ${r%%:*}: workflow probe_seconds '$w', win-oracle-probes.sh '$s'"
done

[ "$fails" -eq 0 ] && echo "manifest-test: ok" || { echo "manifest-test: $fails failed" >&2; exit 1; }
