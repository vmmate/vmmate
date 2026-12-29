#!/usr/bin/env bash
# Build the "win64-full" base: win64-cx + Wine Mono (.NET Framework) + Wine Gecko (mshtml)
# + Windows-style system ICU (icuuc/icuin/icu.dll forwarding to the ICU project's official
# Windows build; scripts/build-icu-shim.py), all installed offline inside the sandbox. The MSIs are pinned to the sha256 values in the
# Wine source the engine was built from (dlls/appwiz.cpl/addons.c, Wine 11.0 / CX 26.3).
# Usage: VMMATE_WINE_APP=<Wine.app> scripts/base-full.sh [from-base] [new-base]
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
FROM=${1:-win64-cx}; NEW=${2:-win64-full}
export VMMATE_CALL_FORWARD=${VMMATE_CALL_FORWARD:-0}  # no resident controller left behind
ROOT=$(cd "$(dirname "$0")/.." && pwd); VMM=${VMMATE_BIN:-$ROOT/target/release/vmmate}
D="$HOME/.vmmate/cache/addons"; mkdir -p "$D"
get() { # path sha256
  local f="$D/$(basename "$1")"
  if [ ! -f "$f" ]; then curl -fsSL --proto '=https' -o "$f.part" "https://dl.winehq.org/wine/$1" && mv "$f.part" "$f"; fi
  echo "$2  $f" | shasum -a 256 -c - >/dev/null || { rm -f "$f"; echo "sha256 mismatch: $f" >&2; exit 1; }
}
get wine-mono/10.4.1/wine-mono-10.4.1-x86.msi       071f4b2887e1c97a11d791ff3d65be9429eed6dec4c2708888bfd546ba358e23
get wine-gecko/2.47.4/wine-gecko-2.47.4-x86.msi     26cecc47706b091908f7f814bddb074c61beb8063318e9efc5a7f789857793d6
get wine-gecko/2.47.4/wine-gecko-2.47.4-x86_64.msi  e590b7d988a32d6aa4cf1d8aa3aa3d33766fdd4cf4c89c2dcc2095ecb28d066f

ICU=78.3
for a in Win64:446b671f9437227daa79e221d4521d75793f9ecd65ac44c06e34dd848f201ac2 Win32:4dcb7cb19c375a3ca0b38b7c82cebaa11d2e765c57bc49a49162bb469ba568a2; do
  z="$D/icu4c-$ICU-${a%%:*}-MSVC2022.zip"
  [ -f "$z" ] || curl -fsSL --proto '=https' -o "$z" "https://github.com/unicode-org/icu/releases/download/release-$ICU/$(basename "$z")"
  echo "${a#*:}  $z" | shasum -a 256 -c - >/dev/null || { rm -f "$z"; echo "sha256 mismatch: $z" >&2; exit 1; }
done
python3 -I "$ROOT/scripts/build-icu-shim.py" "$D/icu4c-$ICU-Win64-MSVC2022.zip" "$D/icu4c-$ICU-Win32-MSVC2022.zip" "$D/icu-shim" >/dev/null

j() { python3 -I -c "import json,sys; print(json.load(sys.stdin)$1)"; }
ENV=$("$VMM" call env_create "{\"base\":\"$FROM\"}" | j "['env']")
trap '"$VMM" call env_destroy "{\"env\":\"$ENV\"}" >/dev/null' EXIT
for m in wine-mono-10.4.1-x86.msi wine-gecko-2.47.4-x86.msi wine-gecko-2.47.4-x86_64.msi; do
  "$VMM" call install "{\"env\":\"$ENV\",\"path\":\"$D/$m\",\"dest\":\"C:\\\\vmmate\\\\addons\\\\$m\"}" >/dev/null
  out=$("$VMM" call run "{\"env\":\"$ENV\",\"exe\":\"C:\\\\windows\\\\system32\\\\msiexec.exe\",\"args\":[\"/i\",\"C:\\\\vmmate\\\\addons\\\\$m\",\"/qn\"],\"timeout_ms\":600000}")
  code=$(echo "$out" | j ".get('exit_code')")
  echo "$m exit=$code"
  [ "$code" = "0" ] || { echo "$out" >&2; exit 1; }
done
# mshtml's own registration (the about:, javascript:, res:, mailto:, sysimage:, vbscript: protocol handlers,
# Internet Explorer's AboutURLs, the htmlfile print verbs) does not run while the prefix is initialised
# (openwine.rs INIT_DLL_OVERRIDES disables mshtml there: it would pop up the Gecko installer). Without it every
# mshtml navigation fails (about:blank: MK_E_SYNTAX) and mshtml/ieframe/msxml3 tests die at start.
# With Gecko installed, register it now: the 64-bit regsvr32 runs the 32-bit one for the syswow64 DLL.
for dll in system32 syswow64; do
  out=$("$VMM" call run "{\"env\":\"$ENV\",\"exe\":\"C:\\\\windows\\\\system32\\\\regsvr32.exe\",\"args\":[\"/s\",\"C:\\\\windows\\\\$dll\\\\mshtml.dll\"],\"timeout_ms\":120000}")
  code=$(echo "$out" | j ".get('exit_code')")
  echo "regsvr32 $dll\\mshtml.dll exit=$code"
  [ "$code" = "0" ] || { echo "$out" >&2; exit 1; }
done
# Wine Mono's Framework64 fake DLLs (Microsoft.NET\Framework64\v*\fusion.dll, ngen.exe, ...): the MSI writes them
# through setupapi's fake-DLL path, which found no x86-64 builtins on the ARM64X engine before patches-arm64ec/0012;
# install them again from Mono's own inf with its 64-bit installer, so every base has them (mscoree/fusion tests,
# .NET Framework 64-bit apps). Idempotent on an engine with 0012.
out=$("$VMM" call run "{\"env\":\"$ENV\",\"exe\":\"C:\\\\windows\\\\mono\\\\mono-2.0\\\\support\\\\installinf-x86_64.exe\",\"args\":[\"C:\\\\windows\\\\mono\\\\mono-2.0\\\\support\\\\dotnetfakedlls.inf\"],\"timeout_ms\":300000}")
code=$(echo "$out" | j ".get('exit_code')")
echo "installinf-x86_64 dotnetfakedlls.inf exit=$code"
[ "$code" = "0" ] || { echo "$out" >&2; exit 1; }
for arch in x64:system32 x86:syswow64; do
  for f in "$D/icu-shim/${arch%%:*}"/*.dll; do
    "$VMM" call install "{\"env\":\"$ENV\",\"path\":\"$f\",\"dest\":\"C:\\\\windows\\\\${arch#*:}\\\\$(basename "$f")\"}" >/dev/null
  done
done
echo "ICU $ICU system DLLs installed"
"$VMM" call base_snapshot "{\"env\":\"$ENV\",\"name\":\"$NEW\"}" >/dev/null
echo "base $NEW ready (from $FROM + Wine Mono 10.4.1 (Framework64 fake DLLs) + Wine Gecko 2.47.4 (mshtml registered) + ICU $ICU)"
