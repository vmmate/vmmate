#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Tests winemagic's loader of the display core (vmmate_display.h) without Wine: a stand-in module
# built from the loader, next to stand-in cores. Cases: the core missing, another boundary version,
# an entry point missing, DYLD_LIBRARY_PATH putting another file of the same name first, a module
# opened by a relative path, and a complete core (every entry point resolved, a call through the
# table reaches it). Each failure must keep the driver off and name its reason on stderr.
# Usage: engine/winemagic/test-loader.sh   (a check.sh gate; needs only clang)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
CC=(/usr/bin/clang -arch "$(uname -m)" -Wall -Werror -O1)

# the stand-in driver module: the loader plus one call through the table
cat > "$T/module.c" <<'EOF'
#define VMMATE_DISPLAY_LOADER
#include "vmmate_display.h"
__attribute__((visibility("default"))) int module_start( void )
{
    uint32_t w = 0, h = 0;
    if (!vmmate_display_load()) return 0;
    vmmate_display.screen_size( &w, &h );
    return w == 1234 && h == 567 ? 2 : 1;
}
EOF
# a stand-in core: every entry point of vmmate_display_api.h (as stubs), the boundary version VERSION,
# without the entry point SKIP
cat > "$T/core.c" <<'EOF'
#include <stdint.h>
unsigned int vmmate_display_abi_version( void ) { return VERSION; }
void vmm_screen_size( uint32_t *w, uint32_t *h ) { *w = 1234; *h = 567; }
EOF
# the other entry points as stubs (only their addresses matter to the loader)
names=$(sed -n 's/^[[:space:]]*VMM_FN([^,]*,[[:space:]]*\([A-Za-z0-9_]*\)[[:space:]]*,.*/\1/p' "$HERE/vmmate_display_api.h")
n=$(grep -c '^[[:space:]]*VMM_FN(' "$HERE/vmmate_display_api.h")
[ "$n" -gt 10 ] && [ "$(echo "$names" | wc -l | tr -d ' ')" = "$n" ] || { echo "cannot read the entry list" >&2; exit 1; }
stubs() { # skip
  for n in $names; do
    [ "$n" = screen_size ] || [ "$n" = "$1" ] || echo "void vmm_$n( void ) {}"
  done
}
cat > "$T/main.c" <<'EOF'
#include <dlfcn.h>
#include <stdio.h>
int main( int argc, char **argv )
{
    void *h = dlopen( argv[1], RTLD_NOW | RTLD_LOCAL );
    int (*start)( void );
    if (!h) { fprintf( stderr, "%s\n", dlerror() ); return 9; }
    start = (int (*)( void ))dlsym( h, "module_start" );
    return start();
}
EOF
"${CC[@]}" -o "$T/main" "$T/main.c"
core() { # dir version skip
  mkdir -p "$1"
  { echo "#include <stdint.h>"; stubs "$3"; } > "$1/stubs.c"
  "${CC[@]}" -dynamiclib -DVERSION="$2" -o "$1/libvmmate_display.dylib" \
    -install_name @rpath/libvmmate_display.dylib "$T/core.c" "$1/stubs.c"
}
module() { # dir
  mkdir -p "$1"
  "${CC[@]}" -dynamiclib -fvisibility=hidden -I"$HERE" -o "$1/winemagic.so" "$T/module.c"
}
abi=$(sed -n 's/^#define VMMATE_DISPLAY_ABI \([0-9]*\)$/\1/p' "$HERE/vmmate_display.h")
fails=0
expect() { # name want-exit stderr-pattern cmd...
  local name=$1 want=$2 pat=$3; shift 3
  local got=0 err
  err=$("$@" 2>&1 >/dev/null) || got=$?
  if [ "$got" = "$want" ] && { [ -z "$pat" ] || grep -q -- "$pat" <<<"$err"; }; then
    echo "ok   $name"
  else
    echo "FAIL $name: exit $got (want $want), stderr: $err"; fails=$((fails + 1))
  fi
}
module "$T/none"
expect "core missing: driver off, path named" 0 "cannot load /.*/none/libvmmate_display.dylib" "$T/main" "$T/none/winemagic.so"
module "$T/ver"; core "$T/ver" $((abi + 1)) ""
expect "another boundary version: refused" 0 "has boundary version $((abi + 1)), this driver needs $abi" "$T/main" "$T/ver/winemagic.so"
module "$T/miss"; core "$T/miss" "$abi" gpu_wait
expect "an entry point missing: refused, named" 0 "has no vmm_gpu_wait" "$T/main" "$T/miss/winemagic.so"
module "$T/good"; core "$T/good" "$abi" ""
expect "complete core: loaded, calls reach it" 2 "" "$T/main" "$T/good/winemagic.so"
core "$T/evil" "$abi" ""
expect "DYLD_LIBRARY_PATH redirect: refused" 0 "is not vmmate's display library" env DYLD_LIBRARY_PATH="$T/evil" "$T/main" "$T/good/winemagic.so"
# dyld reports a module opened by a relative path by its absolute path: the core next to it is found
expect "module loaded by a relative path: core beside it" 2 "" sh -c "cd '$T/good' && '$T/main' ./winemagic.so"
[ "$fails" = 0 ] || { echo "winemagic loader: $fails failure(s)"; exit 1; }
echo "winemagic loader ok: 6 cases"
