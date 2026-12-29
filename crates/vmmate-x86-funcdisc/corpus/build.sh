#!/usr/bin/env bash
# Build the funcdisc ground-truth corpus: {mingw gcc, llvm-mingw clang} x {x86_64, i686}
# x {-O0, -O2, -Os} x programs, plus clang -O2 variants with CFGuard (-mguard=cf) and with
# CodeView + PDB. Every binary keeps debug info; a stripped copy (<name>.stripped.<ext>) is
# what the discoverer gets. Then truth.py writes <name>.truth.tsv and <name>.meta.json.
# Outputs go to $FUNCDISC_WORK/corpus (default ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/funcdisc/corpus), never the repo.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=$HERE/src
WORK=${FUNCDISC_WORK:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/funcdisc}
OUT=${FUNCDISC_CORPUS:-$WORK/corpus}
case $OUT in "" | / | "$HOME" | "$HOME/") echo "refusing corpus dir '$OUT'" >&2; exit 2 ;; esac
LLVM_MINGW=${LLVM_MINGW:-$(ls -d "$WORK"/toolchains/llvm-mingw-*-x86_64 2>/dev/null | sort | tail -1)}
JOBS=${JOBS:-$(nproc)}
[ -x "$LLVM_MINGW/bin/clang" ] || { echo "llvm-mingw not found (set LLVM_MINGW)" >&2; exit 1; }
command -v x86_64-w64-mingw32-gcc >/dev/null || { echo "mingw-w64 gcc not found" >&2; exit 1; }

rm -rf "$OUT"
mkdir -p "$OUT/lib" "$OUT/logs"
BUILD=$OUT/BUILD.tsv
printf 'name\tfile\tstripped\tcompiler\tcompiler_version\tarch\topt\tvariant\tlang\tkind\tpdb\tflags\n' > "$BUILD"

triple() { case $1 in x64) echo x86_64-w64-mingw32 ;; x86) echo i686-w64-mingw32 ;; esac; }

# build <cc> <arch> <opt> <variant> <prog>
build() {
  local cc=$1 arch=$2 opt=$3 variant=$4 prog=$5
  local t; t=$(triple "$arch")
  local name=$prog-$cc-$arch-$opt; [ "$variant" = - ] || name=$name-$variant
  local lang=c src ext=exe kind=exe drv strip ver pdb=-
  case $prog in
    switches|interp|dllhost) src=$SRC/$prog.c ;;
    cxxexc) src=$SRC/$prog.cpp; lang=c++ ;;
    corpusdll) src=$SRC/$prog.c; ext=dll; kind=dll ;;
  esac
  local flags=(-g "-$opt" -Wall -Wno-unused-function -I"$SRC")
  if [ "$cc" = gcc ]; then
    drv=$t-gcc; [ $lang = c++ ] && drv=$t-g++
    strip=$t-strip
    flags+=(-Wl,--no-insert-timestamp)
    [ "$opt" = O0 ] || flags+=(-freorder-blocks-and-partition)
  else
    drv=$LLVM_MINGW/bin/$t-clang; [ $lang = c++ ] && drv=$LLVM_MINGW/bin/$t-clang++
    strip=$LLVM_MINGW/bin/llvm-strip
    [ "$opt" = O2 ] && flags+=(-mllvm -hot-cold-split=true -mllvm -hotcoldsplit-threshold=-1)
    case $variant in
      cfg) flags+=(-mguard=cf) ;;
      cv) flags+=(-gcodeview -Wl,--pdb="$OUT/$name.pdb" -Wl,--Xlink=-debug:symtab); pdb=$name.pdb ;;
    esac
  fi
  ver=$("$drv" -dumpfullversion -dumpversion 2>/dev/null | head -1)
  local log=$OUT/logs/$name.log
  if [ $kind = dll ]; then
    local def=$OUT/lib/$name.def
    { echo "LIBRARY $name.dll"
      if [ "$arch" = x86 ]; then sed 's/^\( *corpus_stdcall\)$/\1@12/' "$SRC/corpusdll.def"; else cat "$SRC/corpusdll.def"; fi
    } > "$def"
    flags+=(-shared -static-libgcc "$def" -Wl,--out-implib="$OUT/lib/$name.dll.a")
  else
    flags+=(-static)
  fi
  local extra=()
  [ "$prog" = dllhost ] && extra=("$OUT/lib/corpusdll-${name#dllhost-}.dll.a")
  if ! "$drv" "${flags[@]}" -o "$OUT/$name.$ext" "$src" "${extra[@]}" >"$log" 2>&1; then
    echo "FAIL $name (see $log)"; return 1
  fi
  "$strip" --strip-all -o "$OUT/$name.stripped.$ext" "$OUT/$name.$ext" >>"$log" 2>&1
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$name.$ext" "$name.stripped.$ext" \
    "$cc" "$ver" "$arch" "$opt" "$variant" "$lang" "$kind" "$pdb" "${flags[*]}" > "$OUT/logs/$name.row"
  echo "ok   $name"
}

jobs_list() {
  local cc arch opt prog v
  for cc in gcc clang; do for arch in x64 x86; do
    for opt in O0 O2 Os; do for prog in switches interp cxxexc corpusdll; do echo "$cc $arch $opt - $prog"; done; done
    if [ $cc = clang ]; then for v in cfg cv; do for prog in switches interp cxxexc corpusdll; do echo "$cc $arch O2 $v $prog"; done; done; fi
  done; done
}

fail=0
run_pool() {
  local line
  while read -r line; do
    while [ "$(jobs -rp | wc -l)" -ge "$JOBS" ]; do wait -n || fail=1; done
    build $line &
  done
  while [ "$(jobs -rp | wc -l)" -gt 0 ]; do wait -n || fail=1; done
}
run_pool < <(jobs_list)
# dllhost links against the matching DLL's import library, so it runs after the DLLs.
run_pool < <(jobs_list | awk '$5 == "corpusdll" { $5 = "dllhost"; print }')
cat "$OUT"/logs/*.row | sort >> "$BUILD"
rm -f "$OUT"/logs/*.row
echo "built $(($(wc -l < "$BUILD") - 1)) binaries into $OUT"
python3 -I "$HERE/truth.py" "$OUT"
[ $fail = 0 ] || { echo "some builds FAILED" >&2; exit 1; }
