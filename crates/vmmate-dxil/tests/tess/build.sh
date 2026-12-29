#!/bin/sh
# Rebuilds *.cso from gpu.hlsl (DXC from ~/.vmmate/cache/tools/dxc).
set -e
cd "$(dirname "$0")"
DXC="${DXC:-$HOME/.vmmate/cache/tools/dxc/build/bin/dxc}"
"$DXC" -nologo -Tvs_6_0 -Evs_main -Fovs.cso gpu.hlsl
"$DXC" -nologo -Ths_6_0 -Ehs_tri -Fohs_tri.cso gpu.hlsl
"$DXC" -nologo -Ths_6_0 -Ehs_quad -Fohs_quad.cso gpu.hlsl
"$DXC" -nologo -Tds_6_0 -Eds_tri -Fods_tri.cso gpu.hlsl
"$DXC" -nologo -Tds_6_0 -Eds_quad -Fods_quad.cso gpu.hlsl
"$DXC" -nologo -Tps_6_0 -Eps_main -Fops.cso gpu.hlsl
"$DXC" -nologo -Ths_6_0 -Ehs_tri_heap -Fohs_tri_heap.cso gpu.hlsl
"$DXC" -nologo -Tds_6_0 -Eds_tri_heap -Fods_tri_heap.cso gpu.hlsl
"$DXC" -nologo -Tds_6_0 -Eds_tri_rw -Fods_tri_rw.cso gpu.hlsl
"$DXC" -nologo -Ths_6_0 -Ehs_tri_maxf -Fohs_tri_maxf.cso gpu.hlsl
"$DXC" -nologo -Ths_6_0 -Ehs_tri_wr -Fohs_tri_wr.cso gpu.hlsl
