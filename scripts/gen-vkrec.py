#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""gen-vkrec.py: crates/vmmate-vkrec/src/cmds.rs, the recorder's tables (block VK1a, docs/designs/vk-batch.md).

Inputs, both sha256-pinned:
  vk.xml 1.4.335      Wine 11.0's VK_XML_VERSION (dlls/winevulkan/make_vulkan:67); cached under ~/.vmmate/cache,
                      fetched from Khronos when missing
  loader_thunks.h     Wine 11.0's generated enum unix_call and params structs (the CrossOver 26.3 tree's copy is
                      byte-identical), from the pristine tree scripts/linux-pregate.sh unpacks
  include/wine/vulkan.h  the structs Wine knows: a struct it does not define is never copied (its command
                      falls back, a pNext member of it falls back at run time), so every descriptor is checkable
  vulkan_thunks.c     Wine 11.0's unix thunks: a vkCmd* whose thunk (or a convert_* function it calls) unwraps a
                      handle other than its own command buffer reads that object when it runs, so it falls back
                      (Lifetime) instead of running late at the replay

Outputs: crates/vmmate-vkrec/glue/vmmate_vkrec_ids.h, a C_ASSERT(unix_X == N) for every id the recorder
does not pass straight through (the glue includes it, so an engine tree whose enum order differs fails to
build), and cmds.rs: for every unix call id, what the recorder does with it (record, fall back with a reason, or a
command-buffer lifetime action), the deep-copy descriptors of each recordable command's params and of every
struct it can reach (pNext extensions included), and the sorted sType table.

  scripts/gen-vkrec.py              write cmds.rs and vmmate_vkrec_ids.h
  scripts/gen-vkrec.py --check      regenerate in memory, exit 1 if a committed file differs
  scripts/gen-vkrec.py --c-check    compile offsetof/sizeof/sType assertions for every descriptor against
                                    Wine's own headers with x86_64-w64-mingw32-gcc (needs the pristine tree)
"""
import hashlib
import os
import re
import subprocess
import sys
import tempfile
import urllib.request
import xml.etree.ElementTree as ET
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

ROOT = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
OUT = os.path.join(ROOT, "crates/vmmate-vkrec/src/cmds.rs")
OUT_IDS = os.path.join(ROOT, "crates/vmmate-vkrec/glue/vmmate_vkrec_ids.h")
VK_XML_VERSION = "1.4.335"
VK_XML_SHA = "7cf3d7ec74371f4395d221c05aa23d994a5e03d0ccfb6269c60399d333551bcd"
THUNKS_SHA = "c84fa215a1547dd977911ee045506896eebd7b5657bb47097054766b5a4e4467"
VULKAN_H_SHA = "b90b3323da8aabdf5c3d119ec79b442ddc9be0c6488fae59d4530d0564bd6628"
VULKAN_THUNKS_C_SHA = "74e8631a4e8b75c5ec3b13a412d25e5cb57d0fb6bbd87ed21a37d8e5e09c4def"
CACHE = os.path.expanduser(os.environ.get("VMMATE_SCRIPT_CACHE", "~/.vmmate/cache"))
PRISTINE = os.path.expanduser(os.environ.get("VMMATE_CX_PRISTINE", "~/.vmmate/cache/cx-sources-26.3.0-pristine/wine"))
WINEVK = os.path.join(PRISTINE, "dlls/winevulkan")

# commands the recorder handles by name (not by shape)
LIFETIME = {
    "vkBeginCommandBuffer": "Begin",
    "vkEndCommandBuffer": "End",
    "vkResetCommandBuffer": "Reset",
    "vkFreeCommandBuffers": "Free",
    "vkQueuePresentKHR": "Present",
    "vkResetCommandPool": "ResetPool",
}
# params offsets the crate reads (checked by --c-check)
OFFSETS = [
    ("BEGIN_RESULT", "vkBeginCommandBuffer", "result"),
    ("END_RESULT", "vkEndCommandBuffer", "result"),
    ("FREE_COUNT", "vkFreeCommandBuffers", "commandBufferCount"),
    ("FREE_BUFFERS", "vkFreeCommandBuffers", "pCommandBuffers"),
    ("RESET_POOL", "vkResetCommandPool", "commandPool"),
]
MAX_DEPTH = 8
# noautovalidity pointers that are, by the spec's own valid usage, NULL or a valid array of their len
# (so a copy of len elements reads only what a direct call's driver may read). Every other noautovalidity
# pointer (descriptor-type-dependent arrays, strided arrays, opaque markers) makes its command fall back.
NOAUTO_OK = {
    # VUID-VkRenderPassBeginInfo-clearValueCount-*: an array of clearValueCount (Wine passes it through)
    ("VkRenderPassBeginInfo", "pClearValues"),
    # VUID-vkCmdClearColorImage-pColor-04961: a valid pointer to one VkClearColorValue
    ("vkCmdClearColorImage", "pColor"),
    # NULL or counterBufferCount handles / sizes
    ("vkCmdBeginTransformFeedbackEXT", "pCounterBuffers"),
    ("vkCmdEndTransformFeedbackEXT", "pCounterBuffers"),
    ("vkCmdBindTransformFeedbackBuffersEXT", "pSizes"),
    # NULL or colorAttachmentCount locations
    ("VkRenderingAttachmentLocationInfo", "pColorAttachmentLocations"),
}

SCALARS = {
    "void": None, "char": (1, 1), "int8_t": (1, 1), "uint8_t": (1, 1), "int16_t": (2, 2), "uint16_t": (2, 2),
    "int32_t": (4, 4), "uint32_t": (4, 4), "float": (4, 4), "int64_t": (8, 8), "uint64_t": (8, 8),
    "double": (8, 8), "size_t": (8, 8),
    # windows.h types Wine's vulkan.h uses (LLP64)
    "HANDLE": (8, 8), "HINSTANCE": (8, 8), "HWND": (8, 8), "HMONITOR": (8, 8), "LPCWSTR": (8, 8), "DWORD": (4, 4),
}


def die(msg):
    sys.exit(f"gen-vkrec: {msg}")


def pinned(path, sha, what):
    if not os.path.isfile(path):
        die(f"{what}: {path} missing")
    h = hashlib.sha256(open(path, "rb").read()).hexdigest()
    if h != sha:
        die(f"{what}: {path}: sha256 {h}, pinned {sha}")
    return path


def vk_xml():
    path = os.path.join(CACHE, f"vk-{VK_XML_VERSION}.xml")
    if not os.path.isfile(path):
        os.makedirs(CACHE, exist_ok=True)
        url = f"https://raw.githubusercontent.com/KhronosGroup/Vulkan-Docs/v{VK_XML_VERSION}/xml/vk.xml"
        data = urllib.request.urlopen(url, timeout=60).read()
        if hashlib.sha256(data).hexdigest() != VK_XML_SHA:
            die(f"{url}: sha256 mismatch")
        open(path + ".part", "wb").write(data)
        os.replace(path + ".part", path)
    return pinned(path, VK_XML_SHA, "vk.xml")


def for_vulkan(e):
    api = e.get("api")
    return api is None or "vulkan" in api.split(",")


class Member:
    """One struct member or command parameter."""

    def __init__(self, e):
        self.name = e.find("name").text
        t = e.find("type")
        self.type = t.text if t is not None else None
        tail = (t.tail or "") if t is not None else ""
        self.ptr = tail.count("*")
        head = e.text or ""
        self.const = "const" in head or "const" in tail
        rest = e.find("name").tail or ""
        enum = e.find("enum")
        self.dims = [int(m.group(1)) for m in re.finditer(r"\[(\d+)\]", rest)]
        if enum is not None:
            self.dims.append(enum.text)
        self.bitfield = ":" in rest and "[" not in rest
        self.len = e.get("len")
        self.optional = e.get("optional")
        self.noauto = e.get("noautovalidity") == "true"
        self.values = e.get("values")


class Registry:
    def __init__(self, path):
        root = ET.parse(path).getroot()
        self.constants = {}
        self.enums = {}  # enum type name -> bitwidth
        self.stype = {}  # VK_STRUCTURE_TYPE_* -> value
        self.types = {}  # name -> (category, payload)
        self.alias = {}
        self.extends = {}  # struct -> [structs it extends]
        self.commands = {}  # name -> (return type, [Member])
        for enums in root.findall("enums"):
            name = enums.get("name")
            if name == "API Constants":
                for e in enums.findall("enum"):
                    if e.get("value") is not None:
                        self.constants[e.get("name")] = e.get("value")
                    elif e.get("alias"):
                        self.constants[e.get("name")] = self.constants.get(e.get("alias"))
                continue
            self.enums[name] = int(enums.get("bitwidth", "32"))
            if name == "VkStructureType":
                for e in enums.findall("enum"):
                    if e.get("value") is not None:
                        self.stype[e.get("name")] = int(e.get("value"), 0)
        aliases = []
        for ext_or_feature in list(root.iter("extension")) + list(root.iter("feature")):
            number = ext_or_feature.get("number") if ext_or_feature.tag == "extension" else None
            for e in ext_or_feature.iter("enum"):
                if e.get("extends") != "VkStructureType" or not for_vulkan(e):
                    continue
                if e.get("alias"):
                    aliases.append((e.get("name"), e.get("alias")))
                    continue
                if e.get("value") is not None:
                    v = int(e.get("value"), 0)
                else:
                    ext = int(e.get("extnumber") or number)
                    v = 1000000000 + (ext - 1) * 1000 + int(e.get("offset"))
                    if e.get("dir") == "-":
                        v = -v
                self.stype.setdefault(e.get("name"), v)
        for n, a in aliases:
            self.stype.setdefault(n, self.stype.get(a))
        for t in root.find("types").findall("type"):
            if not for_vulkan(t):
                continue
            name = t.get("name") or t.find("name").text
            if t.get("alias"):
                self.alias[name] = t.get("alias")
                continue
            cat = t.get("category")
            if cat in ("struct", "union"):
                ms = [Member(m) for m in t.findall("member") if for_vulkan(m)]
                self.types[name] = (cat, ms)
                if t.get("structextends"):
                    self.extends[name] = t.get("structextends").split(",")
            elif cat == "handle":
                self.types[name] = ("handle", None)
            elif cat == "enum":
                self.types[name] = ("enum", None)
            elif cat == "bitmask":
                inner = t.find("type")
                self.types[name] = ("bitmask", inner.text if inner is not None else "VkFlags")
            elif cat == "basetype":
                inner = t.find("type")
                text = "".join(t.itertext())
                if inner is not None and "*" not in text:
                    self.types[name] = ("basetype", inner.text)
                elif "*" in text or name.endswith("_id"):
                    self.types[name] = ("opaque8", None)
                else:
                    self.types[name] = ("opaque", None)
            elif cat == "funcpointer":
                self.types[name] = ("opaque8", None)
        for c in root.find("commands").findall("command"):
            if not for_vulkan(c):
                continue
            if c.get("alias"):
                self.alias[c.get("name")] = c.get("alias")
                continue
            proto = c.find("proto")
            name = proto.find("name").text
            params = [Member(p) for p in c.findall("param") if for_vulkan(p)]
            self.commands[name] = (proto.find("type").text, params)

    def resolve(self, name):
        while name in self.alias:
            name = self.alias[name]
        return name

    def command(self, name):
        return self.commands[self.resolve(name)]

    def category(self, t):
        return self.types.get(self.resolve(t or ""), (None, None))[0]


class Layout:
    """C layouts on a 64-bit Windows target, and the deep-copy descriptors."""

    def __init__(self, reg, wine_structs):
        self.reg = reg
        self.wine = wine_structs
        self.cache = {}
        self.structs = {}  # struct name -> index into self.desc
        self.desc = []  # [name, size, ptrs]
        self.desc_err = {}

    def scalar(self, t):
        t = self.reg.resolve(t)
        if t in SCALARS:
            return SCALARS[t]
        cat, p = self.reg.types.get(t, (None, None))
        if cat in ("handle", "opaque8"):
            return (8, 8)
        if cat == "enum":
            return (8, 8) if self.reg.enums.get(t, 32) == 64 else (4, 4)
        if cat in ("bitmask", "basetype"):
            return self.scalar(p)
        return None

    def size_align(self, t):
        """(size, align) of a type by value, or a string saying why it has none."""
        t = self.reg.resolve(t)
        s = self.scalar(t)
        if s is not None:
            return s
        cat, ms = self.reg.types.get(t, (None, None))
        if cat not in ("struct", "union"):
            return f"type {t}"
        if t in self.cache:
            return self.cache[t]
        self.cache[t] = f"recursive {t}"
        self.cache[t] = self.aggregate(cat, ms)
        return self.cache[t]

    def member_layout(self, m):
        if m.bitfield:
            return f"bitfield {m.name}"
        if m.ptr:
            sa = (8, 8)
        else:
            sa = self.size_align(m.type)
            if isinstance(sa, str):
                return sa
        n = 1
        for d in m.dims:
            if isinstance(d, str):
                v = self.reg.constants.get(d)
                if v is None:
                    return f"constant {d}"
                d = int(v.rstrip("U"), 0)
            n *= d
        return (sa[0] * n, sa[1])

    def offsets(self, ms):
        off, align, out = 0, 1, []
        for m in ms:
            sa = self.member_layout(m)
            if isinstance(sa, str):
                return sa
            off = (off + sa[1] - 1) // sa[1] * sa[1]
            out.append(off)
            off += sa[0]
            align = max(align, sa[1])
        return out, (off + align - 1) // align * align, align

    def aggregate(self, cat, ms):
        if cat == "union":
            size = align = 1
            for m in ms:
                sa = self.member_layout(m)
                if isinstance(sa, str):
                    return sa
                size, align = max(size, sa[0]), max(align, sa[1])
            return ((size + align - 1) // align * align, align)
        r = self.offsets(ms)
        if isinstance(r, str):
            return r
        return (r[1], r[2])

    def has_pointers(self, t):
        cat = self.reg.category(t)
        if cat not in ("struct", "union"):
            return False
        return any(m.ptr or self.has_pointers(m.type) for m in self.reg.types[self.reg.resolve(t)][1])

    def ptrs(self, ms, base, depth, owner):
        """Pointer descriptors of members ms at base, or a reason string."""
        if depth > MAX_DEPTH:
            return f"nesting over {MAX_DEPTH} in {owner}"
        r = self.offsets(ms)
        if isinstance(r, str):
            return r
        by_name = {m.name: (m, o) for m, o in zip(ms, r[0])}
        out = []
        for m, o in zip(ms, r[0]):
            o += base
            if m.ptr == 0:
                cat = self.reg.category(m.type)
                if cat in ("struct", "union") and self.has_pointers(m.type):
                    if m.dims:
                        return f"array of pointer-holding {m.type} in {owner}"
                    if cat == "union":
                        return f"union {m.type} holds a pointer"
                    sub = self.ptrs(self.reg.types[self.reg.resolve(m.type)][1], o, depth + 1, m.type)
                    if isinstance(sub, str):
                        return sub
                    out += sub
                continue
            if m.name == "pNext":
                out.append((o, "Next", "One"))
                continue
            if m.ptr > 1:
                return f"pointer to pointers {owner}.{m.name}"
            if not m.const:
                return f"output pointer {owner}.{m.name}"
            if m.noauto and (owner, m.name) not in NOAUTO_OK:
                return f"noautovalidity {owner}.{m.name}"
            t = self.reg.resolve(m.type)
            ln = m.len.split(",")[0] if m.len else None
            if ln == "null-terminated":
                if t != "char":
                    return f"null-terminated non-char {owner}.{m.name}"
                out.append((o, "CStr", "One"))
                continue
            if ln is None:
                count = "One"
            elif ln in by_name:
                cm, co = by_name[ln]
                csa = self.member_layout(cm)
                if cm.ptr or isinstance(csa, str) or csa[0] not in (4, 8):
                    return f"count {owner}.{ln}"
                count = f"Field{csa[0] * 8}({co + base})"
            elif ln.isdigit():
                count = f"Fixed({ln})"
            else:
                return f"length expression {owner}.{m.name} ({m.len})"
            if t == "void":
                if ln is None:
                    return f"void pointer without len {owner}.{m.name}"
                out.append((o, "Bytes(1)", count))
                continue
            cat = self.reg.category(t)
            if cat == "struct":
                i = self.struct_desc(t, depth + 1)
                if isinstance(i, str):
                    return i
                out.append((o, f"Struct({i})", count))
                continue
            if cat == "union" and self.has_pointers(t):
                return f"union {t} holds a pointer"
            sa = self.size_align(t)
            if isinstance(sa, str):
                return sa
            out.append((o, f"Bytes({sa[0]})", count))
        return out

    def struct_desc(self, t, depth=0):
        """Index of struct t's descriptor (it is copyable), or a reason string."""
        t = self.reg.resolve(t)
        if t in self.structs:
            return self.structs[t]
        if t in self.desc_err:
            return self.desc_err[t]
        if t not in self.wine:
            self.desc_err[t] = f"{t} unknown to Wine's vulkan.h"
            return self.desc_err[t]
        sa = self.size_align(t)
        if isinstance(sa, str):
            self.desc_err[t] = sa
            return sa
        # index assigned once the members are known: a struct that cannot be copied takes no slot
        self.structs[t] = None
        p = self.ptrs(self.reg.types[t][1], 0, depth, t)
        if isinstance(p, str):
            del self.structs[t]
            self.desc_err[t] = p
            return p
        self.structs[t] = len(self.desc)
        self.desc.append([t, sa[0], p])
        return self.structs[t]


def unix_ids(path):
    s = open(path).read()
    m = re.search(r"enum unix_call\n\{\n(.*?)\n\};", s, re.S)
    if not m:
        die(f"{path}: no enum unix_call")
    ids = [x.strip().rstrip(",") for x in m.group(1).splitlines()]
    if ids[-1] != "unix_count" or not all(i.startswith("unix_") for i in ids):
        die(f"{path}: unexpected enum unix_call")
    return [i[len("unix_"):] for i in ids[:-1]]


def decayed(ps):
    """Command params as Wine's params struct holds them: array parameters are pointers."""
    out = []
    for p in ps:
        if p.dims:
            q = Member.__new__(Member)
            q.__dict__.update(p.__dict__)
            q.ptr, q.const, q.len, q.dims = 1, True, str(p.dims[0]), []
            p = q
        out.append(p)
    return out


def params_layout(lay, name):
    ret, ps = lay.reg.command(name)
    ms = decayed(ps)
    r = lay.offsets(ms)
    if isinstance(r, str):
        return r
    offs, size, align = r
    names = [m.name for m in ms]
    if ret != "void":
        # Wine's params struct ends with the result
        sa = lay.scalar(ret) or (8, 8)
        off = (size + sa[1] - 1) // sa[1] * sa[1]
        offs = offs + [off]
        names.append("result")
        align = max(align, sa[1])
        size = (off + sa[0] + align - 1) // align * align
    return dict(zip(names, offs)), size


REASONS = [
    ("pointer to pointers", "PtrToPtr"), ("output pointer", "OutPtr"), ("noautovalidity", "NoAutoValidity"),
    ("length expression", "LenExpr"), ("count ", "LenExpr"), ("without len", "NoLen"), ("union", "UnionPtr"),
]


def thunk_unwraps(path):
    """{vkCmd name: sorted unwraps} for every thunk64_vkCmd* that unwraps a handle other than
    params->commandBuffer, in its body or in a convert_* function it reaches. ExecuteCommands (each
    secondary's unix handle), PreprocessGeneratedCommandsEXT (stateCommandBuffer) and BindTileMemoryQCOM
    (a VkDeviceMemory) are such: deferred, they would read the object at the replay, possibly freed."""
    src = open(path).read()
    bodies = dict(re.findall(r"^\w[\w \*]*?\b(\w+)\([^;{]*?\)\n\{\n(.*?)\n\}\n", src, re.M | re.S))
    out = {}
    for fn in bodies:
        if not fn.startswith("thunk64_vkCmd"):
            continue
        seen, todo, found = set(), [fn], set()
        while todo:
            f = todo.pop()
            if f in seen or f not in bodies:
                continue
            seen.add(f)
            body = bodies[f]
            for kind, arg in re.findall(r"\b(\w+)_from_handle\(([^()]*)\)", body):
                if not (kind == "vulkan_command_buffer" and arg.strip() == "params->commandBuffer"):
                    found.add(f"{kind}({arg.strip()})")
            todo += re.findall(r"\b(convert_\w+)\(", body)
        if found:
            out[fn[len("thunk64_"):]] = sorted(found)
    if "vkCmdExecuteCommands" not in out:
        die(f"{path}: the unwrap scan no longer sees vkCmdExecuteCommands' secondaries")
    return out


def classify(lay, name, unwraps):
    """("Record", size, ptrs) or ("Fallback", reason, why) for a vkCmd* unix call."""
    ret, ps = lay.reg.command(name)
    if ret != "void":
        return ("Fallback", "ReturnsValue", f"returns {ret}")
    if name in unwraps:
        return ("Fallback", "Lifetime", f"its thunk unwraps {', '.join(unwraps[name])} when it runs")
    if not ps or lay.reg.resolve(ps[0].type) != "VkCommandBuffer" or ps[0].ptr:
        return ("Fallback", "Shape", "first parameter is not a VkCommandBuffer")
    r = params_layout(lay, name)
    if isinstance(r, str):
        return ("Fallback", "Layout", r)
    p = lay.ptrs(decayed(ps), 0, 0, name)
    if isinstance(p, str):
        reason = next((v for k, v in REASONS if k in p), "Layout")
        return ("Fallback", reason, p)
    return ("Record", r[1], p)


def extension_closure(lay, reachable):
    """Every struct that extends (structextends) a reachable struct, transitively."""
    out, todo = set(), set(reachable)
    while todo:
        new = {s for s, bases in lay.reg.extends.items()
               if s not in out and s not in reachable and any(lay.reg.resolve(b) in todo for b in bases)}
        out |= new
        todo = new
    return out


def generate():
    reg = Registry(vk_xml())
    ids = unix_ids(pinned(os.path.join(WINEVK, "loader_thunks.h"), THUNKS_SHA, "loader_thunks.h"))
    vh = open(pinned(os.path.join(PRISTINE, "include/wine/vulkan.h"), VULKAN_H_SHA, "wine/vulkan.h")).read()
    unwraps = thunk_unwraps(pinned(os.path.join(WINEVK, "vulkan_thunks.c"), VULKAN_THUNKS_C_SHA, "vulkan_thunks.c"))
    lay = Layout(reg, set(re.findall(r"^typedef (?:struct|union) (\w+)\n\{", vh, re.M)))
    kinds, cmds, fallbacks, extra_cbs = [], [], [], []
    for name in ids:
        if name in LIFETIME:
            kinds.append(LIFETIME[name])
        elif name.startswith("vkCmd"):
            c = classify(lay, name, unwraps)
            if c[0] == "Record":
                kinds.append(f"Record({len(cmds)})")
                cmds.append((name, c[1], c[2]))
            else:
                kinds.append(f"Fallback(Reason::{c[1]})")
                fallbacks.append((name, c[1], c[2]))
                # another command buffer the call reads (externsync): its records go first
                _, ps = reg.command(name)
                offs = params_layout(lay, name)
                for q in ps[1:]:
                    if reg.resolve(q.type) == "VkCommandBuffer" and not q.ptr and not q.dims:
                        if isinstance(offs, str):
                            die(f"{name}: {offs}")
                        extra_cbs.append((name, len(kinds) - 1, offs[0][q.name]))
        else:
            kinds.append("Direct")
    # pNext extensions of every struct the recordable commands reach (a pass can reach new structs)
    done = set()
    while True:
        reach = {d[0] for d in lay.desc}
        todo = sorted(extension_closure(lay, reach) - done)
        if not todo:
            break
        for s in todo:
            done.add(s)
            lay.struct_desc(s)
    stypes = []
    for i, (sname, _, _) in enumerate(lay.desc):
        ms = reg.types[sname][1]
        if len(ms) > 1 and ms[0].name == "sType" and ms[0].values and ms[1].name == "pNext":
            v = reg.stype.get(ms[0].values)
            if v is None:
                die(f"{sname}: sType {ms[0].values} has no value")
            stypes.append((v, i, ms[0].values))
    stypes.sort()
    for a, b in zip(stypes, stypes[1:]):
        if a[0] == b[0]:
            die(f"duplicate sType {a[0]}: {lay.desc[a[1]][0]} {lay.desc[b[1]][0]}")
    offsets = [(c, fn, f, params_layout(lay, fn)[0][f]) for c, fn, f in OFFSETS]
    return dict(reg=reg, lay=lay, ids=ids, kinds=kinds, cmds=cmds, fallbacks=fallbacks, stypes=stypes,
                offsets=offsets, extra_cbs=extra_cbs)


def rs_str(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def ptr_rs(p):
    return f"Ptr {{ off: {p[0]}, what: What::{p[1]}, count: Count::{p[2]} }}"


def render(g):
    lay, ids = g["lay"], g["ids"]
    o = []
    w = o.append
    w("// SPDX-License-Identifier: LGPL-2.1-or-later")
    w(f"// @generated by scripts/gen-vkrec.py from vk.xml {VK_XML_VERSION} (sha256 {VK_XML_SHA[:16]}) and Wine 11.0")
    w(f"// loader_thunks.h (sha256 {THUNKS_SHA[:16]}). Do not edit: rerun the script.")
    w("//! The recorder's tables, by Wine's unix call id (docs/designs/vk-batch.md 3.3-3.5).")
    w("use crate::desc::{Cmd, Count, Kind, Ptr, Reason, Struct, What};")
    w("")
    w("/// Wine's unix_count before the glue's own entry (the glue appends unix_vmmate_vkrec_replay).")
    w(f"pub const UNIX_COUNT: usize = {len(ids)};")
    w("/// unix_vkCmd* ids in Wine's enum.")
    w(f"pub const VK_CMD_COUNT: usize = {sum(1 for i in ids if i.startswith('vkCmd'))};")
    for const, fn, field, off in g["offsets"]:
        w(f"/// Offset of {field} in Wine's struct {fn}_params.")
        w(f"pub const {const}: usize = {off};")
    w("")
    w("/// What the recorder does with each unix call id.")
    w("pub static KINDS: [Kind; UNIX_COUNT] = [")
    for i, k in zip(ids, g["kinds"]):
        w(f"    Kind::{k}, // {i}")
    w("];")
    w("")
    w("/// The unix call names, by id (logs and tests).")
    w("pub static NAMES: [&str; UNIX_COUNT] = [")
    for i in ids:
        w(f"    \"{i}\",")
    w("];")
    w("")
    w("/// Recordable commands: Wine's params size and pointer members.")
    w(f"pub static CMDS: [Cmd; {len(g['cmds'])}] = [")
    for name, size, ps in g["cmds"]:
        if ps:
            w(f"    // {name}")
            w(f"    Cmd {{ size: {size}, ptrs: &[")
            for p in ps:
                w(f"        {ptr_rs(p)},")
            w("    ] },")
        else:
            w(f"    Cmd {{ size: {size}, ptrs: &[] }}, // {name}")
    w("];")
    w("")
    w("/// Copyable structs: size and pointer members (embedded structs flattened).")
    w(f"pub static STRUCTS: [Struct; {len(lay.desc)}] = [")
    for i, (name, size, ps) in enumerate(lay.desc):
        if ps:
            w(f"    // {i}: {name}")
            w(f"    Struct {{ size: {size}, ptrs: &[")
            for p in ps:
                w(f"        {ptr_rs(p)},")
            w("    ] },")
        else:
            w(f"    Struct {{ size: {size}, ptrs: &[] }}, // {i}: {name}")
    w("];")
    w("")
    w("/// pNext chain members: (sType, index into STRUCTS), sorted by sType.")
    w(f"pub static STYPES: [(u32, u16); {len(g['stypes'])}] = [")
    for v, i, sname in g["stypes"]:
        w(f"    ({v}, {i}), // {sname}")
    w("];")
    w("")
    w("/// Struct names by index (tests).")
    w(f"pub static STRUCT_NAMES: [&str; {len(lay.desc)}] = [")
    for name, _, _ in lay.desc:
        w(f"    \"{name}\",")
    w("];")
    w("")
    w("/// Fallbacks that read another command buffer (externally synchronised): (unix id, offset of that")
    w("/// VkCommandBuffer in the params). Its records are replayed before the call.")
    w(f"pub static EXTRA_CBS: [(u32, usize); {len(g['extra_cbs'])}] = [")
    for name, i, off in g["extra_cbs"]:
        w(f"    ({i}, {off}), // {name}")
    w("];")
    w("")
    w("/// Why each static fallback falls back (tests, docs).")
    w(f"pub static FALLBACK_WHY: [(&str, &str); {len(g['fallbacks'])}] = [")
    for name, _, why in g["fallbacks"]:
        w(f"    ({rs_str(name)}, {rs_str(why)}),")
    w("];")
    return "\n".join(o) + "\n"


def render_ids(g):
    o = [
        "/* SPDX-License-Identifier: LGPL-2.1-or-later",
        f" * @generated by scripts/gen-vkrec.py from Wine 11.0 loader_thunks.h (sha256 {THUNKS_SHA[:16]}). Do not edit.",
        " * Included by the winevulkan glue (lane patch winevulkan-vmmate-vkrec): every unix call id the recorder",
        " * does not pass straight through must be the id crates/vmmate-vkrec/src/cmds.rs was generated for, so an",
        " * engine tree whose enum unix_call order differs fails to build instead of misclassifying calls. */",
    ]
    for n, (name, kind) in enumerate(zip(g["ids"], g["kinds"])):
        if kind != "Direct":
            o.append(f"C_ASSERT( unix_{name} == {n} );")
    o.append(f"C_ASSERT( unix_vkrec_replay == {len(g['ids'])} );")
    o.append(f"C_ASSERT( unix_count == {len(g['ids']) + 1} );")
    return "\n".join(o) + "\n"


def c_check(g):
    """Assert every descriptor against Wine's own headers (64-bit mingw), sType values included."""
    lay, reg = g["lay"], g["reg"]
    inc = os.path.join(PRISTINE, "include")
    lines = [
        "#include <stddef.h>",
        "#include <stdint.h>",
        "#include <windef.h>",
        "#include <winbase.h>",
        '#include "wine/vulkan.h"',
        '#include "loader_thunks.h"',
        "#define A(x) _Static_assert(x, #x)",
    ]
    head = len(lines)
    for name, size, ps in g["cmds"]:
        lines.append(f"A(sizeof(struct {name}_params) == {size});")
        for f, o in params_layout(lay, name)[0].items():
            lines.append(f"A(offsetof(struct {name}_params, {f}) == {o});")
    for const, fn, field, off in g["offsets"]:
        lines.append(f"A(offsetof(struct {fn}_params, {field}) == {off});")
    for name, size, ps in lay.desc:
        lines.append(f"A(sizeof({name}) == {size});")
        for m, o in zip(reg.types[name][1], lay.offsets(reg.types[name][1])[0]):
            lines.append(f"A(offsetof({name}, {m.name}) == {o});")
    for v, i, sname in g["stypes"]:
        lines.append(f"A({sname} == {v});")
    with tempfile.TemporaryDirectory() as d:
        src = os.path.join(d, "check.c")
        open(src, "w").write("\n".join(lines) + "\n")
        cmd = ["x86_64-w64-mingw32-gcc", "-fsyntax-only", "-std=gnu11", "-I", WINEVK, "-I", inc,
               "-D__WINESRC__", src]
        r = subprocess.run(cmd, capture_output=True, text=True)
        if r.returncode:
            sys.stderr.write(r.stderr[-6000:])
            die(f"--c-check: compile failed")
    print(f"gen-vkrec --c-check: {len(lines) - head} assertions hold against Wine's headers")


def main():
    args = sys.argv[1:]
    g = generate()
    text = render(g)
    ids = render_ids(g)
    if "--c-check" in args:
        c_check(g)
        return
    if "--check" in args:
        for path, want in ((OUT, text), (OUT_IDS, ids)):
            cur = open(path).read() if os.path.exists(path) else ""
            if cur != want:
                die(f"{path} is stale: rerun scripts/gen-vkrec.py")
        print(f"gen-vkrec --check: {OUT} and {OUT_IDS} current")
        return
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    open(OUT, "w").write(text)
    open(OUT_IDS, "w").write(ids)
    print(f"gen-vkrec: {OUT}: {len(g['ids'])} unix ids, {len(g['cmds'])} recorded, {len(g['fallbacks'])} fallback, "
          f"{len(g['lay'].desc)} structs, {len(g['stypes'])} sTypes")
    for name, reason, why in g["fallbacks"]:
        print(f"  fallback {name}: {reason} ({why})")


if __name__ == "__main__":
    main()
