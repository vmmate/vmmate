#!/usr/bin/env python3 -I
"""Generate the WOW64-D3D-NATIVE method contract (docs/designs/d3d-wow64-native.md, W0) from the
same pinned windows-rs metadata (the <iface>_Vtbl signatures: the real ABI) and object table as scripts/gen-d3d-impls.py: one row per COM method of
every D3D11/DXGI interface vmmate-d3d implements, with its i686 stdcall argument layout, the stack bytes
the callee pops, and how the result returns. The i686 faces (W2), the native core (W3) and xtajit's
binding tests (W1) all read these rows, so the three sides cannot disagree.

Usage: scripts/gen-d3d-w64abi.py   (writes crates/vmmate-d3d-w64abi/src/methods.rs and methods.json)
       scripts/gen-d3d-w64abi.py --check   (exit 1 when either file is stale)
"""
import contextlib
import importlib.util
import io
import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT_RS = os.path.join(ROOT, "crates/vmmate-d3d-w64abi/src/methods.rs")
OUT_JSON = os.path.join(ROOT, "crates/vmmate-d3d-w64abi/methods.json")


def load_impls():
    """gen-d3d-impls.py's tables (it prints generated.rs on import, which is discarded)."""
    spec = importlib.util.spec_from_file_location("gen_d3d_impls", os.path.join(ROOT, "scripts/gen-d3d-impls.py"))
    mod = importlib.util.module_from_spec(spec)
    argv = sys.argv
    sys.argv = [argv[0]]
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            spec.loader.exec_module(mod)
    finally:
        sys.argv = argv
    return mod


G = load_impls()
G.SRC["Direct3D9"] = open(os.path.join(G.REG, "src/Windows/Win32/Graphics/Direct3D9/mod.rs")).read()

# Objects that always stay on the i686 COM side (never native faces in the slab): excluded from the
# native method/vtable tables so existing D3D11/DXGI/D3D9 method ids and FIRST9 stay put.
I686_ONLY_OBJECTS = {"ClassLinkage"}

# D9N (docs/designs/d3d9-wow64-native.md, W0a): the Direct3D 9 objects a native D3D9 device owns, each
# with the interfaces it answers in QueryInterface (bases come from the vtable chain). IDirect3D9(Ex)
# stays i686 (cold: adapters, caps, CreateDevice is the probe point), so it has no rows. Their methods
# follow the D3D11/DXGI rows, so every D3D11 id stays as it was.
OBJECTS9 = {
    "Device9": ["IDirect3DDevice9Ex"],
    "SwapChain9": ["IDirect3DSwapChain9Ex"],
    "Texture9": ["IDirect3DTexture9"],
    "CubeTexture9": ["IDirect3DCubeTexture9"],
    "VolumeTexture9": ["IDirect3DVolumeTexture9"],
    "Surface9": ["IDirect3DSurface9"],
    "Volume9": ["IDirect3DVolume9"],
    "VertexBuffer9": ["IDirect3DVertexBuffer9"],
    "IndexBuffer9": ["IDirect3DIndexBuffer9"],
    "VertexShader9": ["IDirect3DVertexShader9"],
    "PixelShader9": ["IDirect3DPixelShader9"],
    "VertexDeclaration9": ["IDirect3DVertexDeclaration9"],
    "Query9": ["IDirect3DQuery9"],
    "StateBlock9": ["IDirect3DStateBlock9"],
}

# D9N rev 2 H5 (docs/designs/d3d9-wow64-native.md §6f step 0): each Direct3D 9 row's class. Shim: i686-led
# (the i686 side runs Win32 work around private native steps, §4 item 5); I686Only: answered on the i686
# side with no crossing; Setter: a state setter the write-combined ring may append (S4; native until
# then); Native: every other row.
SHIM9 = {
    ("IDirect3DDevice9", "Present"), ("IDirect3DDevice9Ex", "PresentEx"), ("IDirect3DSwapChain9", "Present"),
    ("IDirect3DDevice9", "Reset"), ("IDirect3DDevice9Ex", "ResetEx"),
    ("IDirect3DDevice9Ex", "SetMaximumFrameLatency"), ("IDirect3DDevice9Ex", "GetMaximumFrameLatency"),
    ("IDirect3DDevice9Ex", "WaitForVBlank"), ("IDirect3DDevice9", "GetRasterStatus"),
    ("IDirect3DSwapChain9", "GetRasterStatus"), ("IDirect3DDevice9", "SetCursorProperties"),
    ("IDirect3DDevice9", "SetCursorPosition"), ("IDirect3DDevice9", "ShowCursor"), ("IDirect3DDevice9", "SetGammaRamp"),
    ("IDirect3DSurface9", "GetDC"), ("IDirect3DSurface9", "ReleaseDC"), ("IDirect3DDevice9", "CreateAdditionalSwapChain"),
}
I686ONLY9 = {
    ("IDirect3DDevice9", "TestCooperativeLevel"), ("IDirect3DDevice9Ex", "CheckDeviceState"),
    ("IDirect3DDevice9", "GetDirect3D"),
}
# the device's state setters with no out value and no object creation (§4 item 4; SetRenderTarget and
# SetDepthStencilSurface stay Native: they check the surface's usage and reset the viewport)
SETTER9 = {("IDirect3DDevice9", n) for n in (
    "SetTransform", "MultiplyTransform", "SetViewport", "SetMaterial", "SetLight", "LightEnable", "SetClipPlane",
    "SetRenderState", "SetClipStatus", "SetTexture", "SetTextureStageState", "SetSamplerState", "SetPaletteEntries",
    "SetCurrentTexturePalette", "SetScissorRect", "SetNPatchMode", "SetVertexDeclaration", "SetFVF",
    "SetVertexShader", "SetVertexShaderConstantF", "SetVertexShaderConstantI", "SetVertexShaderConstantB",
    "SetStreamSource", "SetStreamSourceFreq", "SetIndices", "SetPixelShader", "SetPixelShaderConstantF",
    "SetPixelShaderConstantI", "SetPixelShaderConstantB")}


def class9(iface, name):
    key = (iface, name)
    return "shim" if key in SHIM9 else "i686only" if key in I686ONLY9 else "setter" if key in SETTER9 else "native"


# by-value structs in a vtable signature, and their i686 size
BYVAL = {"LUID": 8}
EIGHT = {"u64", "i64", "f64", "LARGE_INTEGER"}
FOUR = {"u32", "i32", "u16", "i16", "u8", "i8", "BOOL", "HRESULT", "HWND", "HANDLE", "HMONITOR", "HDC", "HMODULE",
        "HINSTANCE", "usize", "isize", "PCSTR", "PCWSTR", "PSTR", "PWSTR"}


def vtbl(iface):
    """(parent or None, [(method, [arg type], ret type)]) from windows-rs's <iface>_Vtbl: the real ABI,
    slot order and all, with no _Impl-trait sugar."""
    for src in G.SRC.values():
        m = re.search(rf"pub struct {iface}_Vtbl \{{\n(.*?)\n\}}", src, re.S)
        if not m:
            continue
        body = m.group(1)
        base = re.search(r"pub base__: ([\w:]+)_Vtbl", body).group(1).split("::")[-1]
        seen, out = set(), []
        for fm in re.finditer(r"pub (\w+): unsafe extern \"system\" fn\((.*?)\)(?: -> ([^,\n]+))?,(?:\n|$)", body, re.S):
            name = fm.group(1)
            if name in seen:
                continue
            seen.add(name)
            params = [p.strip() for p in re.split(r",(?![^<]*>)", fm.group(2)) if p.strip()]
            out.append((name, params[1:], (fm.group(3) or "").strip()))
        for um in re.finditer(r"\n\s*(\w+): usize,", "\n" + body):
            if um.group(1) not in seen:
                sys.exit(f"{iface}::{um.group(1)} has no fn signature in this windows-rs build (feature off)")
        slots = len({n for n in re.findall(r"^\s*(?:pub )?(\w+):", body, re.M) if n != "base__"})
        if slots != len(out):
            sys.exit(f"{iface}_Vtbl: {slots} slots, {len(out)} parsed")
        return (None if base == "IUnknown" else base), out
    sys.exit(f"no {iface}_Vtbl")


def own_slots(iface):
    """The interface's own vtable slot count, counted apart from the method parse (any field)."""
    for src in G.SRC.values():
        m = re.search(rf"pub struct {iface}_Vtbl \{{\n(.*?)\n\}}", src, re.S)
        if m:
            return len({n for n in re.findall(r"^\s*(?:pub )?(\w+):", m.group(1), re.M) if n != "base__"})
    sys.exit(f"no {iface}_Vtbl")


def chain(iface):
    out = []
    while iface:
        out.append(iface)
        iface = vtbl(iface)[0]
    return list(reversed(out))


def arg_kind(ty):
    """(kind, i686 bytes) of one vtable parameter type."""
    t = ty.strip()
    if t.startswith(("*const", "*mut")):
        return "ptr", 4
    name = re.sub(r"<.*", "", t).split("::")[-1]
    if name in EIGHT:
        return "u64", 8
    if name == "f32":
        return "f32", 4
    if name in BYVAL:
        return f"val{BYVAL[name]}", BYVAL[name]
    if name in FOUR or re.fullmatch(r"(D3D\w*|DXGI_\w*|D3D11_\w*)", name):
        if name.endswith("_DESC") or name.endswith("_DATA"):
            sys.exit(f"by-value struct of unknown size: {t}")
        return "u32", 4
    sys.exit(f"unknown parameter type: {t}")


def ret_kind(ret):
    name = re.sub(r"<.*", "", ret).split("::")[-1]
    if not name or name == "()":
        return "void"
    if name == "HRESULT":
        return "hresult"
    if name == "f32":
        return "f32"
    if name in EIGHT:
        return "u64"
    if name in FOUR or re.fullmatch(r"(D3D\w*|DXGI_\w*)", name):
        return "u32"
    sys.exit(f"unknown return type: {ret}")


def rows():
    d3d11_objects = {s: c for s, c in G.OBJECTS.items() if s not in I686_ONLY_OBJECTS}
    ifaces = []
    for objects in (d3d11_objects, OBJECTS9):
        for chain_list in objects.values():
            for iface in chain_list:
                for i in chain(iface):
                    if i not in ifaces:
                        ifaces.append(i)
    methods = [("IUnknown", "QueryInterface", [("ptr", 4), ("ptr", 4)], "hresult"),
               ("IUnknown", "AddRef", [], "u32"), ("IUnknown", "Release", [], "u32")]
    own = {}
    for iface in ifaces:
        own[iface] = []
        for name, params, ret in vtbl(iface)[1]:
            own[iface].append(len(methods))
            methods.append((iface, name, [arg_kind(p) for p in params], ret_kind(ret)))
    vtables = {}
    for iface in ifaces:
        v = [0, 1, 2]
        for i in chain(iface):
            v += own[i]
        vtables[iface] = v
    first9 = next(k for k, m in enumerate(methods) if m[0].startswith("IDirect3D"))
    named = {(i, n) for i, n, _, _ in methods[first9:]}
    unknown = sorted((SHIM9 | I686ONLY9 | SETTER9) - named)
    if unknown:
        sys.exit(f"class tables name rows that do not exist: {unknown}")
    return methods, vtables, {s: list(c) for s, c in d3d11_objects.items()}, {s: list(c) for s, c in OBJECTS9.items()}, first9


def render(methods, vtables, structs, structs9, first9):
    kinds = {"ptr": "Arg::Ptr", "u32": "Arg::U32", "f32": "Arg::F32", "u64": "Arg::U64", "val8": "Arg::Val8"}
    rets = {"void": "Ret::Void", "hresult": "Ret::Hresult", "u32": "Ret::U32", "f32": "Ret::F32", "u64": "Ret::U64"}
    rs = ["// @generated by scripts/gen-d3d-w64abi.py from windows-rs 0.62.2 metadata. Do not edit.",
          "use crate::{Arg, Class, Method, Ret};", "",
          f"/// Every method, indexed by its id ({len(methods)}).", "pub static METHODS: &[Method] = &["]
    for k, (iface, name, args, rk) in enumerate(methods):
        pop = 4 + sum(n for _, n in args)
        a = ", ".join(kinds[x] for x, _ in args)
        rs.append(f'    Method {{ id: {k}, iface: "{iface}", name: "{name}", args: &[{a}], pop: {pop}, ret: {rets[rk]} }},')
    rs += ["];", "", "/// Each interface's vtable: method ids in slot order (IUnknown first).",
           "pub static VTABLES: &[(&str, &[u16])] = &["]
    for iface, v in vtables.items():
        rs.append(f'    ("{iface}", &[{", ".join(map(str, v))}]),')
    rs += ["];", "", "/// Each interface's full slot count from windows-rs (3 for IUnknown plus every own field of each",
           "/// Vtbl in the chain), counted apart from the method parse: VTABLES rows must match it.",
           "pub static VTBL_SLOTS: &[(&str, u16)] = &["]
    for iface in vtables:
        rs.append(f'    ("{iface}", {3 + sum(own_slots(i) for i in chain(iface))}),')
    rs += ["];", "", "/// The objects and the interfaces each answers in QueryInterface (gen-d3d-impls.py's OBJECTS).",
           "pub static OBJECTS: &[(&str, &[&str])] = &["]
    for s, c in structs.items():
        rs.append(f'    ("{s}", &[{", ".join(chr(34) + i + chr(34) for i in c)}]),')
    rs += ["];", "", "/// D9N: the Direct3D 9 objects of a native D3D9 device and the interfaces each answers.",
           "pub static OBJECTS9: &[(&str, &[&str])] = &["]
    for s, c in structs9.items():
        rs.append(f'    ("{s}", &[{", ".join(chr(34) + i + chr(34) for i in c)}]),')
    rs += ["];", "", "/// D9N: the id of the first Direct3D 9 row; every row from here on is a Direct3D 9 method.",
           f"pub const FIRST9: u16 = {first9};", "",
           "/// D9N rev 2 H5: the class of every Direct3D 9 row, indexed by id - FIRST9 ([crate::Class]).",
           "pub static CLASS9: &[Class] = &["]
    names = {"native": "Class::Native", "shim": "Class::Shim", "i686only": "Class::I686Only", "setter": "Class::Setter"}
    for k, (iface, name, _, _) in enumerate(methods[first9:], first9):
        rs.append(f"    {names[class9(iface, name)]}, // {k} {iface}::{name}")
    rs += ["];", ""]
    def row(k, i, n, a, r):
        out = {"id": k, "iface": i, "name": n, "args": [x for x, _ in a], "pop": 4 + sum(b for _, b in a), "ret": r}
        if k >= first9:
            out["class"] = class9(i, n)
        return out
    js = {"methods": [row(k, i, n, a, r) for k, (i, n, a, r) in enumerate(methods)],
          "vtables": vtables, "objects": structs, "objects9": structs9, "first9": first9}
    return "\n".join(rs), json.dumps(js, indent=1) + "\n"


rs, js = render(*rows())
if "--check" in sys.argv:
    stale = [p for p, t in ((OUT_RS, rs), (OUT_JSON, js)) if not os.path.exists(p) or open(p).read() != t]
    if stale:
        sys.exit("stale: " + ", ".join(stale) + " (run scripts/gen-d3d-w64abi.py)")
    sys.exit(0)
os.makedirs(os.path.dirname(OUT_RS), exist_ok=True)
with open(OUT_RS, "w") as f:
    f.write(rs)
with open(OUT_JSON, "w") as f:
    f.write(js)
print(f"{OUT_RS}: {rs.count('Method {')} methods, {rs.count(chr(10) + '    (')} tables")
