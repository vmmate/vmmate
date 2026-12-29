#!/bin/sh
# Rebuilds wave64-cs.cso from wave64.hlsl (DXC from ~/.vmmate/cache/tools/dxc).
set -e
cd "$(dirname "$0")"
DXC="${DXC:-$HOME/.vmmate/cache/tools/dxc/build/bin/dxc}"
"$DXC" -nologo -HV 2021 -Tcs_6_0 -Ecs_main -Fowave64-cs.cso wave64.hlsl
