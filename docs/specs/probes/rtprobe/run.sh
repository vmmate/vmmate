#!/bin/sh
# rtprobe: the registration of a runtime class in a fresh Wine prefix, which of its values activation
# reads, what a prefix update does to it, and where a COM class's key lies in system.reg for each view
# (controller-winrt-classes.md). Needs x86_64-w64-mingw32-gcc
# and i686-w64-mingw32-gcc. Usage: run.sh <wine> <wineserver>
set -eu
WINE=$1
WINESERVER=$2
HERE=$(cd "$(dirname "$0")" && pwd)
P=$(mktemp -d)
unset TMPDIR
export WINEPREFIX="$P/pfx" WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml="
for a in x86_64:64 i686:32; do
  t=${a%%:*} b=${a#*:}
  $t-w64-mingw32-gcc -O1 -static-libgcc -o "$P/rtprobe$b.exe" "$HERE/rtprobe.c"
  $t-w64-mingw32-gcc -O1 -shared -static-libgcc -Wl,--kill-at -o "$P/rtprobe$b.dll" "$HERE/rtprobedll.c"
done
"$WINE" wineboot -i >/dev/null 2>&1 </dev/null
"$WINESERVER" -w
cp "$P"/rtprobe*.exe "$P"/rtprobe*.dll "$WINEPREFIX/drive_c/"
K='HKLM\Software\Microsoft\WindowsRuntime\ActivatableClassId\Windows.Media.SpeechSynthesis.SpeechSynthesizer'
r() { "$WINE" reg "$@" >/dev/null 2>&1 </dev/null; }
q() { "$WINE" reg query "$K" /reg:$1 2>/dev/null </dev/null | tr -d '\r' | sed '/^$/d' | sed "s/^/$2 /"; }
run() { v=$1; shift; "$WINE" "C:\\rtprobe$v.exe" "$@" 2>/dev/null </dev/null | tr -d '\r'; }
echo "# rtprobe 3; $("$WINE" --version 2>/dev/null </dev/null)"
q 64 fresh64; q 32 fresh32
for v in 64 32; do
  "$WINE" reg query 'HKLM\Software\Classes\CLSID\{D5120AA3-46BA-44C5-822D-CA8092C1FC72}' /s /reg:$v 2>/dev/null </dev/null | tr -d '\r' | sed '/^$/d' | sed "s/^/inputpane$v /"; echo "inputpane$v end"
done
for v in 64 32; do
  run $v a$v-fresh
  r add "$K" /v DllPath /t REG_SZ /d "C:\\rtprobe$v.dll" /f /reg:$v
  run $v b$v-dllpath-ours
  r add "$K" /v ActivationType /t REG_DWORD /d 1 /f /reg:$v
  r add "$K" /v Threading /t REG_DWORD /d 2 /f /reg:$v
  run $v c$v-with-activationtype-1-threading-2
  r delete "$K" /v ActivationType /f /reg:$v; r delete "$K" /v Threading /f /reg:$v
  r delete "$K" /v DllPath /f /reg:$v
  r add "$K" /v VmmateProbeSaved /t REG_SZ /d "C:\\rtprobe$v.dll" /f /reg:$v
  run $v d$v-no-dllpath
  r add "$K" /v DllPath /t REG_SZ /d "C:\\rtprobe$v.dll" /f /reg:$v
  run $v e$v-dllpath-again
done
"$WINESERVER" -w
"$WINE" wineboot -u >/dev/null 2>&1 </dev/null
"$WINESERVER" -w
q 64 after-update64; q 32 after-update32
run 64 f64-after-update; run 32 f32-after-update
# COM class keys (WRC-5). g1: a 32-bit process creates HKLM\Software\Classes\CLSID\{g1}\InprocServer32
# through the API; g2: 64-bit reg.exe with /reg:32; g3: 64-bit reg.exe with /reg:64. Each prints the
# system.reg key lines that name its CLSID. Then t4 and t5 are written into system.reg as text, with the
# server stopped, at the two candidate 32-bit paths, and a 32-bit and a 64-bit process ask COM for each.
G=7A1C0000-5E2B-4C1D-9A3F-0000000000
S="$WINEPREFIX/system.reg"
keys() { grep -i "^\[.*$1" "$S" | sed 's/\] [0-9].*$/]/' | sed "s/^/$2 /"; echo "$2 end"; }
run 32 g1-32bit-api regwrite "{${G}01}"
r add "HKLM\\Software\\Classes\\CLSID\\{${G}02}\\InprocServer32" /ve /d 'C:\rtprobe32.dll' /f /reg:32
r add "HKLM\\Software\\Classes\\CLSID\\{${G}03}\\InprocServer32" /ve /d 'C:\rtprobe64.dll' /f /reg:64
"$WINESERVER" -w
keys "${G}01" g1-text; keys "${G}02" g2-text; keys "${G}03" g3-text
for v in 64 32; do
  "$WINE" reg query "HKLM\\Software\\Classes\\CLSID\\{${G}01}\\InprocServer32" /reg:$v >/dev/null 2>&1 </dev/null \
    && echo "g1-api$v present" || echo "g1-api$v absent"
done
"$WINESERVER" -w
grep -i -A1 '^\[Software\\\\Wow6432Node\\\\Classes\]' "$S" | sed 's/\] [0-9]* */] /' | sed 's/^/wow-classes-key /'
grep -i -A1 '^\[Software\\\\Classes\\\\Wow6432Node\]' "$S" | sed 's/\] [0-9]* */] /' | sed 's/^/classes-wow-key /'
for p in 'Wow6432Node\\\\Classes\\\\CLSID:04' 'Classes\\\\Wow6432Node\\\\CLSID:05'; do
  printf '\n[Software\\\\%s\\\\{%s}\\\\InprocServer32] 1762905600\n@="C:\\\\rtprobe32.dll"\n"ThreadingModel"="Both"\n' \
    "${p%%:*}" "$G${p#*:}" >> "$S"
done
for c in 04:t4-wow6432node-classes 05:t5-classes-wow6432node; do
  run 32 "${c#*:}-coget32" coget "{$G${c%%:*}}"
  run 64 "${c#*:}-coget64" coget "{$G${c%%:*}}"
done
"$WINESERVER" -w
keys "${G}04" t4-text-after; keys "${G}05" t5-text-after
"$WINESERVER" -k 2>/dev/null || true
rm -rf "$P"
