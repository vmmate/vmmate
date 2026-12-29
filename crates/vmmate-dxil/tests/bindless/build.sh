#!/bin/sh
# Rebuilds bindless-*.cso from bindless.hlsl (DXC from ~/.vmmate/cache/tools/dxc).
set -e
cd "$(dirname "$0")"
DXC="${DXC:-$HOME/.vmmate/cache/tools/dxc/build/bin/dxc}"
"$DXC" -nologo -HV 2021 -Tcs_6_0 -Ecs_main -Fobindless-cs.cso bindless.hlsl
"$DXC" -nologo -HV 2021 -Tvs_6_0 -Evs_main -Fobindless-vs.cso bindless.hlsl
"$DXC" -nologo -HV 2021 -Tps_6_0 -Eps_main -Fobindless-ps.cso bindless.hlsl
"$DXC" -nologo -HV 2021 -Tcs_6_0 -Ecs_buf -Fobindless-cs_buf.cso bindless.hlsl
"$DXC" -nologo -HV 2021 -Tcs_6_0 -Ecs_read -Fobindless-cs_read.cso bindless.hlsl
