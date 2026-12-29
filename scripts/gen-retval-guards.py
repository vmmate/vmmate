#!/usr/bin/env python3 -I
"""Generate null out-pointer guards for crates/vmmate-d3d (src/retval_guards.rs).

windows-rs maps a COM method's last [out, retval] pointer to a `Result<T>` return and writes
it unconditionally on success: the implementation never sees the pointer, so a null one
(Wine's tests pass them; so do careless apps) crashes inside windows-rs instead of getting
the error Windows returns. For every such method of the objects below this emits a wrapper
with the method's exact ABI (from windows-rs's vtable structs) that answers a null out
pointer with the API's error and otherwise calls the original, plus an `install_<struct>`
function that patches the wrappers into the object's vtables once (com.rs `patch_slots`).

Usage: scripts/gen-retval-guards.py > crates/vmmate-d3d/src/retval_guards.rs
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
MODS = {
    "Direct3D11": open(f"{REG}/src/Windows/Win32/Graphics/Direct3D11/mod.rs").read(),
    "Dxgi": open(f"{REG}/src/Windows/Win32/Graphics/Dxgi/mod.rs").read(),
    "Direct3D9": open(f"{REG}/src/Windows/Win32/Graphics/Direct3D9/mod.rs").read(),
    "Direct3D10": open(f"{REG}/src/Windows/Win32/Graphics/Direct3D10/mod.rs").read(),
    "Direct3D12": open(f"{REG}/src/Windows/Win32/Graphics/Direct3D12/mod.rs").read(),
}

# struct -> the interfaces its #[implement] lists (each the leaf of a vtable chain)
OBJECTS = {
    "Factory": ["IDXGIFactory7"],
    "Adapter": ["IDXGIAdapter4"],
    "Output": ["IDXGIOutput6"],
    "SwapChain": ["IDXGISwapChain4"],
    "Device": ["ID3D11Device5", "IDXGIDevice3", "ID3D10Device1"],
    "Device9": ["IDirect3DDevice9Ex"],
    "SwapChain9": ["IDirect3DSwapChain9Ex"],
    # resources and other device children (GetDevice, GetSurfaceLevel, IDXGIResource, ...)
    "Surface9": ["IDirect3DSurface9"],
    "Texture9": ["IDirect3DTexture9"],
    "CubeTexture9": ["IDirect3DCubeTexture9"],
    "VolumeTexture9": ["IDirect3DVolumeTexture9"],
    "Volume9": ["IDirect3DVolume9"],
    "VertexBuffer9": ["IDirect3DVertexBuffer9"],
    "IndexBuffer9": ["IDirect3DIndexBuffer9"],
    "VertexDeclaration9": ["IDirect3DVertexDeclaration9"],
    "VertexShader9": ["IDirect3DVertexShader9"],
    "PixelShader9": ["IDirect3DPixelShader9"],
    "Query9": ["IDirect3DQuery9"],
    "StateBlock9": ["IDirect3DStateBlock9"],
    "Texture1D": ["IDXGIResource"],
    "Texture2D": ["IDXGIResource", "IDXGISurface1", "ID3D10Texture2D"],
    "Texture3D": ["IDXGIResource", "ID3D10Texture3D"],
    "Buffer": ["IDXGIResource"],
    # D3D11 fences (CreateSharedHandle) and D3D12 (com/d3d12): CreateSharedHandle /
    # OpenSharedHandleByName, GetTimestampFrequency, GetCachedBlob,
    # GetRootSignatureDescAtVersion; all answer E_INVALIDARG
    "Fence": ["ID3D11Fence"],
    "ClassLinkage": ["ID3D11ClassLinkage"],
    "D12Device": ["ID3D12Device10"],
    "D12Queue": ["ID3D12CommandQueue"],
    "D12Pso": ["ID3D12PipelineState"],
    "VrsDeserializer": ["ID3D12VersionedRootSignatureDeserializer"],
}
# the error a null out pointer gets
DXGI_INVALID_CALL = "HRESULT(0x887a_0001_u32 as i32)"
ERR = {"Device9": "HRESULT(0x8876_086c_u32 as i32)",
       "Factory": DXGI_INVALID_CALL, "Adapter": DXGI_INVALID_CALL,
       "Output": DXGI_INVALID_CALL, "SwapChain": DXGI_INVALID_CALL,
       "SwapChain9": "HRESULT(0x8876_086c_u32 as i32)"}
# every Direct3D 9 object answers D3DERR_INVALIDCALL
for _s, _l in OBJECTS.items():
    if _l[0].startswith("IDirect3D"):
        ERR.setdefault(_s, "HRESULT(0x8876_086c_u32 as i32)")
# interfaces whose methods answer their own error, whatever object implements them
ERR_IFACE = {"IDXGIResource": DXGI_INVALID_CALL, "IDXGISurface": DXGI_INVALID_CALL,
             "IDXGISurface1": DXGI_INVALID_CALL}
# methods whose out pointer is cleared on failure (others leave it untouched)
NULL_ON_FAIL = {"Device9": {"GetBackBuffer", "GetSwapChain", "GetDepthStencilSurface"}}
# methods whose null out pointer means something else: an error of its own, "optional"
# (the method runs, the value is dropped: CheckInterfaceSupport's UMD version), or "skip"
# (no guard: the implementation answers a null pointer itself)
NULL_SPECIAL = {("Adapter", "GetDesc"): "E_INVALIDARG",
                # Wine's dxgi tests (test_create_swapchain): Windows answers E_INVALIDARG
                ("SwapChain", "GetFullscreenDesc"): "E_INVALIDARG",
                ("Adapter", "CheckInterfaceSupport"): "optional",
                # a null out pointer asks whether the query type is supported (D3D_OK /
                # D3DERR_NOTAVAILABLE): com.rs create_query_checked answers it
                ("Device9", "CreateQuery"): "skip"}
# objects whose Create* methods clear their out pointer on failure
NULL_ON_FAIL_CREATE = {"Device9"}


def find(name):
    for mod, src in MODS.items():
        if f"pub struct {name}_Vtbl {{" in src:
            return mod, src
    raise SystemExit(f"no vtable {name}")


def vtbl(name):
    """(parent or None, [(method, [abi types])]) of an interface's vtable."""
    mod, src = find(name)
    body = re.search(rf"pub struct {name}_Vtbl {{\n(.*?)\n}}", src, re.S).group(1)
    parent = re.search(r"pub base__: (\w+)_Vtbl", body)
    parent = parent.group(1) if parent and parent.group(1) != "windows_core::IUnknown" else None
    if "windows_core::IUnknown_Vtbl" in body:
        parent = None
    methods = []
    for m, args in re.findall(r"pub (\w+): unsafe extern \"system\" fn\((.*?)\) -> windows_core::HRESULT,", body):
        types = [t.strip() for t in re.split(r",(?![^<]*>)", args)]
        methods.append((m, types[1:]))  # drop `this`
    return parent, methods, mod


def retvals(name):
    """Methods the trait maps to Result<T> (T not unit)."""
    _, src = find(name)
    m = re.search(rf"pub trait {name}_Impl: [^{{]*\{{\n(.*?)\n\}}", src, re.S)
    if not m:
        return set()
    return {n for n, r in re.findall(r"^\s*fn (\w+)\(.*?\)( -> [^;]+)?;", m.group(1), re.M)
            if r and "Result<" in r and "Result<()>" not in r}


def absolutize(t, mod):
    t = t.replace("super::super::", "windows::Win32::")
    t = t.replace("super::", "windows::Win32::Graphics::")
    t = re.sub(r"(?<![\w:])Common::", "windows::Win32::Graphics::Dxgi::Common::", t)
    if re.match(r"^\*?(mut |const )?[A-Z][A-Z0-9_]+$", t.split()[-1]) and "::" not in t:
        # a type of the interface's own module
        base = t.split()[-1]
        t = t[: len(t) - len(base)] + f"windows::Win32::Graphics::{mod}::{base}"
    return t


out = ["// @generated by scripts/gen-retval-guards.py from windows-rs 0.62.2 metadata. Do not edit.",
       "#![allow(non_snake_case, non_upper_case_globals, clippy::all, reason = \"generated code: names follow the COM interfaces and methods\")]",
       "use super::*;",
       "use std::sync::atomic::{AtomicBool, AtomicUsize};",
       ""]
for struct, leaves in OBJECTS.items():
    err = ERR.get(struct, "E_INVALIDARG")
    installs = []
    for leaf in leaves:
        # walk the chain: (path to the interface's own fields, interface)
        chain = []
        name, path = leaf, ""
        while name:
            chain.append((name, path))
            parent, _, _ = vtbl(name)
            path = path + "base__."
            name = parent
        for iface, path in chain:
            _, methods, mod = vtbl(iface)
            rv = retvals(iface)
            for m, types in methods:
                create_out = None
                if struct in NULL_ON_FAIL_CREATE and m.startswith("Create"):
                    create_out = next((k for k, t in enumerate(types) if t == "*mut *mut core::ffi::c_void"), None)
                if create_out is not None and m not in rv:
                    # D3D9 clears a Create* method's out pointer when it fails
                    ident = f"{struct}_{leaf}_{m}"
                    abis = [absolutize(t, mod) for t in types]
                    params = ", ".join(f"a{i}: {t}" for i, t in enumerate(abis))
                    names = ", ".join(f"a{i}" for i in range(len(abis)))
                    fty = f"unsafe extern \"system\" fn(*mut core::ffi::c_void, {', '.join(abis)}) -> HRESULT"
                    o = f"a{create_out}"
                    out.append(f"static ORIG_{ident}: AtomicUsize = AtomicUsize::new(0);")
                    out.append(f"unsafe extern \"system\" fn guard_{ident}(this: *mut core::ffi::c_void, {params}) -> HRESULT {{")
                    out.append("    // SAFETY: the original slot, saved before this wrapper was installed; the app's out pointer.")
                    out.append("    unsafe {")
                    out.append(f"        let hr = std::mem::transmute::<usize, {fty}>(saved_slot(&ORIG_{ident}))(this, {names});")
                    out.append(f"        if hr.is_err() && !{o}.is_null() {{")
                    out.append(f"            *{o} = std::ptr::null_mut();")
                    out.append("        }")
                    out.append("        hr")
                    out.append("    }")
                    out.append("}")
                    installs.append((leaf, f"std::mem::offset_of!(windows::Win32::Graphics::{vtbl(leaf)[2]}::{leaf}_Vtbl, {path}{m})",
                                     f"guard_{ident}", f"ORIG_{ident}"))
                    continue
                if m not in rv or not types or "*mut" not in types[-1]:
                    continue
                ident = f"{struct}_{leaf}_{m}"
                abis = [absolutize(t, mod) for t in types]
                params = ", ".join(f"a{i}: {t}" for i, t in enumerate(abis))
                names = ", ".join(f"a{i}" for i in range(len(abis)))
                last = f"a{len(abis) - 1}"
                fty = f"unsafe extern \"system\" fn(*mut core::ffi::c_void, {', '.join(abis)}) -> HRESULT"
                if NULL_SPECIAL.get((struct, m)) == "skip":
                    continue
                out.append(f"static ORIG_{ident}: AtomicUsize = AtomicUsize::new(0);")
                out.append(f"unsafe extern \"system\" fn guard_{ident}(this: *mut core::ffi::c_void, {params}) -> HRESULT {{")
                special = NULL_SPECIAL.get((struct, m))
                out.append(f"    if {last}.is_null() {{")
                if not special and iface in ERR_IFACE:
                    special = ERR_IFACE[iface]
                if special == "optional":
                    ty = abis[-1].replace("*mut ", "", 1)
                    args = ", ".join(f"a{i}" for i in range(len(abis) - 1))
                    out.append(f"        let mut v = <{ty}>::default();")
                    out.append(f"        // SAFETY: the original slot; a local for the dropped value.")
                    out.append(f"        return unsafe {{ std::mem::transmute::<usize, {fty}>(saved_slot(&ORIG_{ident}))(this, {args}, &mut v) }};")
                else:
                    out.append(f"        return {special or err};")
                out.append("    }")
                out.append(f"    // SAFETY: the original slot, saved before this wrapper was installed.")
                call = f"std::mem::transmute::<usize, {fty}>(saved_slot(&ORIG_{ident}))(this, {names})"
                if m in NULL_ON_FAIL.get(struct, ()):
                    out.append(f"    unsafe {{")
                    out.append(f"        let hr = {call};")
                    out.append(f"        if hr.is_err() {{")
                    out.append(f"            *{last} = std::ptr::null_mut();")
                    out.append(f"        }}")
                    out.append(f"        hr")
                    out.append(f"    }}")
                else:
                    out.append(f"    unsafe {{ {call} }}")
                out.append("}")
                installs.append((leaf, f"std::mem::offset_of!(windows::Win32::Graphics::{vtbl(leaf)[2]}::{leaf}_Vtbl, {path}{m})",
                                 f"guard_{ident}", f"ORIG_{ident}"))
    out.append(f"/// Patches the null out-pointer guards of [`{struct}`]'s vtables (once).")
    out.append(f"pub(crate) fn install_{struct}(obj: &impl windows_core::Interface) {{")
    out.append("    // the vtables are static per object type: patched once, then a load per object")
    out.append("    static DONE: AtomicBool = AtomicBool::new(false);")
    out.append("    if DONE.load(Ordering::Acquire) {")
    out.append("        return;")
    out.append("    }")
    for leaf in leaves:
        mod = vtbl(leaf)[2]
        slots = [i for i in installs if i[0] == leaf]
        if not slots:
            continue
        out.append(f"    if let Ok(i) = obj.cast::<windows::Win32::Graphics::{mod}::{leaf}>() {{")
        out.append("        patch_slots(i.as_raw(), &[")
        for _, off, g, o in slots:
            out.append(f"            ({off}, {g} as *const () as usize, &{o}),")
        out.append("        ]);")
        out.append("    }")
    out.append("    DONE.store(true, Ordering::Release);")
    out.append("}")
    out.append("")
print("\n".join(out))
