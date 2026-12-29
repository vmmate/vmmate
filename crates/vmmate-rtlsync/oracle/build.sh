#!/bin/sh
# Wine-oracle harness for vmmate-rtlsync (oracle/README.md). Usage: build.sh <wine 11.0 / CrossOver 26.3 source> <out dir>
# Builds bench.exe (contended-lock throughput), ntsync.exe and k32sync.exe (the family's subtests of Wine's ntdll and kernel32 sync tests, fronts
# written by mkfront.py), each beside its own sx.dll in:
#   w11/  Wine's dlls/ntdll/sync.c, the routed exports renamed w11_Rtl*
#   vmr/  vmmate-rtlsync through the glue's vmr_Rtl* entry points (VMR_SHIM)
#   vmp/  that sync.c patched as the engine patch patches it (glue/mkpatch.py) over the same glue and crate
# ARCH=i686 builds the 32-bit set (run with wine under a WoW64 prefix); default x86_64.
# SPDX-License-Identifier: LGPL-2.1-or-later
set -eu
W=$(cd "$1" && pwd); OUT=$2; HERE=$(cd "$(dirname "$0")" && pwd); CRATE=$HERE/..
ARCH=${ARCH:-x86_64}
CC=$ARCH-w64-mingw32-gcc
CF="-nostdinc -isystem $W/include/msvcrt -I$W/include -D__WINESRC__ -D_UCRT -DWINE_CROSS_PE -fno-builtin -fno-strict-aliasing -Wno-format -O2 -g"
mkdir -p "$OUT/w11" "$OUT/vmr" "$OUT/vmp" "$OUT/obj/wh"
printf '#include "wine/debug.h"\n' > "$OUT/obj/wh/ntdll_misc.h"
cat > "$OUT/obj/testlist.c" <<'EOF'
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#define STANDALONE
#include "wine/test.h"
extern void func_sync(void);
const struct test winetest_testlist[] = { { "sync", func_sync }, { 0, 0 } };
EOF
python3 -I "$HERE/mkfront.py" ntdll "$W" "$OUT/obj/ntsync.c"
python3 -I "$HERE/mkfront.py" kernel32 "$W" "$OUT/obj/k32sync.c"
$CC $CF -I"$W/dlls" -I"$HERE" -c "$OUT/obj/ntsync.c" -o "$OUT/obj/ntsync.o"
$CC $CF -I"$W/dlls" -I"$HERE" -c "$OUT/obj/k32sync.c" -o "$OUT/obj/k32sync.o"
$CC $CF -c "$OUT/obj/testlist.c" -o "$OUT/obj/testlist.o"
$CC $CF -D_NTSYSTEM_ -c "$HERE/dbgstub.c" -o "$OUT/obj/dbgstub.o"
NTCF="-D_NTSYSTEM_ -I$OUT/obj/wh -include $HERE/w11_rename.h"
# sync.c up to the SList section: the family only (the SList pop needs Wine's exception frames)
cut_sync() { python3 -I -c 'import sys; s = open(sys.argv[1]).read(); i = s.index(" *           RtlInitializeSListHead"); open(sys.argv[2], "w").write(s[:s.rindex("/*", 0, i)])' "$1" "$2"; }
# sx.dll over Wine's sync.c
cut_sync "$W/dlls/ntdll/sync.c" "$OUT/obj/w11sync.c"
$CC $CF $NTCF -c "$OUT/obj/w11sync.c" -o "$OUT/obj/w11sync.o"
$CC $CF -DSX=w11_ -c "$HERE/sx.c" -o "$OUT/obj/sx-w11.o"
$CC -shared -o "$OUT/w11/sx.dll" "$OUT/obj/sx-w11.o" "$OUT/obj/w11sync.o" "$OUT/obj/dbgstub.o" \
    -Wl,--out-implib,"$OUT/obj/libsx.a" -lucrt -lkernel32 -lntdll
# sx.dll over vmmate-rtlsync
(cd "$CRATE" && cargo rustc -q -p vmmate-rtlsync --release --target $ARCH-pc-windows-gnu --crate-type staticlib --features ntdll)
LIB=$(cd "$CRATE" && cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')/$ARCH-pc-windows-gnu/release/libvmmate_rtlsync.a
$CC $CF -DVMR_SHIM -I"$CRATE/glue" -c "$CRATE/glue/vmmate_rtlsync_glue.c" -o "$OUT/obj/glue.o"
$CC $CF -I"$CRATE/glue" -DSX=vmr_ -DSX_VMR -c "$HERE/sx.c" -o "$OUT/obj/sx-vmr.o"
$CC -shared -o "$OUT/vmr/sx.dll" "$OUT/obj/sx-vmr.o" "$OUT/obj/glue.o" "$OUT/obj/dbgstub.o" "$LIB" \
    -lucrt -lkernel32 -lntdll -lsynchronization
# sx.dll over the patched sync.c, the glue and the crate
WSRC="$W" POUT="$OUT/obj/patchgen" python3 -I "$CRATE/glue/mkpatch.py" > "$OUT/obj/rtlsync.patch"
cut_sync "$OUT/obj/patchgen/b/dlls/ntdll/sync.c" "$OUT/obj/vmpsync.c"
$CC $CF $NTCF -I"$CRATE/glue" -c "$OUT/obj/vmpsync.c" -o "$OUT/obj/vmpsync.o"
$CC $CF -I"$CRATE/glue" -DSX=w11_ -DSX_VMP -c "$HERE/sx.c" -o "$OUT/obj/sx-vmp.o"
$CC -shared -o "$OUT/vmp/sx.dll" "$OUT/obj/sx-vmp.o" "$OUT/obj/vmpsync.o" "$OUT/obj/glue.o" "$OUT/obj/dbgstub.o" "$LIB" \
    -lucrt -lkernel32 -lntdll -lsynchronization
$CC $CF -I"$HERE" -c "$HERE/bench.c" -o "$OUT/obj/bench.o"
for v in w11 vmr vmp; do
  $CC -o "$OUT/$v/bench.exe" "$OUT/obj/bench.o" -L"$OUT/obj" -lsx -lucrt -lkernel32
  $CC -o "$OUT/$v/ntsync.exe" "$OUT/obj/ntsync.o" "$OUT/obj/testlist.o" "$OUT/obj/dbgstub.o" -L"$OUT/obj" -lsx -lucrt -lkernel32 -lntdll
  $CC -o "$OUT/$v/k32sync.exe" "$OUT/obj/k32sync.o" "$OUT/obj/testlist.o" "$OUT/obj/dbgstub.o" -L"$OUT/obj" -lsx -lucrt -ladvapi32 -lkernel32 -lntdll
done
echo built "$OUT"
