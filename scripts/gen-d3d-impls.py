#!/usr/bin/env python3 -I
"""Generate COM interface implementations for crates/vmmate-d3d from the pinned
windows-rs source (exact method signatures and vtable order come from Microsoft's
metadata, so they cannot drift).

For every (struct, interface) pair below, emits `impl <Iface>_Impl for <Struct>_Impl`
with every method. A method whose name is listed in HOOKS[struct] forwards to
`self.<snake_case>(args)` (hand-written in the crate); every other method gets a safe
default: E_NOTIMPL for fallible methods, a no-op for void ones, Default for values.

Usage: scripts/gen-d3d-impls.py > crates/vmmate-d3d/src/generated.rs
"""
import glob
import os
import re
import sys

CARGO_HOME = os.environ.get("CARGO_HOME") or os.path.expanduser("~/.cargo")
REG_SRC = os.path.join(CARGO_HOME, "registry", "src")
_matches = sorted(glob.glob(os.path.join(REG_SRC, "*", "windows-0.62.2")))
if not _matches:
    sys.exit(
        f"windows-0.62.2 source not found under {REG_SRC}: "
        "run cargo fetch --locked, then any cargo build for a Windows target"
    )
REG = _matches[0]
SRC = {
    "Direct3D11": open(f"{REG}/src/Windows/Win32/Graphics/Direct3D11/mod.rs").read(),
    "Dxgi": open(f"{REG}/src/Windows/Win32/Graphics/Dxgi/mod.rs").read(),
    "Direct3D12": open(f"{REG}/src/Windows/Win32/Graphics/Direct3D12/mod.rs").read(),
}

# `--d3d12`: the Direct3D 12 objects (crates/vmmate-d3d/src/com/d3d12/generated.rs). Their hooks
# are found in the module's sources: every method of an interface below whose snake-case name is
# a fn of `impl <Struct>_Impl` in com/d3d12/*.rs forwards to it; the rest are `nyi` defaults.
D3D12 = "--d3d12" in sys.argv
_D12_CHILD = ["ID3D12Object", "ID3D12DeviceChild"]
_D12_PAGE = _D12_CHILD + ["ID3D12Pageable"]
OBJECTS12 = {
    "D12Device": ["ID3D12Object", "ID3D12Device"] + [f"ID3D12Device{i}" for i in range(1, 11)],
    "D12Queue": _D12_PAGE + ["ID3D12CommandQueue"],
    "D12Allocator": _D12_PAGE + ["ID3D12CommandAllocator"],
    "D12List": _D12_CHILD + ["ID3D12CommandList", "ID3D12GraphicsCommandList"]
               + [f"ID3D12GraphicsCommandList{i}" for i in range(1, 11)],
    "D12Resource": _D12_PAGE + ["ID3D12Resource"],
    "D12DescHeap": _D12_PAGE + ["ID3D12DescriptorHeap"],
    "D12Fence": _D12_PAGE + ["ID3D12Fence"],
    "D12RootSig": _D12_CHILD + ["ID3D12RootSignature"],
    "D12Pso": _D12_PAGE + ["ID3D12PipelineState"],
    "D12CmdSig": _D12_PAGE + ["ID3D12CommandSignature"],
    "D12QueryHeap": _D12_PAGE + ["ID3D12QueryHeap"],
    "D12Heap": _D12_PAGE + ["ID3D12Heap"],
    "D12PipelineLibrary": _D12_CHILD + ["ID3D12PipelineLibrary", "ID3D12PipelineLibrary1"],
}


def _d3d12_hooks():
    d = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../crates/vmmate-d3d/src/com/d3d12")
    fns = {}
    for f in sorted(os.listdir(d)):
        if not f.endswith(".rs") or f == "generated.rs":
            continue
        src = open(os.path.join(d, f)).read()
        for m in re.finditer(r"^impl (\w+)_Impl \{\n(.*?)^\}", src, re.M | re.S):
            fns.setdefault(m.group(1), set()).update(re.findall(r"^    (?:pub\(crate\) )?fn (\w+)\(", m.group(2), re.M))
    # private data and names on every object, GetDevice on device children (macros in objects.rs)
    common = {"GetPrivateData", "SetPrivateData", "SetPrivateDataInterface", "SetName"}
    return {s: _camel_hooks(s, OBJECTS12[s], fns.get(s, set())) | common
            | ({"GetDevice"} if "ID3D12DeviceChild" in OBJECTS12[s] else set()) for s in OBJECTS12}

# struct -> interfaces it implements (most-derived first per chain, parents included)
OBJECTS = {
    "Factory": ["IDXGIObject", "IDXGIFactory", "IDXGIFactory1", "IDXGIFactory2", "IDXGIFactory3",
                "IDXGIFactory4", "IDXGIFactory5", "IDXGIFactory6", "IDXGIFactory7"],
    "Adapter": ["IDXGIObject", "IDXGIAdapter", "IDXGIAdapter1", "IDXGIAdapter2", "IDXGIAdapter3", "IDXGIAdapter4"],
    "Output": ["IDXGIObject", "IDXGIOutput", "IDXGIOutput1", "IDXGIOutput2", "IDXGIOutput3", "IDXGIOutput4",
               "IDXGIOutput5", "IDXGIOutput6"],
    "SwapChain": ["IDXGIObject", "IDXGIDeviceSubObject", "IDXGISwapChain", "IDXGISwapChain1", "IDXGISwapChain2",
                  "IDXGISwapChain3", "IDXGISwapChain4"],
    "Device": ["ID3D11Device", "ID3D11Device1", "ID3D11Device2", "ID3D11Device3", "ID3D11Device4",
               "ID3D11Device5", "IDXGIObject", "IDXGIDevice", "IDXGIDevice1", "IDXGIDevice2", "IDXGIDevice3",
               "IDXGIDevice4"],
    "Context": ["ID3D11DeviceChild", "ID3D11DeviceContext", "ID3D11DeviceContext1",
                "ID3D11DeviceContext2", "ID3D11DeviceContext3", "ID3D11DeviceContext4",
                "ID3DUserDefinedAnnotation"],
    "Deferred": ["ID3D11DeviceChild", "ID3D11DeviceContext", "ID3D11DeviceContext1",
                 "ID3D11DeviceContext2", "ID3D11DeviceContext3", "ID3D11DeviceContext4",
                 "ID3DUserDefinedAnnotation"],
    "CommandList": ["ID3D11DeviceChild", "ID3D11CommandList"],
    "Texture1D": ["ID3D11DeviceChild", "ID3D11Resource", "ID3D11Texture1D", "IDXGIObject", "IDXGIDeviceSubObject", "IDXGIResource"],
    "Texture2D": ["ID3D11DeviceChild", "ID3D11Resource", "ID3D11Texture2D", "ID3D11Texture2D1", "IDXGIObject", "IDXGIDeviceSubObject", "IDXGIResource",
                  "IDXGIResource1", "IDXGISurface", "IDXGISurface1"],
    "Texture3D": ["ID3D11DeviceChild", "ID3D11Resource", "ID3D11Texture3D", "ID3D11Texture3D1", "IDXGIObject", "IDXGIDeviceSubObject", "IDXGIResource"],
    "Buffer": ["ID3D11DeviceChild", "ID3D11Resource", "ID3D11Buffer", "IDXGIObject", "IDXGIDeviceSubObject", "IDXGIResource"],
    "Rtv": ["ID3D11DeviceChild", "ID3D11View", "ID3D11RenderTargetView", "ID3D11RenderTargetView1"],
    "Srv": ["ID3D11DeviceChild", "ID3D11View", "ID3D11ShaderResourceView", "ID3D11ShaderResourceView1"],
    "Dsv": ["ID3D11DeviceChild", "ID3D11View", "ID3D11DepthStencilView"],
    "Uav": ["ID3D11DeviceChild", "ID3D11View", "ID3D11UnorderedAccessView", "ID3D11UnorderedAccessView1"],
    "VertexShader": ["ID3D11DeviceChild", "ID3D11VertexShader"],
    "PixelShader": ["ID3D11DeviceChild", "ID3D11PixelShader"],
    "ComputeShader": ["ID3D11DeviceChild", "ID3D11ComputeShader"],
    "GeometryShader": ["ID3D11DeviceChild", "ID3D11GeometryShader"],
    "HullShader": ["ID3D11DeviceChild", "ID3D11HullShader"],
    "DomainShader": ["ID3D11DeviceChild", "ID3D11DomainShader"],
    "InputLayout": ["ID3D11DeviceChild", "ID3D11InputLayout"],
    "BlendState": ["ID3D11DeviceChild", "ID3D11BlendState", "ID3D11BlendState1"],
    "RasterizerState": ["ID3D11DeviceChild", "ID3D11RasterizerState", "ID3D11RasterizerState1",
                        "ID3D11RasterizerState2"],
    "DepthStencilState": ["ID3D11DeviceChild", "ID3D11DepthStencilState"],
    "SamplerState": ["ID3D11DeviceChild", "ID3D11SamplerState"],
    "Query": ["ID3D11DeviceChild", "ID3D11Asynchronous", "ID3D11Query", "ID3D11Query1"],
    "Predicate": ["ID3D11DeviceChild", "ID3D11Asynchronous", "ID3D11Query", "ID3D11Predicate"],
    "ContextState": ["ID3D11DeviceChild", "ID3DDeviceContextState"],
    "Fence": ["ID3D11DeviceChild", "ID3D11Fence"],
    "ClassLinkage": ["ID3D11DeviceChild", "ID3D11ClassLinkage"],
}

# methods implemented by hand (forwarded to snake_case methods on the struct); every
# other method logs itself once via `nyi` (the to-do list an app run produces)
HOOKS = {
    "Factory": {"EnumAdapters", "EnumAdapters1", "CreateSwapChain", "CreateSwapChainForHwnd",
                # Windows.UI.Composition (vmmate-dcomp): Paint.NET 5's Direct2D controls
                "CreateSwapChainForComposition",
                "MakeWindowAssociation", "GetWindowAssociation", "IsCurrent", "GetParent",
                # IDXGIFactory3-7: engines pick the adapter with EnumAdapterByGpuPreference and ask
                # for tearing support (CheckFeatureSupport)
                "GetCreationFlags", "EnumAdapterByLuid", "EnumWarpAdapter", "CheckFeatureSupport",
                "EnumAdapterByGpuPreference", "RegisterAdaptersChangedEvent", "UnregisterAdaptersChangedEvent"},
    "Adapter": {"EnumOutputs", "GetDesc", "GetDesc1", "CheckInterfaceSupport", "GetParent",
                # IDXGIAdapter2-4: descriptions and the video memory budget games poll
                "GetDesc2", "GetDesc3", "QueryVideoMemoryInfo", "SetVideoMemoryReservation",
                "RegisterVideoMemoryBudgetChangeNotificationEvent", "UnregisterVideoMemoryBudgetChangeNotification",
                "RegisterHardwareContentProtectionTeardownStatusEvent",
                "UnregisterHardwareContentProtectionTeardownStatus"},
    "Output": {"GetDesc", "GetDisplayModeList", "FindClosestMatchingMode", "WaitForVBlank", "GetParent",
               "GetFrameStatistics",
               # IDXGIOutput1-6: DXGI_MODE_DESC1 lists, colour description (HDR probing), overlays
               "GetDisplayModeList1", "FindClosestMatchingMode1", "SupportsOverlays", "CheckOverlaySupport",
               "CheckOverlayColorSpaceSupport", "GetDesc1", "CheckHardwareCompositionSupport",
               # GR1 (VMMATE_GAMMA=1): gamma control and output ownership
               "TakeOwnership", "ReleaseOwnership", "GetGammaControlCapabilities", "SetGammaControl",
               "GetGammaControl"},
    "SwapChain": {"Present", "GetBuffer", "GetDesc", "GetDesc1", "ResizeBuffers", "GetContainingOutput",
                  "SetFullscreenState", "GetFullscreenState", "ResizeTarget", "GetHwnd", "GetDevice", "Present1", "GetParent",
                  "GetLastPresentCount", "GetFrameStatistics", "GetFullscreenDesc",
                  # IDXGISwapChain2: frame latency (Qt's RHI uses the waitable object)
                  "SetMaximumFrameLatency", "GetMaximumFrameLatency", "GetFrameLatencyWaitableObject",
                  "SetSourceSize", "GetSourceSize", "SetMatrixTransform", "GetMatrixTransform",
                  # IDXGISwapChain1: SDL3's renderer sets the identity rotation
                  "SetRotation", "GetRotation",
                  # IDXGISwapChain1: Office's UI sets a background colour on its flip swap chains
                  "SetBackgroundColor", "GetBackgroundColor",
                  # IDXGISwapChain3/4: flip-model buffer index, colour spaces, HDR metadata
                  "GetCurrentBackBufferIndex", "CheckColorSpaceSupport", "SetColorSpace1", "ResizeBuffers1",
                  "SetHDRMetaData"},
    "Device": {"CreateBuffer", "CreateTexture2D", "CreateShaderResourceView", "CreateRenderTargetView",
               "CreateDepthStencilView", "CreateInputLayout", "CreateVertexShader", "CreatePixelShader",
               "CreateBlendState", "CreateDepthStencilState", "CreateRasterizerState", "CreateSamplerState",
               "CreateQuery", "CheckFormatSupport", "CheckMultisampleQualityLevels", "CheckFeatureSupport",
               "GetFeatureLevel", "GetCreationFlags", "GetDeviceRemovedReason", "GetImmediateContext",
               "GetExceptionMode", "SetExceptionMode", "GetAdapter", "GetParent", "SetGPUThreadPriority",
               "GetGPUThreadPriority", "CreateTexture1D", "CreateTexture3D", "CreateSurface",
               # IDXGIDevice1: the frame latency of swap chains without a waitable object
               "SetMaximumFrameLatency", "GetMaximumFrameLatency",
               # IDXGIDevice2/3: ANGLE's Renderer11 requires IDXGIDevice2 to present to another
               # process's HWND (Chromium's GPU process)
               "OfferResources", "ReclaimResources", "EnqueueSetEvent", "Trim",
               # shared textures between two devices of the process (com/shared.rs; Office's
               # Direct2D-on-D3D10.1 UI rendering)
               "OpenSharedResource", "OpenSharedResource1", "OpenSharedResourceByName",
               # protocol 1.3: compute shaders and unordered access views
               "CreateComputeShader", "CreateUnorderedAccessView",
               # geometry shaders are created (bytecode kept) but not executed yet: draws
               # with one bound are skipped
               "CreateGeometryShader", "CreateGeometryShaderWithStreamOutput",
               # ID3D11Device1: SDL3's Direct3D 11 renderer requires the interface (it only
               # uses ID3D11Device's methods through it, and the 11.1 context)
               "GetImmediateContext1",
               # D3D11.1 state objects (Wine's d3d11 tests use them through ID3D11Device1)
               "CreateBlendState1", "CreateRasterizerState1",
               # occlusion / stream-output overflow predicates (Wine's d3d11 tests)
               "CreatePredicate",
               # D3D11.1 context state objects (snapshots of the immediate context)
               "CreateDeviceContextState",
               # tessellation shaders: created (bytecode checked), not executed (draws with one
               # bound are skipped, like before)
               "CreateHullShader", "CreateDomainShader",
               # deferred contexts (com/deferred.rs)
               "CreateDeferredContext", "CreateDeferredContext1",
               # ID3D11Device2-5: Paint.NET queries its D3D11 device for ID3D11Device5;
               # the *1 descriptions, fences, device-removed events
               "GetImmediateContext2", "CreateDeferredContext2", "CheckMultisampleQualityLevels1",
               "GetResourceTiling", "CreateTexture2D1", "CreateTexture3D1", "CreateRasterizerState2",
               "CreateShaderResourceView1", "CreateUnorderedAccessView1", "CreateRenderTargetView1",
               "CreateQuery1", "GetImmediateContext3", "CreateDeferredContext3",
               "RegisterDeviceRemovedEvent", "UnregisterDeviceRemoved",
               "OpenSharedFence", "CreateFence",
               # ID3D11Device3 MapOnDefaultTextures (VMMATE_D3D11_CAPS=next, d3d11-caps.md)
               "WriteToSubresource", "ReadFromSubresource",
               # ID3D11ClassLinkage: minimal object (shader interfaces stay unsupported)
               "CreateClassLinkage",
               # IDXGIDevice4: Paint.NET queries every DXGI device for IDXGIDevice4
               # and fails without it
               "OfferResources1", "ReclaimResources1"},
    "Context": {"GetDevice", "ClearRenderTargetView", "OMSetRenderTargets", "OMGetRenderTargets",
                "CopyResource", "CopySubresourceRegion", "UpdateSubresource", "Map", "Unmap", "Flush",
                "GetType", "GetContextFlags", "RSSetViewports", "ClearState", "GetData", "Begin", "End",
                # M2 step 6d: recorded into the GPU command ring
                "IASetInputLayout", "IASetVertexBuffers", "IASetIndexBuffer", "IASetPrimitiveTopology",
                "VSSetShader", "PSSetShader", "VSSetConstantBuffers", "PSSetConstantBuffers",
                "VSSetShaderResources", "PSSetShaderResources", "VSSetSamplers", "PSSetSamplers",
                "RSSetScissorRects", "RSSetState", "OMSetBlendState", "OMSetDepthStencilState",
                "ClearDepthStencilView", "Draw", "DrawIndexed", "DrawInstanced", "DrawIndexedInstanced",
                # M2 step 7a: transfers (protocol 1.1) and the state queries overlays use
                "GenerateMips", "ResolveSubresource",
                "IAGetInputLayout", "IAGetVertexBuffers", "IAGetIndexBuffer", "IAGetPrimitiveTopology",
                "VSGetShader", "PSGetShader", "GSGetShader", "HSGetShader", "DSGetShader", "CSGetShader",
                "RSGetState", "RSGetViewports", "RSGetScissorRects",
                "OMGetBlendState", "OMGetDepthStencilState",
                # GS/HS/DS/CS: state kept for Get* only (not executed yet)
                "GSSetShader", "HSSetShader", "DSSetShader", "CSSetShader",
                # D3D11.1 (Qt RHI requires ID3D11DeviceContext1): ranged constant
                # buffers, the *1 transfer variants, discard hints
                "CopySubresourceRegion1", "UpdateSubresource1", "DiscardResource", "DiscardView",
                "DiscardView1",
                # ClearView (VMMATE_D3D11_CAPS=next, d3d11-caps.md; not implemented otherwise)
                "ClearView",
                # stream output (protocol 1.7): targets, DrawAuto
                "SOSetTargets", "SOGetTargets", "DrawAuto",
                # protocol 1.3: compute and UAVs
                "CSSetUnorderedAccessViews", "CSGetUnorderedAccessViews",
                "OMSetRenderTargetsAndUnorderedAccessViews", "OMGetRenderTargetsAndUnorderedAccessViews",
                "Dispatch", "DispatchIndirect", "DrawInstancedIndirect",
                "DrawIndexedInstancedIndirect", "ClearUnorderedAccessViewUint",
                "ClearUnorderedAccessViewFloat", "CopyStructureCount",
                # predication state (kept for Get*, rendering is not predicated)
                "SetPredication", "GetPredication", "SwapDeviceContextState",
                "ExecuteCommandList", "FinishCommandList",
                # ID3DUserDefinedAnnotation: no capture tool listens
                "BeginEvent", "EndEvent", "SetMarker", "GetStatus",
                # ID3D11DeviceContext2-4: annotations, Flush1, protection state, fences (tiled
                # resources stay nyi: CheckFeatureSupport reports tier 0)
                "IsAnnotationEnabled", "SetMarkerInt", "BeginEventInt", "Flush1",
                "SetHardwareProtectionState", "GetHardwareProtectionState", "Signal", "Wait"}
               | {f"{s}{op}ConstantBuffers1" for s in ("VS", "PS", "GS", "HS", "DS", "CS")
                  for op in ("Set", "Get")}
               | {f"{s}{op}{what}" for s in ("VS", "PS", "GS", "HS", "DS", "CS")
                  for op in ("Set", "Get") for what in ("ConstantBuffers", "ShaderResources", "Samplers")},
    # resources are DXGI resources too (IDXGIResource; 2D textures IDXGISurface1):
    # "Iface::Method" hooks forward to <iface>_<method> (names that collide across chains)
    # deferred contexts (com/deferred.rs): every method it defines, by snake-case name
    "Deferred": "DEFERRED",
    "CommandList": {"GetDevice", "GetContextFlags"},
    "Texture1D": {"GetDesc", "GetType", "GetDevice", "SetEvictionPriority", "GetEvictionPriority",
                  "IDXGIObject::GetParent", "IDXGIDeviceSubObject::GetDevice", "IDXGIResource::GetSharedHandle", "IDXGIResource::GetUsage", "IDXGIResource::SetEvictionPriority", "IDXGIResource::GetEvictionPriority"},
    "Texture2D": {"GetDesc", "GetDesc1", "GetType", "GetDevice", "SetEvictionPriority", "GetEvictionPriority",
                  "IDXGIObject::GetParent", "IDXGIDeviceSubObject::GetDevice", "IDXGIResource::GetSharedHandle", "IDXGIResource::GetUsage", "IDXGIResource::SetEvictionPriority", "IDXGIResource::GetEvictionPriority",
                  "IDXGISurface::GetDesc", "IDXGISurface::Map", "IDXGISurface::Unmap",
                  "IDXGISurface1::GetDC", "IDXGISurface1::ReleaseDC",
                  # NT shared handles (com/shared.rs): Chromium's D3D shared images (GOG GALAXY's
                  # QtWebEngine) ask for IDXGIResource1
                  "IDXGIResource1::CreateSharedHandle"},
    "Texture3D": {"GetDesc", "GetDesc1", "GetType", "GetDevice", "SetEvictionPriority", "GetEvictionPriority",
                  "IDXGIObject::GetParent", "IDXGIDeviceSubObject::GetDevice", "IDXGIResource::GetSharedHandle", "IDXGIResource::GetUsage", "IDXGIResource::SetEvictionPriority", "IDXGIResource::GetEvictionPriority"},
    "Buffer": {"GetDesc", "GetType", "GetDevice", "SetEvictionPriority", "GetEvictionPriority",
               "IDXGIObject::GetParent", "IDXGIDeviceSubObject::GetDevice", "IDXGIResource::GetSharedHandle", "IDXGIResource::GetUsage", "IDXGIResource::SetEvictionPriority", "IDXGIResource::GetEvictionPriority"},
    "Rtv": {"GetResource", "GetDesc", "GetDevice", "GetDesc1"},
    "Srv": {"GetResource", "GetDesc", "GetDevice", "GetDesc1"},
    "Dsv": {"GetResource", "GetDesc", "GetDevice"},
    "Uav": {"GetResource", "GetDesc", "GetDevice", "GetDesc1"},
    "VertexShader": {"GetDevice"},
    "PixelShader": {"GetDevice"},
    "ComputeShader": {"GetDevice"},
    "GeometryShader": {"GetDevice"},
    "HullShader": {"GetDevice"},
    "DomainShader": {"GetDevice"},
    "InputLayout": {"GetDevice"},
    "BlendState": {"GetDevice", "GetDesc", "GetDesc1"},
    "RasterizerState": {"GetDevice", "GetDesc", "GetDesc1", "GetDesc2"},
    "DepthStencilState": {"GetDevice", "GetDesc"},
    "SamplerState": {"GetDevice", "GetDesc"},
    "Query": {"GetDevice", "GetDesc", "GetDataSize", "GetDesc1"},
    "Predicate": {"GetDevice", "GetDesc", "GetDataSize"},
    "ContextState": {"GetDevice"},
    "Fence": {"GetDevice", "CreateSharedHandle", "GetCompletedValue", "SetEventOnCompletion"},
    "ClassLinkage": {"GetDevice"},
}
def _camel_hooks(struct, ifaces, fns):
    names = set()
    for iface in ifaces:
        for name, _p, _r in trait_methods(iface)[1]:
            if snake(name) in fns:
                names.add(name)
    return names


DEFERRED_FNS = set(re.findall(r"^\s+(?:pub\(crate\) )?fn \$?(\w+)\(", open(os.path.join(os.path.dirname(os.path.abspath(__file__)),
                   "../crates/vmmate-d3d/src/com/deferred.rs")).read(), re.M))
for _st in ("vs", "hs", "ds", "gs", "ps", "cs"):
    for _suf in ("set_shader", "get_shader", "set_constant_buffers", "get_constant_buffers",
                 "set_constant_buffers1", "get_constant_buffers1", "set_shader_resources",
                 "get_shader_resources", "set_samplers", "get_samplers"):
        DEFERRED_FNS.add(f"{_st}_{_suf}")

# Every object keeps a private-data store (ID3D11DeviceChild / ID3D11Device / IDXGIObject).
def _private(h):
    return h | {"GetPrivateData", "SetPrivateData", "SetPrivateDataInterface"}


def trait_methods(iface):
    for mod, src in SRC.items():
        if re.search(rf"pub trait {iface}_Impl: [^{{\n]*\{{\}}", src):
            return mod, []  # adds no methods of its own
        m = re.search(rf"pub trait {iface}_Impl: [^{{]*\{{\n(.*?)\n\}}", src, re.S)
        if m:
            return mod, re.findall(r"^\s*fn (\w+)\((.*?)\)( -> [^;]+)?;", m.group(1), re.M)
    sys.exit(f"no trait {iface}_Impl")


def absolutize(text):
    text = text.replace("super::super::", "windows::Win32::")
    text = text.replace("super::", "windows::Win32::Graphics::")
    return re.sub(r"(?<![\w:])Common::", "windows::Win32::Graphics::Dxgi::Common::", text)


def snake(name):
    s = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", name)
    s = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", s)
    return s.lower()


def default_body(ret):
    if not ret:
        return ""
    r = ret.strip()[3:].strip()
    if r.startswith("windows_core::Result"):
        return "Err(windows_core::Error::from(windows::Win32::Foundation::E_NOTIMPL))"
    return "Default::default()"


HOOKS["Deferred"] = _camel_hooks("Deferred", OBJECTS["Deferred"],
                                 DEFERRED_FNS | {"begin_event", "end_event", "set_marker", "get_status"})
for _k in HOOKS:
    HOOKS[_k] = _private(HOOKS[_k])
if D3D12:
    OBJECTS, HOOKS = OBJECTS12, _d3d12_hooks()

out = ["// @generated by scripts/gen-d3d-impls.py" + (" --d3d12" if D3D12 else "") + " from windows-rs 0.62.2 metadata. Do not edit.",
       "#![allow(non_snake_case, unused_variables, clippy::all, reason = \"generated code: names follow the COM method and parameter names; unused parameters and clippy style are not checked\")]",
       "use super::*; // the parent module brings the windows-rs D3D12 types into scope" if D3D12 else
       "use super::*; // the crate root brings windows-rs D3D11/DXGI types into scope",
       ""]
for struct, ifaces in OBJECTS.items():
    for iface in ifaces:
        _, methods = trait_methods(iface)
        out.append(f"impl {iface}_Impl for {struct}_Impl {{")
        for name, params, ret in methods:
            params = re.sub(r"^\s*&self\s*,?\s*", "", params)
            params_a = absolutize(params)
            ret_a = absolutize(ret or "")
            args = [p.split(":")[0].strip() for p in re.split(r",(?![^<]*>)", params_a) if p.strip() and ":" in p]
            hooks = HOOKS.get(struct, set())
            qualified = f"{iface}::{name}" in hooks
            if qualified or name in hooks:
                fn = f"{snake(iface[1:])}_{snake(name)}" if qualified else snake(name)
                body = f"self.{fn}({', '.join(args)})"
                # failures are logged once per method and code (`traced`, com.rs): the
                # first thing to read when an app gives up on the device
                r = ret_a.strip()[3:].strip()
                if r.startswith("windows_core::Result"):
                    body = f'traced("{iface}::{name}", {body})'
                elif r == "windows_core::HRESULT":
                    body = f'traced_hr("{iface}::{name}", {body})'
                elif not r and iface == "ID3D11DeviceContext2" and name == "EndEvent":
                    # ID3DUserDefinedAnnotation::EndEvent's hook returns the nesting depth;
                    # ID3D11DeviceContext2's returns nothing
                    body = f"let _ = {body};"
            else:
                body = f'nyi("{iface}::{name}"); {default_body(ret_a)}'.rstrip("; ")
            # the immediate context's methods hold the device's multithread lock while
            # protection is on (ID3D11Multithread / ID3D10Multithread, com/mt.rs)
            if struct == "Context" and iface.startswith("ID3D11DeviceContext"):
                body = f"let _mt = self.mt.guard(); {body}"
            # the opt-in call trace (VMMATE_D3D_CALLS, com/calltrace.rs): one relaxed load
            if not D3D12:
                body = f'calltrace::hit("{iface}::{name}"); {body}'
            out.append(f"    fn {name}(&self{', ' if params_a.strip() else ''}{params_a}){ret_a} {{ {body} }}")
        out.append("}")
        out.append("")
print("\n".join(out))
