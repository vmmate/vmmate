#!/bin/sh
# Rebuilds the SPIR-V fixtures from their GLSL (glslang-tools 15.1.0, SPIRV-Tools v2025.1 on Ubuntu 24.04).
# The .spv files are committed: the crate tests need neither tool.
set -eu
cd "$(dirname "$0")"
for f in *.vert *.frag; do
    glslangValidator -V --target-env vulkan1.2 -o "${f%.*}.spv" "$f" >/dev/null
done
spirv-opt -O vs_func.spv -o vs_func_opt.spv
for f in *.spvasm; do spirv-as --target-env vulkan1.2 -o "${f%.*}.spv" "$f"; done
for f in *.spv; do spirv-val --target-env vulkan1.2 "$f"; done
