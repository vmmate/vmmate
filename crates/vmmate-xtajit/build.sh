#!/usr/bin/env bash
# Build VMMate's x86-64 emulator DLL for ARM64EC Wine (Wine's xtajit64 interface) and install it
# into an engine next to Wine's own xtajit64.dll stub (which stays as the fallback):
#   lib/wine/aarch64-windows/vmmate_x64.dll   PE shim (ARM64EC, pe/xtajit64.c)
#   lib/wine/aarch64-unix/vmmate_x64.so       the emulator (this crate, Rust, aarch64-apple-darwin)
# ntdll loads the DLL named by HKLM\Software\Microsoft\Wow64\amd64 (default value); lane A's
# wine.inf sets "vmmate_x64.dll"; on an engine without that, set it per prefix:
#   wine reg add 'HKLM\Software\Microsoft\Wow64\amd64' /ve /d vmmate_x64.dll /f
# Usage: crates/vmmate-xtajit/build.sh <wine-build-dir> <wine-src-dir> <prefix>/lib/wine
#        crates/vmmate-xtajit/build.sh tests <out-dir>     x86-64 test programs (tests/engine/x64_*.c)
# Toolchain: the pinned llvm-mingw (engine/install-llvm-mingw.sh) + the configured ARM64EC Wine tree
# (engine/build-arm64ec.sh) for headers, winegcc, winecrt0 and ntdll's import library.
set -euo pipefail
if [ -n "${VMMATE_PGO_PROFILE:-}" ]; then
  case "$VMMATE_PGO_PROFILE" in
    /*) ;;
    *) _b_cwd=${PWD:-$(pwd)}; VMMATE_PGO_PROFILE="${_b_cwd%/}/$VMMATE_PGO_PROFILE" ;;
  esac
  export VMMATE_PGO_PROFILE
fi
HERE=$(cd "$(dirname "$0")" && pwd); ROOT=$(cd "$HERE/../.." && pwd)
ES="$ROOT/engine/arm64/engine-stamp.py"
TARGET="${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-$ROOT/target}}"
case "$TARGET" in
  /*) ;;
  *) TARGET="$ROOT/$TARGET" ;;
esac
while [ "$TARGET" != "/" ] && [ "${TARGET%/}" != "$TARGET" ]; do TARGET="${TARGET%/}"; done
export CARGO_TARGET_DIR="$TARGET"
. "$ROOT/engine/macos-floor.sh"  # minos = the macOS floor (release-v1 R0)
# engine/install-llvm-mingw.sh comes with lane A (arm64 Wine phase 2); same pinned version.
MINGW_BIN=$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null || echo "$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin")
export PATH="$MINGW_BIN:$PATH"
# an engine build is never instrumented: only scripts/pgo.sh engine builds VMMATE_PGO=gen, into a lane engine
[ "${VMMATE_PGO:-}" != gen ] || { echo "build.sh: VMMATE_PGO=gen instruments the dylibs; unset it (gen engines: scripts/pgo.sh engine)" >&2; exit 2; }
# pgo_mark <lib/wine dir> <image>...: record in aarch64-unix/vmmate-pgo.txt, one line per image, which profile it was
# built with (scripts/pgo.sh line); scripts/package.sh refuses an engine whose images were not built with PGO
pgo_mark() {
  local m="$1/aarch64-unix/vmmate-pgo.txt" l f; shift
  l=$("$ROOT/scripts/pgo.sh" line)
  for f in "$@"; do
    { grep -v "^$f: " "$m" 2>/dev/null || true; echo "$f: $l"; } > "$m.new" && mv "$m.new" "$m"
  done
}
# Map scripts/pgo.sh's status line to engine-stamp.py's --pgo value (use, gen, or none).
pgo_stamp_mode() {
  case "$("$ROOT/scripts/pgo.sh" line)" in
    "use "*) echo use ;;
    "gen "*) echo gen ;;
    *) echo none ;;
  esac
}
# verify_pgo_proof <pgo_dir> <profile_path> <crate_name> <dylib_path>
# Fails closed unless <dylib_path>.pgo-proof in <pgo_dir> binds raw dylib SHA-256 and profile SHA-256.
verify_pgo_proof() {
  python3 -I - "$1" "$2" "$3" "$4" <<'PY'
import hashlib, json, os, re, stat, sys

pgo_dir, profile_path, crate, dylib_path = sys.argv[1:5]
HEX64 = re.compile(r"^[0-9a-f]{64}$")

def fail(msg):
    sys.stderr.write("build.sh: PGO proof check failed for {}: {}\n".format(crate, msg))
    sys.exit(1)

def sha256_nofollow(path, label):
    try:
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    except OSError as exc:
        fail("cannot open {} ({}): {}".format(label, path, exc))
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            fail("{} is not a regular file: {}".format(label, path))
        h = hashlib.sha256()
        while True:
            chunk = os.read(fd, 1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
        return h.hexdigest()
    finally:
        os.close(fd)

pgo_abs = os.path.abspath(pgo_dir)
if not os.path.isdir(pgo_abs) or os.path.islink(pgo_abs):
    fail("invalid PGO target dir: {}".format(pgo_dir))
pgo_real = os.path.realpath(pgo_abs)

dylib_abs = os.path.abspath(dylib_path)
if dylib_abs != pgo_abs and not dylib_abs.startswith(pgo_abs + os.sep):
    fail("dylib path outside PGO target dir: {}".format(dylib_path))
cur = pgo_abs
for seg in os.path.relpath(dylib_abs, pgo_abs).split(os.sep)[:-1]:
    cur = os.path.join(cur, seg)
    try:
        st = os.lstat(cur)
    except OSError as exc:
        fail("cannot stat intermediate dir {}: {}".format(cur, exc))
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        fail("symlink or non-directory intermediate: {}".format(cur))

dylib_real = os.path.realpath(dylib_abs)
if not dylib_real.startswith(pgo_real + os.sep):
    fail("dylib canonical path escapes PGO target dir: {}".format(dylib_path))

proof_path = dylib_abs + ".pgo-proof"
if not os.path.lexists(proof_path):
    fail("missing sidecar {}".format(proof_path))
if os.path.realpath(proof_path) != dylib_real + ".pgo-proof":
    fail("proof sidecar path mismatch: {}".format(proof_path))

got_dylib_sha = sha256_nofollow(dylib_abs, "dylib")
want_prof_sha = sha256_nofollow(os.path.realpath(profile_path), "profile")

try:
    fd = os.open(proof_path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
except OSError as exc:
    fail("cannot open sidecar {}: {}".format(proof_path, exc))
try:
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode) or st.st_size > 4096:
        fail("invalid sidecar file {}".format(proof_path))
    raw = os.read(fd, 4097)
finally:
    os.close(fd)
if len(raw) > 4096:
    fail("sidecar too large {}".format(proof_path))

try:
    data = json.loads(raw.decode("utf-8"))
except Exception as exc:
    fail("malformed sidecar JSON: {}".format(exc))

req = {"schema", "mode", "target", "crate", "dylib_sha256", "profile_sha256"}
if not isinstance(data, dict) or set(data.keys()) != req:
    fail("unexpected sidecar schema keys")
if type(data["schema"]) is not int or data["schema"] != 1:
    fail("unsupported sidecar schema {!r}".format(data.get("schema")))
if data["mode"] != "use" or data["target"] != "aarch64-apple-darwin" or data["crate"] != crate:
    fail("sidecar metadata mismatch")
if not isinstance(data["dylib_sha256"], str) or not HEX64.match(data["dylib_sha256"]) or data["dylib_sha256"] != got_dylib_sha:
    fail("dylib hash mismatch (stale or unchecked dylib)")
if not isinstance(data["profile_sha256"], str) or not HEX64.match(data["profile_sha256"]) or data["profile_sha256"] != want_prof_sha:
    fail("profile hash mismatch")

print(want_prof_sha)
PY
}

pgo_stamp_args() {
  local mode eff shipped sha pgo_checked=${1:-0} verified_sha=${2:-}
  mode=$(pgo_stamp_mode)
  PGO_STAMP_ARGS=(--pgo "$mode" --flag "VMMATE_PGO=${VMMATE_PGO:-}")
  if [ "$mode" = use ]; then
    shipped="$ROOT/profiles/pgo/vmmate.profdata"
    eff="${VMMATE_PGO_PROFILE:-$shipped}"
    sha=$(shasum -a 256 < "$eff" | cut -c1-64)
    case "$sha" in *[!0123456789abcdef]*|'') echo "pgo_stamp_args: bad profile sha256" >&2; return 1 ;; esac
    [ "${#sha}" -eq 64 ] || { echo "pgo_stamp_args: bad profile sha256" >&2; return 1; }
    if [ "$pgo_checked" != 1 ] || [ -z "$verified_sha" ] || [ "$verified_sha" != "$sha" ]; then
      echo "pgo_stamp_args: missing or mismatched PGO proof for profile $sha" >&2
      return 1
    fi
    PGO_STAMP_ARGS+=(--flag "VMMATE_PGO_PROFILE_SHA256=$sha")
    PGO_STAMP_ARGS+=(--flag "PGO_RUSTC_CHECK=1")
    if [ ! -f "$shipped" ] || [ -L "$shipped" ] || ! cmp -s "$eff" "$shipped"; then
      PGO_STAMP_ARGS+=(--flag "VMMATE_CUSTOM_PGO=1")
    fi
  fi
}

# Resolve <Wine.app> only when <lib/wine dir> is an exact */Contents/Resources/wine/lib/wine
# bundle path with no symlink intermediates and matching canonical destination. Non-bundle
# scratch directories (e.g. scripts/ndll-perf-gate.sh's $stage, or x64 scratch output) print
# nothing and return 0 so they install without stamping any bundle. Malformed Wine.app-like
# or symlinked bundle paths fail closed.
resolve_bundle_app() {
  python3 -I - "$1" <<'PY'
import os
import stat
import sys

raw = sys.argv[1]
if not raw or "\x00" in raw:
    sys.stderr.write("build.sh: invalid destination path\n")
    sys.exit(1)

BUNDLE_TAIL = ("Contents", "Resources", "wine", "lib", "wine")

def split_parts(p):
    return tuple(seg for seg in p.split("/") if seg and seg != ".")

def has_bundle_markers(parts):
    low = tuple(seg.lower() for seg in parts)
    for i in range(len(low) - 1):
        if low[i] == "contents" and low[i + 1] == "resources":
            return True
        if low[i].endswith(".app") and low[i + 1] in ("contents", "wine"):
            return True
        if (
            i + 2 < len(low)
            and low[i].endswith(".app")
            and low[i + 1] == "lib"
            and low[i + 2] == "wine"
        ):
            return True
    if low and low[-1].endswith(".app"):
        return True
    return False

if not os.path.exists(raw) or not os.path.isdir(raw):
    sys.stderr.write("build.sh: destination is not an existing directory: {}\n".format(raw))
    sys.exit(1)

raw_parts = split_parts(raw)
w_abs = os.path.abspath(raw)
abs_parts = split_parts(w_abs)
w_real = os.path.realpath(raw)
real_parts = split_parts(w_real)

abs_is_exact = len(abs_parts) >= 6 and abs_parts[-5:] == BUNDLE_TAIL
real_is_exact = len(real_parts) >= 6 and real_parts[-5:] == BUNDLE_TAIL
raw_tail_exact = len(raw_parts) >= 5 and raw_parts[-5:] == BUNDLE_TAIL

if abs_is_exact:
    if not raw_tail_exact:
        sys.stderr.write("build.sh: malformed bundle destination path: {}\n".format(raw))
        sys.exit(1)
    if any(seg.lower() == "wine.app" for seg in abs_parts[:-6]):
        sys.stderr.write("build.sh: malformed nested Wine.app path: {}\n".format(raw))
        sys.exit(1)
    app_abs = "/" + "/".join(abs_parts[:-5])
    cur = app_abs
    for sub in ("",) + BUNDLE_TAIL:
        if sub:
            cur = os.path.join(cur, sub)
        try:
            st = os.lstat(cur)
        except OSError as exc:
            sys.stderr.write("build.sh: cannot stat bundle component {}: {}\n".format(cur, exc))
            sys.exit(1)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            sys.stderr.write("build.sh: symlink or non-directory intermediate in bundle path: {}\n".format(cur))
            sys.exit(1)
    for leaf_dir in ("aarch64-windows", "aarch64-unix"):
        leaf_path = os.path.join(w_abs, leaf_dir)
        if os.path.lexists(leaf_path):
            lst = os.lstat(leaf_path)
            if stat.S_ISLNK(lst.st_mode) or not stat.S_ISDIR(lst.st_mode):
                sys.stderr.write("build.sh: symlink or non-directory install subdir in bundle path: {}\n".format(leaf_path))
                sys.exit(1)
    app_real = os.path.realpath(app_abs)
    expected_w_real = os.path.join(app_real, *BUNDLE_TAIL)
    if app_real == "/" or w_real != expected_w_real or os.path.realpath(w_abs) != w_real:
        sys.stderr.write(
            "build.sh: bundle destination canonical mismatch: {} -> {} (expected {})\n".format(
                raw, w_real, expected_w_real
            )
        )
        sys.exit(1)
    print(app_real)
    sys.exit(0)

if real_is_exact or has_bundle_markers(raw_parts) or has_bundle_markers(abs_parts) or has_bundle_markers(real_parts):
    sys.stderr.write(
        "build.sh: malformed Wine.app/bundle destination (expected */Contents/Resources/wine/lib/wine): {}\n".format(
            raw
        )
    )
    sys.exit(1)

sys.exit(0)
PY
}

if [ "${1:-}" = tests ]; then
  OUT=$(mkdir -p "${2:?out dir}" && cd "$2" && pwd)
  for t in x64_hello x64_threads x64_bench x64_loadlib x64_misaligned_call x64_stale_slot_call x64_smc x64_rbp_lock; do
    x86_64-w64-mingw32-clang -O2 -Wall -o "$OUT/$t.exe" "$ROOT/tests/engine/$t.c"
  done
  x86_64-w64-mingw32-clang -O2 -Wall -shared -DX64_DLL -o "$OUT/x64_dll.dll" "$ROOT/tests/engine/x64_loadlib.c"
  echo "built x64 tests in $OUT"
  exit 0
fi

if [ "${1:-}" = wow ]; then
  # xtajit.dll (plain aarch64 PE, pe/wowcpu.c) for an engine built with i386 (WoW64): the WoW64 x86
  # CPU DLL under its Windows name (Windows on ARM and Wine name it xtajit.dll; HKLM\Software\
  # Microsoft\Wow64\x86 and wow64.dll's default), its unix side xtajit.so beside it.
  #   crates/vmmate-xtajit/build.sh wow <wine-build-dir (arm64ec,aarch64,i386)> <wine-src-dir> <prefix>/lib/wine
  B=$(cd "${2:?wine build dir}" && pwd); S=$(cd "${3:?wine source dir}" && pwd); W=${4:?lib/wine dir}
  APP=$(resolve_bundle_app "$W")
  pgo_mode_before=$(pgo_stamp_mode)
  OUT="$ROOT/target/xtajit"; mkdir -p "$OUT"
  # scripts/pgo.sh: the release profile plus PGO with the checked-in profile (profiles/pgo; VMMATE_PGO=0 off)
  (cd "$ROOT" && "$ROOT/scripts/pgo.sh" cargo rustc -q --release -p vmmate-xtajit --target aarch64-apple-darwin --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/xtajit.so)
  SO_PGO_DIR=$("$ROOT/scripts/pgo.sh" dir)
  SO="$SO_PGO_DIR/aarch64-apple-darwin/release/libvmmate_xtajit.dylib"
  python3 -I "$ROOT/scripts/check-build-flags.py" --fresh "$SO" >/dev/null || { echo "stale $SO" >&2; exit 1; }
  N=xtajit
  cp "$HERE/pe/wowcpu.spec" "$OUT/$N.spec"
  aarch64-w64-mingw32-clang -c -o "$OUT/wowcpu.o" "$HERE/pe/wowcpu.c" -I"$HERE/pe" -I"$B/include" \
    -I"$S/include" -I"$S/include/msvcrt" -D_MSVCR_VER=0 -D__WINESRC__ -D_CRTIMP= -D__WINE_PE_BUILD \
    -fno-strict-aliasing -ffunction-sections -O2 -Wall --no-default-config
  "$B/tools/winegcc/winegcc" -o "$OUT/$N.dll" --wine-objdir "$B" -b aarch64-w64-mingw32 \
    -Wl,--wine-builtin -shared "$OUT/$N.spec" -nodefaultlibs "$OUT/wowcpu.o" \
    "$B/dlls/wow64/aarch64-windows/libwow64.a" "$B/dlls/ntdll/aarch64-windows/libntdll.a" \
    "$B/dlls/winecrt0/aarch64-windows/libwinecrt0.a" --no-default-config
  llvm-strip --strip-debug "$OUT/$N.dll"
  # the LGPL provider of native exports that share Wine's lock protocol (crates/vmmate-ndll-wine,
  # docs/designs/native-dlls.md section 7): a separate dylib the emulator dlopens beside itself
  (cd "$ROOT" && "$HOME/.cargo/bin/cargo" rustc -q --release -p vmmate-ndll-wine --target aarch64-apple-darwin --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/vmmate_ndll_wine.so)
  NDLL="$TARGET/aarch64-apple-darwin/release/libvmmate_ndll_wine.dylib"
  python3 -I "$ROOT/scripts/check-build-flags.py" --fresh "$NDLL" >/dev/null ||
    { echo "stale $NDLL" >&2; exit 1; }
  # the own (GPL) D3D11/DXGI provider (crates/vmmate-d3d-ndll, docs/designs/d3d-wow64-native.md), NDLL slot 1: the
  # emulator dlopens it from its own directory only with VMMATE_D3D_WOW64_NATIVE on; never linked to either side
  (cd "$ROOT" && "$ROOT/scripts/pgo.sh" cargo rustc -q --release -p vmmate-d3d-ndll --target aarch64-apple-darwin --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_d3d_ndll.dylib)
  D3N_PGO_DIR=$("$ROOT/scripts/pgo.sh" dir)
  D3N="$D3N_PGO_DIR/aarch64-apple-darwin/release/libvmmate_d3d_ndll.dylib"
  python3 -I "$ROOT/scripts/check-build-flags.py" --fresh "$D3N" >/dev/null || { echo "stale $D3N" >&2; exit 1; }
  for f in vmm_ndll_abi vmm_ndll_exports vmm_ndll_call vmm_ndll_host; do
    nm -gU "$D3N" | grep -q " _$f\$" || { echo "libvmmate_d3d_ndll.dylib lacks $f" >&2; exit 1; }
  done
  pgo_mode_after=$(pgo_stamp_mode)
  pgo_checked=0 pgo_sha=""
  if [ "$pgo_mode_before" != "$pgo_mode_after" ]; then
    echo "build.sh: PGO mode changed during build ($pgo_mode_before -> $pgo_mode_after)" >&2
    exit 1
  fi
  if [ "$pgo_mode_after" = use ]; then
    [ "$SO_PGO_DIR" = "$D3N_PGO_DIR" ] || { echo "build.sh: PGO target dir changed during build" >&2; exit 1; }
    pgo_eff="${VMMATE_PGO_PROFILE:-$ROOT/profiles/pgo/vmmate.profdata}"
    pgo_sha=$(verify_pgo_proof "$SO_PGO_DIR" "$pgo_eff" vmmate_xtajit "$SO")
    pgo_sha2=$(verify_pgo_proof "$D3N_PGO_DIR" "$pgo_eff" vmmate_d3d_ndll "$D3N")
    [ "$pgo_sha" = "$pgo_sha2" ] || { echo "build.sh: PGO profile changed between xtajit and d3d-ndll proof checks" >&2; exit 1; }
    pgo_checked=1
  fi
  install -m 644 "$OUT/$N.dll" "$W/aarch64-windows/$N.dll"
  install -m 755 "$SO" "$W/aarch64-unix/$N.so"
  install -m 755 "$NDLL" "$W/aarch64-unix/vmmate_ndll_wine.so"
  install -m 755 "$D3N" "$W/aarch64-unix/libvmmate_d3d_ndll.dylib"
  pgo_mark "$W" $N.so libvmmate_d3d_ndll.dylib
  if [ -n "$APP" ]; then
    pgo_stamp_args "$pgo_checked" "$pgo_sha"
    python3 -I "$ES" record "$APP" --component xtajit-wow --root "$ROOT" \
      "${PGO_STAMP_ARGS[@]}" \
      --crate vmmate-xtajit --crate vmmate-ndll-wine --crate vmmate-d3d-ndll \
      "lib/wine/aarch64-windows/$N.dll" \
      "lib/wine/aarch64-unix/$N.so" \
      lib/wine/aarch64-unix/vmmate_ndll_wine.so \
      lib/wine/aarch64-unix/libvmmate_d3d_ndll.dylib \
      lib/wine/aarch64-unix/vmmate-pgo.txt
  fi
  echo "$N (vmmate i386 emulator), vmmate_ndll_wine.so and libvmmate_d3d_ndll.dylib installed into $W"
  exit 0
fi

B=$(cd "${1:?wine build dir}" && pwd); S=$(cd "${2:?wine source dir}" && pwd); W=${3:?lib/wine dir}
APP=$(resolve_bundle_app "$W")
pgo_mode_before=$(pgo_stamp_mode)
OUT="$ROOT/target/xtajit"; mkdir -p "$OUT"

# one crate type per build keeps fat LTO: the manifest's crate type is rlib
(cd "$ROOT" && "$ROOT/scripts/pgo.sh" cargo rustc -q --release -p vmmate-xtajit --target aarch64-apple-darwin --crate-type cdylib \
  -- -C link-arg=-Wl,-install_name,@rpath/xtajit.so)
SO_PGO_DIR=$("$ROOT/scripts/pgo.sh" dir)
SO="$SO_PGO_DIR/aarch64-apple-darwin/release/libvmmate_xtajit.dylib"
python3 -I "$ROOT/scripts/check-build-flags.py" --fresh "$SO" >/dev/null || { echo "stale $SO" >&2; exit 1; }
nm -gU "$SO" | grep -q ___wine_unix_call_funcs || { echo "xtajit64.so lacks __wine_unix_call_funcs" >&2; exit 1; }
pgo_mode_after=$(pgo_stamp_mode)
pgo_checked=0 pgo_sha=""
if [ "$pgo_mode_before" != "$pgo_mode_after" ]; then
  echo "build.sh: PGO mode changed during build ($pgo_mode_before -> $pgo_mode_after)" >&2
  exit 1
fi
if [ "$pgo_mode_after" = use ]; then
  pgo_eff="${VMMATE_PGO_PROFILE:-$ROOT/profiles/pgo/vmmate.profdata}"
  pgo_sha=$(verify_pgo_proof "$SO_PGO_DIR" "$pgo_eff" vmmate_xtajit "$SO")
  pgo_checked=1
fi

N=vmmate_x64
cp "$HERE/pe/xtajit64.spec" "$OUT/$N.spec"
arm64ec-w64-mingw32-clang -c -o "$OUT/xtajit64.o" "$HERE/pe/xtajit64.c" -I"$HERE/pe" -I"$B/include" \
  -I"$S/include" -I"$S/include/msvcrt" -D_MSVCR_VER=0 -D__WINESRC__ -D_CRTIMP= -D__WINE_PE_BUILD \
  -DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000 -fno-strict-aliasing -ffunction-sections -O2 -Wall \
  --no-default-config
"$B/tools/winegcc/winegcc" -o "$OUT/$N.dll" --wine-objdir "$B" -b arm64ec-w64-mingw32 \
  -Wl,--wine-builtin -shared "$OUT/$N.spec" -nodefaultlibs "$OUT/xtajit64.o" \
  "$B/dlls/ntdll/aarch64-windows/libntdll.a" "$B/dlls/winecrt0/aarch64-windows/libwinecrt0.a" --no-default-config
llvm-strip --strip-debug "$OUT/$N.dll"

install -m 644 "$OUT/$N.dll" "$W/aarch64-windows/$N.dll"
install -m 755 "$SO" "$W/aarch64-unix/$N.so"
pgo_mark "$W" $N.so
if [ -n "$APP" ]; then
  pgo_stamp_args "$pgo_checked" "$pgo_sha"
  python3 -I "$ES" record "$APP" --component xtajit-x64 --root "$ROOT" \
    "${PGO_STAMP_ARGS[@]}" \
    --crate vmmate-xtajit \
    "lib/wine/aarch64-windows/$N.dll" \
    "lib/wine/aarch64-unix/$N.so" \
    lib/wine/aarch64-unix/vmmate-pgo.txt
fi
echo "$N (vmmate x86-64 emulator) installed into $W"
