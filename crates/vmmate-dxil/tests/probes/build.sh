#!/bin/bash
# Compile the SM 6.x feature probes (one HLSL per feature) into tests/probes/*.cso with
# Microsoft DXC v1.9.2609 (NCSA; a build tool, not part of the output). The .cso files are
# committed so tests never need DXC; the dxil-check example's selftests (PROBES in
# examples/dxil-check.rs) pin what each one translates to.
#
# DXC: $VMMATE_DXC, else the Linux release fetched and sha256-checked here into
# $DXC_HOME (default ~/.vmmate/cache/tools/dxc-linux-1.9.2609). On macOS set VMMATE_DXC to the
# native build (~/.vmmate/cache/tools/dxc/build/bin/dxc, docs/designs/dxil.md §7).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
url=https://github.com/microsoft/DirectXShaderCompiler/releases/download/v1.9.2609/linux_dxc_2026_09_28.x86_x64.tar.gz
sha=96faadc7f5c282d2ffda49804beb4c3ee38127bc252b723234e3c5cdf7aa39a1
dxc=${VMMATE_DXC:-}
if [ -z "$dxc" ]; then
  home=${DXC_HOME:-$HOME/.vmmate/cache/tools/dxc-linux-1.9.2609}
  dxc=$home/bin/dxc
  if [ ! -x "$dxc" ]; then
    mkdir -p "$home"
    curl -fsSL -o "$home/dxc.tgz.part" "$url"
    echo "$sha  $home/dxc.tgz.part" | sha256sum -c -
    # only the NCSA compiler: the tarball also ships libdxil.so and dxv under Microsoft's
    # Windows-only licence (LICENSE-MS), which this build neither needs nor extracts
    tar -xzf "$home/dxc.tgz.part" -C "$home" ./bin/dxc ./lib/libdxcompiler.so ./LICENSE-LLVM.txt
    rm "$home/dxc.tgz.part"
  fi
fi
"$dxc" --version | grep -q '1\.9\.2609' || { echo "need DXC v1.9.2609: $("$dxc" --version)" >&2; exit 1; }
# <probe> <profile> [extra dxc args]; entry point main unless the probe is a library
while read -r f p extra; do
  [ -z "$f" ] || [ "${f#\#}" != "$f" ] && continue
  e=(-E main)
  case $p in lib_*) e=() ;; esac
  # shellcheck disable=SC2086
  "$dxc" -nologo -HV 2021 -T "$p" ${e[@]+"${e[@]}"} $extra -Fo "$here/$f.cso" "$here/$f.hlsl"
done <<'LIST'
sm60_wave_cs cs_6_0
sm60_uav64_cs cs_6_0
sm60_uav_array_cs cs_6_0
sm62_godot_uavs_cs cs_6_2
sm60_quad_ps ps_6_0
sm60_double_cs cs_6_0
sm60_int64_cs cs_6_0
sm60_minprec_ps ps_6_0
sm60_uav_vs vs_6_0
sm60_stencilref_ps ps_6_0
sm60_innercoverage_ps ps_6_0
sm60_rov_ps ps_6_0
sm60_rtindex_vs vs_6_0
sm60_clipcull_vs vs_6_0
sm60_evaluate_ps ps_6_0
sm60_bindless_space1_ps ps_6_0
sm60_tess_hs hs_6_0
sm60_tess_ds ds_6_0
sm60_isoline_hs hs_6_0
sm60_gs_stream1_gs gs_6_0
sm61_viewid_vs vs_6_1
sm61_barycentrics_ps ps_6_1
sm62_native16_cs cs_6_2 -enable-16bit-types
sm63_raytracing_lib lib_6_3
sm64_dot_cs cs_6_4 -enable-16bit-types
sm64_shadingrate_ps ps_6_4
sm65_rayquery_cs cs_6_5
sm65_mesh_ms ms_6_5
sm65_amp_as as_6_5
sm65_wavematch_cs cs_6_5
sm65_feedback_ps ps_6_5
sm66_heap_ps ps_6_6
sm66_atomic64_typed_cs cs_6_6
sm66_atomic64_shared_cs cs_6_6
sm66_pack_cs cs_6_6 -enable-16bit-types
sm66_helper_ps ps_6_6
sm66_derivatives_cs cs_6_6
sm66_mesh_derivatives_ms ms_6_6
sm66_wavesize_cs cs_6_6
sm67_quadany_ps ps_6_7
sm67_helperlanes_ps ps_6_7
sm67_texops_ps ps_6_7
sm67_msaa_uav_cs cs_6_7
sm68_startvertex_vs vs_6_8
sm68_samplecmpbias_ps ps_6_8
sm68_workgraph_lib lib_6_8
LIST
ls -la "$here"/*.cso
