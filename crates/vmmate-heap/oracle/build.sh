#!/bin/sh
# Wine-oracle harness for vmmate-heap (oracle/README.md). Usage: build.sh <wine-11.0 source> <out dir>
# Builds heaptest.exe (Wine 11.0's kernel32 heap test) and bench.exe, each with its own hx.dll in:
#   w11/  Wine 11.0's heap.c
#   vmh/  vmmate-heap through the glue's vmh_Rtl* entry points (VMH_SHIM)
#   vmp/  Wine 11.0's heap.c patched as engine/patches-arm64ec/0083-ntdll-vmmate-heap.patch patches it
#         (glue/mkpatch.py), over the same glue and crate: heap.c's own exports dispatch to
#         vmmate-heap and its heap_thread_detach runs at every thread exit, as in the engine
# ARCH=i686 builds the 32-bit set (run with wine under a WoW64 prefix); default x86_64.
set -eu
W=$(cd "$1" && pwd); OUT=$2; HERE=$(cd "$(dirname "$0")" && pwd); CRATE=$HERE/..
ARCH=${ARCH:-x86_64}
CC=$ARCH-w64-mingw32-gcc
CF="-nostdinc -isystem $W/include/msvcrt -I$W/include -D__WINESRC__ -D_UCRT -DWINE_CROSS_PE -fno-builtin -Wno-format -O2 -g"
mkdir -p "$OUT/w11" "$OUT/vmh" "$OUT/vmp" "$OUT/obj/wh"
printf '#include "wine/debug.h"\nextern void heap_thread_detach(void);\n' > "$OUT/obj/wh/ntdll_misc.h"
cat > "$OUT/obj/testlist.c" <<'EOF'
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#define STANDALONE
#include "wine/test.h"
extern void func_heap(void);
const struct test winetest_testlist[] = { { "heap", func_heap }, { 0, 0 } };
EOF
$CC $CF -I"$W/dlls" -I"$HERE" -c "$HERE/heaptest.c" -o "$OUT/obj/heaptest.o"
$CC $CF -c "$OUT/obj/testlist.c" -o "$OUT/obj/testlist.o"
$CC $CF -c "$HERE/dbgstub.c" -o "$OUT/obj/dbgstub.o"
# hx.dll over Wine 11.0's heap.c
$CC $CF -D_NTSYSTEM_ -I"$OUT/obj/wh" -include "$HERE/w11_rename.h" -c "$W/dlls/ntdll/heap.c" -o "$OUT/obj/w11heap.o"
$CC $CF -DHX=w11_ -c "$HERE/hx.c" -o "$OUT/obj/hx-w11.o"
$CC -shared -o "$OUT/w11/hx.dll" "$OUT/obj/hx-w11.o" "$OUT/obj/w11heap.o" "$OUT/obj/dbgstub.o" \
    -Wl,--out-implib,"$OUT/obj/libhx.a" -lucrt -lkernel32 -lntdll
# hx.dll over vmmate-heap
(cd "$CRATE" && cargo rustc -q -p vmmate-heap --release --target $ARCH-pc-windows-gnu --crate-type staticlib --features ntdll)
LIB=$(cd "$CRATE" && cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')/$ARCH-pc-windows-gnu/release/libvmmate_heap.a
$CC $CF -DVMH_SHIM -I"$CRATE/glue" -c "$CRATE/glue/vmmate_heap_glue.c" -o "$OUT/obj/glue.o"
$CC $CF -DHX=vmh_ -DHX_VMH -c "$HERE/hx.c" -o "$OUT/obj/hx-vmh.o"
$CC -shared -o "$OUT/vmh/hx.dll" "$OUT/obj/hx-vmh.o" "$OUT/obj/glue.o" "$OUT/obj/dbgstub.o" "$LIB" -lucrt -lkernel32 -lntdll -lsynchronization
# hx.dll over the patched heap.c, the glue and the crate
WSRC="$W" POUT="$OUT/obj/patchgen" python3 "$CRATE/glue/mkpatch.py" > "$OUT/obj/0250.patch"
mkdir -p "$OUT/obj/vmp" && cp "$OUT/obj/patchgen/b/dlls/ntdll/heap.c" "$OUT/obj/vmp/heap.c"
$CC $CF -D_NTSYSTEM_ -I"$OUT/obj/wh" -I"$CRATE/glue" -include "$HERE/w11_rename.h" \
    -c "$OUT/obj/vmp/heap.c" -o "$OUT/obj/vmpheap.o"
$CC $CF -DHX=w11_ -DHX_VMP -c "$HERE/hx.c" -o "$OUT/obj/hx-vmp.o"
$CC -shared -o "$OUT/vmp/hx.dll" "$OUT/obj/hx-vmp.o" "$OUT/obj/vmpheap.o" "$OUT/obj/glue.o" "$OUT/obj/dbgstub.o" "$LIB" \
    -lucrt -lkernel32 -lntdll -lsynchronization
$CC $CF -I"$HERE" -c "$HERE/bench.c" -o "$OUT/obj/bench.o"
for v in w11 vmh vmp; do
  $CC -o "$OUT/$v/bench.exe" "$OUT/obj/bench.o" -L"$OUT/obj" -lhx -lucrt -lkernel32
  $CC -o "$OUT/$v/heaptest.exe" "$OUT/obj/heaptest.o" "$OUT/obj/testlist.o" -L"$OUT/obj" -lhx -lucrt -ladvapi32 -lkernel32 -lntdll
done
echo built "$OUT"
