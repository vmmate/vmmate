#!/usr/bin/env bash
# MSI1 probe on stock Wine 9 (Linux x86_64, 64-bit msiexec): two x64 products whose components (different
# GUIDs) share one key path in system32; install the first, install the second, uninstall the first: is the
# second's file still there? Then uninstall the second (the last owner: the file goes).
# Usage: run.sh <stock|off|on> <out dir> [first second file]   (default: a b vmm_probe_shared.dll; build.sh first)
#   run.sh on /tmp/p c d vmm_probe_counted.dll   the SharedDllRefCount pair
#   stock: Wine 9's own msi.dll; off: msi.dll with the glue, VMMATE_MSIREF unset; on: the glue with VMMATE_MSIREF=1
set -u
mode=$1 out=$2 first=${3:-a} second=${4:-b} name=${5:-vmm_probe_shared.dll}
W=${MSIREF_PROBE:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/msiref-probe}
H=$W
MSI_DLL=$W/msi-glue-native.dll
REF_DLL=$W/vmmate_msiref.dll
rm -rf "$out"; mkdir -p "$out"
export WINEPREFIX=$out/pfx WINEDEBUG=-all,warn+msi,trace+msi DISPLAY=
wineboot -i >/dev/null 2>&1; wineserver -w
SYS=$WINEPREFIX/drive_c/windows/system32
if [ "$mode" != stock ]; then
  cp "$MSI_DLL" "$SYS/msi.dll"
  cp "$REF_DLL" "$SYS/vmmate_msiref.dll"
  export WINEDLLOVERRIDES="msi=n"
fi
[ "$mode" = on ] && export VMMATE_MSIREF=1
step() { wine64 msiexec "$@" /qn >>"$out/msi.log" 2>&1; echo "rc=$? msiexec $*" >>"$out/steps.txt"; wineserver -w; }
f=$SYS/$name
show() { echo "$1: $(cat "$f" 2>/dev/null || echo MISSING)" >>"$out/steps.txt"; }
step /i "$H/$first.msi"; show "after install $first"
step /i "$H/$second.msi"; show "after install $second"
step /x "$H/$first.msi"; show "after uninstall $first"
step /x "$H/$second.msi"; show "after uninstall $second"
cat "$out/steps.txt"
grep -a "vmmate msiref\|RefCount=\|removing L\|clients left" "$out/msi.log" | sed 's/^[0-9a-f]*:\(trace\|warn\):msi:/  /' | head -20
