#!/bin/sh
# Rebuilds gpu-*.cso from gpu.hlsl (DXC from ~/.vmmate/cache/tools/dxc).
set -e
cd "$(dirname "$0")"
DXC="${DXC:-$HOME/.vmmate/cache/tools/dxc/build/bin/dxc}"
"$DXC" -nologo -Tvs_6_0 -Evs_main -Fogpu-vs.cso gpu.hlsl
"$DXC" -nologo -Tgs_6_0 -Egs_quad -Fogpu-gs_quad.cso gpu.hlsl
"$DXC" -nologo -Tgs_6_0 -Egs_layers -Fogpu-gs_layers.cso gpu.hlsl
"$DXC" -nologo -Tgs_6_0 -Egs_pass -Fogpu-gs_pass.cso gpu.hlsl
"$DXC" -nologo -Tps_6_0 -Eps_main -Fogpu-ps.cso gpu.hlsl
