#!/bin/bash
# Compile the feature shaders into tests/corpus/feature/*.cso with DXC (v1.9.2609; built
# natively by scripts/dxil-corpus.py's instructions, or $VMMATE_DXC). The .cso files are
# committed so tests never need DXC.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out="$here/../corpus/feature"
dxc=${VMMATE_DXC:-$HOME/.vmmate/cache/tools/dxc/build/bin/dxc}
mkdir -p "$out"
c() { # <file> <entry> <profile> [extra args]
  local f=$1 e=$2 p=$3; shift 3
  "$dxc" -nologo -HV 2021 -T "$p" -E "$e" "$@" -Fo "$out/${f%.hlsl}-$e.cso" "$here/$f"
}
for e in basic structured control shared_reduce atomics intops cbuf waves hostile; do
  c cs_features.hlsl "$e" cs_6_0
done
c cs_types.hlsl types16 cs_6_2 -enable-16bit-types
c cs_types.hlsl types64 cs_6_2 -enable-16bit-types
c gfx_features.hlsl VSMain vs_6_0
c gfx_features.hlsl PSMain ps_6_0
c ps_waves.hlsl PSMain ps_6_0
c gfx_exec.hlsl VSMain vs_6_0
c gfx_exec.hlsl PSMain ps_6_0
c sm66_bindless.hlsl CSMain cs_6_6
c sm66_bindless.hlsl PSMain ps_6_6
c sm66_ops.hlsl CSMain cs_6_6 -enable-16bit-types
c sm66_ops.hlsl PSMain ps_6_6
c cs_uav_arrays.hlsl main cs_6_0
c cs_shared_struct.hlsl main cs_6_0
ls -la "$out"
# slot-model collisions (tests/slots.rs; outside tests/corpus, which must translate)
slots="$here/../slots"
mkdir -p "$slots"
for e in counter_vs_raw8 counter_ok unbounded_uavs; do
  "$dxc" -nologo -HV 2021 -T cs_6_0 -E "$e" -Fo "$slots/slots-$e.cso" "$here/slots.hlsl"
done
# [WaveSize] (tests/slots.rs wave_size_*): 6.6 single sizes, 6.8 ranges
for e in w64 w32; do
  "$dxc" -nologo -HV 2021 -T cs_6_6 -E "$e" -Fo "$slots/wavesize-$e.cso" "$here/wavesize.hlsl"
done
for e in r4_16 r16_64; do
  "$dxc" -nologo -HV 2021 -T cs_6_8 -E "$e" -Fo "$slots/wavesize-$e.cso" "$here/wavesize.hlsl"
done
# texture records (tests/slots.rs, vmmate-gpu shader.rs / tests/records.rs)
for e in overlap disjoint unbounded; do
  "$dxc" -nologo -HV 2021 -T ps_6_0 -E "$e" -Fo "$slots/records-$e.cso" "$here/records.hlsl"
done
# SM 6.6 64-bit atomics (tests/slots.rs atomic64_*, vmmate-metal dxil_compute atomic64_min_max)
c atomic64.hlsl CSMain cs_6_6
for e in refused_used refused_signed refused_add heap_tex; do
  "$dxc" -nologo -HV 2021 -T cs_6_6 -E "$e" -Fo "$slots/atomic64-$e.cso" "$here/atomic64.hlsl"
done
c sm66_typed_heap.hlsl CSMain cs_6_6
# globallycoherent UAVs (tests/coherent.rs): slot and root models, SM 6.6 heap records
"$dxc" -nologo -HV 2021 -T cs_6_0 -E slots -Fo "$slots/coherent-slots.cso" "$here/coherent.hlsl"
"$dxc" -nologo -HV 2021 -T cs_6_6 -E heap -Fo "$slots/coherent-heap.cso" "$here/coherent.hlsl"
# loop budget across group barriers (tests/budget.rs)
"$dxc" -nologo -HV 2021 -T cs_6_0 -E main -Fo "$slots/budget-barrier.cso" "$here/budget_barrier.hlsl"
# D3D12 raster block probes (tests/raster.rs): ROVs, the stencil reference, VS layer / viewport
raster="$here/../raster"
mkdir -p "$raster"
for e in ps_rov ps_rov_kinds ps_rov_array ps_stencil; do
  "$dxc" -nologo -HV 2021 -T ps_6_0 -E "$e" -Fo "$raster/raster-$e.cso" "$here/raster.hlsl"
done
"$dxc" -nologo -HV 2021 -T vs_6_0 -E vs_layer -Fo "$raster/raster-vs_layer.cso" "$here/raster.hlsl"
"$dxc" -nologo -HV 2021 -T ps_6_6 -E ps_rov_heap -Fo "$raster/raster-ps_rov_heap.cso" "$here/raster66.hlsl"
