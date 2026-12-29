#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Tests the media glue's loader of vmmate's media library (engine/media/vmmate_media.h) without
# Wine: a stand-in glue module built from the loader, next to stand-in libraries. Cases: the
# library missing, another boundary version, an entry point missing, DYLD_LIBRARY_PATH putting
# another file of the same name first, a module opened by a relative path, and a complete library
# (every entry point resolved, a call through the table reaches it). Each failure must leave the
# library off and name its reason on stderr.
# Usage: engine/media/test-loader.sh   (a check.sh gate; needs only clang)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
CC=(/usr/bin/clang -arch "$(uname -m)" -Wall -Werror -O1)

# the stand-in glue: the loader (with the Wine types it names) plus one call through the table
cat > "$T/module.c" <<'EOF'
typedef unsigned char BYTE;
typedef unsigned int UINT32;
typedef unsigned long long UINT64;
typedef long long INT64;
#include "vmmate_media.h"
__attribute__((visibility("default"))) int module_start( void )
{
    const struct vmmate_media_api *api = vmmate_media();
    if (!api) return 0;
    return api->unix_call( 0 ) == 4242 ? 2 : 1;
}
EOF
names="vmmate_media_unix_call vmmate_demux_supports vmmate_demux_open vmmate_demux_close vmmate_demux_info vmmate_demux_stream vmmate_demux_read vmmate_demux_seek vmmate_demux_mime"
# every name the loader looks up must be in this list (and nothing else)
want=$(grep -o 'LOAD( [a-z_]*, "[a-z_]*" )' "$HERE/vmmate_media.h" | sed 's/.*"\(.*\)".*/\1/' | sort | tr '\n' ' ')
[ "$want" = "$(echo $names | tr ' ' '\n' | sort | tr '\n' ' ')" ] || { echo "the entry list changed: $want" >&2; exit 1; }
lib() { # dir version skip
  mkdir -p "$1"
  {
    echo "unsigned int vmmate_media_abi_version( void ) { return $2; }"
    for n in $names; do
      [ "$n" = "$3" ] && continue
      if [ "$n" = vmmate_media_unix_call ]; then echo "unsigned int $n( void *c ) { return 4242; }"; else echo "void $n( void ) {}"; fi
    done
  } > "$1/lib.c"
  "${CC[@]}" -dynamiclib -o "$1/libvmmate_media.dylib" -install_name @rpath/libvmmate_media.dylib "$1/lib.c"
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
module() { # dir
  mkdir -p "$1"
  "${CC[@]}" -dynamiclib -fvisibility=hidden -I"$HERE" -o "$1/vmmmedia.so" "$T/module.c"
}
abi=$(sed -n 's/^#define VMMATE_MEDIA_ABI \([0-9]*\)$/\1/p' "$HERE/vmmate_media.h")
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
expect "library missing: off, path named" 0 "cannot load /.*/none/libvmmate_media.dylib" "$T/main" "$T/none/vmmmedia.so"
module "$T/ver"; lib "$T/ver" $((abi + 1)) ""
expect "another boundary version: refused" 0 "has boundary version $((abi + 1)), this glue needs $abi" "$T/main" "$T/ver/vmmmedia.so"
module "$T/miss"; lib "$T/miss" "$abi" vmmate_demux_seek
expect "an entry point missing: refused, named" 0 "has no vmmate_demux_seek" "$T/main" "$T/miss/vmmmedia.so"
module "$T/good"; lib "$T/good" "$abi" ""
expect "complete library: loaded, calls reach it" 2 "" "$T/main" "$T/good/vmmmedia.so"
lib "$T/evil" "$abi" ""
expect "DYLD_LIBRARY_PATH redirect: refused" 0 "is not vmmate's media library" env DYLD_LIBRARY_PATH="$T/evil" "$T/main" "$T/good/vmmmedia.so"
expect "module loaded by a relative path: library beside it" 2 "" sh -c "cd '$T/good' && '$T/main' ./vmmmedia.so"
[ "$fails" = 0 ] || { echo "media loader: $fails failure(s)"; exit 1; }
echo "media loader ok: 6 cases"
