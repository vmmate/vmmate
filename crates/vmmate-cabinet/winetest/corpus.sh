#!/bin/bash
# Differential corpus check (msi-rust.md section 11): every cabinet through Wine's
# FDICopy (face off), the Rust face (face on) and cabextract, under this machine's Wine, x86_64 and
# i686. Needs the face directories winetest/run.sh made in <work-dir>.
#   winetest/corpus.sh <work-dir> <cab>...
# Prints per arch and cabinet: the three sha256s (or MISMATCH) and the FDICopy seconds off and on.
set -eu
W=$1
shift
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
for arch in ${ARCHES:-x86_64 i686}; do
  d=$W/$arch
  case $arch in
    x86_64) cc=x86_64-w64-mingw32-gcc; wine=wine64; unset WINEARCH ;;
    i686) cc=i686-w64-mingw32-gcc; wine=wine; export WINEARCH=win32 ;;
  esac
  $cc -O2 -o "$d/winecab.exe" "$ROOT/crates/vmmate-cabinet/bench/winecab.c" -lcabinet
  for cab in "$@"; do
    name=$(basename "$cab" .cab)
    cp "$cab" "$d/bench.cab"
    declare -A sum=() secs=()
    for mode in off on; do
      on=$([ $mode = on ] && echo 1 || echo 0)
      line=$(cd "$d" && WINEPREFIX=$W/pfx-$arch WINEDEBUG=-all WINEDLLOVERRIDES="cabinet=n,b" VMMATE_CABINET=$on \
        VMMATE_CABINET_THREADS=${THREADS:-2} timeout 900 $wine ./winecab.exe bench.cab dump-$mode.bin | tr -d '\r' || true)
      secs[$mode]=$(echo "$line" | grep -o '[0-9.]* s ' | head -1)
      sum[$mode]=$(sha256sum < "$d/dump-$mode.bin" | cut -c1-64)
      rm -f "$d/dump-$mode.bin"
    done
    sum[cabextract]=$(cabextract -q -p "$cab" | sha256sum | cut -c1-64)
    rm -f "$d/bench.cab"
    if [ "${sum[off]}" = "${sum[on]}" ] && [ "${sum[on]}" = "${sum[cabextract]}" ]; then v=IDENTICAL; else v=MISMATCH; fi
    echo "corpus $arch $name: $v wine=${sum[off]:0:16} face=${sum[on]:0:16} cabextract=${sum[cabextract]:0:16} off ${secs[off]}on ${secs[on]}"
    unset sum secs
  done
done
