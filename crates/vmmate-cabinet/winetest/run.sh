#!/bin/bash
# Wine's cabinet:fdi and cabinet:extract tests against the cabinet face under this machine's Wine
# (msi-rust.md section 11), x86_64 and i686, face off and on.
#   winetest/run.sh <wine-src> <work-dir>
# <wine-src>: a Wine source tree with dlls/cabinet/tests and include/wine/{test,debug}.h (not
# committed). The front is a test-only forwarder DLL (build-module.py makes the real one on the
# Mac); Wine's copy is this machine's builtin cabinet.dll, installed as cabinet_wine.dll.
# Prints one line per arch, mode and test: "winetest <arch> <mode> <test>: <winetest summary>".
set -eu
WSRC=$1
W=$2
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
T=${CARGO_TARGET_DIR:-$ROOT/target}
mkdir -p "$W/inc/wine"
cp "$WSRC/include/wine/test.h" "$WSRC/include/wine/debug.h" "$W/inc/wine/"
cat > "$W/testlist.c" <<'EOF'
#define STANDALONE
#include <wine/test.h>
extern void func_extract(void);
extern void func_fdi(void);
const struct test winetest_testlist[] = { { "extract", func_extract }, { "fdi", func_fdi }, { 0, 0 } };
EOF
IMPL="FDICreate FDIIsCabinet FDICopy FDIDestroy FDITruncateCabinet"
for arch in ${ARCHES:-x86_64 i686}; do
  case $arch in
    x86_64) triple=x86_64-pc-windows-gnu; cc=x86_64-w64-mingw32-gcc; wdir=x86_64-windows; suf=x64; extra=() ;;
    i686) triple=i686-pc-windows-gnu; cc=i686-w64-mingw32-gcc; wdir=i386-windows; suf=x86
      # Ubuntu's i686 mingw-w64 unwinds with DWARF: its libgcc_eh has _Unwind_Resume, which
      # collides with the runtime's panic=abort stub, so the Linux test build unwinds
      extra=(--config 'profile.release.panic="unwind"') ;;
  esac
  d=$W/$arch
  mkdir -p "$d"
  (cd "$ROOT" && cargo rustc -q --release -p vmmate-cabinet --target $triple --crate-type cdylib ${extra[@]+"${extra[@]}"} 2>&1 \
    | grep -v 'stdcall-fixup\|resolving _\|^\s*$' || true)
  cp "$T/$triple/release/vmmate_cabinet.dll" "$d/vmmate_cabinet_$suf.dll"
  wine_cab=$(ls /usr/lib/*/wine/$wdir/cabinet.dll 2>/dev/null | head -1)
  cp "$wine_cab" "$d/cabinet_wine.dll"
  {
    echo "LIBRARY cabinet.dll"
    echo "EXPORTS"
    for spec in 1:GetDllVersion 2:DllGetVersion 3:Extract 4:DeleteExtractedFiles 10:FCICreate 11:FCIAddFile \
        12:FCIFlushFolder 13:FCIFlushCabinet 14:FCIDestroy 20:FDICreate 21:FDIIsCabinet 22:FDICopy 23:FDIDestroy \
        24:FDITruncateCabinet 30:CreateCompressor 33:Compress 35:CloseCompressor 40:CreateDecompressor \
        43:Decompress 45:CloseDecompressor; do
      o=${spec%%:*}; n=${spec#*:}
      if [[ " $IMPL " == *" $n "* ]]; then echo "  $n = vmmate_cabinet_$suf.$n @$o"; else echo "  $n = cabinet_wine.$n @$o"; fi
    done
  } > "$d/cabinet.def"
  echo 'int __stdcall DllMain(void *h, unsigned r, void *x) { return 1; }' > "$d/front.c"
  $cc -shared -nostdlib -e $([ $arch = i686 ] && echo _DllMain@12 || echo DllMain) -o "$d/cabinet.dll" "$d/front.c" "$d/cabinet.def"
  $cc -O1 -w -I"$W/inc" -DDECLSPEC_EXPORT= -DENABLE_PROCESSED_OUTPUT=1 -DENABLE_VIRTUAL_TERMINAL_PROCESSING=4 -include windows.h \
    -o "$d/cabinet_test.exe" "$WSRC/dlls/cabinet/tests/fdi.c" "$WSRC/dlls/cabinet/tests/extract.c" "$W/testlist.c" \
    -lcabinet -lkernel32
  for mode in off on; do
    pfx=$W/pfx-$arch
    if [ $arch = i686 ]; then export WINEARCH=win32; wine=wine; else unset WINEARCH; wine=wine64; fi
    on=$([ $mode = on ] && echo 1 || echo 0)
    for t in extract fdi; do
      out=$(cd "$d" && WINEPREFIX=$pfx WINEDEBUG=-all WINEDLLOVERRIDES="cabinet=n,b" VMMATE_CABINET=$on VMMATE_CABINET_STATS=1 \
        VMMATE_CABINET_THREADS=${THREADS:-2} timeout 300 $wine ./cabinet_test.exe $t 2>&1 | tr -d '\r' || true)
      echo "$out" > "$d/log-$mode-$t.txt"
      echo "winetest $arch $mode $t: $(echo "$out" | grep -E "$t: [0-9]+ tests executed" | tail -1) | $(echo "$out" | grep -c "^vmmate-cabinet: copies") face copies, last: $(echo "$out" | grep "^vmmate-cabinet: copies" | tail -1 | cut -c1-90)"
    done
  done
done
