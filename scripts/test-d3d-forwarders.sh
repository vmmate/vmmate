#!/usr/bin/env bash
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
! bash "$ROOT/scripts/d3d-forwarders.sh" 2>/dev/null || { echo "FAIL: source-only guard" >&2; exit 1; }
# shellcheck source=scripts/d3d-forwarders.sh
. "$ROOT/scripts/d3d-forwarders.sh"
fail() { echo "FAIL: $*" >&2; exit 1; }
chk() { local got; got=$("$3" "$4") || fail "$1: exit $?"; [ "$got" = "$2" ] || fail "$1: got '$got'"; }
expect_fail() {
  local label="$1" arch="$2" file="$3" err; shift 3
  if err=$("$@" 2>&1); then fail "$label: unexpectedly passed"; fi
  case "$err" in *"$arch"*"$file"*) ;; *) fail "$label: '$err' missing $arch/$file" ;; esac
}
W6="d3d11 dxgi d3d9 d3d8 ddraw d3d12"
W9="$W6 amd_fidelityfx_dx12 _nvngx nvapi64"
chk "i686 names" "$W6" vmm_d3d_forwarders i686
chk "x86_64 names" "$W9" vmm_d3d_forwarders x86_64
chk "aarch64 names" "$W9" vmm_d3d_forwarders aarch64
! vmm_d3d_forwarders arm64 >/dev/null 2>&1 || fail "invalid arch accepted"
! vmm_d3d_forwarders "" >/dev/null 2>&1 || fail "empty arch accepted"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
for a in aarch64 x86_64 i686; do
  mkdir -p "$T/$a/src" "$T/$a/dst"
  list=$W9; [ "$a" = i686 ] && list=$W6
  for f in $list; do printf '%s\n' "$a:$f" > "$T/$a/src/$f.dll"; cp "$T/$a/src/$f.dll" "$T/$a/dst/$f.dll"; done
  vmm_verify_staged_d3d_forwarders "$a" "$T/$a/src" "$T/$a/dst" || fail "positive $a"
done
! vmm_verify_staged_d3d_forwarders arm64 "$T/i686/src" "$T/i686/dst" 2>/dev/null || fail "verify invalid arch"
rm "$T/aarch64/dst/d3d12.dll"
expect_fail missing aarch64 d3d12.dll vmm_verify_staged_d3d_forwarders aarch64 "$T/aarch64/src" "$T/aarch64/dst"
cp "$T/aarch64/src/d3d12.dll" "$T/aarch64/dst/d3d12.dll"; ln -sf "$T/aarch64/src/_nvngx.dll" "$T/aarch64/dst/_nvngx.dll"
expect_fail staged-link aarch64 _nvngx.dll vmm_verify_staged_d3d_forwarders aarch64 "$T/aarch64/src" "$T/aarch64/dst"
printf 'tampered\n' > "$T/x86_64/dst/nvapi64.dll"
expect_fail substituted x86_64 nvapi64.dll vmm_verify_staged_d3d_forwarders x86_64 "$T/x86_64/src" "$T/x86_64/dst"
cp "$T/x86_64/src/nvapi64.dll" "$T/x86_64/dst/nvapi64.dll"; mv "$T/x86_64/src/ddraw.dll" "$T/ddraw.real"; ln -s "$T/ddraw.real" "$T/x86_64/src/ddraw.dll"
expect_fail src-link x86_64 ddraw.dll vmm_verify_staged_d3d_forwarders x86_64 "$T/x86_64/src" "$T/x86_64/dst"
: > "$T/i686/src/d3d8.dll"; : > "$T/i686/dst/d3d8.dll"
expect_fail empty i686 d3d8.dll vmm_verify_staged_d3d_forwarders i686 "$T/i686/src" "$T/i686/dst"
printf 'i686:d3d8\n' > "$T/i686/src/d3d8.dll"; cp "$T/i686/src/d3d8.dll" "$T/i686/dst/d3d8.dll"; printf 'extra\n' > "$T/i686/dst/amd_fidelityfx_dx12.dll"
expect_fail extra-32bit i686 amd_fidelityfx_dx12.dll vmm_verify_staged_d3d_forwarders i686 "$T/i686/src" "$T/i686/dst"
FWS_A64=$(vmm_d3d_forwarders aarch64) || fail "manifest aarch64"
FWS_X64=$(vmm_d3d_forwarders x86_64) || fail "manifest x86_64"
FWS_X86=$(vmm_d3d_forwarders i686) || fail "manifest i686"
python3 -I -B - "$ROOT" "$FWS_A64" "$FWS_X64" "$FWS_X86" "${VMM_D3D_FORWARDERS_64:-}" <<'PY'
import os
import sys

if len(sys.argv) != 6:
    sys.exit(f"FAIL: expected 5 arguments, got {len(sys.argv) - 1}")
root, fws_a64, fws_x64, fws_x86, fws_64 = sys.argv[1:6]
scripts_dir = os.path.join(root, "scripts")
pkg = os.path.join(scripts_dir, "package.sh")
if not os.path.isfile(pkg):
    sys.exit(f"FAIL: missing {pkg}")
sys.path.insert(0, scripts_dir)
import compat

try:
    lists = compat.shipped_lists(pkg)
except Exception as exc:
    sys.exit(f"FAIL: compat.shipped_lists({pkg}) failed: {exc}")

only_64 = [f"{n}.dll" for n in fws_64.split()]
if not only_64:
    sys.exit("FAIL: empty 64-bit-only D3D forwarder manifest")

expected = (
    ("aarch64", "WIN_A64", fws_a64.split()),
    ("x86_64", "WIN_X64", fws_x64.split()),
    ("i686", "WIN_X86", fws_x86.split()),
)
errors = []
for arch, var, names in expected:
    if not names:
        errors.append(f"{arch} ({var}): empty builder forwarder manifest")
        continue
    if len(names) != len({n.lower() for n in names}):
        errors.append(f"{arch} ({var}): duplicate entry in builder forwarder manifest: {names}")
    if var not in lists or not lists[var]:
        errors.append(f"{arch} ({var}): missing or empty in compat.shipped_lists({pkg})")
        continue
    shipped = lists[var]
    shipped_lower = [s.lower() for s in shipped]
    for name in names:
        dll = f"{name}.dll"
        exact = shipped.count(dll)
        ci = shipped_lower.count(dll.lower())
        if exact != 1 or ci != 1:
            errors.append(f"{arch} ({var}): expected {dll} once, found exact={exact} ci={ci}")
    if arch == "i686":
        for dll in only_64:
            if dll.lower() in shipped_lower:
                errors.append(f"{arch} ({var}): unexpected 64-bit-only {dll}")

if errors:
    sys.exit("FAIL: package.sh/compat.shipped_lists check failed:\n  " + "\n  ".join(errors))
PY
echo "test-d3d-forwarders: PASS"
