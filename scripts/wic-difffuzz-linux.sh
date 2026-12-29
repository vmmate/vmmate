#!/usr/bin/env bash
# wic-difffuzz-linux.sh: replays tests/engine/difffuzz/regress/wic.cases (or another cases file) on Linux Wine
# x86_64 (Ubuntu's wine 9.0) for cloud lanes without the Mac. The probe
# (tests/engine/difffuzz/dfz_wic.c) and vmmate-wic's x86_64-pc-windows-gnu DLL are built with mingw-w64; a front
# windowscodecs.dll forwards the served exports to vmmate_wic.dll and the rest to Wine's own copy
# (windowscodecs_wine.dll), as the engine installs them. Each case runs on the oracle arm
# (VMMATE_WINDOWSCODECS_WINE=*) and on ours; each differing case is classified by scripts/diff-fuzz.py's rules.
# Wine 9.0 and CrossOver 26.3 share the converter and BMP paths the regress cases use, and every record of the
# 2026-11-06 run matched the Mac's; it is an oracle diff on x86_64, not the engine.
#
#   scripts/wic-difffuzz-linux.sh [cases-file] [out-dir]   one line per case: SAME | <class>; exit 1 on an open
#                                                          (mismatch or crash) case not tagged open in the file
#   scripts/wic-difffuzz-linux.sh --selftest              the record parser and classifier, no Wine
#   WIC_DFZ_OURS=VMMATE_WIC_GUARD=1 scripts/wic-difffuzz-linux.sh [cases-file] [out-dir]   the ours arm at the
#                                                          guard-only level (default VMMATE_WIC=1, the whole module)
# Needs: wine64 (/usr/lib/wine/wine64), mingw-w64, rustup target x86_64-pc-windows-gnu, Wine 9.0's
# windowscodecs.spec (fetched once), libjpeg-turbo's djpeg (libjpeg-turbo-progs) and IJG djpeg 9e (scripts/ijg-djpeg.sh,
# built once) for the rule wic-jpeg-ijg-upsampling. CARGO_TARGET_DIR defaults to <out-dir>/target (never a worktree's target/).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
classify() { # classify <oracle.out> <ours.out> <cases-file>
    python3 -I - "$ROOT/scripts/diff-fuzz.py" "$@" <<'EOF'
import importlib.util, sys
spec = importlib.util.spec_from_file_location("diff_fuzz", sys.argv[1])
df = importlib.util.module_from_spec(spec)
spec.loader.exec_module(df)
def recs(f):
    d = {}
    for line in open(f, errors="replace"):
        line = line.rstrip("\r\n")
        if line.startswith("R "):
            i, r = line[2:].split(" ", 1)
            d[int(i)] = r
    return d
notes, data, note = {}, {}, ""
for line in open(sys.argv[4]):
    if line.startswith("#"):
        note = line[2:]
    elif line.strip():
        i, hx = line.split()[:2]
        notes[int(i)], data[int(i)] = note, bytes.fromhex(hx)
        note = ""
a, b = recs(sys.argv[2]), recs(sys.argv[3])
bad = 0
for i in sorted(notes):
    x, y = a.get(i), b.get(i)
    if y is None:  # no record of ours (crash-oracle is an oracle bug only when ours answered)
        cls = "crash-ours"
    elif x is None:
        cls = "crash-oracle"
    elif x == y:
        cls = "SAME"
    else:
        cls = df.classify("wic", x, y, data[i])[0]
    ok = cls == "SAME" or cls.startswith("known:") or cls == "crash-oracle" or notes[i].startswith("open")
    bad += not ok
    print(i, cls, "" if ok else "FAIL")
print(f"WIC-DIFFFUZZ-LINUX: {len(notes)} cases, {bad} failure(s)")
sys.exit(1 if bad else 0)
EOF
}
if [ "${1:-}" = --selftest ]; then
    T=$(mktemp -d)
    trap 'rm -rf "$T"' EXIT
    printf '# known x\n0 00\n# known y\n1 00\n# known z\n2 00\n# known w\n3 00\n' > "$T/c"
    c="conv copy 0,0 37x23 b24 s111 n2553 = "
    h="init 0;decoder 0;container 0 cdd2197f;frames 0 1;frame 0;size 0 37x23;format 0 ff353d02;convinit 2 0;"
    printf 'R 0 init 0;\nR 1 %s%s88982f81;conv px -;\nR 2 %s%s88982f81;\r\nR 3 init 0;\n' "$h" "$c" "$h" "$c" > "$T/o"
    printf 'R 0 init 0;\nR 1 %s%s80004005;conv px -;\nR 2 %s%s88982f60;\r\n' "$h" "$c" "$h" "$c" > "$T/u"
    out=$(classify "$T/o" "$T/u" "$T/c" || true)
    grep -qx "0 SAME " <<<"$out" && grep -qx "1 known:wic-conv-source-error " <<<"$out" && grep -qx "2 mismatch FAIL" <<<"$out" \
        && grep -qx "3 crash-ours FAIL" <<<"$out" && grep -q "4 cases, 2 failure" <<<"$out" && { echo "SELFTEST OK"; exit 0; }
    echo "$out"; echo "SELFTEST FAILED"; exit 1
fi
CASES=$(realpath "${1:-$ROOT/tests/engine/difffuzz/regress/wic.cases}")
OUT=${2:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/wic-difffuzz-linux}
mkdir -p "$OUT/bin"
cd "$OUT"
CC=x86_64-w64-mingw32-gcc
TGT=${CARGO_TARGET_DIR:-$OUT/target}
SPEC=$OUT/windowscodecs.spec
SPEC_SHA=c87a76c28764bb8e383544288e8b9f3860bd7abeb7ccc26b4f05c14f175eafca
[ -s "$SPEC" ] || curl -fsSL https://gitlab.winehq.org/wine/wine/-/raw/wine-9.0/dlls/windowscodecs/windowscodecs.spec -o "$SPEC"
got=$(sha256sum "$SPEC")
[ "${got%% *}" = "$SPEC_SHA" ] || { echo "wic-difffuzz-linux: $SPEC is not Wine 9.0's windowscodecs.spec (sha256 ${got%% *})" >&2; exit 1; }
( cd "$ROOT" && CARGO_TARGET_DIR=$TGT cargo rustc -q -p vmmate-wic --release --target x86_64-pc-windows-gnu --crate-type cdylib )
cp "$TGT/x86_64-pc-windows-gnu/release/vmmate_wic.dll" bin/
python3 -I - "$SPEC" > front.def <<'EOF'
import re, sys
served = {"DllGetClassObject", "WICCreateImagingFactory_Proxy", "DllRegisterServer", "DllUnregisterServer", "WICConvertBitmapSource"}
out = ["LIBRARY windowscodecs.dll", "EXPORTS"]
for line in open(sys.argv[1]):
    m = re.match(r"^(\d+|@)\s+(stdcall|cdecl|stub|varargs|extern)\s+((?:-\S+\s+)*)(\w+)", line)
    if not m or m.group(2) == "stub":
        continue
    ordinal, _, flags, name = m.groups()
    target = "vmmate_wic" if name in served else "windowscodecs_wine"
    o = f" @{ordinal}" if ordinal != "@" else ""
    priv = " PRIVATE" if "-private" in flags or name.startswith("Dll") else ""
    out.append(f"    {name}={target}.{name}{o}{priv}")
print("\n".join(out))
EOF
printf 'int __stdcall entry(void *h, unsigned r, void *x) { (void)h; (void)r; (void)x; return 1; }\n' > front.c
$CC -shared -nostdlib -Wl,-e,entry -o bin/windowscodecs.dll front.c front.def
cp /usr/lib/x86_64-linux-gnu/wine/x86_64-windows/windowscodecs.dll bin/windowscodecs_wine.dll
$CC -O1 -w -o bin/dfz_wic.exe "$ROOT/tests/engine/difffuzz/dfz_wic.c" -lole32 -lwindowscodecs -luuid
export WINEPREFIX=$OUT/pfx WINEDEBUG=-all
[ -d "$WINEPREFIX/drive_c/windows/system32" ] || /usr/lib/wine/wine64 wineboot -i > /dev/null 2>&1 || true
cp bin/windowscodecs.dll bin/vmmate_wic.dll bin/windowscodecs_wine.dll "$WINEPREFIX/drive_c/windows/system32/"
cp bin/dfz_wic.exe "$WINEPREFIX/drive_c/"
grep -v '^#' "$CASES" | grep -v '^$' > "$WINEPREFIX/drive_c/cases.txt"
# the module serves a process only when VMMATE_WIC=1 reaches it: the ours arm sets it and must show
# Rust calls in its modstats, or it compared Wine with Wine
for arm in oracle ours; do
    sw="VMMATE_WINDOWSCODECS_WINE=*"
    [ $arm = ours ] && sw="${WIC_DFZ_OURS:-VMMATE_WIC=1}"
    rm -rf "$WINEPREFIX/drive_c/stats-$arm" && mkdir -p "$WINEPREFIX/drive_c/stats-$arm"
    rc=0
    env "$sw" VMMATE_MODSTATS="C:\stats-$arm" WINEDLLOVERRIDES="windowscodecs=n,b" \
        timeout 600 /usr/lib/wine/wine64 'C:\dfz_wic.exe' replay 'C:\cases.txt' v > "$arm.out" 2>&1 || rc=$?
    # an arm that did not run (wine missing, broken prefix, timeout) must not pass as "no differences"
    if [ $rc -ne 0 ] || ! grep -qE $'^done\r?$' "$arm.out" || ! grep -q '^R ' "$arm.out"; then
        echo "wic-difffuzz-linux: the $arm replay did not finish (exit $rc; $(grep -c '^R ' "$arm.out" || true) records): $OUT/$arm.out" >&2
        exit 1
    fi
    rust=$(cat "$WINEPREFIX/drive_c/stats-$arm"/*.modstats 2>/dev/null | awk '!/^#/ { r += $2 } END { print r + 0 }')
    echo "wic-difffuzz-linux: $arm arm: rust $rust"
    if { [ $arm = ours ] && [ "$rust" -eq 0 ]; } || { [ $arm = oracle ] && [ "$rust" -ne 0 ]; }; then
        echo "wic-difffuzz-linux: the $arm arm served $rust calls in Rust (ours must serve some, the oracle none)" >&2
        exit 1
    fi
done
export VMMATE_DFZ_DJPEG_IJG=${VMMATE_DFZ_DJPEG_IJG:-$("$ROOT/scripts/ijg-djpeg.sh")}
classify oracle.out ours.out "$CASES"
