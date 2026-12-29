#!/bin/sh
# Rebuilds so-*.cso from so.hlsl (DXC v1.9.2609: ~/.vmmate/cache/tools/dxc, or $DXC). The .cso files
# are committed so tests never need DXC.
set -e
cd "$(dirname "$0")"
DXC="${DXC:-$HOME/.vmmate/cache/tools/dxc/build/bin/dxc}"
for e in vs_main vs_packed; do "$DXC" -nologo -Tvs_6_0 -E$e -Foso-$e.cso so.hlsl; done
for e in gs_fixed gs_varying gs_points; do "$DXC" -nologo -Tgs_6_0 -E$e -Foso-$e.cso so.hlsl; done
"$DXC" -nologo -Tps_6_0 -Eps_main -Foso-ps_main.cso so.hlsl
