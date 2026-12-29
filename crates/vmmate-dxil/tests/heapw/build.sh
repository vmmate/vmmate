#!/bin/sh
# Rebuilds heapw-*.cso from heapw.hlsl (DXC from ~/.vmmate/cache/tools/dxc, or $VMMATE_DXC).
set -e
cd "$(dirname "$0")"
DXC="${VMMATE_DXC:-$HOME/.vmmate/cache/tools/dxc/build/bin/dxc}"
c() { "$DXC" -nologo -HV 2021 -T "$2" -E "$1" -Fo "heapw-$1.cso" heapw.hlsl; }
c hs_read hs_6_6
c hs_write hs_6_6
c vs_write vs_6_6
c vs_read vs_6_6
c ds_write ds_6_6
c ds_read ds_6_6
c ps_merge ps_6_6
c ps_merge_read ps_6_6
c cs_read cs_6_6
