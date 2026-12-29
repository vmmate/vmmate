#!/usr/bin/env bash
# timed.sh <off|on> <out dir>: install big.msi (big.py: 19 252 versioned files, one product) in a fresh prefix with the
# glue's msi.dll and the module, then time its uninstall with the switch off and on. The product is
# the files' only owner, so with the switch on every file runs every rule (snapshot, owner lookup, version read) and is
# deleted. Prints "uninstall_s=<wall seconds> files_left=<n>".
set -u
mode=$1 out=$2
W=${MSIREF_PROBE:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/msiref-probe}
rm -rf "$out"; mkdir -p "$out"
export WINEPREFIX=$out/pfx WINEDEBUG=-all DISPLAY= WINEDLLOVERRIDES="msi=n"
wineboot -i >/dev/null 2>&1; wineserver -w
SYS=$WINEPREFIX/drive_c/windows/system32
cp "$W/msi-glue-native.dll" "$SYS/msi.dll"
cp "$W/vmmate_msiref.dll" "$SYS/vmmate_msiref.dll"
[ "$mode" = on ] && export VMMATE_MSIREF=1
wine64 msiexec /i "$W/big.msi" /qn >"$out/install.log" 2>&1; echo "install rc=$?"; wineserver -w
dir=$WINEPREFIX/drive_c/Program\ Files/VmmBig
echo "installed=$(ls "$dir" | wc -l)"
t0=$(date +%s.%N)
wine64 msiexec /x "$W/big.msi" /qn >"$out/uninstall.log" 2>&1; rc=$?; wineserver -w
t1=$(date +%s.%N)
left=$(ls "$dir" 2>/dev/null | wc -l)
echo "uninstall rc=$rc uninstall_s=$(python3 -c "print(round($t1 - $t0, 2))") files_left=$left"
