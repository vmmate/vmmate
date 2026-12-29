#!/usr/bin/env bash
# Build VMMate's Direct3D 11 (crates/vmmate-d3d) and the d3d11.dll / dxgi.dll / d3d9.dll
# forwarders that expose it under the system names, with exactly the export lists of Wine's own
# d3d11/dxgi (kernel-mode D3DKMT* entries forward to gdi32 as in Wine; unimplemented ones
# to a stub returning E_NOTIMPL).
# Usage: scripts/build-d3d.sh [x86_64|i686|aarch64]
#   x86_64 (default), i686 (WoW64 processes): target/<arch>-pc-windows-gnu/release/
#   aarch64 (native arm64 engines, docs/designs/native-dlls.md N6): target/aarch64-pc-windows-gnullvm/
#     release/ gets vmmate_d3d_arm64.dll (the aarch64 build) and ARM64X forwarders: an aarch64
#     process's view forwards to vmmate_d3d_arm64.dll, an x86-64 (ARM64EC) process's view to the
#     vmmate_d3d.dll the controller puts beside it in system32 (one system32 serves both on an
#     ARM64X engine): the ARM64EC build, vmmate_d3d_arm64ec.dll here (target
#     arm64ec-pc-windows-msvc linked by scripts/arm64ec-link.sh), so x64 apps call native
#     arm64 code; without it (or with VMMATE_D3D_EC=0 at environment creation) the x86-64 build,
#     run translated by the emulator. The ARM64X forwarders are linked by the pinned llvm-mingw's
#     lld-link (engine/install-llvm-mingw.sh; no Wine build tree).
set -euo pipefail
ARCH=${1:-x86_64}
case "$ARCH" in x86_64|i686|aarch64) ;; *) echo "arch must be x86_64, i686 or aarch64" >&2; exit 2;; esac
ROOT=$(cd "$(dirname "$0")/.." && pwd)
if [ "$ARCH" = aarch64 ]; then
  TRIPLE=aarch64-pc-windows-gnullvm
  MINGW=$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null) || { echo "no verified llvm-mingw (engine/install-llvm-mingw.sh)" >&2; exit 1; }
  export PATH="$MINGW:$PATH"
else
  TRIPLE=$ARCH-pc-windows-gnu
fi
# CARGO_TARGET_DIR (a lane's own target dir) is honoured: the set lands in its release dir
OUT="${CARGO_TARGET_DIR:-$ROOT/target}/$TRIPLE/release"
(cd "$ROOT" && "$HOME/.cargo/bin/cargo" build -q --release -p vmmate-d3d --target "$TRIPLE" 2>&1 \
  | { grep -v -e 'warning: resolving _' -e 'stdcall-fixup' -e '/align specified without /driver' \
           -e 'linker stderr' -e 'linker_messages' -e '^ *|$' -e '^ *= note' >&2 || true; })
# (only grep's "no lines left" is ignored: with pipefail a cargo failure fails the build, and
# never leaves the previous DLLs behind as if they were this build's)
[ -f "$OUT/vmmate_d3d.dll" ] || { echo "vmmate_d3d.dll was not built" >&2; exit 1; }
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
# "<export> <module>.<entry> @<ordinal> [NONAME] [X64|HOOK]" per forwarder; @D3D@ is VMMate's Direct3D DLL (per
# architecture). Stubs: vmm_d3d_stub_<n> (E_NOTIMPL) and vmm_d3d_false_<n> (0) take n pointer-sized
# arguments, as i686 stdcall callers need (D3DKMT* and OpenAdapter10*: one; the rest per Wine's former
# specs); vmm_d3d_stub (E_NOTIMPL) and vmm_d3d_stub0 (0: no profiler, no capture, a no-op) take none, so
# an export on them whose argument count is unknown is X64: left out of the i686 forwarders, where a
# stdcall caller passing arguments would be left with a wrong stack (an absent export is NULL instead). Every
# export sits at Windows 11's ordinal (10.0.26100; d3d8: 6.3, the last table published, which DXVK's d3d8.def
# matches; docs/designs/d3d12.md 12.29), checked by scripts/check-d3d-exports.py: titles import by ordinal.
# Wine-only exports follow after Windows' last ordinal.
# d3d11.dll: kernel-mode D3DKMT* entries forward to gdi32 as in Wine, the unimplemented ones to a stub.
cat > "$T/d3d11.fw" <<'EOF'
D3D11CreateDeviceForD3D12 @D3D@.vmm_d3d_stub @1 X64
D3DKMTCloseAdapter gdi32.D3DKMTCloseAdapter @2
D3DKMTDestroyAllocation @D3D@.vmm_d3d_stub_1 @3
D3DKMTDestroyContext @D3D@.vmm_d3d_stub_1 @4
D3DKMTDestroyDevice gdi32.D3DKMTDestroyDevice @5
D3DKMTDestroySynchronizationObject @D3D@.vmm_d3d_stub_1 @6
D3DKMTPresent @D3D@.vmm_d3d_stub_1 @7
D3DKMTQueryAdapterInfo gdi32.D3DKMTQueryAdapterInfo @8
D3DKMTSetDisplayPrivateDriverFormat @D3D@.vmm_d3d_stub_1 @9
D3DKMTSignalSynchronizationObject @D3D@.vmm_d3d_stub_1 @10
D3DKMTUnlock @D3D@.vmm_d3d_stub_1 @11
D3DKMTWaitForSynchronizationObject @D3D@.vmm_d3d_stub_1 @12
EnableFeatureLevelUpgrade @D3D@.vmm_d3d_stub @13 X64
OpenAdapter10 @D3D@.vmm_d3d_stub_1 @14
OpenAdapter10_2 @D3D@.vmm_d3d_stub_1 @15
CreateDirect3D11DeviceFromDXGIDevice @D3D@.CreateDirect3D11DeviceFromDXGIDevice @16
CreateDirect3D11SurfaceFromDXGISurface @D3D@.CreateDirect3D11SurfaceFromDXGISurface @17
D3D11CoreCreateDevice @D3D@.D3D11CoreCreateDevice @18
D3D11CoreCreateLayeredDevice @D3D@.D3D11CoreCreateLayeredDevice @19
D3D11CoreGetLayeredDeviceSize @D3D@.D3D11CoreGetLayeredDeviceSize @20
D3D11CoreRegisterLayers @D3D@.D3D11CoreRegisterLayers @21
D3D11CreateDevice @D3D@.D3D11CreateDevice @22
D3D11CreateDeviceAndSwapChain @D3D@.D3D11CreateDeviceAndSwapChain @23
D3D11On12CreateDevice @D3D@.D3D11On12CreateDevice @24
D3DKMTCreateAllocation @D3D@.vmm_d3d_stub_1 @25
D3DKMTCreateContext @D3D@.vmm_d3d_stub_1 @26
D3DKMTCreateDevice gdi32.D3DKMTCreateDevice @27
D3DKMTCreateSynchronizationObject @D3D@.vmm_d3d_stub_1 @28
D3DKMTEscape @D3D@.vmm_d3d_stub_1 @29
D3DKMTGetContextSchedulingPriority @D3D@.vmm_d3d_stub_1 @30
D3DKMTGetDeviceState @D3D@.vmm_d3d_stub_1 @31
D3DKMTGetDisplayModeList @D3D@.vmm_d3d_stub_1 @32
D3DKMTGetMultisampleMethodList @D3D@.vmm_d3d_stub_1 @33
D3DKMTGetRuntimeData @D3D@.vmm_d3d_stub_1 @34
D3DKMTGetSharedPrimaryHandle @D3D@.vmm_d3d_stub_1 @35
D3DKMTLock @D3D@.vmm_d3d_stub_1 @36
D3DKMTOpenAdapterFromHdc @D3D@.vmm_d3d_stub_1 @37
D3DKMTOpenResource @D3D@.vmm_d3d_stub_1 @38
D3DKMTQueryAllocationResidency @D3D@.vmm_d3d_stub_1 @39
D3DKMTQueryResourceInfo @D3D@.vmm_d3d_stub_1 @40
D3DKMTRender @D3D@.vmm_d3d_stub_1 @41
D3DKMTSetAllocationPriority @D3D@.vmm_d3d_stub_1 @42
D3DKMTSetContextSchedulingPriority @D3D@.vmm_d3d_stub_1 @43
D3DKMTSetDisplayMode @D3D@.vmm_d3d_stub_1 @44
D3DKMTSetGammaRamp @D3D@.vmm_d3d_stub_1 @45
D3DKMTSetVidPnSourceOwner gdi32.D3DKMTSetVidPnSourceOwner @46
D3DKMTWaitForVerticalBlankEvent @D3D@.vmm_d3d_stub_1 @47
D3DPerformance_BeginEvent @D3D@.vmm_d3d_stub0 @48 X64
D3DPerformance_EndEvent @D3D@.vmm_d3d_stub0 @49 X64
D3DPerformance_GetStatus @D3D@.vmm_d3d_stub0 @50 X64
D3DPerformance_SetMarker @D3D@.vmm_d3d_stub0 @51 X64
D3DKMTCheckVidPnExclusiveOwnership gdi32.D3DKMTCheckVidPnExclusiveOwnership @52
D3DKMTOpenAdapterFromGdiDisplayName gdi32.D3DKMTOpenAdapterFromGdiDisplayName @53
EOF
# HOOK lines are no Windows exports: they are the bodies the factory's vtable points at, so that a method's
# address lies in dxgi.dll as on Windows (com/hotpatch.rs finds them by name). x64 processes only: neither
# the i686 forwarder nor the native view of the ARM64X one has them.
cat > "$T/dxgi.fw" <<'EOF'
ApplyCompatResolutionQuirking @D3D@.vmm_d3d_stub_2 @1
CompatString @D3D@.vmm_d3d_false_4 @2
CompatValue @D3D@.vmm_d3d_false_2 @3
DXGIDumpJournal @D3D@.vmm_d3d_stub @4 X64
PIXBeginCapture @D3D@.vmm_d3d_stub @5 X64
PIXEndCapture @D3D@.vmm_d3d_stub @6 X64
PIXGetCaptureState @D3D@.vmm_d3d_stub0 @7 X64
SetAppCompatStringPointer @D3D@.vmm_d3d_stub_2 @8
UpdateHMDEmulationStatus @D3D@.vmm_d3d_stub_1 @9
CreateDXGIFactory @D3D@.CreateDXGIFactory @10
CreateDXGIFactory1 @D3D@.CreateDXGIFactory1 @11
CreateDXGIFactory2 @D3D@.CreateDXGIFactory2 @12
DXGID3D10CreateDevice @D3D@.DXGID3D10CreateDevice @13
DXGID3D10CreateLayeredDevice @D3D@.DXGID3D10CreateLayeredDevice @14
DXGID3D10GetLayeredDeviceSize @D3D@.DXGID3D10GetLayeredDeviceSize @15
DXGID3D10RegisterLayers @D3D@.DXGID3D10RegisterLayers @16
DXGIDeclareAdapterRemovalSupport @D3D@.DXGIDeclareAdapterRemovalSupport @17
DXGIDisableVBlankVirtualization @D3D@.DXGIDisableVBlankVirtualization @18
DXGIGetDebugInterface1 @D3D@.DXGIGetDebugInterface1 @19
DXGIReportAdapterConfiguration @D3D@.vmm_d3d_stub @20 X64
hpe_IDXGIFactory_CreateSwapChain @D3D@.hpe_IDXGIFactory_CreateSwapChain @21 HOOK
hpe_IDXGIFactory2_CreateSwapChainForHwnd @D3D@.hpe_IDXGIFactory2_CreateSwapChainForHwnd @22 HOOK
hpe_IDXGIFactory2_CreateSwapChainForCoreWindow @D3D@.hpe_IDXGIFactory2_CreateSwapChainForCoreWindow @23 HOOK
hpe_IDXGIFactory2_CreateSwapChainForComposition @D3D@.hpe_IDXGIFactory2_CreateSwapChainForComposition @24 HOOK
EOF
# d3d9.dll: VMMate's Direct3D 9 (docs/designs/d3d9-metal.md) for the creation entry points; the other
# exports of Wine's d3d9.spec forward to Wine's own d3d9, which the controller copies into the prefix as
# d3d9_wine.dll (per-export fallback). #16 has no name (docs/specs/d3d9-tables-n.md NX-4; d3d9_ordinal_16 is ours);
# Windows' other unnamed ordinals (17-19, 22, 23) have no public name or signature and are not exported.
cat > "$T/d3d9.fw" <<'EOF'
Direct3DCreate9 @D3D@.Direct3DCreate9 @37
d3d9_ordinal_16 @D3D@.d3d9_ordinal_16 @16 NONAME
Direct3DCreate9On12 @D3D@.Direct3DCreate9On12 @20
Direct3DCreate9On12Ex @D3D@.Direct3DCreate9On12Ex @21
Direct3DShaderValidatorCreate9 d3d9_wine.Direct3DShaderValidatorCreate9 @24
PSGPError d3d9_wine.PSGPError @25
PSGPSampleTexture d3d9_wine.PSGPSampleTexture @26
D3DPERF_BeginEvent d3d9_wine.D3DPERF_BeginEvent @27
D3DPERF_EndEvent d3d9_wine.D3DPERF_EndEvent @28
D3DPERF_GetStatus d3d9_wine.D3DPERF_GetStatus @29
D3DPERF_QueryRepeatFrame d3d9_wine.D3DPERF_QueryRepeatFrame @30
D3DPERF_SetMarker d3d9_wine.D3DPERF_SetMarker @31
D3DPERF_SetOptions d3d9_wine.D3DPERF_SetOptions @32
D3DPERF_SetRegion d3d9_wine.D3DPERF_SetRegion @33
DebugSetLevel d3d9_wine.DebugSetLevel @34
DebugSetMute d3d9_wine.DebugSetMute @35
Direct3D9EnableMaximizedWindowedModeShim @D3D@.Direct3D9EnableMaximizedWindowedModeShim @36
Direct3DCreate9Ex @D3D@.Direct3DCreate9Ex @38
EOF
# d3d8.dll: Direct3D 8 on VMMate's Direct3D 9 (crates/vmmate-d3d/src/d3d9/d3d8.rs), loaded only when a
# run routes `d3d8` to vmmate; the rest of Wine's d3d8.spec forwards to Wine's d3d8 (d3d8_wine.dll).
cat > "$T/d3d8.fw" <<'EOF'
Direct3D8EnableMaximizedWindowedModeShim @D3D@.Direct3D8EnableMaximizedWindowedModeShim @1
ValidatePixelShader d3d8_wine.ValidatePixelShader @2
ValidateVertexShader d3d8_wine.ValidateVertexShader @3
DebugSetMute d3d8_wine.DebugSetMute @4
Direct3DCreate8 @D3D@.Direct3DCreate8 @5
D3D8GetSWInfo d3d8_wine.D3D8GetSWInfo @6
EOF
# ddraw.dll: DirectDraw 7 / Direct3D 7 on VMMate's Direct3D 9 (crates/vmmate-d3d/src/d3d9/ddraw.rs), loaded
# only when a run routes `ddraw` to vmmate; the rest of Wine's ddraw.spec forwards to Wine's ddraw
# (ddraw_wine.dll); Windows' driver-helper exports Wine lacks are stubs (the thread lock pair: no-ops).
cat > "$T/ddraw.fw" <<'EOF'
AcquireDDThreadLock @D3D@.vmm_d3d_stub0 @1
CompleteCreateSysmemSurface @D3D@.vmm_d3d_stub_1 @2
D3DParseUnknownCommand @D3D@.vmm_d3d_stub_2 @3
DDGetAttachedSurfaceLcl @D3D@.vmm_d3d_stub_3 @4
DDInternalLock @D3D@.vmm_d3d_stub_2 @5
DDInternalUnlock @D3D@.vmm_d3d_stub_1 @6
DSoundHelp @D3D@.vmm_d3d_stub @7 X64
DirectDrawCreate @D3D@.DirectDrawCreate @8
DirectDrawCreateClipper @D3D@.DirectDrawCreateClipper @9
DirectDrawCreateEx @D3D@.DirectDrawCreateEx @10
DirectDrawEnumerateA ddraw_wine.DirectDrawEnumerateA @11
DirectDrawEnumerateExA ddraw_wine.DirectDrawEnumerateExA @12
DirectDrawEnumerateExW ddraw_wine.DirectDrawEnumerateExW @13
DirectDrawEnumerateW ddraw_wine.DirectDrawEnumerateW @14
DllCanUnloadNow ddraw_wine.DllCanUnloadNow @15
DllGetClassObject ddraw_wine.DllGetClassObject @16
GetDDSurfaceLocal @D3D@.vmm_d3d_stub @17 X64
GetOLEThunkData @D3D@.vmm_d3d_stub_1 @18
GetSurfaceFromDC @D3D@.GetSurfaceFromDC @19
RegisterSpecialCase @D3D@.vmm_d3d_stub @20 X64
ReleaseDDThreadLock @D3D@.vmm_d3d_stub0 @21
SetAppCompatData @D3D@.vmm_d3d_stub_2 @22
DllRegisterServer ddraw_wine.DllRegisterServer @23
DllUnregisterServer ddraw_wine.DllUnregisterServer @24
EOF
# d3d12.dll: VMMate's Direct3D 12 (docs/designs/d3d12.md), loaded only when a run routes `d3d12`
# to VMMate (Wine's d3d12 on vkd3d stays the default). Every export at Windows 11's ordinal (the
# third field; d3d12.dll 10.0.26100, docs/designs/d3d12.md "d3d12.dll exports"): titles import
# D3D12CreateDevice by ordinal 101, and 101/102 are the same on every Windows
# 10 and 11 build. @D3DDATA@ is a data export, a PE forwarder to the implementation DLL's symbol.
# The two undocumented app-compat entries are stubs (two arguments each).
cat > "$T/d3d12.fw" <<'EOF'
SetAppCompatStringPointer @D3D@.vmm_d3d_stub_2 @100
D3D12CreateDevice @D3D@.D3D12CreateDevice @101
D3D12GetDebugInterface @D3D@.D3D12GetDebugInterface @102
D3D12CoreCreateLayeredDevice @D3D@.D3D12CoreCreateLayeredDevice @103
D3D12CoreGetLayeredDeviceSize @D3D@.D3D12CoreGetLayeredDeviceSize @104
D3D12CoreRegisterLayers @D3D@.D3D12CoreRegisterLayers @105
D3D12CreateRootSignatureDeserializer @D3D@.D3D12CreateRootSignatureDeserializer @106
D3D12CreateVersionedRootSignatureDeserializer @D3D@.D3D12CreateVersionedRootSignatureDeserializer @107
D3D12DeviceRemovedExtendedData @D3DDATA@.D3D12DeviceRemovedExtendedData @108
D3D12EnableExperimentalFeatures @D3D@.D3D12EnableExperimentalFeatures @109
D3D12GetInterface @D3D@.D3D12GetInterface @110
D3D12PIXEventsReplaceBlock @D3D@.D3D12PIXEventsReplaceBlock @111
D3D12PIXGetThreadInfo @D3D@.D3D12PIXGetThreadInfo @112
D3D12PIXNotifyWakeFromFenceSignal @D3D@.D3D12PIXNotifyWakeFromFenceSignal @113
D3D12PIXReportCounter @D3D@.D3D12PIXReportCounter @114
D3D12SerializeRootSignature @D3D@.D3D12SerializeRootSignature @115
D3D12SerializeVersionedRootSignature @D3D@.D3D12SerializeVersionedRootSignature @116
GetBehaviorValue @D3D@.vmm_d3d_stub_2 @117
EOF
# amd_fidelityfx_dx12.dll / _nvngx.dll (64-bit only; docs/designs/metalfx-upscale.md): the FFX API
# 3.1 upscaler entries and the NGX core's DLSS entries, both on MetalFX through the executor's
# Ext::Upscale. _nvngx.dll is the name the NGX SDK loader looks for in system32; a game's own
# amd_fidelityfx_dx12.dll in its folder wins over ours (by design: its FSR keeps running).
o=1
for n in ffxCreateContext ffxDestroyContext ffxConfigure ffxQuery ffxDispatch; do
  echo "$n @D3D@.$n @$o"; o=$((o + 1)); done > "$T/amd_fidelityfx_dx12.fw"
{ for a in D3D12 D3D11; do
    for n in Init Init_Ext Init_with_ProjectID Init_ProjectID GetParameters GetCapabilityParameters \
             AllocateParameters DestroyParameters CreateFeature ReleaseFeature EvaluateFeature \
             EvaluateFeature_C GetScratchBufferSize Shutdown Shutdown1 GetFeatureRequirements; do
      echo "NVSDK_NGX_${a}_$n @D3D@.NVSDK_NGX_${a}_$n"; done; done; } | awk '{ print $0 " @" NR }' > "$T/_nvngx.fw"
# nvapi64.dll: the NVIDIA identity DLSS games check (com/nvapi.rs; answers only while NGX serves)
echo "nvapi_QueryInterface @D3D@.nvapi_QueryInterface @1" > "$T/nvapi64.fw"
# shellcheck source=scripts/d3d-forwarders.sh
. "$ROOT/scripts/d3d-forwarders.sh"
FWS=$(vmm_d3d_forwarders "$ARCH")
# every line names its ordinal, once per DLL; X64 and HOOK lines are not exported to 32-bit processes
for d in $FWS; do
  bad=$(grep -Ev '^[^ ]+ [^ ]+ @[0-9]+( NONAME)?( X64| HOOK)?$' "$T/$d.fw" || true)
  dup=$(cut -d' ' -f3 "$T/$d.fw" | sort | uniq -d)
  [ -z "$bad$dup" ] || { echo "build-d3d.sh: $d.fw: a line without an ordinal, or a repeated one: $bad$dup" >&2; exit 1; }
  if [ "$ARCH" = i686 ]; then { grep -Ev ' (X64|HOOK)$' "$T/$d.fw" || true; } > "$T/$d.fw.i686"; mv "$T/$d.fw.i686" "$T/$d.fw"; fi
done
echo 'int __stdcall DllMain(void *h, unsigned long r, void *p) { return 1; }' > "$T/stub.c"

# Hookable entry points: every @D3D@ entry is a real export body inside the forwarder DLL, not a
# PE forwarder, so a tool that patches the entry finds code in the module the export belongs to.
# The body jumps to the implementation.
#   i686 / x86-64 (GNU ld): an asm stub, hot-patch prologue then `jmp *__imp_X`
#     i686:   8b ff 55 8b ec 5d ff 25 <imp>      (mov edi,edi; push ebp; mov ebp,esp; pop ebp)
#     x86-64: 48 8b c4 48 89 58 20 55 5d ff 25 <rip imp>  (Windows' fast-forward sequence)
#   aarch64: the ARM64X forwarders' native view stays forwarders (arm64 apps); the EC view (x64
#     processes) gets an ARM64EC C body `return X(args)` per entry (exact prototype below: its
#     entry/exit thunks marshal by it), a tail `br` through the import; lld gives every ARM64EC
#     export an x64 export thunk, which is the fast-forward sequence, so the hooker's detour lands
#     in d3d9.dll and an untouched thunk is fast-forwarded to the body.
# "<export> <return> <parameter types>" (P = void *, u64 = unsigned long long, u8 = unsigned char);
# an @D3D@ entry missing
# here fails the build (its prototype must be known for the ARM64EC body).
cat > "$T/protos" <<'EOF'
D3D11CreateDevice long P int P unsigned P unsigned unsigned P P P
D3D11CreateDeviceAndSwapChain long P int P unsigned P unsigned unsigned P P P P P
CreateDXGIFactory long P P
CreateDXGIFactory1 long P P
CreateDXGIFactory2 long unsigned P P
hpe_IDXGIFactory_CreateSwapChain long P P P P
hpe_IDXGIFactory2_CreateSwapChainForHwnd long P P P P P P P
hpe_IDXGIFactory2_CreateSwapChainForCoreWindow long P P P P P P
hpe_IDXGIFactory2_CreateSwapChainForComposition long P P P P P
DXGID3D10CreateDevice long P P P unsigned P unsigned P
DXGIDeclareAdapterRemovalSupport long
Direct3DCreate9 P unsigned
Direct3DCreate9Ex long unsigned P
Direct3DCreate8 P unsigned
DirectDrawCreateEx long P P P P
DirectDrawCreate long P P P
DirectDrawCreateClipper long unsigned P P
GetSurfaceFromDC long P P P
D3D12CreateDevice long P int P P
D3D12GetDebugInterface long P P
D3D12CreateRootSignatureDeserializer long P size_t P P
D3D12CreateVersionedRootSignatureDeserializer long P size_t P P
D3D12EnableExperimentalFeatures long unsigned P P P
D3D12GetInterface long P P P
D3D12SerializeRootSignature long P int P P
D3D12SerializeVersionedRootSignature long P P P
D3D12CoreCreateLayeredDevice long P unsigned P P P
Direct3DCreate9On12 P unsigned P unsigned
vmm_d3d_stub_1 long size_t
vmm_d3d_stub_2 long size_t size_t
vmm_d3d_stub_3 long size_t size_t size_t
vmm_d3d_false_2 int size_t size_t
vmm_d3d_false_4 int size_t size_t size_t size_t
CreateDirect3D11DeviceFromDXGIDevice long P P
CreateDirect3D11SurfaceFromDXGISurface long P P
DXGID3D10CreateLayeredDevice long P P P P P
DXGID3D10GetLayeredDeviceSize size_t P unsigned
DXGIDisableVBlankVirtualization long
Direct3D9EnableMaximizedWindowedModeShim int unsigned
d3d9_ordinal_16 int unsigned
Direct3DCreate9On12Ex long unsigned P unsigned P
Direct3D8EnableMaximizedWindowedModeShim int unsigned
vmm_d3d_stub0 int
D3D12CoreGetLayeredDeviceSize size_t P unsigned
D3D12CoreRegisterLayers long P unsigned
D3D12PIXEventsReplaceBlock u64 P u8
D3D12PIXGetThreadInfo P
D3D12PIXNotifyWakeFromFenceSignal void P
D3D12PIXReportCounter void P float
D3D11CoreCreateDevice long
D3D11CoreCreateLayeredDevice long
D3D11CoreGetLayeredDeviceSize long
D3D11CoreRegisterLayers long
D3D11On12CreateDevice long P unsigned P unsigned P unsigned unsigned P P P
DXGID3D10RegisterLayers long
DXGIGetDebugInterface1 long
vmm_d3d_stub long
ffxCreateContext unsigned P P P
ffxDestroyContext unsigned P P
ffxConfigure unsigned P P
ffxQuery unsigned P P
ffxDispatch unsigned P P
NVSDK_NGX_D3D12_Init unsigned u64 P P P unsigned
NVSDK_NGX_D3D12_Init_Ext unsigned u64 P P unsigned P
NVSDK_NGX_D3D12_Init_with_ProjectID unsigned P unsigned P P P P unsigned
NVSDK_NGX_D3D12_Init_ProjectID unsigned P unsigned P P P P unsigned
NVSDK_NGX_D3D12_GetParameters unsigned P
NVSDK_NGX_D3D12_GetCapabilityParameters unsigned P
NVSDK_NGX_D3D12_AllocateParameters unsigned P
NVSDK_NGX_D3D12_DestroyParameters unsigned P
NVSDK_NGX_D3D12_CreateFeature unsigned P unsigned P P
NVSDK_NGX_D3D12_ReleaseFeature unsigned P
NVSDK_NGX_D3D12_EvaluateFeature unsigned P P P P
NVSDK_NGX_D3D12_EvaluateFeature_C unsigned P P P P
NVSDK_NGX_D3D12_GetScratchBufferSize unsigned unsigned P P
NVSDK_NGX_D3D12_Shutdown unsigned
NVSDK_NGX_D3D12_Shutdown1 unsigned P
NVSDK_NGX_D3D12_GetFeatureRequirements unsigned P P P
NVSDK_NGX_D3D11_Init unsigned u64 P P P unsigned
NVSDK_NGX_D3D11_Init_Ext unsigned u64 P P unsigned P
NVSDK_NGX_D3D11_Init_with_ProjectID unsigned P unsigned P P P P unsigned
NVSDK_NGX_D3D11_Init_ProjectID unsigned P unsigned P P P P unsigned
NVSDK_NGX_D3D11_GetParameters unsigned P
NVSDK_NGX_D3D11_GetCapabilityParameters unsigned P
NVSDK_NGX_D3D11_AllocateParameters unsigned P
NVSDK_NGX_D3D11_DestroyParameters unsigned P
NVSDK_NGX_D3D11_CreateFeature unsigned P unsigned P P
NVSDK_NGX_D3D11_ReleaseFeature unsigned P
NVSDK_NGX_D3D11_EvaluateFeature unsigned P P P P
NVSDK_NGX_D3D11_EvaluateFeature_C unsigned P P P P
NVSDK_NGX_D3D11_GetScratchBufferSize unsigned unsigned P P
NVSDK_NGX_D3D11_Shutdown unsigned
NVSDK_NGX_D3D11_Shutdown1 unsigned P
NVSDK_NGX_D3D11_GetFeatureRequirements unsigned P P P
nvapi_QueryInterface P unsigned
EOF
# the @D3D@ entries of forwarder $1: "<export> <implementation entry>" (a line's optional third
# field is its ordinal)
d3d_entries() { sed -n 's/ X64$//; s/ HOOK$//; s/ NONAME$//; s/ @[0-9][0-9]*$//; s/^\([^ ]*\) @D3D@\.\([^ ]*\)$/\1 \2/p' "$T/$1.fw"; }
# the implementation's import library .def (every entry any forwarder names)
{ echo "LIBRARY vmmate_d3d.dll"; echo "EXPORTS"
  for d in $FWS; do d3d_entries $d | cut -d' ' -f2; done | sort -u | sed 's/^/  /'; } > "$T/vmm.def"
# forwarder $1's .def for the view whose implementation DLL is $2: bodies vmmate_fw_<export>, data
# (@D3DDATA@) forwarders into the view's implementation DLL, the rest forwarders; @N = the line's
# ordinal field. HOOK lines are in the x64 view only.
fw_def() {
  { echo "LIBRARY $1.dll"; echo "EXPORTS"
    awk -v dll="$2" '$NF == "HOOK" && dll != "" { next }
                     { t = $2; o = substr($3, 2)
                       if (t ~ /^@D3D@\./) t = (dll == "" ? "vmmate_fw_" $1 : dll substr(t, 6))
                       else if (t ~ /^@D3DDATA@\./) t = (dll == "" ? "vmmate_d3d" : dll) substr(t, 10)
                       printf "  %s=%s @%d%s\n", $1, t, o, ($4 == "NONAME" ? " NONAME" : "") }' "$T/$1.fw"; }
}

if [ "$ARCH" != aarch64 ]; then
  ENTRY=DllMain; [ "$ARCH" = i686 ] && ENTRY=DllMain@12
  "$ARCH-w64-mingw32-dlltool" -d "$T/vmm.def" -l "$T/vmm.a"
  for d in $FWS; do
    fw_def $d "" > "$T/$d.def"
    { echo ".text"
      d3d_entries $d | while read -r n e; do
        if [ "$ARCH" = i686 ]; then
          printf '.p2align 4\n.byte 0xcc,0xcc,0xcc,0xcc,0xcc\n.globl _vmmate_fw_%s\n_vmmate_fw_%s:\n' "$n" "$n"
          printf '.byte 0x8b,0xff,0x55,0x8b,0xec,0x5d\njmp *__imp__%s\n' "$e"
        else
          printf '.p2align 4\n.globl vmmate_fw_%s\nvmmate_fw_%s:\n' "$n" "$n"
          printf '.byte 0x48,0x8b,0xc4,0x48,0x89,0x58,0x20,0x55,0x5d\njmp *__imp_%s(%%rip)\n' "$e"
        fi
      done; } > "$T/$d.s"
    "$ARCH-w64-mingw32-gcc" -shared -nostdlib -O2 -Wl,--entry,$ENTRY -o "$OUT/$d.dll" "$T/stub.c" "$T/$d.s" \
      "$T/$d.def" "$T/vmm.a"
  done
  echo "built $OUT/vmmate_d3d.dll and $FWS (.dll)"
  exit 0
fi

# aarch64: the aarch64 build under its own name, and ARM64X forwarders
cp "$OUT/vmmate_d3d.dll" "$OUT/vmmate_d3d_arm64.dll"
# the ARM64EC build for x64 processes (the forwarders' x86-64 view loads it as vmmate_d3d.dll)
EC_OUT="${CARGO_TARGET_DIR:-$ROOT/target}/arm64ec-pc-windows-msvc/release"
(cd "$ROOT" && "$HOME/.cargo/bin/cargo" build -q --release -p vmmate-d3d --target arm64ec-pc-windows-msvc 2>&1 \
  | { grep -v -e '/align specified without /driver' -e 'linker stderr' -e 'linker_messages' -e '^ *|$' \
           -e '^ *= note' -e '^warning: [0-9]* warnings* emitted' >&2 || true; })
[ -f "$EC_OUT/vmmate_d3d.dll" ] || { echo "the ARM64EC vmmate_d3d.dll was not built" >&2; exit 1; }
llvm-readobj --file-headers "$EC_OUT/vmmate_d3d.dll" | grep -q 'IMAGE_FILE_MACHINE_ARM64EC' \
  || { echo "vmmate_d3d.dll (arm64ec) is not ARM64EC" >&2; exit 1; }
cp "$EC_OUT/vmmate_d3d.dll" "$OUT/vmmate_d3d_arm64ec.dll"
# ARM64X images linked by llvm-mingw's lld-link (as scripts/build-module.py does; no
# Wine build tree): one .def per view, a data-only stub object per view, the EC view's bodies
# (above), and mingw-w64's load configuration (the EC view's CHPE metadata).
printf 'int vmmate_forwarder_only;\n' > "$T/fw.c"
aarch64-w64-mingw32-clang -O2 -c -o "$T/stub_a64.o" "$T/fw.c"
arm64ec-w64-mingw32-clang -O2 -c -o "$T/stub_ec.o" "$T/fw.c"
MINGWEX="$(dirname "$MINGW")/aarch64-w64-mingw32/lib/libmingwex.a"
# the EC view's bodies import the ARM64EC (or x86-64) vmmate_d3d.dll
llvm-dlltool -m arm64ec -d "$T/vmm.def" -l "$T/vmm_ec.lib"
for d in $FWS; do
  # native view: entries with @D3D@ forward to the aarch64 build; EC view: bodies (see above);
  # the other entries forward to the same target in both views
  fw_def $d vmmate_d3d_arm64 > "$T/$d.native.def"
  fw_def $d "" > "$T/$d.ec.def"
  d3d_entries $d | while read -r n e; do
    p=$(awk -v n="$e" '$1 == n { $1 = ""; print; f = 1 } END { exit !f }' "$T/protos") \
      || { echo "build-d3d.sh: no prototype for $e" >&2; exit 1; }
    set -- $p; ret=$1; shift
    decl="" args="" i=0
    for ty in "$@"; do
      case $ty in P) ty="void *" ;; u64) ty="unsigned long long" ;; u8) ty="unsigned char" ;; esac
      decl="$decl${decl:+, }$ty a$i"; args="$args${args:+, }a$i"; i=$((i + 1))
    done
    case $ret in P) ret="void *" ;; u64) ret="unsigned long long" ;; esac
    rv="return "; [ "$ret" = void ] && rv=""
    # one import declaration per implementation entry (stub entries share vmm_d3d_stub)
    echo "__declspec(dllimport) $ret __stdcall $e(${decl:-void});"
    echo "$ret __stdcall vmmate_fw_$n(${decl:-void}) { $rv$e($args); }"
  done | awk '!seen[$0]++' > "$T/$d.ec.c" || exit 1
  arm64ec-w64-mingw32-clang -O2 -Wall -Werror -include stddef.h -c -o "$T/$d.ec.o" "$T/$d.ec.c"
  lld-link /machine:arm64x /dll /noentry /nodefaultlib /align:0x10000 /filealign:0x4000 /include:_load_config_used \
    "/def:$T/$d.ec.def" "/defarm64native:$T/$d.native.def" "/out:$OUT/$d.dll" "/implib:$T/$d.lib" \
    "$T/stub_a64.o" "$T/stub_ec.o" "$T/$d.ec.o" "$T/vmm_ec.lib" "$MINGWEX" 2>&1 \
    | { grep -v '/align specified without /driver' >&2 || true; }
  llvm-readobj --file-headers "$OUT/$d.dll" | grep -q 'IMAGE_FILE_MACHINE_ARM64X' \
    || { echo "$d.dll is not ARM64X" >&2; exit 1; }
  # the EC view: every @D3D@ entry a body (no forwarder into vmmate_d3d but the @D3DDATA@ ones),
  # the native view none
  ex=$(llvm-readobj --coff-exports "$OUT/$d.dll")
  data=" $(sed -n 's/^[^ ]* @D3DDATA@\.\([^ ]*\).*/\1/p' "$T/$d.fw" | tr '\n' ' ') "
  code_fwd=$(sed -n '/HybridObject/,$p' <<<"$ex" | sed -n 's/.*ForwardedTo: vmmate_d3d\.//p' \
    | while read -r s; do [[ "$data" == *" $s "* ]] || echo "$s"; done)
  # (an unused ordinal between two exports is listed with RVA 0)
  rva='RVA: 0x0*[1-9a-fA-F]'
  [ "$(sed -n '/HybridObject/,$p' <<<"$ex" | grep -c "$rva")" = "$(d3d_entries $d | wc -l | tr -d ' ')" ] \
    && [ -z "$code_fwd" ] \
    && ! sed '/HybridObject/,$d' <<<"$ex" | grep -q "$rva" \
    || { echo "$d.dll: the EC view's entries are not all bodies" >&2; exit 1; }
  read -r first _ ord _ <<<"$(head -1 "$T/$d.fw")"; ord=${ord#@}
  llvm-readobj --coff-exports "$OUT/$d.dll" | grep -A1 "Ordinal: ${ord:-1}\$" | grep -q "Name: $first\$" \
    || { echo "$d.dll: ordinal ${ord:-1} is not $first" >&2; exit 1; }
  # both views against Windows 11's table (the Direct3D system DLLs)
  printf '%s\n' "$ex" > "$T/$d.exports"
  python3 -I "$ROOT/scripts/check-d3d-exports.py" --arm64x "$d.dll" "$T/$d.exports" >&2 || exit 1
done
echo "built $OUT/{vmmate_d3d_arm64,vmmate_d3d_arm64ec}.dll and $FWS (.dll, ARM64X forwarders)"
