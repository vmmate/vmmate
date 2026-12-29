#!/usr/bin/env bash
# Self-contained regression test for crates/vmmate-xtajit/build.sh; isolated stubs under mktemp.
set -euo pipefail
REPO=$(cd "$(dirname "$0")/.." && pwd -P)
TMP=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/test-engine-writers.XXXXXX")" && pwd -P)
trap 'rm -rf "$TMP"' EXIT
NL=$'\n'
FH="$TMP/home" FR="$TMP/repo" SB="$TMP/bin" B="$TMP/wb" S="$TMP/ws" OC="$TMP/other" SL="$TMP/stamp.log"
mkdir -p "$FH/.cargo/bin" "$SB" "$OC" "$TMP/tmp" "$FR/crates/vmmate-xtajit/pe" "$FR/engine/arm64" "$FR/scripts" "$FR/profiles/pgo" "$B/tools/winegcc" "$B/include" "$S/include/msvcrt"
cp "$REPO/crates/vmmate-xtajit/build.sh" "$FR/crates/vmmate-xtajit/build.sh"; chmod +x "$FR/crates/vmmate-xtajit/build.sh"
cp "$REPO/scripts/pgo-rustc.sh" "$FR/scripts/pgo-rustc.sh"; chmod +x "$FR/scripts/pgo-rustc.sh"
for f in wowcpu.spec wowcpu.c xtajit64.spec xtajit64.c; do printf '%s\n' "$f" > "$FR/crates/vmmate-xtajit/pe/$f"; done
printf 'MACOS_FLOOR=27.0\nexport MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\n' > "$FR/engine/macos-floor.sh"
printf 'fake-pgo-profile\n' > "$FR/profiles/pgo/vmmate.profdata"
mkstub() { cat > "$1"; chmod +x "$1"; }

printf '#!/usr/bin/env bash\necho "BLOCKED real tool: $(basename "$0") $*" >&2; exit 99\n' | mkstub "$SB/_blocked"
ln -s "$SB/_blocked" "$FH/.cargo/bin/rustc"
for t in rustc clang cc c++ gcc ld ar strip otool codesign security git xcrun xcodebuild make x86_64-w64-mingw32-clang; do ln -s "_blocked" "$SB/$t"; done

mkstub "$SB/fake-rustc" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
cname="" tgt="" out="" efn=""
while [ $# -gt 0 ]; do
  case "$1" in
    -vV|-V|--version|--print|--print=*) printf 'stub-probe\n'; exit 0 ;;
    --crate-name) [ $# -ge 2 ] || exit 91; cname=$2; shift 2 ;;
    --crate-name=*) cname=${1#--crate-name=}; shift ;;
    --target) [ $# -ge 2 ] || exit 91; tgt=$2; shift 2 ;;
    --target=*) tgt=${1#--target=}; shift ;;
    --out-dir) [ $# -ge 2 ] || exit 91; out=$2; shift 2 ;;
    --out-dir=*) out=${1#--out-dir=}; shift ;;
    -C|--codegen)
      [ $# -ge 2 ] || exit 91
      case "$2" in
        extra-filename=*) efn=${2#extra-filename=} ;;
        extra_filename=*) efn=${2#extra_filename=} ;;
      esac
      shift 2 ;;
    -Cextra-filename=*) efn=${1#-Cextra-filename=}; shift ;;
    -Cextra_filename=*) efn=${1#-Cextra_filename=}; shift ;;
    --codegen=extra-filename=*) efn=${1#--codegen=extra-filename=}; shift ;;
    --codegen=extra_filename=*) efn=${1#--codegen=extra_filename=}; shift ;;
    *) shift ;;
  esac
done
[ "${STUB_RUSTC_FAIL:-0}" = 0 ] || exit 42
[ -n "$cname" ] && [ -n "$tgt" ] && [ -n "$out" ] || { echo "fake-rustc: missing args" >&2; exit 91; }
mkdir -p "$out"
printf 'CARGO:%s:%s:%s:%s\n' "${STUB_PKG:-$cname}" "$tgt" "${CARGO_TARGET_DIR:-}" "${STUB_TAG:-0}" > "$out/lib${cname}${efn}.dylib"
EOF

mkstub "$FH/.cargo/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[ "${1:-}" = rustc ] || { echo "stub cargo: expected rustc, got ${1:-}" >&2; exit 91; }
case "${CARGO_TARGET_DIR:-}" in /*) ;; *) echo "stub cargo: non-absolute CARGO_TARGET_DIR='${CARGO_TARGET_DIR:-}'" >&2; exit 91 ;; esac
pkg="" tgt=""; while [ $# -gt 0 ]; do case "$1" in -p|--package) pkg=$2; shift 2 ;; -p=*) pkg=${1#-p=}; shift ;; --package=*) pkg=${1#--package=}; shift ;; --target) tgt=$2; shift 2 ;; --target=*) tgt=${1#--target=}; shift ;; *) shift ;; esac; done
[ -n "$pkg" ] && [ -n "$tgt" ] || { echo "stub cargo: missing -p/--target" >&2; exit 91; }
if [ "${STUB_CACHE_HIT:-0}" = 1 ]; then exit 0; fi
cname=$(printf '%s' "$pkg" | tr - _)
rel_dir="$CARGO_TARGET_DIR/$tgt/release"
out="$rel_dir/lib${cname}.dylib"
if [ -n "${RUSTC_WRAPPER:-}" ]; then
  STUB_PKG="$pkg" "$RUSTC_WRAPPER" "$(command -v fake-rustc)" \
    --crate-name "$cname" --crate-type cdylib --target "$tgt" --emit=dep-info,link \
    --out-dir "$rel_dir/deps" -C extra-filename=-stub1234 \
    -C "profile-use=${VMMATE_PGO_EXPECT_PROFILE:-}" -C llvm-args=-no-pgo-warn-mismatch
  cp "$rel_dir/deps/lib${cname}-stub1234.dylib" "$out"
else
  mkdir -p "$rel_dir"
  printf 'CARGO:%s:%s:%s:%s\n' "$pkg" "$tgt" "$CARGO_TARGET_DIR" "${STUB_TAG:-0}" > "$out"
fi
EOF
ln -s "$FH/.cargo/bin/cargo" "$SB/cargo"
printf '#!/usr/bin/env bash\nset -euo pipefail\nout="" src=""; while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift 2 ;; *.c) src=$1; shift ;; *) shift ;; esac; done\n[ -n "$out" ] && [ -f "$src" ] || exit 92; printf "OBJ:%%s:%%s:%%s\\n" "$(basename "$0")" "$(basename "$src")" "${STUB_TAG:-0}" > "$out"\n' | mkstub "$SB/aarch64-w64-mingw32-clang"
ln -s "aarch64-w64-mingw32-clang" "$SB/arm64ec-w64-mingw32-clang"
printf '#!/usr/bin/env bash\nset -euo pipefail\nout="" arch="" spec="" obj=""; while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift 2 ;; -b) arch=$2; shift 2 ;; *.spec) spec=$1; shift ;; *.o) obj=$1; shift ;; *) shift ;; esac; done\n[ -n "$out" ] && [ -n "$arch" ] && [ -f "$spec" ] && [ -f "$obj" ] || exit 93; printf "DLL:%%s:%%s\\n" "$arch" "$(cat "$obj")" > "$out"\n' | mkstub "$B/tools/winegcc/winegcc"
printf '#!/usr/bin/env bash\nset -euo pipefail\n[ "${1:-}" = --strip-debug ] && [ -f "${2:-}" ] || exit 94\nprintf "STRIPPED\\n" >> "$2"\n' | mkstub "$SB/llvm-strip"
printf '#!/usr/bin/env bash\nset -euo pipefail\n[ "${1:-}" = -gU ] && [ -f "${2:-}" ] || exit 95\ncase "$(cat "$2")" in CARGO:vmmate-d3d-ndll:*) printf "0 T _vmm_ndll_abi\\n0 T _vmm_ndll_exports\\n0 T _vmm_ndll_call\\n0 T _vmm_ndll_host\\n" ;; CARGO:vmmate-xtajit:*) printf "0 T ___wine_unix_call_funcs\\n" ;; *) exit 95 ;; esac\n' | mkstub "$SB/nm"
printf '#!/usr/bin/env bash\n[ "${1:-}" = --verify ] || exit 96\nprintf "%%s\\n" "%s"\n' "$SB" | mkstub "$FR/engine/install-llvm-mingw.sh"
cat > "$FR/scripts/pgo.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
t="\${CARGO_TARGET_DIR:-$FR/target}"
p="\${VMMATE_PGO_PROFILE:-$FR/profiles/pgo/vmmate.profdata}"
case "\${1:-}" in
  line) printf 'use 0123456789ab (LLVM stub, profiles/pgo/vmmate.profdata)\\n' ;;
  dir) printf '%s/pgo-use-stub\\n' "\$t" ;;
  cargo)
    shift
    p_real=\$(python3 -I -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "\$p")
    CARGO_TARGET_DIR="\$t/pgo-use-stub" RUSTC_WRAPPER="$FR/scripts/pgo-rustc.sh" \\
      VMMATE_PGO_EXPECT_MODE=use VMMATE_PGO_EXPECT_TARGET=aarch64-apple-darwin \\
      VMMATE_PGO_EXPECT_PROFILE="\$p_real" "\$HOME/.cargo/bin/cargo" "\$@"
    ;;
  *) exit 96 ;;
esac
EOF
chmod +x "$FR/scripts/pgo.sh"

cat > "$FR/scripts/check-build-flags.py" <<'EOF'
import os, sys
if len(sys.argv) < 3 or sys.argv[1] != "--fresh": sys.exit(97)
for p in sys.argv[2:]:
    if not os.path.isfile(p): sys.exit(97)
    with open(p, "rb") as f:
        if f.read(6) != b"CARGO:": sys.exit(97)
EOF
printf 'LOG = "%s"\n' "$SL" > "$FR/engine/arm64/engine-stamp.py"
cat >> "$FR/engine/arm64/engine-stamp.py" <<'EOF'
import argparse, os, sys
p = argparse.ArgumentParser(); r = p.add_subparsers(dest="cmd", required=True).add_parser("record")
r.add_argument("app"); r.add_argument("--component", required=True); r.add_argument("--root", required=True); r.add_argument("--pgo", default="")
r.add_argument("--flag", action="append", default=[]); r.add_argument("--crate", action="append", default=[]); r.add_argument("--path", action="append", default=[]); r.add_argument("files", nargs="*")
a, extras = p.parse_known_args()
if extras:
    if a.cmd != "record":
        p.error("unrecognized arguments: {}".format(" ".join(extras)))
    bad = [t for t in extras if not t or t.startswith("-") or "\x00" in t]
    if bad:
        p.error("unrecognized arguments: {}".format(" ".join(bad)))
    a.files = list(a.files) + extras
app = a.app.rstrip("/"); root = a.root.rstrip("/")
with open(LOG, "a", encoding="utf-8") as fh:
    fh.write("|".join([a.cmd, app, a.component, root, a.pgo, ",".join(sorted(a.flag)), ",".join(sorted(a.crate)), ",".join(sorted(a.files))]) + "\n")
if a.cmd != "record" or not a.files or os.path.islink(app) or not os.path.isdir(app): sys.exit(98)
cur = app
for part in ("Contents", "Resources", "wine"):
    cur = os.path.join(cur, part)
    if os.path.islink(cur) or not os.path.isdir(cur): sys.exit(98)
for rel in a.files:
    if not os.path.lexists(os.path.join(cur, rel)): sys.exit(98)
EOF

fail() { echo "FAIL: $*" >&2; exit 1; }
eq_file() { printf '%s\n' "$2" | cmp -s "$1" - || fail "$3: $1 mismatch (got: $(cat "$1" 2>/dev/null || echo '<missing>'))"; }
no_stamp() { [ ! -s "$SL" ] || fail "$1: unexpected stamp: $(cat "$SL")"; }
eq_stamp() { local g; g=$(cat "$SL" 2>/dev/null || true); [ "$g" = "$1" ] || fail "$2: stamp mismatch${NL}  want: $1${NL}  got:  $g"; }
mk_bundle() { mkdir -p "$1/Contents/Resources/wine/lib/wine/aarch64-unix" "$1/Contents/Resources/wine/lib/wine/aarch64-windows"; printf '{}\n' > "$1/Contents/Resources/vmmate-engine.json"; }
run_b() {
  local cwd=$1 tag=$2; shift 2; local envs=(); while [ "$1" != -- ]; do envs+=("$1"); shift; done; shift
  (cd "$cwd" && env -u CARGO_TARGET_DIR -u CARGO_BUILD_TARGET_DIR -u VMMATE_PGO -u VMMATE_PGO_PROFILE -u RUSTC -u CARGO_BUILD_RUSTC -u RUSTC_WRAPPER -u CARGO_BUILD_RUSTC_WRAPPER -u RUSTC_WORKSPACE_WRAPPER -u CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_BUILD_RUSTFLAGS -u CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS -u STUB_CACHE_HIT -u STUB_RUSTC_FAIL HOME="$FH" PATH="$SB:/usr/bin:/bin" TMPDIR="$TMP/tmp" STUB_TAG="$tag" ${envs[@]+"${envs[@]}"} "$FR/crates/vmmate-xtajit/build.sh" "$@")
}
check_wow() {
  local w=$1 td=$2 tag=$3 d=$4 dll
  dll="DLL:aarch64-w64-mingw32:OBJ:aarch64-w64-mingw32-clang:wowcpu.c:$tag${NL}STRIPPED"
  eq_file "$w/aarch64-windows/xtajit.dll" "$dll" "$d xtajit.dll"
  eq_file "$w/aarch64-unix/xtajit.so" "CARGO:vmmate-xtajit:aarch64-apple-darwin:$td/pgo-use-stub:$tag" "$d xtajit.so"
  eq_file "$w/aarch64-unix/vmmate_ndll_wine.so" "CARGO:vmmate-ndll-wine:aarch64-apple-darwin:$td:$tag" "$d ndll_wine"
  eq_file "$w/aarch64-unix/libvmmate_d3d_ndll.dylib" "CARGO:vmmate-d3d-ndll:aarch64-apple-darwin:$td/pgo-use-stub:$tag" "$d d3d_ndll"
  grep -q '^xtajit\.so: use ' "$w/aarch64-unix/vmmate-pgo.txt" && grep -q '^libvmmate_d3d_ndll\.dylib: use ' "$w/aarch64-unix/vmmate-pgo.txt" || fail "$d pgo.txt"
}
PROF_SHA=$(shasum -a 256 < "$FR/profiles/pgo/vmmate.profdata" | cut -c1-64)
PGO_FL="VMMATE_PGO=,VMMATE_PGO_PROFILE_SHA256=$PROF_SHA,PGO_RUSTC_CHECK=1"
WOW_F="lib/wine/aarch64-unix/libvmmate_d3d_ndll.dylib,lib/wine/aarch64-unix/vmmate-pgo.txt,lib/wine/aarch64-unix/vmmate_ndll_wine.so,lib/wine/aarch64-unix/xtajit.so,lib/wine/aarch64-windows/xtajit.dll"
X64_F="lib/wine/aarch64-unix/vmmate-pgo.txt,lib/wine/aarch64-unix/vmmate_x64.so,lib/wine/aarch64-windows/vmmate_x64.dll"
WOW_C="vmmate-d3d-ndll,vmmate-ndll-wine,vmmate-xtajit"

# 1. ndll-perf-gate scratch call shape: writes products, never stamps even when 5 parents up is a valid Wine.app
DECOY="$TMP/decoy/Wine.app"; mk_bundle "$DECOY"; STAGE="$DECOY/a/b/c/d/stage"; mkdir -p "$STAGE/aarch64-unix" "$STAGE/aarch64-windows"; : > "$SL"
run_b "$TMP" t1 -- wow "$B" "$S" "$STAGE" >/dev/null; check_wow "$STAGE" "$FR/target" t1 "t1 scratch"; no_stamp "t1 scratch decoy"
# 2 & 3. Canonical Wine.app/Contents/Resources/wine/lib/wine for wow & x64
APP="$TMP/good/Wine.app"; mk_bundle "$APP"; W="$APP/Contents/Resources/wine/lib/wine"
: > "$SL"; run_b "$TMP" t2 -- wow "$B" "$S" "$W" >/dev/null; check_wow "$W" "$FR/target" t2 "t2 wow"; eq_stamp "record|$APP|xtajit-wow|$FR|use|$PGO_FL|$WOW_C|$WOW_F" "t2 wow"
: > "$SL"; run_b "$TMP" t3 -- "$B" "$S" "$W" >/dev/null; eq_file "$W/aarch64-windows/vmmate_x64.dll" "DLL:arm64ec-w64-mingw32:OBJ:arm64ec-w64-mingw32-clang:xtajit64.c:t3${NL}STRIPPED" "t3 x64 dll"; eq_file "$W/aarch64-unix/vmmate_x64.so" "CARGO:vmmate-xtajit:aarch64-apple-darwin:$FR/target/pgo-use-stub:t3" "t3 x64 so"; grep -q '^vmmate_x64\.so: use ' "$W/aarch64-unix/vmmate-pgo.txt" || fail "t3 pgo.txt"; eq_stamp "record|$APP|xtajit-x64|$FR|use|$PGO_FL|vmmate-xtajit|$X64_F" "t3 x64"
# 4. Reject misdirected canonical path (symlink under Wine.app) with specific text+rc and no sentinel writes
OAPP="$TMP/other_app/Wine.app"; mk_bundle "$OAPP"; OW="$OAPP/Contents/Resources/wine/lib/wine"
BAPP="$TMP/bad_app/Wine.app"; mkdir -p "$BAPP/Contents/Resources"; printf '{}\n' > "$BAPP/Contents/Resources/vmmate-engine.json"; ln -s "$OAPP/Contents/Resources/wine" "$BAPP/Contents/Resources/wine"; BADW="$BAPP/Contents/Resources/wine/lib/wine"
for rel in aarch64-unix/xtajit.so aarch64-unix/vmmate_x64.so aarch64-unix/libvmmate_d3d_ndll.dylib aarch64-unix/vmmate-pgo.txt aarch64-windows/xtajit.dll aarch64-windows/vmmate_x64.dll; do printf 'SENTINEL\n' > "$OW/$rel"; done
for mode in wow x64; do
  : > "$SL"; rc=0; if [ "$mode" = wow ]; then run_b "$TMP" "t4-$mode" -- wow "$B" "$S" "$BADW" >/dev/null 2>"$TMP/t4.err" || rc=$?; else run_b "$TMP" "t4-$mode" -- "$B" "$S" "$BADW" >/dev/null 2>"$TMP/t4.err" || rc=$?; fi
  [ "$rc" -eq 1 ] || fail "t4 $mode symlink: expected rc 1, got $rc (stderr: $(cat "$TMP/t4.err"))"
  grep -q 'symlink or non-directory intermediate in bundle path:' "$TMP/t4.err" || fail "t4 $mode symlink: unexpected stderr: $(cat "$TMP/t4.err")"
  no_stamp "t4 $mode symlink"
  for rel in aarch64-unix/xtajit.so aarch64-unix/vmmate_x64.so aarch64-unix/libvmmate_d3d_ndll.dylib aarch64-unix/vmmate-pgo.txt aarch64-windows/xtajit.dll aarch64-windows/vmmate_x64.dll; do eq_file "$OW/$rel" "SENTINEL" "t4 $mode sentinel $rel"; done
done
# 5. Stale A (repo/target) vs B (relative CARGO_BUILD_TARGET_DIR anchored to repo root, not invocation cwd)
for d in "$FR/target" "$OC/rel-b"; do for rel in aarch64-apple-darwin/release/libvmmate_ndll_wine.dylib pgo-use-stub/aarch64-apple-darwin/release/libvmmate_xtajit.dylib pgo-use-stub/aarch64-apple-darwin/release/libvmmate_d3d_ndll.dylib; do mkdir -p "$(dirname "$d/$rel")"; printf 'STALE_A\n' > "$d/$rel"; done; done
: > "$SL"; run_b "$OC" t5 CARGO_BUILD_TARGET_DIR=rel-b -- wow "$B" "$S" "$W" >/dev/null; check_wow "$W" "$FR/rel-b" t5 "t5 CARGO_BUILD_TARGET_DIR"; eq_file "$FR/target/aarch64-apple-darwin/release/libvmmate_ndll_wine.dylib" "STALE_A" "t5 stale A untouched"; eq_stamp "record|$APP|xtajit-wow|$FR|use|$PGO_FL|$WOW_C|$WOW_F" "t5 CARGO_BUILD_TARGET_DIR"
# 6. CARGO_TARGET_DIR precedence over CARGO_BUILD_TARGET_DIR (both relative, anchored to repo root)
: > "$SL"; run_b "$OC" t6 CARGO_TARGET_DIR=rel-c CARGO_BUILD_TARGET_DIR=rel-b -- wow "$B" "$S" "$W" >/dev/null; check_wow "$W" "$FR/rel-c" t6 "t6 CARGO_TARGET_DIR precedence"; eq_file "$FR/rel-b/aarch64-apple-darwin/release/libvmmate_ndll_wine.dylib" "CARGO:vmmate-ndll-wine:aarch64-apple-darwin:$FR/rel-b:t5" "t6 rel-b untouched"; eq_stamp "record|$APP|xtajit-wow|$FR|use|$PGO_FL|$WOW_C|$WOW_F" "t6 CARGO_TARGET_DIR precedence"
# 7. PGO proof across Cargo cache hits; stale/tampered dylib & missing proof fail closed before install/stamp
PAPP="$TMP/pgo_app/Wine.app"; mk_bundle "$PAPP"; PW="$PAPP/Contents/Resources/wine/lib/wine"
: > "$SL"; run_b "$TMP" t7-hit STUB_CACHE_HIT=1 CARGO_TARGET_DIR=rel-c -- wow "$B" "$S" "$PW" >/dev/null
eq_file "$PW/aarch64-windows/xtajit.dll" "DLL:aarch64-w64-mingw32:OBJ:aarch64-w64-mingw32-clang:wowcpu.c:t7-hit${NL}STRIPPED" "t7 wow cache hit dll"
eq_file "$PW/aarch64-unix/xtajit.so" "CARGO:vmmate-xtajit:aarch64-apple-darwin:$FR/rel-c/pgo-use-stub:t6" "t7 wow cache hit xtajit"
eq_file "$PW/aarch64-unix/libvmmate_d3d_ndll.dylib" "CARGO:vmmate-d3d-ndll:aarch64-apple-darwin:$FR/rel-c/pgo-use-stub:t6" "t7 wow cache hit d3d"
eq_stamp "record|$PAPP|xtajit-wow|$FR|use|$PGO_FL|$WOW_C|$WOW_F" "t7 wow cache hit"
for rel in aarch64-unix/xtajit.so aarch64-unix/libvmmate_d3d_ndll.dylib aarch64-unix/vmmate_x64.so aarch64-unix/vmmate-pgo.txt; do printf 'SENTINEL\n' > "$PW/$rel"; done
printf 'CARGO:vmmate-d3d-ndll:aarch64-apple-darwin:STALE:0\n' > "$FR/rel-c/pgo-use-stub/aarch64-apple-darwin/release/libvmmate_d3d_ndll.dylib"
: > "$SL"; rc=0; run_b "$TMP" t7-stale STUB_CACHE_HIT=1 CARGO_TARGET_DIR=rel-c -- wow "$B" "$S" "$PW" >/dev/null 2>"$TMP/t7.err" || rc=$?
[ "$rc" -eq 1 ] && grep -q 'PGO proof check failed for vmmate_d3d_ndll: dylib hash mismatch' "$TMP/t7.err" || fail "t7 stale d3d: rc=$rc stderr=$(cat "$TMP/t7.err")"
no_stamp "t7 stale d3d"; eq_file "$PW/aarch64-unix/xtajit.so" "SENTINEL" "t7 stale no xtajit install"; eq_file "$PW/aarch64-unix/libvmmate_d3d_ndll.dylib" "SENTINEL" "t7 stale no d3d install"; eq_file "$PW/aarch64-unix/vmmate-pgo.txt" "SENTINEL" "t7 stale no pgo.txt"
rm -f "$FR/rel-c/pgo-use-stub/aarch64-apple-darwin/release/libvmmate_xtajit.dylib.pgo-proof"
: > "$SL"; rc=0; run_b "$TMP" t7-miss STUB_CACHE_HIT=1 CARGO_TARGET_DIR=rel-c -- "$B" "$S" "$PW" >/dev/null 2>"$TMP/t7m.err" || rc=$?
[ "$rc" -eq 1 ] && grep -q 'PGO proof check failed for vmmate_xtajit: missing sidecar' "$TMP/t7m.err" || fail "t7 missing proof: rc=$rc stderr=$(cat "$TMP/t7m.err")"
no_stamp "t7 missing proof"; eq_file "$PW/aarch64-unix/vmmate_x64.so" "SENTINEL" "t7 missing no x64 install"
# 8. Direct pgo-rustc.sh pass/fail/probe (underscore opt normalization + extra_filename) & relative VMMATE_PGO_PROFILE anchoring
PDIR="$TMP/prof_dir"; mkdir -p "$PDIR"; printf 'direct-prof\n' > "$PDIR/my_pgo.profdata"
DT="$TMP/direct_tdir"; mkdir -p "$DT/aarch64-apple-darwin/release/deps"
env -u RUSTFLAGS PATH="$SB:/usr/bin:/bin" CARGO_TARGET_DIR="$DT" VMMATE_PGO_EXPECT_MODE=use VMMATE_PGO_EXPECT_TARGET=aarch64-apple-darwin VMMATE_PGO_EXPECT_PROFILE="$PDIR/my_pgo.profdata" STUB_TAG=t8 "$FR/scripts/pgo-rustc.sh" "$SB/fake-rustc" --crate-name vmmate_xtajit --crate-type cdylib --target aarch64-apple-darwin --emit=dep-info,link --out-dir "$DT/aarch64-apple-darwin/release/deps" -C profile_use="$PDIR/my_pgo.profdata" -C extra_filename=-ef1 >/dev/null
P8="$DT/aarch64-apple-darwin/release/libvmmate_xtajit.dylib.pgo-proof"
[ -f "$P8" ] || fail "t8 direct pass missing proof"
D8_SHA=$(shasum -a 256 < "$DT/aarch64-apple-darwin/release/deps/libvmmate_xtajit-ef1.dylib" | cut -c1-64)
P8_SHA=$(shasum -a 256 < "$PDIR/my_pgo.profdata" | cut -c1-64)
grep -q "\"dylib_sha256\": \"$D8_SHA\"" "$P8" && grep -q "\"profile_sha256\": \"$P8_SHA\"" "$P8" || fail "t8 direct pass proof hash mismatch"
DT2="$TMP/direct_fail"; mkdir -p "$DT2/aarch64-apple-darwin/release/deps"
rc=0; env PATH="$SB:/usr/bin:/bin" CARGO_TARGET_DIR="$DT2" VMMATE_PGO_EXPECT_MODE=use VMMATE_PGO_EXPECT_TARGET=aarch64-apple-darwin VMMATE_PGO_EXPECT_PROFILE="$PDIR/my_pgo.profdata" "$FR/scripts/pgo-rustc.sh" "$SB/fake-rustc" --crate-name vmmate_xtajit --crate-type cdylib --target aarch64-apple-darwin --out-dir "$DT2/aarch64-apple-darwin/release/deps" -C profile_use="$PDIR/wrong.profdata" >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 1 ] && [ ! -e "$DT2/aarch64-apple-darwin/release/libvmmate_xtajit.dylib.pgo-proof" ] || fail "t8 direct bad profile: rc=$rc"
rc=0; env PATH="$SB:/usr/bin:/bin" CARGO_TARGET_DIR="$DT2" STUB_RUSTC_FAIL=1 VMMATE_PGO_EXPECT_MODE=use VMMATE_PGO_EXPECT_TARGET=aarch64-apple-darwin VMMATE_PGO_EXPECT_PROFILE="$PDIR/my_pgo.profdata" "$FR/scripts/pgo-rustc.sh" "$SB/fake-rustc" --crate-name vmmate_xtajit --crate-type cdylib --target aarch64-apple-darwin --out-dir "$DT2/aarch64-apple-darwin/release/deps" -C profile-use="$PDIR/my_pgo.profdata" >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 42 ] && [ ! -e "$DT2/aarch64-apple-darwin/release/libvmmate_xtajit.dylib.pgo-proof" ] || fail "t8 direct rustc fail: rc=$rc"
env PATH="$SB:/usr/bin:/bin" CARGO_TARGET_DIR="$DT2" VMMATE_PGO_EXPECT_MODE=use VMMATE_PGO_EXPECT_TARGET=aarch64-apple-darwin VMMATE_PGO_EXPECT_PROFILE="$PDIR/my_pgo.profdata" "$FR/scripts/pgo-rustc.sh" "$SB/fake-rustc" --crate-name ___ --print=file-names --target aarch64-apple-darwin --crate-type cdylib >/dev/null
[ ! -e "$DT2/aarch64-apple-darwin/release/lib___.dylib.pgo-proof" ] || fail "t8 probe wrote proof"
printf 'custom-pgo-profile\n' > "$OC/rel_prof.profdata"; CP_SHA=$(shasum -a 256 < "$OC/rel_prof.profdata" | cut -c1-64)
CP_FL="VMMATE_CUSTOM_PGO=1,VMMATE_PGO=,VMMATE_PGO_PROFILE_SHA256=$CP_SHA,PGO_RUSTC_CHECK=1"
: > "$SL"; run_b "$OC" t8-prof VMMATE_PGO_PROFILE=rel_prof.profdata CARGO_TARGET_DIR=rel-p -- "$B" "$S" "$PW" >/dev/null
eq_stamp "record|$PAPP|xtajit-x64|$FR|use|$CP_FL|vmmate-xtajit|$X64_F" "t8 relative VMMATE_PGO_PROFILE"
rc=0; python3 -I "$FR/engine/arm64/engine-stamp.py" record "$APP" --component xtajit-x64 --root "$FR" --bogus 2>/dev/null || rc=$?
[ "$rc" -ne 0 ] || fail "t8 stub engine-stamp accepted option-looking extra"
echo "PASS: engine writer regressions (8/8)"
