#!/usr/bin/env python3 -I
"""Check vmmate's Direct3D forwarder DLLs' export tables against Windows 11's.

  scripts/check-d3d-exports.py RELEASE_DIR...   d3d12, d3d11, dxgi, d3d9, d3d8 and ddraw.dll in each
  scripts/check-d3d-exports.py --table          "<dll> <ordinal> <name or ->" per export (the probe's input)
  scripts/check-d3d-exports.py --arm64x DLL READOBJ   an ARM64X forwarder (build-d3d.sh aarch64), from
                                                `llvm-readobj --coff-exports DLL` saved in READOBJ: both views

For the x86-64 and i686 builds (scripts/build-d3d.sh), and both views of the ARM64X builds. Every export of Windows 11's DLL (10.0.26100;
d3d8: 6.3, the last published table; docs/designs/d3d12.md 12.29) must be there at Windows' ordinal
with Windows' name (or none), since some titles import by ordinal (d3d12.dll #101). Wine-only
exports we keep sit after Windows' last ordinal (EXTRA; optional). Code exports must be bodies inside the
DLL or forwarders to Wine/gdi32, never forwarders into vmmate_d3d (hookers patch the body; the ARM64X
native view forwards to vmmate_d3d_arm64 by design); data exports (DATA) must forward to the view's
implementation DLL. i686 builds leave out X64_ONLY (stubs whose argument count is unknown: a stdcall
caller would be left with a wrong stack). Prints "OK <dll>" or "FAIL <dll>: ..." lines.
"""
import os
import struct
import sys

WINDOWS_11 = {
    "d3d12.dll": {
        100: "SetAppCompatStringPointer", 101: "D3D12CreateDevice", 102: "D3D12GetDebugInterface",
        103: "D3D12CoreCreateLayeredDevice", 104: "D3D12CoreGetLayeredDeviceSize",
        105: "D3D12CoreRegisterLayers", 106: "D3D12CreateRootSignatureDeserializer",
        107: "D3D12CreateVersionedRootSignatureDeserializer", 108: "D3D12DeviceRemovedExtendedData",
        109: "D3D12EnableExperimentalFeatures", 110: "D3D12GetInterface",
        111: "D3D12PIXEventsReplaceBlock", 112: "D3D12PIXGetThreadInfo",
        113: "D3D12PIXNotifyWakeFromFenceSignal", 114: "D3D12PIXReportCounter",
        115: "D3D12SerializeRootSignature", 116: "D3D12SerializeVersionedRootSignature",
        117: "GetBehaviorValue",
    },
    "d3d11.dll": dict(enumerate("""D3D11CreateDeviceForD3D12 D3DKMTCloseAdapter D3DKMTDestroyAllocation
        D3DKMTDestroyContext D3DKMTDestroyDevice D3DKMTDestroySynchronizationObject D3DKMTPresent
        D3DKMTQueryAdapterInfo D3DKMTSetDisplayPrivateDriverFormat D3DKMTSignalSynchronizationObject
        D3DKMTUnlock D3DKMTWaitForSynchronizationObject EnableFeatureLevelUpgrade OpenAdapter10
        OpenAdapter10_2 CreateDirect3D11DeviceFromDXGIDevice CreateDirect3D11SurfaceFromDXGISurface
        D3D11CoreCreateDevice D3D11CoreCreateLayeredDevice D3D11CoreGetLayeredDeviceSize
        D3D11CoreRegisterLayers D3D11CreateDevice D3D11CreateDeviceAndSwapChain D3D11On12CreateDevice
        D3DKMTCreateAllocation D3DKMTCreateContext D3DKMTCreateDevice D3DKMTCreateSynchronizationObject
        D3DKMTEscape D3DKMTGetContextSchedulingPriority D3DKMTGetDeviceState D3DKMTGetDisplayModeList
        D3DKMTGetMultisampleMethodList D3DKMTGetRuntimeData D3DKMTGetSharedPrimaryHandle D3DKMTLock
        D3DKMTOpenAdapterFromHdc D3DKMTOpenResource D3DKMTQueryAllocationResidency
        D3DKMTQueryResourceInfo D3DKMTRender D3DKMTSetAllocationPriority
        D3DKMTSetContextSchedulingPriority D3DKMTSetDisplayMode D3DKMTSetGammaRamp
        D3DKMTSetVidPnSourceOwner D3DKMTWaitForVerticalBlankEvent D3DPerformance_BeginEvent
        D3DPerformance_EndEvent D3DPerformance_GetStatus D3DPerformance_SetMarker""".split(), 1)),
    "dxgi.dll": dict(enumerate("""ApplyCompatResolutionQuirking CompatString CompatValue DXGIDumpJournal
        PIXBeginCapture PIXEndCapture PIXGetCaptureState SetAppCompatStringPointer UpdateHMDEmulationStatus
        CreateDXGIFactory CreateDXGIFactory1 CreateDXGIFactory2 DXGID3D10CreateDevice
        DXGID3D10CreateLayeredDevice DXGID3D10GetLayeredDeviceSize DXGID3D10RegisterLayers
        DXGIDeclareAdapterRemovalSupport DXGIDisableVBlankVirtualization DXGIGetDebugInterface1
        DXGIReportAdapterConfiguration""".split(), 1)),
    "d3d9.dll": {
        16: None, 20: "Direct3DCreate9On12", 21: "Direct3DCreate9On12Ex",
        **dict(enumerate("""Direct3DShaderValidatorCreate9 PSGPError PSGPSampleTexture D3DPERF_BeginEvent
            D3DPERF_EndEvent D3DPERF_GetStatus D3DPERF_QueryRepeatFrame D3DPERF_SetMarker D3DPERF_SetOptions
            D3DPERF_SetRegion DebugSetLevel DebugSetMute Direct3D9EnableMaximizedWindowedModeShim
            Direct3DCreate9 Direct3DCreate9Ex""".split(), 24)),
    },
    "d3d8.dll": dict(enumerate("""Direct3D8EnableMaximizedWindowedModeShim ValidatePixelShader
        ValidateVertexShader DebugSetMute Direct3DCreate8""".split(), 1)),
    "ddraw.dll": dict(enumerate("""AcquireDDThreadLock CompleteCreateSysmemSurface D3DParseUnknownCommand
        DDGetAttachedSurfaceLcl DDInternalLock DDInternalUnlock DSoundHelp DirectDrawCreate
        DirectDrawCreateClipper DirectDrawCreateEx DirectDrawEnumerateA DirectDrawEnumerateExA
        DirectDrawEnumerateExW DirectDrawEnumerateW DllCanUnloadNow DllGetClassObject GetDDSurfaceLocal
        GetOLEThunkData GetSurfaceFromDC RegisterSpecialCase ReleaseDDThreadLock SetAppCompatData""".split(), 1)),
}
# Windows' unnamed d3d9 ordinals without a public name or signature: not exported
ABSENT = {"d3d9.dll": {17, 18, 19, 22, 23}}
# Wine-only exports kept after Windows' last ordinal (optional)
EXTRA = {
    "d3d11.dll": {52: "D3DKMTCheckVidPnExclusiveOwnership", 53: "D3DKMTOpenAdapterFromGdiDisplayName"},
    "d3d8.dll": {6: "D3D8GetSWInfo"},
    "ddraw.dll": {23: "DllRegisterServer", 24: "DllUnregisterServer"},
}
# our own: the bodies of the factory methods an x64 program may patch (build-d3d.sh's HOOK lines).
# Required in x64 views, absent elsewhere.
HOOK = {
    "dxgi.dll": {21: "hpe_IDXGIFactory_CreateSwapChain", 22: "hpe_IDXGIFactory2_CreateSwapChainForHwnd",
                 23: "hpe_IDXGIFactory2_CreateSwapChainForCoreWindow",
                 24: "hpe_IDXGIFactory2_CreateSwapChainForComposition"},
}
DATA = {"D3D12DeviceRemovedExtendedData"}
# zero-argument stubs for exports whose argument count is unknown: x64 views only (build-d3d.sh's X64 lines)
X64_ONLY = {
    "d3d11.dll": {"D3D11CreateDeviceForD3D12", "EnableFeatureLevelUpgrade", "D3DPerformance_BeginEvent",
                  "D3DPerformance_EndEvent", "D3DPerformance_GetStatus", "D3DPerformance_SetMarker"},
    "dxgi.dll": {"DXGIDumpJournal", "PIXBeginCapture", "PIXEndCapture", "PIXGetCaptureState",
                 "DXGIReportAdapterConfiguration"},
    "ddraw.dll": {"DSoundHelp", "GetDDSurfaceLocal", "RegisterSpecialCase"},
}


def exports(path):
    """({ordinal: (name or None, forwarder target or None)}, i686?) of a PE's export directory."""
    d = open(path, "rb").read()
    if d[:2] != b"MZ":
        raise ValueError("not a PE")
    pe = struct.unpack_from("<I", d, 0x3C)[0]
    if d[pe:pe + 4] != b"PE\0\0":
        raise ValueError("not a PE")
    nsec, = struct.unpack_from("<H", d, pe + 6)
    optsz, = struct.unpack_from("<H", d, pe + 20)
    opt = pe + 24
    machine, = struct.unpack_from("<H", d, pe + 4)
    magic, = struct.unpack_from("<H", d, opt)
    dirs = opt + (112 if magic == 0x20B else 96)
    secs = [struct.unpack_from("<IIII", d, opt + optsz + 40 * i + 8) for i in range(nsec)]

    def off(rva):
        for vs, va, rs, ro in secs:
            if va <= rva < va + max(vs, rs) and rva - va < rs:
                return rva - va + ro
        raise ValueError(f"RVA {rva:#x} outside every section")

    def cstr(rva):
        o = off(rva)
        return d[o:d.index(b"\0", o)].decode("ascii")

    erva, esize = struct.unpack_from("<II", d, dirs)
    if not erva:
        return {}, machine == 0x14C
    e = off(erva)
    base, nfun, nnames, afun, anames, aords = struct.unpack_from("<IIIIII", d, e + 16)
    names = {}
    for i in range(nnames):
        nrva, = struct.unpack_from("<I", d, off(anames) + 4 * i)
        idx, = struct.unpack_from("<H", d, off(aords) + 2 * i)
        names[idx] = cstr(nrva)
    out = {}
    for idx in range(nfun):
        frva, = struct.unpack_from("<I", d, off(afun) + 4 * idx)
        if frva:
            fwd = cstr(frva) if erva <= frva < erva + esize else None
            out[base + idx] = (names.get(idx), fwd)
    return out, machine == 0x14C


def readobj_views(text):
    """The native and EC views' {ordinal: (name or None, forwarder or None)} from llvm-readobj --coff-exports."""
    views, e = [{}], None
    for line in text.splitlines():
        t = line.strip()
        if t.startswith("HybridObject"):
            views.append({})
        elif t == "Export {":
            e = {}
        elif e is not None and ":" in t:
            k, v = t.split(":", 1)
            e[k] = v.strip()
        elif t == "}" and e is not None:
            if "Ordinal" in e and ("ForwardedTo" in e or int(e.get("RVA", "0"), 16)):
                views[-1][int(e["Ordinal"])] = (e.get("Name") or None, e.get("ForwardedTo"))
            e = None
    return views


def check(dll, got, i686=False, impl="vmmate_d3d", code_fwd_ok=False):
    want, extra, errs = WINDOWS_11[dll], EXTRA.get(dll, {}), []
    if not i686 and not code_fwd_ok:  # an x64 view
        want = {**want, **HOOK.get(dll, {})}
    optional = X64_ONLY.get(dll, set()) if i686 else set()
    for o in sorted(want.keys() | extra.keys()):
        n = want.get(o, extra.get(o))
        if o not in got:
            if o in want and n not in optional:
                errs.append(f"ordinal {o} ({n or 'no name'}) missing")
            continue
        name, fwd = got[o]
        if name != n:
            errs.append(f"ordinal {o} is {name or 'unnamed'}, Windows 11 has {n or 'no name'}")
        elif n in optional:
            errs.append(f"{n} is exported to i686, but its stub takes no arguments (X64 only)")
        elif n in DATA:
            if fwd != f"{impl}.{n}":
                errs.append(f"{n} (data) is not a forwarder to {impl}.{n}: {fwd}")
        elif fwd is not None and fwd.lower().startswith("vmmate_d3d") and not (code_fwd_ok and fwd.startswith(impl + ".")):
            errs.append(f"{n or o} forwards to {fwd}: hookers need a body inside {dll}")
    for o, (name, _) in sorted(got.items()):
        if o not in want and o not in extra:
            why = "Windows 11 has no name or signature for it" if o in ABSENT.get(dll, ()) else "not in Windows 11's table"
            errs.append(f"ordinal {o} ({name or 'no name'}) is exported: {why}")
    return errs


def main(argv):
    if len(argv) == 3 and argv[0] == "--arm64x":
        dll = os.path.basename(argv[1]).lower()
        if dll not in WINDOWS_11:
            return 0
        views = readobj_views(open(argv[2]).read())
        if len(views) != 2:
            print(f"FAIL {argv[1]}: not an ARM64X image (no HybridObject view)")
            return 1
        errs = [f"native view: {m}" for m in check(dll, views[0], impl="vmmate_d3d_arm64", code_fwd_ok=True)]
        errs += [f"EC view: {m}" for m in check(dll, views[1])]
        for m in errs:
            print(f"FAIL {argv[1]}: {m}")
        if not errs:
            print(f"OK {argv[1]}: both ARM64X views at Windows 11's ordinals")
        return 1 if errs else 0
    if argv == ["--table"]:
        for dll, t in WINDOWS_11.items():
            for o, n in sorted({**t, **EXTRA.get(dll, {})}.items()):
                print(dll, o, n or "-")
        return 0
    if not argv or argv[0].startswith("-"):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    rc = 0
    for d in argv:
        for dll in WINDOWS_11:
            p = os.path.join(d, dll)
            try:
                errs = check(dll, *exports(p))
            except (OSError, ValueError) as e:
                errs = [str(e)]
            for m in errs:
                print(f"FAIL {p}: {m}")
            if errs:
                rc = 1
            else:
                print(f"OK {p}: {len(WINDOWS_11[dll])} exports at Windows 11's ordinals")
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
