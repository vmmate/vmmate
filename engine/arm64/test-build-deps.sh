#!/usr/bin/env bash
# Self-test for engine/build-arm64.sh deps TOCTOU guards and make env sanitization.
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
SRC_BUILD="$SCRIPT_DIR/../build-arm64.sh"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/test-build-deps.XXXXXX")
trap 'rm -rf "$TMP"' EXIT
failed=0
fail() { echo "FAIL: $*" >&2; failed=1; }
sha() { printf '%s' "$1" | shasum -a 256 | cut -c1-64; }

ENG="$TMP/repo/engine"
WORK="$TMP/work"
BIN="$WORK/tools/bin"
HOME_DIR="$TMP/home"
U="$HOME_DIR/.vmmate/engines/wine-arm64-dev/Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix"
mkdir -p "$ENG/arm64" "$BIN" "$WORK/build" "$U"

cp "$SRC_BUILD" "$ENG/build-arm64.sh"
printf 'MACOS_FLOOR=27.0\nexport MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\n' > "$ENG/macos-floor.sh"
: > "$ENG/arm64/carriers.sh"
printf '%s  libfreetype.6.dylib\n' "$(sha ft-good)" > "$ENG/deps-arm64-extra.sha256"
printf '%s  libgnutls.30.dylib\n' "$(sha gnu-good)" > "$ENG/deps-arm64.sha256"
printf '%s  libMoltenVK.dylib\n' "$(sha mvk-good)" > "$ENG/deps.sha256"
printf '%s' "mvk-good" > "$TMP/mvk.dylib"

cat > "$ENG/arm64/deps.py" <<'PY'
import os, sys
lib = os.path.join(sys.argv[3], "lib")
os.makedirs(lib, exist_ok=True)
for name, body in (("libfreetype.6.dylib", os.environ.get("T_FT", "ft-good").encode()),
                   ("libgnutls.30.dylib", os.environ.get("T_GNU", "gnu-good").encode())):
    with open(os.path.join(lib, name), "wb") as fh:
        fh.write(body)
PY

printf 'import sys\nsys.exit(0 if sys.argv[1] == "configure-deps-check" else 1)\n' > "$ENG/arm64/engine-stamp.py"
printf 'import sys\nsys.exit(42)\n' > "$ENG/arm64/check-loads.py"
cat > "$ENG/check-ntmem-link.sh" <<'SH'
#!/usr/bin/env bash
for k in CPATH C_INCLUDE_PATH CPLUS_INCLUDE_PATH OBJC_INCLUDE_PATH LIBRARY_PATH PKG_CONFIG_PATH CCC_OVERRIDE_OPTIONS; do
  if printenv "$k" >/dev/null; then echo "leaked $k" >&2; exit 1; fi
done
[ "${CONFIG_SITE:-}" = /dev/null ] || exit 1
exit 43
SH

printf '#!/usr/bin/env bash\necho 2\n' > "$BIN/sysctl"
printf '#!/usr/bin/env bash\nexit 0\n' > "$BIN/codesign"
printf '#!/usr/bin/env bash\n[ -z "${VMM_INT_MARK:-}" ] || : > "$VMM_INT_MARK"\n' > "$BIN/install_name_tool"
printf '#!/usr/bin/env bash\necho "unexpected make" >&2; exit 99\n' > "$BIN/make"
cat > "$BIN/otool" <<'SH'
#!/usr/bin/env bash
case "${1:-}" in
  -D) printf '%s:\n@rpath/%s\n' "$2" "$(basename "${2/.arm64.dylib/.dylib}")" ;;
  -L) printf '%s:\n\t/opt/homebrew/lib/%s\n\t/usr/lib/libSystem.B.dylib\n' "$2" "$(basename "$2")" ;;
  *) exit 1 ;;
esac
SH
cat > "$BIN/lipo" <<'SH'
#!/usr/bin/env bash
printf '%s' "mvk-tampered" > "$VMM_MOLTENVK"
[ "$(cat "$1")" = "mvk-good" ] || { echo "lipo read tampered input" >&2; exit 1; }
cp -p "$1" "$5"
SH

chmod +x "$ENG/build-arm64.sh" "$ENG/check-ntmem-link.sh" \
  "$BIN/sysctl" "$BIN/otool" "$BIN/install_name_tool" "$BIN/codesign" "$BIN/make" "$BIN/lipo"

run_build() {
  (
    unset VMM_WOW64 VMM_ARM64EC VMM_OWN_CRYPTO VMM_DROP_NATIVE VMM_VULKAN VMM_MOLTENVK VMM_INT_MARK
    export HOME="$HOME_DIR" ENGINE_NAME=wine-arm64-dev CARGO_TARGET_DIR="$TMP/target"
    "$@"
  )
}

# 1. MoltenVK TOCTOU: fake lipo swaps original VMM_MOLTENVK before reading its input
rc=0
run_build env VMM_VULKAN=1 VMM_MOLTENVK="$TMP/mvk.dylib" \
  bash "$ENG/build-arm64.sh" "$WORK" deps >"$TMP/t1.log" 2>&1 || rc=$?
[ "$rc" -eq 42 ] || fail "mvk TOCTOU: expected sentinel 42, got $rc ($(cat "$TMP/t1.log"))"
[ "$(stat -f '%Lp' "$U/libMoltenVK.dylib" 2>/dev/null)" = 644 ] || fail "MoltenVK not readable by other users"
rm -f "$U/libMoltenVK.dylib"

# 2. Bottle TOCTOU: fake install tampers installed copy; must reject before install_name_tool
printf '#!/usr/bin/env bash\nfor dst; do :; done\nprintf %%s "bottle-tampered" > "$dst"\n' > "$BIN/install"
chmod +x "$BIN/install"
rm -f "$TMP/int-called"
rc=0
run_build env VMM_INT_MARK="$TMP/int-called" \
  bash "$ENG/build-arm64.sh" "$WORK" deps >"$TMP/t2.log" 2>&1 || rc=$?
rm -f "$BIN/install"
[ "$rc" -ne 0 ] && grep -q 'installed copy .* does not match its pin' "$TMP/t2.log" || fail "bottle TOCTOU: expected pin rejection, got $rc ($(cat "$TMP/t2.log"))"
[ ! -e "$TMP/int-called" ] || fail "bottle TOCTOU: install_name_tool ran before verification"

# 3. Env leakage in make: compiler/linker/pkg-config vars must be unset before make
rc=0
run_build env CPATH=/leak C_INCLUDE_PATH=/leak CPLUS_INCLUDE_PATH=/leak \
  OBJC_INCLUDE_PATH=/leak LIBRARY_PATH=/leak PKG_CONFIG_PATH=/leak CCC_OVERRIDE_OPTIONS=/leak CONFIG_SITE=/leak \
  bash "$ENG/build-arm64.sh" "$WORK" make >"$TMP/t3.log" 2>&1 || rc=$?
[ "$rc" -eq 43 ] || fail "make env leak: expected sentinel 43, got $rc ($(cat "$TMP/t3.log"))"

# 4. FreeType is built here from pinned source: other bytes are a note, never a stop. A downloaded library stays exact.
rc=0
run_build env VMM_VULKAN=1 VMM_MOLTENVK="$TMP/mvk.dylib" T_FT=ft-other-clang \
  bash "$ENG/build-arm64.sh" "$WORK" deps >"$TMP/t4.log" 2>&1 || rc=$?
[ "$rc" -ne 0 ] && ! grep -q 'does not match its pin' "$TMP/t4.log" && grep -q 'note: libfreetype.6.dylib was built by another compiler' "$TMP/t4.log" \
  && [ "$(cat "$U/libfreetype.6.dylib")" = ft-other-clang ] || fail "other FreeType bytes: got $rc ($(cat "$TMP/t4.log"))"
rc=0
run_build env T_GNU=gnu-other bash "$ENG/build-arm64.sh" "$WORK" deps >"$TMP/t5.log" 2>&1 || rc=$?
[ "$rc" -ne 0 ] && grep -q 'libgnutls.30.dylib does not match its pin' "$TMP/t5.log" || fail "other GnuTLS bytes accepted: $rc ($(cat "$TMP/t5.log"))"

[ "$failed" = 0 ] || exit 1
echo "test-build-deps: 4/4 passed"
