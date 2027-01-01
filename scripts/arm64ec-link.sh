#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Linker for Rust's arm64ec-pc-windows-msvc target with llvm-mingw instead of the MSVC toolchain
# (docs/designs/wine-exit.md §9: the ARM64EC face of our Rust PE DLLs, so x64 processes
# call native arm64 code instead of a translated x86-64 build).
#
# rustc calls this with lld-link (MSVC-style) arguments. We hand them to llvm-mingw's lld-link with:
#  - /libpath to a directory of `<name>.lib` aliases of llvm-mingw's `lib<name>.a` import libraries
#    (its aarch64 sysroot's import libraries carry the ARM64EC/ARM64X members);
#  - mingw-w64's DLL startup (dllcrt2.o: DllMainCRTStartup, the CHPE metadata with the
#    __os_arm64x_* pointers, __icall_helper_arm64ec, _tls_index, atexit) instead of vcruntime's;
#  - -lldmingw (synthesises __CTOR_LIST__/__DTOR_LIST__ and auto-imports like ld.lld -m arm64ecpe);
#  - an empty softintrin.lib (MSVC's x64-intrinsics library for ARM64EC; Rust names it but core
#    code uses none) and a null `type_info` vftable (std's MSVC unwind tables name it; never read
#    with panic=abort);
#  - 64K section alignment like Wine's own modules (a 16K host page cannot be W and X), and
#    16K file alignment like theirs, so ntdll maps each section from the file;
#  - exit thunks for the C runtime calls LLVM makes on its own (memset, memmove ...), which the
#    compiler leaves out: scripts/arm64ec-bridges.py checks the image and links it again with them.
# The compat directory is built once per llvm-mingw version under ~/.vmmate/toolchains.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${VMM_LLVM_MINGW_BIN:-$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null)} \
  || { echo "arm64ec-link: no verified llvm-mingw (engine/install-llvm-mingw.sh)" >&2; exit 1; }
TC=$(cd "$BIN/.." && pwd)
SYS=$TC/aarch64-w64-mingw32/lib
COMPAT=$HOME/.vmmate/toolchains/arm64ec-msvc-compat-$(basename "$TC")
if [ ! -f "$COMPAT/.done" ]; then
  tmp=$(mktemp -d "$COMPAT.XXXXXX")
  for a in "$SYS"/lib*.a; do
    n=$(basename "$a" .a); n=${n#lib}
    ln -s "$a" "$tmp/$n.lib"
  done
  "$BIN/llvm-ar" rcs "$tmp/softintrin.lib"
  printf 'void *const vmm_type_info_vftable[2] __asm__("??_7type_info@@6B@") = {0, 0};\n' > "$tmp/shim.c"
  "$BIN/arm64ec-w64-mingw32-clang" -O2 -c -o "$tmp/shim.o" "$tmp/shim.c"
  touch "$tmp/.done"
  # Another build may have won the race; either copy is complete. A plain `mv` onto an existing
  # directory would move ours *into* it, so publish only when there is none (macOS mv has no -T)
  # and drop ours if a racing build published between the test and the rename.
  if [ -d "$COMPAT" ]; then
    rm -rf "$tmp"
  else
    mv "$tmp" "$COMPAT" 2>/dev/null || true
    [ -d "$COMPAT/$(basename "$tmp")" ] && rm -rf "${COMPAT:?}/$(basename "$tmp")"
    rm -rf "$tmp"
  fi
fi
CLANG_RT=$(ls "$TC"/lib/clang/*/lib/windows/libclang_rt.builtins-aarch64.a | head -1)
# lld-link warns "/align specified without /driver" for every DLL (Wine's builds see the same)
exec python3 -I "$ROOT/scripts/arm64ec-bridges.py" link "$BIN/arm64ec-w64-mingw32-clang" -- \
  "$BIN/lld-link" -lldmingw "/libpath:$COMPAT" /entry:DllMainCRTStartup /align:0x10000 /filealign:0x4000 \
  "$@" /debug:nodwarf "$SYS/dllcrt2.o" "$SYS/crtbegin.o" "$COMPAT/shim.o" \
  "$SYS/libmingw32.a" "$SYS/libmingwex.a" "$SYS/libmsvcrt.a" "$CLANG_RT" "$SYS/libkernel32.a" "$SYS/crtend.o"
