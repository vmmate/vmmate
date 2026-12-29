#!/bin/bash
# Builds fixedframes.exe (fixedframes.c, shaders.h) with the pinned llvm-mingw for x86_64 and aarch64 into <outdir>
# Usage: tests/d3d11/fixedframes/build.sh <outdir>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
out=${1:?outdir}
mkdir -p "$out"
mingw=$("$root/engine/install-llvm-mingw.sh" --verify)
for arch in x86_64 aarch64; do
  "$mingw/$arch-w64-mingw32-clang" -O2 -Wall -Wextra -Werror -std=c11 -o "$out/fixedframes-$arch.exe" "$here/fixedframes.c" -ld3d11
  echo "$out/fixedframes-$arch.exe $(shasum -a 256 "$out/fixedframes-$arch.exe" | cut -c1-16)"
done
