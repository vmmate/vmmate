#!/usr/bin/env bash
# Rebuild the x86-64 Windows fixtures (needs x86_64-w64-mingw32-gcc). The outputs are checked
# in so tests do not need the cross compiler.
set -euo pipefail
cd "$(dirname "$0")"
CC=x86_64-w64-mingw32-gcc
OBJCOPY=x86_64-w64-mingw32-objcopy
FLAGS="-O2 -ffreestanding -fno-builtin -fno-stack-protector -fno-asynchronous-unwind-tables -mno-red-zone"
$CC $FLAGS -shared -nostdlib -e DllMainCRTStartup -Wl,--dynamicbase -Wl,--no-insert-timestamp \
  -Wl,--image-base,0x180000000 -o compute.dll compute.c
$CC $FLAGS -fno-pic -mgeneral-regs-only -c -o leaf.o leaf.c
x86_64-w64-mingw32-objdump -r leaf.o | grep -q R_X86 && { echo "leaf.o needs relocations"; exit 1; }
$OBJCOPY -O binary -j .text leaf.o leaf.bin
rm -f leaf.o
shasum -a 256 compute.dll leaf.bin
