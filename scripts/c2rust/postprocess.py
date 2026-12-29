#!/usr/bin/env python3 -I
"""C2Rust output -> a vmmate module crate (docs/designs/c2rust-pilot.md).

  scripts/c2rust/postprocess.py <unit> [--out-dir OUT] [--crate DIR] [--faces aarch64,arm64ec,i386]
  scripts/c2rust/postprocess.py --selftest

Reads OUT/<face>/src/*.rs (scripts/c2rust/translate.py <unit>) and OUT/abi.json, writes
DIR/src/c2r_<face>.rs per face and DIR/src/lib.rs (default DIR: crates/vmmate-<module>). The repairs
are the ones every Wine unit needs (failure classes in the design note), each a rule below:

  R1 crate attributes -> one module-level allow block with reasons (the workspace denies
     unsafe_op_in_unsafe_fn and undocumented_unsafe_blocks; generated code is exempt, the glue in
     lib.rs is not); no #![feature]: the output must build on stable Rust.
  R2 `pub type X;` in an extern block (extern_types, nightly) -> an opaque #[repr(C)] struct.
  R3 variadic definitions and va_list helpers (c_variadic, nightly) are dropped: a variadic export
     forwards to Wine (not in the export table), a CRT header inline (sprintf, snprintf, ...)
     becomes an import of msvcrt.dll's export (Wine's msvcrt and ucrtbase share the printf core).
  R4 calling conventions: c2rust drops __stdcall (all functions become extern "C", cdecl on i386).
     Every function and function-pointer typedef clang marks stdcall in the i386 build (abi.json)
     becomes extern "system" on every face ("system" is "C" on aarch64 and ARM64EC).
  R5 imports are grouped by DLL from Wine's .spec files: #[link(name = "<dll>")] unsafe extern
     "system"/"C"; malloc/calloc/realloc/free become local wrappers over vmmate_modrt::crt (the heap
     of ucrtbase.dll, as Wine's PE modules use, on every face: the i386 Rust target links msvcrt).
  R6 #[no_mangle] is dropped: the exports are made by vmmate_modrt::exports! in lib.rs (Wine's
     fallback, kill switches, counters); the translated DllMain becomes the attach hook.
  R0 (translate.py, on the preprocessed unit): Wine's NtCurrentTeb inline becomes an extern,
     served here by vmmate_modrt::crt::teb; __stdcall is removed (R4 restores it).
  R8 every record the translation defines gets a compile-time size/alignment assert against clang's
     record layout dump of the face's unit (a layout bug fails the build, not the app).
  R9 an anonymous record nested in a packed one inherits the packing (C2Rust drops it).
  R10 the module's .rc resources are compiled (Wine's wrc) into crate/res/*.res, linked by build.rs.
  R7 lib.rs is generated from the module's .spec: every stdcall/cdecl export with a translated
     definition is served by it; stubs, varargs and Wine's forwards stay Wine's.
"""
import json
import os
import re
import subprocess
import sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.realpath(__file__)), ".."))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
HOME = os.path.expanduser("~")
sys.path.insert(0, HERE)
import translate  # noqa: E402

FACE_CFG = {
    "aarch64": 'all(target_arch = "aarch64", not(target_arch = "arm64ec"))',
    "arm64ec": 'target_arch = "arm64ec"',
    "i386": 'target_arch = "x86"',
}
# the import libraries an import may come from, in lookup order (llvm-mingw and mingw-w64 have all)
SPEC_DLLS = ("kernel32", "user32", "gdi32", "ntdll", "advapi32", "winmm", "msvfw32", "ole32", "shell32", "version")
CRT_ALLOC = ("malloc", "calloc", "realloc", "free")
CRT_SPECS = ("ucrtbase", "msvcrt")
ALLOWS = [
    ("dead_code", "a translation keeps every helper of the C unit"),
    ("non_camel_case_types", "C names"), ("non_snake_case", "C names"), ("non_upper_case_globals", "C names"),
    ("unused_assignments", "C2Rust output"), ("unused_mut", "C2Rust output"), ("unused_variables", "C2Rust output"),
    ("unsafe_op_in_unsafe_fn", "translated C: every function is one unsafe region"),
    ("static_mut_refs", "the C unit's globals, used as C uses them"),
    ("suspicious_runtime_symbol_definitions",
     "C2Rust spells size_t per target (c_ulonglong, c_uint): the same width as std's usize"),
    ("unused_unsafe", "C2Rust output"), ("unused_must_use", "C2Rust output (C expression statements)"), ("unreachable_code", "C2Rust output"), ("unused_parens", "C2Rust output"),
    ("clippy::all", "generated code, kept as C2Rust emits it (regenerate, never hand-edit)"),
    ("clippy::pedantic", "generated code"), ("clippy::undocumented_unsafe_blocks", "generated code"),
    ("clippy::missing_safety_doc", "generated code"),
]


def die(msg):
    sys.exit(f"c2rust-postprocess: {msg}")


# ---------------------------------------------------------------- a small Rust item splitter

def split_items(text):
    """Top-level items of rustfmt'ed C2Rust output: [(attrs+item text)], strings and comments skipped
    when matching brackets."""
    items, i, n, start, depth = [], 0, len(text), 0, 0
    while i < n:
        c = text[i]
        if text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j < 0 else j
            continue
        if text.startswith("/*", i):
            i = text.index("*/", i) + 2
            continue
        if c == '"' or (c == "b" and i + 1 < n and text[i + 1] == '"' and not text[i - 1].isalnum()):
            i += 2 if c == "b" else 1
            while text[i] != '"':
                i += 2 if text[i] == "\\" else 1
            i += 1
            continue
        if c == "'" and re.match(r"'(\\.[^']*|[^\\'])'", text[i:i + 12]):
            i += re.match(r"'(\\.[^']*|[^\\'])'", text[i:i + 12]).end()
            continue
        if depth == 0 and text.startswith("#![", i):
            # an inner attribute is an item of its own (never glued to the next one)
            j, d = i + 2, 0
            while True:
                d += text[j] == "["
                d -= text[j] == "]"
                j += 1
                if d == 0:
                    break
            if text[start:i].strip():
                items.append(text[start:i].strip())
            items.append(text[i:j])
            start = i = j
            continue
        if c in "{([":
            depth += 1
        elif c in "})]":
            depth -= 1
            if depth == 0 and c == "}":
                # an item ends at its closing brace unless a `;` or `else` follows on the line
                rest = text[i + 1:text.find("\n", i + 1) if text.find("\n", i + 1) >= 0 else n]
                if not rest.strip().startswith((";", ",", ")", "else")):
                    items.append(text[start:i + 1].strip())
                    start = i + 1
        elif c == ";" and depth == 0:
            items.append(text[start:i + 1].strip())
            start = i + 1
        elif c == "]" and depth == 0:
            pass
        i += 1
    tail = text[start:].strip()
    if tail:
        items.append(tail)
    # attributes stay with their item: an item that is only attributes is glued to the next one
    out, pend = [], ""
    for it in items:
        if re.fullmatch(r"(#!?\[[^\n]*\]\s*)+", it):
            pend += it + "\n"
        else:
            out.append(pend + it)
            pend = ""
    return out


def strip_attrs(it):
    """The item without its leading #[...] attributes (multi-line ones too)."""
    t = it.strip()
    while t.startswith("#[") or t.startswith("#!["):
        j, d = t.index("["), 0
        while True:
            d += t[j] == "["
            d -= t[j] == "]"
            j += 1
            if d == 0:
                break
        t = t[j:].lstrip()
    return t


def item_name(it):
    body = strip_attrs(it)
    m = re.match(r"(?:pub(?:\([^)]*\))? )?(?:unsafe )?(?:extern \"\w+\" )?fn (\w+)", body)
    if m:
        return "fn", m.group(1)
    m = re.match(r"(?:pub )?(?:static|const) (?:mut )?(\w+)", body)
    if m:
        return "static", m.group(1)
    m = re.match(r"(?:pub )?(?:type|struct|union|enum) (\w+)", body)
    if m:
        return "type", m.group(1)
    if re.match(r"(?:unsafe )?extern \"\w+\" \{", body):
        return "extern", None
    if it.strip().startswith("#!["):
        return "inner", None
    if body.startswith("use "):
        return "use", None
    return "other", None


def fn_signature(it):
    """(name, params text, ret text) of a fn item or an extern fn declaration."""
    m = re.search(r"fn (\w+)\s*\((.*?)\)\s*(?:->\s*([^{;]+?))?\s*[{;]", it, re.S)
    if not m:
        return None
    return m.group(1), m.group(2), (m.group(3) or "()").strip()


def split_params(params):
    out, depth, cur = [], 0, ""
    for c in params:
        if c in "(<[":
            depth += 1
        elif c in ")>]":
            depth -= 1
        if c == "," and depth == 0:
            out.append(cur.strip())
            cur = ""
        else:
            cur += c
    if cur.strip():
        out.append(cur.strip())
    return out


# ---------------------------------------------------------------- Wine's spec files

def spec_exports(path):
    """{name: (convention, impl name or None, forward or None)} of a Wine .spec file."""
    out = {}
    for line in open(path, errors="replace"):
        line = line.split("#", 1)[0].strip()
        m = re.match(r"(?:@|\d+)\s+(\w+)\s+((?:-\S+\s+)*)(\w+)(?:\(([^)]*)\))?\s*(\S+)?", line)
        if not m:
            continue
        conv, _, name, _, target = m.groups()
        if conv in ("stub", "extern"):
            out[name] = (conv, None, None)
            continue
        fwd = target if target and "." in target else None
        impl = target if target and "." not in target else None
        out[name] = (conv, impl, fwd)
    return out


def import_map(src_root):
    m = {}
    for dll in (*CRT_SPECS, *SPEC_DLLS):  # CRT first: ntdll also exports sprintf, memcpy, ...
        p = os.path.join(src_root, "dlls", dll, f"{dll}.spec")
        if not os.path.isfile(p):
            continue
        for name, (conv, _, _) in spec_exports(p).items():
            m.setdefault(name, (dll, conv))
    return m


# ---------------------------------------------------------------- the rules

def c_layouts(face_dir):
    """{record name: (sizeof, align)} of the unit's named records, from clang's record layout dump
    of the face's preprocessed unit (the ABI truth the translation must match)."""
    pre = [f for f in os.listdir(face_dir) if f.endswith(".i.c")]
    if len(pre) != 1:
        return {}
    r = subprocess.run([f"{translate.LLVM}/bin/clang", f"--target={translate.FACES[os.path.basename(face_dir)][0]}",
                        "-nostdinc", "-Wno-everything", "-fsyntax-only", "-Xclang", "-fdump-record-layouts",
                        os.path.join(face_dir, pre[0])], capture_output=True, text=True)
    out, name = {}, None
    for line in r.stdout.splitlines():
        if line.startswith("*** Dumping AST Record Layout"):
            name = None
            continue
        m = re.match(r"\s+0 \| (?:(?:struct|union) )?([A-Za-z_]\w*)$", line)
        if name is None and m:
            name = m.group(1)
            continue
        if name is None and re.match(r"\s+0 \| ", line):
            name = ""  # nested or unnamed: no Rust name to check
            continue
        m = re.match(r"\s+\| \[sizeof=(\d+), (?:dsize=\d+, )?align=(\d+)", line)
        if m and name:
            out[name] = (int(m.group(1)), int(m.group(2)))
            name = ""
    return out


def layout_asserts(text, layouts):
    """R8: a compile-time size and alignment check per record the translation defines."""
    names = sorted(set(re.findall(r"^pub (?:struct|union) (\w+)", text, re.M)) & set(layouts))
    rows = [f"    assert!(::core::mem::size_of::<{n}>() == {layouts[n][0]} && "
            f"::core::mem::align_of::<{n}>() == {layouts[n][1]});" for n in names]
    if not rows:
        return text, 0
    return text + ("\n// R8: the C layouts (clang's record layout dump of this face's unit)\nconst _: () = {\n"
                   + "\n".join(rows) + "\n};\n"), len(rows)


def inherit_pack(text):
    """R9: C2Rust drops #pragma pack on an anonymous record nested in a packed one (snmp.h's AsnAny
    union under pack(4): 16 bytes in Rust, 12 in C on i386); the nested record gets its parent's."""
    n = 0
    while True:
        changed = False
        for m in re.finditer(r"#\[repr\(C, packed\((\d+)\)\)\]\npub (?:struct|union) \w+ \{(.*?)\n\}", text, re.S):
            for child in set(re.findall(r":\s*(C2Rust_Unnamed\w*)", m.group(2))):
                pat = "#[repr(C)]\npub union " + child + " {", "#[repr(C)]\npub struct " + child + " {"
                for pt in pat:
                    if pt in text:
                        text = text.replace(pt, pt.replace("#[repr(C)]", f"#[repr(C, packed({m.group(1)}))]"))
                        n += 1
                        changed = True
        if not changed:
            return text, n

def fix_abi(text, names, typedefs):
    """R4: extern "C" -> extern "system" for stdcall functions (definitions, declarations) and for
    function-pointer typedefs."""
    for nm in names:
        text = re.sub(r'extern "C" fn ' + re.escape(nm) + r"\b", f'extern "system" fn {nm}', text)
    for td in typedefs:
        text = re.sub(r"(pub type " + re.escape(td) + r' = [^;]*?)extern "C" fn', r'\1extern "system" fn', text)
    # a stdcall function taken as a value (`LZRead as unsafe extern "C" fn(..)`, into a function-local
    # stdcall typedef C2Rust spells inline): every anonymous fn type of that statement is stdcall
    sys_names = set(names)
    spans = []
    for m in re.finditer(r'(?<![\w:])(\w+) as (?:unsafe )?extern "C" fn\(', text):
        if m.group(1) in sys_names:
            a = max(text.rfind(c, 0, m.start()) for c in ";{}") + 1
            b = text.find(";", m.end())
            spans.append((a, b if b >= 0 else len(text)))
    for a, b in sorted(set(spans), reverse=True):
        text = text[:a] + text[a:b].replace('extern "C" fn(', 'extern "system" fn(') + text[b:]
    return text


def process_face(unit, face, src_text, abi, imports, report, known_variadic=None, layouts=None):
    items = split_items(src_text)
    keep, decls, opaque, dropped = [], [], [], {}
    for it in items:
        kind, name = item_name(it)
        if kind == "inner" or it.strip() == "use ::core::arch::asm;":
            continue
        if kind == "extern":
            body = it[it.index("{") + 1:it.rindex("}")]
            for d in split_items(body):
                d = d.strip()
                m = re.match(r"pub type (\w+);", d)
                if m:
                    opaque.append(m.group(1))
                    report["R2"] += 1
                elif d:
                    decls.append(d)
            continue
        if kind == "fn":
            sig = fn_signature(it)
            if sig and ("..." in sig[1] or "VaList" in sig[1] or "va_list" in sig[1]):
                dropped[name] = sig
                report["R3"] += 1
                continue
        it = re.sub(r"#\[(unsafe\()?no_mangle\)?\]\s*\n?", "", it)
        keep.append(it)
    body = "\n".join(keep)
    # R3: CRT inline variadics still called -> msvcrt imports. C2Rust leaves some out entirely
    # (ARM64EC's sprintf, an ms_va_list variadic: neither defined nor declared), so a variadic
    # dropped on another face counts too.
    crt_var = []
    declared = {fn_signature(d)[0] for d in decls if fn_signature(d)}
    defined = {item_name(it)[1] for it in keep if item_name(it)[0] == "fn"}
    for name, sig in (known_variadic or {}).items():
        if name not in dropped and name not in declared and name not in defined:
            dropped[name] = sig
    for name, (nm, params, ret) in sorted(dropped.items()):
        if re.search(r"\b" + re.escape(name) + r"\s*\(", body):
            if name not in imports or imports[name][0] not in CRT_SPECS:
                die(f"{unit} {face}: dropped variadic {name} is still called and is no CRT export")
            ps = [re.sub(r"^mut ", "", p) for p in split_params(params) if not p.endswith("...") and "VaList" not in p]
            ps = [p if not p.startswith("mut ") else p[4:] for p in ps]
            tys = ", ".join(p.split(":", 1)[1].strip() for p in ps)
            crt_var.append(
                f"/// msvcrt's `{name}` (variadic: called through a pointer, see vmmate_modrt::crt::msvcrt).\n"
                f"#[inline]\nunsafe fn c2r_crt_{name}() -> unsafe extern \"C\" fn({tys}, ...) -> {ret} {{\n"
                f"    static SLOT: ::core::sync::atomic::AtomicUsize = ::core::sync::atomic::AtomicUsize::new(0);\n"
                f"    let p = vmmate_modrt::crt::msvcrt(&SLOT, b\"{name}\\0\");\n"
                f"    if p == 0 {{\n        ::std::process::abort();\n    }}\n"
                f"    ::core::mem::transmute::<usize, unsafe extern \"C\" fn({tys}, ...) -> {ret}>(p)\n}}")
            body = re.sub(r"(?<![\w:])" + re.escape(name) + r"\s*\(", f"(c2r_crt_{name}())(", body)
    # R5: imports by DLL
    groups, local = {}, []
    for d in decls:
        sig = fn_signature(d)
        if not sig:
            groups.setdefault(("", "C"), []).append("    " + d)
            continue
        name = sig[0]
        if name == "NtCurrentTeb":  # R0: translate.py made Wine's inline an extern
            local.append(f"#[inline]\nunsafe fn NtCurrentTeb() -> {sig[2]} {{\n    vmmate_modrt::crt::teb().cast()\n}}")
            report["R5"] += 1
            continue
        if name in CRT_ALLOC:
            ps = split_params(sig[1])
            args = ", ".join(p.split(":")[0].strip() + " as _" for p in ps)
            ps2 = ", ".join(("a" + str(k) if p.split(":")[0].strip() == "_" else p.split(":")[0].strip())
                            + ":" + p.split(":", 1)[1] for k, p in enumerate(ps))
            args = ", ".join(("a" + str(k) if p.split(":")[0].strip() == "_" else p.split(":")[0].strip()) + " as _"
                             for k, p in enumerate(ps))
            local.append(f"#[inline]\nunsafe fn {name}({ps2}) -> {sig[2]} {{\n"
                         f"    vmmate_modrt::crt::{name}({args}) as _\n}}" if sig[2] != "()" else
                         f"#[inline]\nunsafe fn {name}({ps2}) {{\n    vmmate_modrt::crt::{name}({args})\n}}")
            report["R5"] += 1
            continue
        dll, conv = imports.get(name, ("", "cdecl"))
        if dll in CRT_SPECS:
            dll = ""  # the C runtime the Rust target links (stateless functions only: see CRT_ALLOC)
        abi_kind = "system" if name in abi["functions"] else "C"
        d2 = d if d.startswith("pub ") or d.startswith("unsafe ") else d
        d2 = re.sub(r"^unsafe fn", "fn", d2)
        d2 = re.sub(r"^pub unsafe fn", "pub fn", d2)
        groups.setdefault((dll, abi_kind), []).append("    " + d2)
        if not dll and abi_kind == "system":
            report["unresolved"].append(name)
    out = [header(unit, face)]
    out += [f"#[repr(C)]\npub struct {o} {{\n    _opaque: [u8; 0],\n}}" for o in opaque]
    for (dll, k), ds in sorted(groups.items()):
        link = f'#[link(name = "{dll}")]\n' if dll else ""
        out.append(f'{link}unsafe extern "{k}" {{\n' + "\n".join(ds) + "\n}")
    out += crt_var
    out += local
    out.append(body)
    if "asm!(" in body:
        out.insert(1, "use ::core::arch::asm;")
    text = "\n".join(out) + "\n"
    n0 = len(re.findall(r'extern "system"', text))
    text = fix_abi(text, abi["functions"], abi["typedefs"])
    text, n9 = inherit_pack(text)
    report["R9"] = report.get("R9", 0) + n9
    text, n8 = layout_asserts(text, layouts or {})
    report["R8"] = report.get("R8", 0) + n8
    for crate_ref in ("c2rust_bitfields", "::libc::", "f128::", "c2rust_asm_casts"):
        if crate_ref in text:  # the crate depends on vmmate-modrt only: a new support crate is a design call
            die(f"{unit} {face}: the translation needs {crate_ref.strip(':')} (see the design note, failure class F4)")
    report["R4"] += len(re.findall(r'extern "system"', text)) - n0
    return text, dropped


def header(unit, face):
    src_rel = translate.UNITS[unit][0]
    c = open(os.path.join(translate.WSRC, src_rel), errors="replace").read()
    notice = []
    for m in re.finditer(r"/\*(.*?)\*/", c[:6000], re.S):
        if "Copyright" in m.group(1) or "copyright" in m.group(1):
            notice.append(m.group(1))
    lines = []
    for blk in notice:
        for ln in blk.strip("\n").splitlines():
            ln = re.sub(r"^\s?\*\s?", "", ln.rstrip())
            lines.append(("// " + ln).rstrip())
    allows = ",\n".join(f'    {a}' for a, _ in ALLOWS)
    reasons = "; ".join(sorted({r for _, r in ALLOWS}))
    return (f"// SPDX-License-Identifier: LGPL-2.1-or-later\n"
            f"// GENERATED by scripts/c2rust/translate.py + postprocess.py {unit} (face {face}) from Wine's\n"
            f"// {src_rel} ({sha256(os.path.join(translate.WSRC, src_rel))[:16]}), C2Rust {C2RUST_REV}:\n"
            f"// regenerate, never edit by hand. Wine's notice:\n//\n" + "\n".join(lines) + "\n"
            f"#![allow(\n{allows},\n    reason = \"{reasons}\"\n)]\n")


C2RUST_REV = "ac687698b6"


def sha256(p):
    import hashlib
    return hashlib.sha256(open(p, "rb").read()).hexdigest()


# Wine's resource compiler, copied out of the reference build (Wine 11.0's tools/wrc; never run there)
WRC = os.path.join(HOME, ".vmmate/work/c2rust/tools/wrc")


def compile_resources(module, crate):
    """R10: the module's resources (Wine's dlls/<module>/*.rc: string tables, version) are compiled
    into crate/res/<name>.res, which the crate's build.rs links into every face: the translated code
    loads them from its own module handle (iccvid's LoadStringW(hModule, IDS_NAME) in ICM_GETINFO)."""
    d = os.path.join(translate.WSRC, "dlls", module)
    rcs = sorted(f for f in os.listdir(d) if f.endswith(".rc"))
    os.makedirs(os.path.join(crate, "res"), exist_ok=True)
    for rc in rcs:
        w = translate.WSRC
        subprocess.run([WRC, "-o", os.path.join(crate, "res", rc[:-3] + ".res"), "--nostdinc", f"-I{w}/include",
                        f"-I{w}/build/include", f"-I{d}", "-D__WINESRC__", os.path.join(d, rc)], check=True)
        # GNU ld (the i686-pc-windows-gnu linker) takes no .res: a COFF object for that face
        subprocess.run([f"{translate.LLVM}/bin/llvm-cvtres", "/machine:x86", "/timestamp:0", "/out:" +
                        os.path.join(crate, "res", rc[:-3] + ".x86.o"), os.path.join(crate, "res", rc[:-3] + ".res")],
                       check=True, capture_output=True)
    return len(rcs)


def gen_lib(unit, module, faces, defs, dropped_all, attach):
    spec = spec_exports(os.path.join(translate.WSRC, translate.UNITS[unit][2]))
    rows, served, kept = [], [], []
    for name, (conv, impl, fwd) in spec.items():
        target = impl or name
        if fwd:  # a forwarding module (lz32 -> kernel32): the implementation name in the target's spec
            fdll, fname = fwd.split(".", 1)
            fspec = os.path.join(translate.REF_SRC, "dlls", fdll, f"{fdll}.spec")
            fent = spec_exports(fspec).get(fname) if os.path.isfile(fspec) else None
            target = (fent and fent[1]) or fname
        if conv not in ("stdcall", "cdecl") or fwd and target not in defs:
            if conv == "varargs" or target in dropped_all:
                kept.append(f"{name} (variadic: Wine's)")
            continue
        if target not in defs:
            kept.append(f"{name} (no translated definition)")
            continue
        params, ret = defs[target]
        ps = []
        for k, p in enumerate(split_params(params)):
            nm, ty = p.split(":", 1)
            nm = nm.replace("mut ", "").strip()
            nm = f"a{k}"  # the C names are not snake case (and may be Rust keywords)
            ps.append((nm, ty.strip()))
        served.append(name)
        sig = ", ".join(f"{n}: {t}" for n, t in ps)
        rows.append((name, target, sig, ", ".join(n for n, _ in ps), ret))
    exp = "\n".join(f"    fn {n}({s}) -> {r}\n        => imp::{n};" for n, _, s, _, r in rows)
    imps = "\n\n".join(
        f"    pub unsafe fn {n}({s}) -> Option<{r}> {{\n"
        f"        // SAFETY: the export's contract, passed on unchanged to the translated function.\n"
        + (f"        Some(unsafe {{ c2r::{t}({a}) }})\n    }}" if r != "()" else
           f"        unsafe {{ c2r::{t}({a}) }};\n        Some(())\n    }}") for n, t, s, a, r in rows)
    mods = "\n".join(f'#[cfg(all(windows, {FACE_CFG[f]}))]\n#[path = "c2r_{f}.rs"]\nmod c2r;' for f in faces)
    att = ""
    att_line = ""
    if attach:
        att_line = ", attach dll_main"
        att = ("\n/// The translated Wine DllMain (its process-attach work), called from the module's DllMain.\n"
               "///\n/// # Safety\n/// The loader's DllMain arguments.\n"
               "unsafe fn dll_main(h: *mut core::ffi::c_void, reason: u32, r: *mut core::ffi::c_void) -> i32 {\n"
               "    // SAFETY: the loader's arguments, as Wine's DllMain gets them.\n"
               "    unsafe { c2r::DllMain(h.cast(), reason as _, r.cast()) as i32 }\n}\n")
    doc = (f"//! vmmate's {module}.dll as a C2Rust translation of Wine's `{translate.UNITS[unit][0]}` (lane\n"
           f"//! c2rust-pilot, docs/designs/c2rust-pilot.md). GENERATED by `scripts/c2rust/postprocess.py {unit}`:\n"
           f"//! regenerate, never edit by hand. Served by the translation: {', '.join(served)}.\n"
           f"//! Wine's (forwarded to `{module}_wine.dll`): {'; '.join(kept) or 'none'}; every other export of Wine's\n"
           f"//! table. Every served export obeys `VMMATE_{module.upper()}_WINE` (kill switch) and\n"
           f"//! `VMMATE_MODSTATS` (crates/vmmate-modrt).\n")
    return (f"// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-{module}/LICENSE)\n{doc}\n"
            f"#![cfg_attr(not(windows), allow(unused, reason = \"the module exists on Windows targets only\"))]\n\n"
            f"{mods}\n\n"
            f"#[cfg(windows)]\n#[allow(unused_imports, reason = \"the export table names the translation's C types\")]\nuse c2r::*;\n\n"
            f"#[cfg(windows)]\nvmmate_modrt::exports! {{\n    module {module.upper()} = \"{module}\"{att_line};\n{exp}\n}}\n"
            f"{('#[cfg(windows)]' + att) if att else ''}\n"
            f"#[cfg(windows)]\n#[allow(non_snake_case, reason = \"Windows export names\")]\nmod imp {{\n    #[allow(unused_imports, reason = \"the translation's C types\")]\n    use super::c2r::{{self, *}};\n\n{imps}\n}}\n")


def main():
    a = sys.argv[1:]
    if a and a[0] == "--selftest":
        return selftest()
    if not a or a[0] not in translate.UNITS:
        sys.exit(__doc__)
    unit = a[0]
    module = translate.UNITS[unit][1]
    opt = lambda n, d=None: a[a.index(n) + 1] if n in a else d  # noqa: E731
    out_dir = os.path.expanduser(opt("--out-dir", os.path.join(HOME, ".vmmate/work/c2rust/out", unit)))
    crate = opt("--crate", os.path.join(ROOT, "crates", f"vmmate-{module}"))
    faces = opt("--faces", "aarch64,arm64ec,i386").split(",")
    abi = json.load(open(os.path.join(out_dir, "abi.json")))
    imports = import_map(translate.REF_SRC)
    report = {"R2": 0, "R3": 0, "R4": 0, "R5": 0, "unresolved": []}
    defs, dropped_all, attach, known_variadic = None, set(), False, {}
    spec_names = set()
    for name, (conv, impl, fwd) in spec_exports(os.path.join(translate.WSRC, translate.UNITS[unit][2])).items():
        spec_names.add(impl or (fwd.split(".", 1)[1] if fwd else name))
        if fwd:  # a forwarder's implementation name (CopyLZFile -> LZCopy)
            fdll, fname = fwd.split(".", 1)
            fspec = os.path.join(translate.REF_SRC, "dlls", fdll, f"{fdll}.spec")
            fent = spec_exports(fspec).get(fname) if os.path.isfile(fspec) else None
            spec_names.add((fent and fent[1]) or fname)
    for face in faces:
        srcs = [f for f in os.listdir(os.path.join(out_dir, face, "src")) if f.endswith(".rs")]
        if len(srcs) != 1:
            die(f"{unit} {face}: expected one translated file, found {srcs}")
        text, dropped = process_face(unit, face, open(os.path.join(out_dir, face, "src", srcs[0])).read(), abi,
                                     imports, report, known_variadic, c_layouts(os.path.join(out_dir, face)))
        known_variadic.update(dropped)
        dropped_all |= set(dropped)
        os.makedirs(os.path.join(crate, "src"), exist_ok=True)
        open(os.path.join(crate, "src", f"c2r_{face}.rs"), "w").write(text)
        fdefs = {}
        for it in split_items(text):
            k, n = item_name(it)
            if k == "fn":
                s = fn_signature(it)
                if s:
                    fdefs[n] = (s[1], s[2])
        attach = attach or "DllMain" in fdefs
        if defs is None:
            defs = fdefs
        else:
            # lib.rs takes the first face's signatures for every face: a spelled-out type that
            # differs (c_ulonglong vs c_uint) would be a wrong ABI on another face
            for n, sig in defs.items():
                if n in fdefs and fdefs[n] != sig and n in spec_names:
                    die(f"{unit} {face}: export {n} has a face-specific signature {fdefs[n]} vs {sig}")
    open(os.path.join(crate, "src", "lib.rs"), "w").write(gen_lib(unit, module, faces, defs, dropped_all, attach))
    report["R10"] = compile_resources(module, crate)
    subprocess.run([os.path.join(HOME, ".cargo/bin/rustfmt"), "--edition", "2024",
                    *[os.path.join(crate, "src", f) for f in ("lib.rs", *[f"c2r_{x}.rs" for x in faces])]])
    report["unresolved"] = sorted(set(report["unresolved"]))
    print(json.dumps({"unit": unit, "rules": report}))


def selftest():
    """Regression cases for the rules (input snippet -> expected property)."""
    fails = 0

    def check(name, cond):
        nonlocal fails
        fails += not cond
        print(f"{'PASS' if cond else 'FAIL'}  {name}")

    t = 'unsafe extern "C" {\n    pub type _TEB;\n    unsafe fn HeapAlloc(_: HANDLE, _: DWORD, _: SIZE_T) -> LPVOID;\n' \
        '    unsafe fn malloc(_: size_t) -> *mut ::core::ffi::c_void;\n    unsafe fn strlen(_: *const c_char) -> size_t;\n}\n' \
        '#[unsafe(no_mangle)]\npub unsafe extern "C" fn Foo(mut x: INT) -> INT {\n    let s = b"}{\\0";\n    return x;\n}\n' \
        '#[inline]\nunsafe extern "C" fn sprintf(mut b: *mut c_char, mut f: *const c_char, mut args: ...) -> c_int {\n    0\n}\n' \
        'unsafe extern "C" fn user() -> c_int {\n    sprintf(0 as _, 0 as _, 1)\n}\n' \
        'pub type _readfun = Option<unsafe extern "C" fn(HFILE, LPVOID, UINT) -> UINT>;\n' \
        'pub type plain = Option<unsafe extern "C" fn(INT) -> INT>;\n'
    items = split_items(t)
    check("R0 splitter: 6 items, a brace inside a byte string does not end an item", len(items) == 6)
    abi = {"functions": ["HeapAlloc", "Foo"], "typedefs": ["_readfun"]}
    imports = {"HeapAlloc": ("kernel32", "stdcall"), "sprintf": ("msvcrt", "varargs"), "strlen": ("ucrtbase", "cdecl")}
    rep = {"R2": 0, "R3": 0, "R4": 0, "R5": 0, "unresolved": []}
    global header
    real_header, header = header, (lambda u, f: "// header\n")
    try:
        out, dropped = process_face("snmpapi", "i386", t, abi, imports, rep)
    finally:
        header = real_header
    check("R2 extern type -> opaque struct", "pub struct _TEB {\n    _opaque: [u8; 0]," in out and "pub type _TEB" not in out)
    check("R3 variadic CRT inline dropped, called through msvcrt's export",
          'unsafe fn c2r_crt_sprintf() -> unsafe extern "C" fn(*mut c_char, *const c_char, ...) -> c_int' in out
          and "(c2r_crt_sprintf())(0 as _" in out and "args: ..." not in out)
    check("R4 stdcall import is system and linked from kernel32",
          '#[link(name = "kernel32")]\nunsafe extern "system" {\n    fn HeapAlloc' in out)
    check("R4 stdcall definition is system", 'unsafe extern "system" fn Foo(' in out)
    t4 = fix_abi('{\n    x = transmute::<Option<unsafe extern "C" fn(INT) -> INT>, F>(Some(\n        LZRead as unsafe extern "C" fn(INT) -> INT,\n    ));\n    y = Some(cfun as unsafe extern "C" fn(INT) -> INT);\n}', ["LZRead"], [])
    check("R4 stdcall function as a value: the statement's fn types are system, others stay C",
          t4.count('extern "system" fn(') == 2 and t4.count('extern "C" fn(') == 1)
    t9, n9 = inherit_pack("#[repr(C, packed(4))]\npub struct AsnAny {\n    pub t: BYTE,\n    pub v: C2Rust_Unnamed_2,\n}\n"
                          "#[repr(C)]\npub union C2Rust_Unnamed_2 {\n    pub n: u64,\n}\n#[repr(C)]\npub union Other {\n    pub n: u64,\n}\n")
    check("R9 nested anonymous record inherits packed(4), others untouched",
          n9 == 1 and "#[repr(C, packed(4))]\npub union C2Rust_Unnamed_2" in t9 and "#[repr(C)]\npub union Other" in t9)
    t8, n8 = layout_asserts("pub struct A {\n}\npub union B {\n}\n", {"A": (12, 4), "C": (1, 1)})
    check("R8 asserts only records the translation defines", n8 == 1 and "size_of::<A>() == 12" in t8)
    check("R4 stdcall typedef is system, others stay C",
          'pub type _readfun = Option<unsafe extern "system" fn' in out and 'pub type plain = Option<unsafe extern "C" fn' in out)
    check("R5 malloc wraps vmmate_modrt::crt", "vmmate_modrt::crt::malloc(" in out and "fn malloc(_:" not in out)
    check("R5 CRT functions link the target's C runtime", 'unsafe extern "C" {\n    fn strlen' in out)
    check("R6 no_mangle dropped", "no_mangle" not in out)
    spec = os.path.join(HOME, ".vmmate/work/c2rust/selftest.spec")
    os.makedirs(os.path.dirname(spec), exist_ok=True)
    open(spec, "w").write("@ stdcall Foo(long)\n@ stub Bar\n@ varargs Baz(long str)\n"
                          "@ stdcall -private DriverProc(long long) X_DriverProc\n@ stdcall Q(long) kernel32.Q\n")
    sp = spec_exports(spec)
    check("R7 spec parse: impl names, stubs, forwards",
          sp["DriverProc"] == ("stdcall", "X_DriverProc", None) and sp["Bar"][0] == "stub"
          and sp["Q"] == ("stdcall", None, "kernel32.Q") and sp["Baz"][0] == "varargs")
    print(f"POSTPROCESS SELFTEST: {fails} failure(s)")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
