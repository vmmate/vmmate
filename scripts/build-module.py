#!/usr/bin/env python3 -I
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Module harness generator (docs/designs/wine-exit.md §5 and §9): builds a partial Rust
replacement of a Windows DLL on every face and the fronts that put it under the system name.

  scripts/build-module.py <module> [--crate CRATE] [--faces aarch64,arm64ec,i386] [--out DIR]
        [--engine WINE.APP] [--no-fallback] [--install PREFIX] [--beside-helpers] [--selftest]
  scripts/build-module.py <module> --linux WINE_BUILD [--crate CRATE] [--faces x86_64,i386] [--llvm DIR]
        [--features F] [--out DIR] [--install PREFIX]

<module> is the Windows module (`version`); the crate (default vmmate-<module>) implements some
of its exports with vmmate_modrt::exports! (crates/vmmate-modrt). Output in DIR (default
target/modules/<module>):
  system32/<module>.dll            ARM64X front: forwarders only. aarch64 view -> vmmate_<m>_arm64.dll,
                                   ARM64EC view (x64 processes) -> vmmate_<m>_ec.dll, for the exports
                                   the crate implements; every other export -> <module>_wine.dll
                                   (or Wine's own forward target, e.g. kernel32.VerLanguageNameW)
  system32/vmmate_<m>_arm64.dll    the crate for aarch64 (aarch64-pc-windows-gnullvm)
  system32/vmmate_<m>_ec.dll       the crate for ARM64EC (arm64ec-pc-windows-msvc, scripts/arm64ec-link.sh)
  system32/<module>_wine.dll       Wine's ARM64X module from the engine (the fallback)
  syswow64/<module>.dll            i386 front, -> vmmate_<m>_x86.dll / <module>_wine.dll
  syswow64/vmmate_<m>_x86.dll      the crate for i386 guests (i686-pc-windows-gnu; translated by
                                   the emulator: the ndll face is a later step, native-dlls.md §2.3)
  syswow64/<module>_wine.dll       Wine's i386 module
  manifest.json                    per face: implemented and forwarded exports, file hashes
The export tables (names, ordinals, Wine's own forwards) are Wine's, read from the engine's
modules (both views of the ARM64X one). A front is linked by llvm-mingw's lld-link alone (no
Wine build tree). An environment loads the set with DllOverrides `<module>=native,builtin`
(`--install PREFIX` copies the files; the override is the caller's: scripts/module-harness.py).
Every implemented export obeys VMMATE_<MODULE>_WINE (kill switches), VMMATE_<MODULE>_VERIFY and
VMMATE_MODSTATS (crates/vmmate-modrt).

No-fallback mode (`fallback = false` in the crate's [package.metadata.vmmate-module]; lane
offreg-rs; --no-fallback is accepted only as a confirmation on such a crate, and the build is
refused when the engine has lib/wine/*/<module>.dll): a module Wine does not have (offreg). The export tables are the crate's own (every
face must export the same names; ordinals 1..N by name), the fronts forward everything to the
Rust builds, no <module>_wine.dll is installed and no engine is needed. The extra face x86_64
(x86_64-pc-windows-gnu) is allowed in this mode only: x64/<module>.dll, the crate itself as a
standalone DLL (for Windows-side checks; never installed into an engine). A module of vmmate's own
(`vmmate_marta`, `vmmate_ndrtl`, `vmmate_cosec`: Rust DLLs that Wine glue loads by name) keeps its name in its
implementations (`vmmate_marta_arm64.dll`) and exports its `<module>_*` names. --beside-helpers (no-fallback sets
with all three faces) also copies the set beside the helpers, where scripts/package.sh ships it and the controller
installs it from (crates/vmmate/src/comcompat.rs): system32's files into target/aarch64-pc-windows-gnullvm/release,
syswow64's into target/i686-pc-windows-gnu/release, each front as <module>_arm64x.dll / <module>_i386.dll.

Linux mode (`--linux WINE_BUILD`, scripts/face-wine-tests.py): no engine, no llvm-mingw.
The faces are x86_64 (x86_64-pc-windows-gnu, front in system32) and i386 (i686-pc-windows-gnu, front in
syswow64), the export tables and <module>_wine.dll come from a Linux Wine build tree
(scripts/wine-linux-build.sh: WINE_BUILD/dlls/<module>/<arch>-windows/<module>.dll), the crates link with
mingw-w64 and the fronts with lld-link from the Linux build of the Mac's pinned llvm-mingw (`--llvm DIR`,
default `scripts/wine-linux-build.sh --print-llvm`; LLD 23+, the i386 front exactly as on the Mac).
Ubuntu's i686 mingw-w64 unwinds with DWARF, so its libgcc_eh also defines the _Unwind_Resume stub
vmmate-modrt gives every i386 module; the i386 link keeps the crate's (--allow-multiple-definition),
as the Mac's SJLJ toolchain does. A test set for Linux Wine, never shipped.
"""
import bisect
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TGT = os.environ.get("CARGO_TARGET_DIR") or os.path.join(ROOT, "target")
CARGO = os.path.expanduser("~/.cargo/bin/cargo")
FACES = {  # face -> (rust triple, impl suffix, Wine's lib/wine dir, front dir)
    "aarch64": ("aarch64-pc-windows-gnullvm", "arm64", "aarch64-windows", "system32"),
    "arm64ec": ("arm64ec-pc-windows-msvc", "ec", "aarch64-windows", "system32"),
    "i386": ("i686-pc-windows-gnu", "x86", "i386-windows", "syswow64"),
    # --no-fallback only: a standalone x64 DLL (no front, no Wine table)
    "x86_64": ("x86_64-pc-windows-gnu", "x64", None, "x64"),
}
# --linux faces: (rust triple, impl suffix, the Wine build's PE dir, front dir)
LINUX_FACES = {
    "x86_64": ("x86_64-pc-windows-gnu", "x64", "x86_64-windows", "system32"),
    "i386": ("i686-pc-windows-gnu", "x86", "i386-windows", "syswow64"),
}
MACHINES = {"aarch64": "IMAGE_FILE_MACHINE_ARM64", "arm64ec": "IMAGE_FILE_MACHINE_ARM64EC",
            "i386": "IMAGE_FILE_MACHINE_I386", "x86_64": "IMAGE_FILE_MACHINE_AMD64"}


# what every module built on vmmate-modrt exports besides its own (not in Wine's table)
RUNTIME_EXPORTS = ("DllMain", "_Unwind_Resume")


# Modules a Rust build imports itself: Rust's std links the C runtime through the API sets
# (api-ms-win-crt-*), which resolve to ucrtbase.dll, i.e. the front of a replaced ucrtbase and
# so the implementation DLL itself. Those imports are pointed at Wine's copy instead.
SELF_IMPORTING = {"ucrtbase": ("api-ms-win-crt-", "ucrtbase.dll")}


# The DLLs whose imports reach a module's front, so an implementation importing one of its own served
# exports from them would call itself: the module itself and the API and extension sets
# (api-ms-win-*, ext-ms-win-*) always; for kernelbase also kernel32, whose exports forward to
# kernelbase. build() refuses such an implementation; a forwarded (unserved) import is fine, it
# reaches Wine's copy.
SELF_REACHING = {"kernelbase": ("kernel32.dll",)}

# Modules whose implementation crate is not vmmate-<module>
CRATES = {"vmmate_marta": "vmmate-marta", "vmmate_ndrtl": "vmmate-ndrtl",
          "vmmate_msiref": "vmmate-msiref",
          "vmmate_cosec": "vmmate-cosec", "vmmate_inputpane": "vmmate-inputpane", "vmmate_speech": "vmmate-speech",
          "vmmate_faudio": "vmmate-faudio", "vmmate_kbdus": "vmmate-kbdus"}


def impl_name(module, suffix):
    """A face's implementation DLL (no .dll): vmmate_<module>_<suffix>, or <module>_<suffix> for a module of vmmate's
    own whose name already says so (vmmate_marta: vmmate_marta_arm64)."""
    return f"{module}_{suffix}" if module.startswith("vmmate_") else f"vmmate_{module}_{suffix}"


def own_export(module, name):
    """Whether `name` is one of the crate's own exports: not the runtime's, and no vmmate_* name except, for a module
    of vmmate's own (vmmate_marta), the names under its prefix (vmmate_marta_version), which are its whole table."""
    return name not in RUNTIME_EXPORTS and (not name.startswith("vmmate_") or
                                            (module.startswith("vmmate_") and name.startswith(f"{module}_")))


# --beside-helpers (no-fallback sets the controller installs itself, crates/vmmate/src/comcompat.rs): each directory's
# files go beside the helper scripts/package.sh ships for it (WIN_A64, WIN_X86), the front under <module>_<name>.dll
BESIDE_HELPERS = {"system32": ("aarch64-pc-windows-gnullvm", "arm64x"), "syswow64": ("i686-pc-windows-gnu", "i386")}


def parse_imports(text):
    """[(dll, symbol)] from llvm-readobj --coff-imports."""
    out, dll = [], None
    for line in text.splitlines():
        m = re.match(r"^\s+Name: (\S+)$", line)
        if m:
            dll = m.group(1).lower()
            continue
        m = re.match(r"^\s+Symbol: (\S+)", line)
        if m and dll:
            out.append((dll, m.group(1)))
    return out


def self_imports(module, imports, implemented):
    """The imports of an implementation that would reach its own served exports."""
    reach = (f"{module}.dll", "api-ms-win-", "ext-ms-win-", *SELF_REACHING.get(module, ()))
    return sorted(f"{d}!{s}" for d, s in imports if d.startswith(reach) and undecorate(s) in implemented)


def retarget_imports(mingw, path, prefixes, target):
    """Rename, in place, every imported DLL name of `path` starting with one of `prefixes` to
    `target` (NUL-padded: the import directory points at the strings, which keep their length)."""
    names = re.findall(r"^\s+Name: (\S+\.dll)$", readobj(mingw, "--coff-imports", path), re.M | re.I)
    data = bytearray(open(path, "rb").read())
    done = 0
    for n in sorted(set(names)):
        if not n.lower().startswith(prefixes):
            continue
        old = n.encode() + b"\0"
        if len(target) > len(n):
            die(f"{path}: import {n} is shorter than {target}")
        if data.count(old) != 1:
            die(f"{path}: import name {n} found {data.count(old)} times")
        at = data.find(old)
        data[at:at + len(old)] = target.encode().ljust(len(old), b"\0")
        done += 1
    with open(path, "wb") as f:
        f.write(data)
    left = [n for n in re.findall(r"^\s+Name: (\S+\.dll)$", readobj(mingw, "--coff-imports", path), re.M | re.I)
            if n.lower().startswith(prefixes)]
    if left:
        die(f"{path}: still imports {', '.join(left)}")
    return done


def die(msg):
    sys.exit(f"build-module: {msg}")


def mingw_bin():
    try:
        out = subprocess.run([os.path.join(ROOT, "engine/install-llvm-mingw.sh"), "--verify"],
                             capture_output=True, text=True, check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        die("no verified llvm-mingw (engine/install-llvm-mingw.sh)")
    return out.splitlines()[-1]


def llvm_bin(given=None):
    """--linux: the bin directory of the Linux build of the Mac's pinned llvm-mingw (scripts/wine-linux-build.sh
    unpacks it). LLVM 23 or newer: older lld-link (Ubuntu's 18 and 20) mangles an i386 .def forward target
    to "_<dll>.<name>", which no loader resolves."""
    d = given or subprocess.run([os.path.join(ROOT, "scripts", "wine-linux-build.sh"), "--print-llvm"],
                                capture_output=True, text=True).stdout.strip()
    tools = ("llvm-readobj", "llvm-objdump", "lld-link", "x86_64-w64-mingw32-clang", "i686-w64-mingw32-clang")
    if not d or not all(os.path.isfile(os.path.join(d, t)) for t in tools):
        die(f"--linux needs llvm-mingw's {', '.join(tools)} in {d or '?'} (scripts/wine-linux-build.sh, or --llvm DIR)")
    v = subprocess.run([os.path.join(d, "lld-link"), "--version"], capture_output=True, text=True).stdout
    m = re.search(r"LLD (\d+)\.", v)
    if not m or int(m.group(1)) < 23:
        die(f"{d}/lld-link is not LLD 23 or newer ({v.strip()[:60]}): it mangles i386 forward targets")
    return d


def find_engine():
    """The engine whose export tables a module follows: VMMATE_GATE_ENGINE (the train gate's engine, a folder name in
    ~/.vmmate/engines) alone when it is set, else the reference engine, else the dev one; None without one."""
    gate = os.environ.get("VMMATE_GATE_ENGINE")
    for n in (gate,) if gate else ("wine-arm64x-wow-ref1", "wine-arm64x-wow-dev"):
        p = os.path.expanduser(f"~/.vmmate/engines/{n}/Wine.app")
        if os.path.isdir(p):
            return p
    if gate:
        die(f"VMMATE_GATE_ENGINE={gate}: no {p}")
    return None


def default_engine():
    return find_engine() or die("no native engine (set --engine or VMMATE_WINE_APP)")


def parse_exports(text):
    """llvm-readobj --coff-exports output -> {view: [(ordinal, name, forward)]}, views 'native'
    (the image's own table; aarch64 for ARM64X) and 'ec' (an ARM64X image's HybridObject)."""
    views, cur, entry = {"native": []}, "native", None
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("HybridObject"):
            cur = "ec"
            views[cur] = []
        elif s.startswith("Ordinal:"):
            entry = [int(s.split(":", 1)[1]), "", None]
            views[cur].append(entry)
        elif s.startswith("Name:") and entry is not None:
            entry[1] = s.split(":", 1)[1].strip()
        elif s.startswith("ForwardedTo:") and entry is not None:
            entry[2] = s.split(":", 1)[1].strip()
    return {v: [tuple(e) for e in es] for v, es in views.items()}


def undecorate(name):
    """`_Name@8` / `Name@8` (i386 stdcall) -> `Name`."""
    return re.sub(r"@\d+$", "", name[1:] if name.startswith("_") and "@" in name else name)


def readobj(mingw, *args):
    return subprocess.run([os.path.join(mingw, "llvm-readobj"), *args], capture_output=True, text=True,
                          check=True).stdout


# Modules that export C library names (memset, memcpy, strlen, wcslen, ...): built without LLVM's
# loop-idiom pass, which turns plain loops into calls to those names, i.e. into our own exports.
# The flag goes to every crate of the build; #![no_builtins] would do it
# per crate but drops the crate from the fat LTO (undefined symbols at link).
NO_LOOP_IDIOM = ("msvcrt", "ucrtbase", "msvcr100", "msvcr110", "msvcr120", "vcruntime140")


def machine(mingw, path):
    m = re.search(r"Machine: (IMAGE_FILE_MACHINE_\w+)", readobj(mingw, "--file-headers", path))
    return m.group(1) if m else None


def build_impl(mingw, crate, face, module=None, linux=None, features=None):
    """linux: the --linux mode's Wine build tree (None on the Mac)."""
    triple = (LINUX_FACES if linux else FACES)[face][0]
    env = dict(os.environ)
    if module:  # a crate serving several modules picks the export list by it (vmmate-xinput's build.rs)
        env["VMMATE_BUILD_MODULE"] = module
    if face == "aarch64":  # gnullvm links with llvm-mingw's driver; i686-pc-windows-gnu keeps mingw-w64's gcc
        env["PATH"] = f"{mingw}:{os.environ.get('PATH', '/usr/bin:/bin')}"
    env.setdefault("CARGO_BUILD_JOBS", "4")
    extra = []
    if module in NO_LOOP_IDIOM:
        # every crate of the build (pre-LTO and LTO): added to .cargo/config.toml's target rustflags
        extra = ["--config", f'target.{triple}.rustflags=["-C", "llvm-args=-disable-loop-idiom-all"]']
    if features:  # --linux only: test-build features (vmmate-bcrypt's serve-x86)
        extra += ["--features", features]
    rargs = []
    if linux and face == "i386":
        # Ubuntu's i686 mingw-w64 (11) import libraries lack newer exports the Mac's Homebrew mingw-w64 has
        # (ole32's CoIncrementMTAUsage, which vmmate-dsound imports): the Wine build's own i386 ole32 import
        # library is searched first (the same ole32.dll exports)
        rargs = ["-C", f"link-arg=-L{os.path.join(linux, 'dlls', 'ole32', 'i386-windows')}"]
    cmd = [CARGO, "rustc", "-q", "--release", *extra, "-p", crate, "--target", triple, "--crate-type", "cdylib"]
    r = subprocess.run([*cmd, *(["--", *rargs] if rargs else [])], cwd=ROOT, env=env, capture_output=True, text=True)
    if r.returncode and (linux or sys.platform.startswith("linux")) and face == "i386":
        # Ubuntu's DWARF libgcc_eh (any build on a Linux host) defines _Unwind_Resume too: relink keeping the crate's stub, but only
        # when that is the one duplicate (any other duplicate is a real error the Mac link would refuse)
        dups = set(re.findall(r"multiple definition of [`'](\w+)'", r.stderr))
        if dups == {"_Unwind_Resume"}:
            r = subprocess.run([*cmd, "--", *rargs, "-C", "link-arg=-Wl,--allow-multiple-definition"], cwd=ROOT,
                               env=env, capture_output=True, text=True)
    noise = ("align specified without /driver", "linker stderr", "linker_messages", "= note", "resolving _",
             "stdcall-fixup")
    for line in r.stderr.splitlines():
        if line.strip() and line.strip() != "|" and not any(n in line for n in noise) \
                and not re.match(r"warning: \d+ warnings? emitted", line):
            print(line, file=sys.stderr)
    if r.returncode:
        die(f"cargo rustc {crate} --target {triple} failed")
    lib = crate_lib_name(crate)
    p = os.path.join(TGT, triple, "release", f"{lib}.dll")
    if not os.path.isfile(p):
        die(f"{p} was not built")
    return p


# Exports a C library's own code must never call: LLVM turns plain loops into calls to these libc
# names (loop-idiom: strlen/wcslen/memset/memcpy), and in a CRT DLL the name is the export itself
# (wcslen's misaligned loop became a tail call into wcslen and hung).
CRT_FN = re.compile(r"^_?(mem|str|wcs)")


def parse_rvas(text):
    """llvm-readobj --coff-exports output -> {name: rva} of the image's own (non-hybrid) view."""
    out, name = {}, None
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("HybridObject"):
            break
        if s.startswith("Ordinal:"):
            name = None
        elif s.startswith("Name:"):
            name = s.split(":", 1)[1].strip()
        elif s.startswith("RVA:") and name:
            out[name] = int(s.split(":", 1)[1], 16)
    return out


def parse_iat(text, ptr):
    """llvm-readobj --coff-imports output -> {IAT slot rva: imported name}."""
    out, rva, i = {}, None, 0
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("ImportAddressTableRVA:"):
            rva, i = int(s.split(":", 1)[1], 16), 0
        elif s.startswith("Symbol:") and rva is not None:
            out[rva + i * ptr] = s.split(":", 1)[1].strip().split(" (")[0]
            i += 1
        elif s.startswith("}"):
            rva = None
    return out


def crt_call_violations(asm, exports, iat):
    """Exported mem*/str*/wcs* functions that reach themselves or another such export, directly or
    through the image's IAT. asm: `llvm-objdump -d --no-show-raw-insn` text; exports: {name: address};
    iat: {slot address: imported name}. Functions are cut at the exports and every call target; a
    branch out of a function is an edge to the function holding its target. The walk from an
    export goes through internal functions and stops at other exports. An ARM64EC export's x64
    thunk (.hexpthk, a jmp to the EC body) counts as the export."""
    ins, sect = [], {}
    cur = None
    for line in asm.splitlines():
        m = re.match(r"^([0-9a-f]+) <([^>]+)>:$", line)
        if m:
            if m.group(2).startswith("."):
                cur = m.group(2)
            continue
        m = re.match(r"^\s*([0-9a-f]+):\s+(\S+)\s*(.*)$", line)
        if m:
            a = int(m.group(1), 16)
            ins.append((a, m.group(2), m.group(3)))
            sect[a] = cur
    if not ins:
        return []
    at = {a: k for k, (a, _, _) in enumerate(ins)}
    calls = ("bl", "call", "calll", "callq")
    jumps = ("b", "jmp", "jmpl", "jmpq")

    def target(mn, ops):
        if mn in calls or mn in jumps or mn.startswith(("b.", "cb", "tb", "j")):
            if "*" in ops or "(" in ops or "[" in ops:
                return None
            m = re.search(r"(?:^|[ ,#])0x([0-9a-f]+)", ops)
            return int(m.group(1), 16) if m else None
        return None

    alias = {}  # export address -> body
    for name, a in exports.items():
        k = at.get(a)
        if k is None or not (sect.get(a) or "").startswith(".hexpthk"):
            continue
        for a2, mn, ops in ins[k:k + 8]:
            if mn in jumps:
                t = target(mn, ops)
                if t is not None:
                    alias[a] = t
                break
    crt = {n: alias.get(a, a) for n, a in exports.items() if CRT_FN.match(undecorate(n))}
    starts = set(crt.values()) | {alias.get(a, a) for a in exports.values()}
    for _, mn, ops in ins:
        if mn in calls:
            t = target(mn, ops)
            if t is not None and t in at:
                starts.add(t)
    order = sorted(starts)

    def owner(a):
        i = bisect.bisect_right(order, a) - 1
        return order[i] if i >= 0 else None

    edges, loads = {}, {}
    regs, prev = {}, None  # adrp page per register, within one function
    for a, mn, ops in ins:
        f = owner(a)
        if f is None:
            continue
        if f != prev:
            regs, prev = {}, f
        t = target(mn, ops)
        if t is not None:
            o = owner(t)
            # a branch to another function, or a call/branch back to this one's entry
            if o is not None and (o != f or t == f):
                edges.setdefault(f, set()).add(o)
        m = re.match(r"(x\d+), 0x([0-9a-f]+)$", ops) if mn == "adrp" else None
        if m:
            regs[m.group(1)] = int(m.group(2), 16)
            continue
        slot = None
        m = re.match(r"\w+, \[(x\d+)(?:, #(-?0x[0-9a-f]+|-?\d+))?\]", ops) if mn.startswith("ldr") else None
        if m and m.group(1) in regs:
            slot = regs[m.group(1)] + (int(m.group(2), 0) if m.group(2) else 0)
        else:
            m = re.search(r"\*0x([0-9a-f]+)$|# 0x([0-9a-f]+)", ops)
            if m:
                slot = int(m.group(1) or m.group(2), 16)
        if slot in iat:
            loads.setdefault(f, set()).add(iat[slot])
        w = re.match(r"(x\d+)\b", ops)
        if w:  # any other write to the register ends its adrp page
            regs.pop(w.group(1), None)
    crt_at = {a: n for n, a in crt.items()}
    crt_names = {undecorate(n) for n in crt}
    other = {alias.get(a, a) for a in exports.values()} - set(crt_at)

    def reach(entry, skip=frozenset()):
        seen, todo = {entry}, [entry]
        while todo:
            for g in edges.get(todo.pop(), ()):
                if g not in seen and g not in crt_at and g not in other and g not in skip:
                    seen.add(g)
                    todo.append(g)
        return seen

    # the module runtime (vmmate-modrt's dispatch, its one-time init, the Wine fallback, panics)
    # is shared with the non-C-library exports (printf, bsearch, DllMain) and allocates and copies
    # through memcpy/memset by design; it is not the exports' own code, so the walk skips it
    shared = set()
    for e in other:
        shared |= reach(e)

    def reenters(entry):
        # A tail call into itself becomes a loop once LLVM eliminates the tail recursion (the
        # wcslen hang: `b.ne wcslen+0x28`, back to the export's first test): a backward branch to
        # the straight-line entry, at or before the body's first conditional branch.
        i = bisect.bisect_right(order, entry)
        end = order[i] if i < len(order) else float("inf")
        k = at.get(entry)
        if k is None:
            return False
        first_cond = None
        for a, mn, ops in ins[k:]:
            if a >= end:
                break
            t = target(mn, ops)
            if first_cond is None and t is not None and mn not in calls and mn not in jumps:
                first_cond = a
            if t is not None and mn not in calls and entry < t < a and first_cond is not None \
                    and t <= first_cond:
                return True
        return False

    found = []
    for name, entry in sorted(crt.items()):
        hits = {f"{name} (itself: a loop back to its entry)"} if reenters(entry) else set()
        for f in reach(entry, shared):
            for imp in loads.get(f, ()):
                if undecorate(imp) in crt_names:
                    hits.add(f"{undecorate(imp)} (IAT)")
            for g in edges.get(f, ()):
                if g == entry:
                    hits.add(f"{name} (itself)")
                elif g in crt_at:
                    hits.add(crt_at[g])
        found += [f"{name} -> {h}" for h in sorted(hits)]
    return found


def check_crt_calls(mingw, path):
    """die() when an exported mem*/str*/wcs* function of the built DLL calls itself or another of them
    (crt_call_violations): the LLVM loop-idiom hazard, which NO_LOOP_IDIOM's flag prevents."""
    head = readobj(mingw, "--file-headers", path)
    m = re.search(r"ImageBase: 0x([0-9A-Fa-f]+)", head)
    base = int(m.group(1), 16) if m else 0
    ptr = 4 if "IMAGE_FILE_MACHINE_I386" in head else 8
    exports = {n: base + r for n, r in parse_rvas(readobj(mingw, "--coff-exports", path)).items()}
    if not any(CRT_FN.match(undecorate(n)) for n in exports):
        return
    iat = {base + r: n for r, n in parse_iat(readobj(mingw, "--coff-imports", path), ptr).items()}
    asm = subprocess.run([os.path.join(mingw, "llvm-objdump"), "-d", "--no-show-raw-insn", path],
                         capture_output=True, text=True, check=True).stdout
    bad = crt_call_violations(asm, exports, iat)
    if bad:
        die(f"{path}: exported C library functions call themselves or each other (LLVM loop idiom?): "
            + "; ".join(bad))


def crate_lib_name(crate):
    toml = open(os.path.join(ROOT, "crates", crate, "Cargo.toml")).read()
    m = re.search(r'\[lib\][^\[]*?name\s*=\s*"([^"]+)"', toml, re.S)
    return m.group(1) if m else crate.replace("-", "_")


def def_text(dll, lines):
    return f"LIBRARY {dll}\nEXPORTS\n" + "".join(f"  {ln}\n" for ln in lines)


def front_lines(module, wine_exports, implemented, impl_dll):
    """The .def lines of a front view, and (served, forwarded) name lists."""
    lines, served, fwd = [], [], []
    for ordinal, name, forward in sorted(wine_exports):
        if not name:
            # ordinal-only (gdi32 @1000..): a nameless forwarder to the same ordinal of Wine's copy
            lines.append(f"__vmm_ord{ordinal}={forward or f'{module}_wine.#{ordinal}'} @{ordinal} NONAME")
            fwd.append(f"#{ordinal}")
            continue
        if name in implemented:
            target = f"{impl_dll}.{implemented[name]}"
            served.append(name)
        else:
            # Wine's own forward stays one hop (kernel32.VerLanguageNameW), the rest go to its copy
            target = forward or f"{module}_wine.{name}"
            fwd.append(name)
        lines.append(f"{name}={target} @{ordinal}")
    return lines, served, fwd


def link_front(mingw, work, module, out, defs, arm64x, linux_face=None):
    """A forwarder-only DLL from .def files with lld-link (no entry point, no code)."""
    stub = os.path.join(work, "stub.c")
    with open(stub, "w") as f:
        f.write("int vmmate_forwarder_only;\n")
    lld = os.path.join(mingw, "lld-link")
    if linux_face == "x86_64":
        o = os.path.join(work, "s64.o")
        subprocess.run([os.path.join(mingw, "x86_64-w64-mingw32-clang"), "-O2", "-c", "-o", o, stub], check=True)
        cmd = [lld, "/machine:x64", "/dll", "/noentry", "/nodefaultlib", f"/def:{defs['native']}", o]
    elif arm64x:
        objs = []
        for cc, o in (("aarch64-w64-mingw32-clang", "s64.o"), ("arm64ec-w64-mingw32-clang", "sec.o")):
            subprocess.run([os.path.join(mingw, cc), "-O2", "-c", "-o", os.path.join(work, o), stub], check=True)
            objs.append(os.path.join(work, o))
        lib = os.path.join(os.path.dirname(mingw), "aarch64-w64-mingw32", "lib", "libmingwex.a")
        # both views need a load configuration (the CHPE metadata of the EC view): mingw-w64's
        cmd = [lld, "/machine:arm64x", "/dll", "/noentry", "/nodefaultlib", "/align:0x10000", "/filealign:0x4000",
               f"/def:{defs['ec']}", f"/defarm64native:{defs['native']}", "/include:_load_config_used",
               *objs, lib]
    else:
        o = os.path.join(work, "s86.o")
        subprocess.run([os.path.join(mingw, "i686-w64-mingw32-clang"), "-O2", "-c", "-o", o, stub], check=True)
        cmd = [lld, "/machine:x86", "/dll", "/noentry", "/nodefaultlib", "/safeseh:no", f"/def:{defs['native']}", o]
    r = subprocess.run([*cmd, f"/out:{out}", f"/implib:{os.path.join(work, module + '.lib')}"],
                       capture_output=True, text=True)
    if r.returncode or not os.path.isfile(out):
        die(f"lld-link {out}: {r.stderr.strip()}")


def sha256(p):
    return hashlib.sha256(open(p, "rb").read()).hexdigest()


def build(module, crate, faces, out, engine, linux=None, llvm=None, features=None):
    """linux: a Linux Wine build tree (the --linux mode); engine is then unused."""
    ft = LINUX_FACES if linux else FACES
    mingw = llvm_bin(llvm) if linux else mingw_bin()
    wine = None if linux else os.path.join(engine, "Contents/Resources/wine/lib/wine")
    manifest = {"module": module, "crate": crate, "engine": f"linux-wine:{linux}" if linux else engine, "faces": {}}
    if features:
        manifest["features"] = features
    work = tempfile.mkdtemp(prefix="build-module-")
    try:
        tables = {}
        for libdir in sorted({ft[f][2] for f in faces}):
            p = os.path.join(linux, "dlls", module, libdir, f"{module}.dll") if linux \
                else os.path.join(wine, libdir, f"{module}.dll")
            if not os.path.isfile(p):
                die(f"{p}: Wine has no {module}.dll for {libdir}")
            tables[libdir] = (p, parse_exports(readobj(mingw, "--coff-exports", p)))
            if libdir == "aarch64-windows" and "ec" not in tables[libdir][1] and "arm64ec" in faces:
                # a data-only forwarder (lz32: plain ARM64, every export forwarded to kernel32, so x64
                # callers resolve the forward's EC view): the ARM64X front gets an EC view of the same
                # names, served by the arm64ec face
                if not all(fwd for _, _, fwd in tables[libdir][1]["native"]):
                    die(f"{p} has no EC view but exports code (not a data-only forwarder)")
                tables[libdir][1]["ec"] = list(tables[libdir][1]["native"])
            elif libdir == "aarch64-windows" and "ec" not in tables[libdir][1]:
                die(f"{p} has no EC view (a data-only forwarder): build the arm64ec face too")
        impls = {}
        for face in faces:
            triple, suffix, libdir, sub = ft[face]
            built = build_impl(mingw, crate, face, module, linux=linux, features=features)
            names = [n for _, n, _ in parse_exports(readobj(mingw, "--coff-exports", built))["native"] if n]
            # `vmmate_*` exports are the build's own (e.g. dsound's mixing kernel, which the x86
            # emulator binds natively): never forwarded by the front, not in Wine's table
            implemented = {undecorate(n): n for n in names
                           if undecorate(n) not in RUNTIME_EXPORTS and not undecorate(n).startswith("vmmate_")}
            view = "ec" if face == "arm64ec" else "native"
            wine_exports = tables[libdir][1].get(view)
            if wine_exports is None:
                die(f"{tables[libdir][0]}: no {view} export view")
            extra = sorted(set(implemented) - {n for _, n, _ in wine_exports})
            if extra:
                die(f"{crate} ({face}) exports what Wine's {module}.dll does not: {', '.join(extra)}")
            impl_dll = f"vmmate_{module}_{suffix}"
            os.makedirs(os.path.join(out, sub), exist_ok=True)
            dst = os.path.join(out, sub, impl_dll + ".dll")
            shutil.copyfile(built, dst)
            check_crt_calls(mingw, dst)
            if module in SELF_IMPORTING:
                retarget_imports(mingw, dst, SELF_IMPORTING[module], f"{module}_wine.dll")
            loops = self_imports(module, parse_imports(readobj(mingw, "--coff-imports", dst)), implemented)
            if loops:
                die(f"{dst} imports what it serves (a call into itself through the front): {', '.join(loops)}")
            impls[face] = (wine_exports, implemented, impl_dll, dst)
        for sub in sorted({ft[f][3] for f in faces}):
            fs = [f for f in faces if ft[f][3] == sub]
            defs, info = {}, {}
            for face in fs:
                wine_exports, implemented, impl_dll, dst = impls[face]
                lines, served, fwd = front_lines(module, wine_exports, implemented, impl_dll)
                view = "ec" if face == "arm64ec" else "native"
                defs[view] = os.path.join(work, f"{sub}-{view}.def")
                with open(defs[view], "w") as f:
                    f.write(def_text(f"{module}.dll", lines))
                info[face] = {"impl": os.path.basename(dst), "served": served, "forwarded": fwd,
                              "impl_sha256": sha256(dst)}
            arm64x = sub == "system32" and not linux
            if arm64x:
                # an ARM64X front has both views; a face not built keeps Wine's for its view
                for view, face in (("native", "aarch64"), ("ec", "arm64ec")):
                    if view not in defs:
                        wine_exports = tables["aarch64-windows"][1][view]
                        lines, _, _ = front_lines(module, wine_exports, {}, None)
                        defs[view] = os.path.join(work, f"{sub}-{view}.def")
                        with open(defs[view], "w") as f:
                            f.write(def_text(f"{module}.dll", lines))
            front = os.path.join(out, sub, f"{module}.dll")
            link_front(mingw, work, module, front, defs, arm64x, fs[0] if linux else None)
            want = MACHINES[fs[0]] if linux else "IMAGE_FILE_MACHINE_ARM64X" if arm64x else "IMAGE_FILE_MACHINE_I386"
            if machine(mingw, front) != want:
                die(f"{front} is not {want}")
            # the front's tables are Wine's, entry for entry
            got = parse_exports(readobj(mingw, "--coff-exports", front))
            libdir = ft[fs[0]][2] if linux else "aarch64-windows" if arm64x else "i386-windows"
            for view, entries in tables[libdir][1].items():
                if sorted((o, n) for o, n, _ in got.get(view, [])) != sorted((o, n) for o, n, _ in entries):
                    die(f"{front}: the {view} view's exports differ from Wine's {module}.dll")
            shutil.copyfile(tables[libdir][0], os.path.join(out, sub, f"{module}_wine.dll"))
            for face in fs:
                info[face]["front_sha256"] = sha256(front)
                manifest["faces"][face] = info[face]
        for face in faces:
            want = MACHINES[face]
            if machine(mingw, impls[face][3]) != want:
                die(f"{impls[face][3]} is not {want}")
        with open(os.path.join(out, "manifest.json"), "w") as f:
            json.dump(manifest, f, indent=1)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    for face, i in manifest["faces"].items():
        print(f"{module} {face:7}: {len(i['served'])} exports in Rust ({', '.join(i['served'])}), "
              f"{len(i['forwarded'])} forwarded")
    print(f"built {out}")
    return manifest

def crate_metadata_fallback(crate):
    """False when the crate's [package.metadata.vmmate-module] says `fallback = false` (True for a
    crate without a Cargo.toml under crates/: the default Wine-table path reports it)."""
    import tomllib
    try:
        with open(os.path.join(ROOT, "crates", crate, "Cargo.toml"), "rb") as f:
            toml = tomllib.load(f)
    except (OSError, tomllib.TOMLDecodeError):
        return True
    meta = toml.get("package", {}).get("metadata", {}).get("vmmate-module", {})
    return meta.get("fallback", True) is not False


def wine_has_module(engine, module):
    """The engine's lib/wine/*-windows/<module>.dll files (Wine has its own copy of the module)."""
    if not engine:
        return []
    wine = os.path.join(engine, "Contents/Resources/wine/lib/wine")
    try:
        dirs = sorted(os.listdir(wine))
    except OSError:
        return []
    return [os.path.join(wine, d, f"{module}.dll") for d in dirs
            if os.path.isfile(os.path.join(wine, d, f"{module}.dll"))]


def no_fallback_mode(module, crate, flag, engine):
    """No-fallback mode only for a crate whose metadata says `fallback = false` (--no-fallback is
    then a redundant confirmation; on any other crate it is refused, so `gdi32 --no-fallback`
    cannot silently drop every Wine export), and never for a module the engine ships itself."""
    declared = not crate_metadata_fallback(crate)
    if flag and not declared:
        die(f"--no-fallback: crates/{crate}/Cargo.toml does not declare "
            "[package.metadata.vmmate-module] fallback = false (only modules Wine lacks)")
    if declared:
        have = wine_has_module(engine, module)
        if have:
            die(f"{crate} declares fallback = false but the engine has {module}.dll ({have[0]}): "
                "a module Wine ships needs the Wine fallback")
    return declared


def own_table(names):
    """A module's own export table (no Wine copy): ordinals 1..N in name order."""
    return [(i + 1, n, None) for i, n in enumerate(sorted(names))]


def build_no_fallback(module, crate, faces, out):
    if ("aarch64" in faces) != ("arm64ec" in faces):
        die("--no-fallback: the ARM64X front needs both the aarch64 and the arm64ec face")
    mingw = mingw_bin()
    manifest = {"module": module, "crate": crate, "engine": None, "fallback": False, "faces": {}}
    work = tempfile.mkdtemp(prefix="build-module-")
    try:
        impls, table = {}, None
        for face in faces:
            triple, suffix, _, sub = FACES[face]
            built = build_impl(mingw, crate, face, module)
            names = [n for _, n, _ in parse_exports(readobj(mingw, "--coff-exports", built))["native"] if n]
            implemented = {undecorate(n): n for n in names if own_export(module, undecorate(n))}
            if table is None:
                table = own_table(implemented)
            elif sorted(implemented) != [n for _, n, _ in table]:
                die(f"{crate} ({face}) exports other names than the other faces")
            os.makedirs(os.path.join(out, sub), exist_ok=True)
            if face == "x86_64":
                dst = os.path.join(out, sub, f"{module}.dll")
                shutil.copyfile(built, dst)
                manifest["faces"][face] = {"impl": f"{module}.dll", "served": sorted(implemented), "forwarded": [],
                                           "impl_sha256": sha256(dst)}
            else:
                dst = os.path.join(out, sub, f"{impl_name(module, suffix)}.dll")
                shutil.copyfile(built, dst)
            check_crt_calls(mingw, dst)
            if machine(mingw, dst) != MACHINES[face]:
                die(f"{dst} is not {MACHINES[face]}")
            impls[face] = (implemented, impl_name(module, suffix), dst)
        for sub in sorted({FACES[f][3] for f in faces if f != "x86_64"}):
            fs = [f for f in faces if FACES[f][3] == sub]
            defs, info = {}, {}
            for face in fs:
                implemented, impl_dll, dst = impls[face]
                lines, served, fwd = front_lines(module, table, implemented, impl_dll)
                if fwd:
                    die(f"{module}: {', '.join(fwd)} would be forwarded to a Wine copy that does not exist")
                view = "ec" if face == "arm64ec" else "native"
                defs[view] = os.path.join(work, f"{sub}-{view}.def")
                with open(defs[view], "w") as f:
                    f.write(def_text(f"{module}.dll", lines))
                info[face] = {"impl": os.path.basename(dst), "served": served, "forwarded": [],
                              "impl_sha256": sha256(dst)}
            arm64x = sub == "system32"
            front = os.path.join(out, sub, f"{module}.dll")
            link_front(mingw, work, module, front, defs, arm64x)
            want = "IMAGE_FILE_MACHINE_ARM64X" if arm64x else "IMAGE_FILE_MACHINE_I386"
            if machine(mingw, front) != want:
                die(f"{front} is not {want}")
            got = parse_exports(readobj(mingw, "--coff-exports", front))
            for view in (("native", "ec") if arm64x else ("native",)):
                if sorted((o, n) for o, n, _ in got.get(view, [])) != [(o, n) for o, n, _ in table]:
                    die(f"{front}: the {view} view's exports differ from the crate's table")
            for face in fs:
                info[face]["front_sha256"] = sha256(front)
                manifest["faces"][face] = info[face]
        with open(os.path.join(out, "manifest.json"), "w") as f:
            json.dump(manifest, f, indent=1)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    for face, i in manifest["faces"].items():
        print(f"{module} {face:7}: {len(i['served'])} exports in Rust, no Wine fallback")
    print(f"built {out}")
    return manifest


def beside_helpers(out, module):
    """Copy a built set's files beside the helpers (BESIDE_HELPERS); returns the copied paths."""
    done = []
    for sub, (triple, front) in BESIDE_HELPERS.items():
        d = os.path.join(out, sub)
        if not os.path.isdir(d):
            die(f"--beside-helpers: the set has no {sub}")
        dst = os.path.join(TGT, triple, "release")
        os.makedirs(dst, exist_ok=True)
        for f in sorted(os.listdir(d)):
            t = os.path.join(dst, f"{module}_{front}.dll" if f == f"{module}.dll" else f)
            shutil.copyfile(os.path.join(d, f), t)
            done.append(t)
    return done


def install(out, prefix):
    for sub in ("system32", "syswow64"):
        d = os.path.join(out, sub)
        if not os.path.isdir(d):
            continue
        t = os.path.join(prefix, "drive_c", "windows", sub)
        if not os.path.isdir(t) or os.path.islink(t):
            die(f"{t}: not a directory")
        for f in os.listdir(d):
            dst = os.path.join(t, f)
            if os.path.islink(dst):
                os.unlink(dst)
            shutil.copyfile(os.path.join(d, f), dst)



def set_override(prefix, module, value="native,builtin"):
    """DllOverrides <module>=<value> written into the prefix's user.reg (no Wine process: the
    controller starts the environment's own server later)."""
    reg = os.path.join(prefix, "user.reg")
    lines = open(reg, encoding="utf-8", errors="surrogateescape").read().split("\n")
    head = "[Software\\\\Wine\\\\DllOverrides]"
    entry = f'"{module}"="{value}"'
    i = next((k for k, ln in enumerate(lines) if ln.startswith(head)), None)
    if i is None:
        lines += ["", f"{head} 0", entry]
    else:
        j = i + 1
        while j < len(lines) and lines[j].strip() and not lines[j].startswith("["):
            if lines[j].startswith(f'"{module}"='):
                lines[j] = entry
                break
            j += 1
        else:
            lines.insert(i + 1, entry)
    with open(reg, "w", encoding="utf-8", errors="surrogateescape") as f:
        f.write("\n".join(lines))


def selftest():
    text = """File: x
Format: COFF-ARM64X
  Export {
    Ordinal: 1
    Name: A
    RVA: 0x1
  }
  Export {
    Ordinal: 2
    Name: B
    ForwardedTo: kernel32.B
  }
HybridObject {
  Format: COFF-ARM64EC
    Export {
      Ordinal: 1
      Name: A
    }
    Export {
      Ordinal: 2
      Name: B
      ForwardedTo: kernel32.B
    }
}
"""
    t = parse_exports(text)
    assert t == {"native": [(1, "A", None), (2, "B", "kernel32.B")], "ec": [(1, "A", None), (2, "B", "kernel32.B")]}, t
    assert undecorate("_GetFileVersionInfoW@16") == "GetFileVersionInfoW"
    assert undecorate("GetFileVersionInfoW@16") == "GetFileVersionInfoW"
    assert undecorate("VerQueryValueW") == "VerQueryValueW"
    lines, served, fwd = front_lines("m", [(2, "B", "kernel32.B"), (1, "A", None), (3, "C", None)],
                                     {"A": "A"}, "vmmate_m_ec")
    assert lines == ["A=vmmate_m_ec.A @1", "B=kernel32.B @2", "C=m_wine.C @3"], lines
    assert (served, fwd) == (["A"], ["B", "C"])
    asm = """
0000000180001000 <.text>:
0000000180001000 <wcslen>:
   180001000:      \tldrh\tw8, [x0]
   180001004:      \tcbz\tw8, 0x180001010 <wcslen+0x10>
   180001008:      \tbl\t0x180001100 <.text+0x100>
   18000100c:      \tret
   180001010:      \tb\t0x180001000 <wcslen>
0000000180001020 <strlen>:
   180001020:      \tadrp\tx16, 0x180005000
   180001024:      \tldr\tx16, [x16, #0x18]
   180001028:      \tbr\tx16
0000000180001040 <memset>:
   180001040:      \tmov\tx8, x0
   180001044:      \tldar\tw9, [x8]
   180001048:      \tcbnz\tw9, 0x180001044 <memset+0x4>
   18000104c:      \tret
0000000180001060 <_vsnprintf>:
   180001060:      \tbl\t0x180001200 <.text+0x200>
   180001064:      \tret
   180001100:      \tb\t0x180001020 <strlen>
   180001200:      \tbl\t0x180001040 <memset>
   180001204:      \tret
"""
    exports = {"wcslen": 0x180001000, "strlen": 0x180001020, "memset": 0x180001040, "_vsnprintf": 0x180001060}
    got = crt_call_violations(asm, exports, {0x180005018: "wcslen"})
    assert got == ["memset -> memset (itself: a loop back to its entry)", "strlen -> wcslen (IAT)",
                   "wcslen -> strlen", "wcslen -> wcslen (itself)"], got
    assert parse_iat("Import {\n  ImportAddressTableRVA: 0x100\n  Symbol: a (0)\n  Symbol: b (0)\n}\n", 4) == \
        {0x100: "a", 0x104: "b"}
    assert own_table(["b", "a"]) == [(1, "a", None), (2, "b", None)]
    assert impl_name("offreg", "ec") == "vmmate_offreg_ec" and impl_name("vmmate_marta", "x86") == "vmmate_marta_x86"
    assert own_export("offreg", "ORCreateHive") and not own_export("offreg", "vmmate_offreg_x")
    assert not own_export("offreg", "DllMain") and not own_export("vmmate_marta", "vmmate_ndrtl_param")
    assert own_export("vmmate_marta", "vmmate_marta_version") and not own_export("vmmate_marta", "DllMain")
    lines, served, fwd = front_lines("m", own_table(["A", "B"]), {"A": "A", "B": "B"}, "vmmate_m_arm64")
    assert lines == ["A=vmmate_m_arm64.A @1", "B=vmmate_m_arm64.B @2"] and not fwd, lines
    # no-fallback mode: only a crate that declares it, never a module the engine ships
    t = tempfile.mkdtemp(prefix="build-module-selftest-")
    try:
        for c, fb in (("nofb", "false"), ("withfb", "true")):
            os.makedirs(os.path.join(t, "crates", c))
            with open(os.path.join(t, "crates", c, "Cargo.toml"), "w") as f:
                f.write(f'[package]\nname = "{c}"\n[package.metadata.vmmate-module]\nfallback = {fb}\n')
        eng = os.path.join(t, "Wine.app")
        os.makedirs(os.path.join(eng, "Contents/Resources/wine/lib/wine/aarch64-windows"))
        open(os.path.join(eng, "Contents/Resources/wine/lib/wine/aarch64-windows/gdi32.dll"), "w").close()
        global ROOT
        saved, ROOT = ROOT, t

        def refused(*args):
            try:
                no_fallback_mode(*args)
            except SystemExit:
                return True
            return False
        try:
            assert no_fallback_mode("offreg", "nofb", False, eng) is True
            assert no_fallback_mode("offreg", "nofb", True, eng) is True
            assert no_fallback_mode("offreg", "nofb", True, None) is True
            assert no_fallback_mode("gdi32", "withfb", False, eng) is False
            assert refused("gdi32", "withfb", True, eng), "--no-fallback on a fallback crate"
            assert refused("gdi32", "missing-crate", True, None), "--no-fallback without metadata"
            assert refused("gdi32", "nofb", False, eng), "fallback = false for a module Wine ships"
        finally:
            ROOT = saved
    finally:
        shutil.rmtree(t, ignore_errors=True)
    imp = parse_imports("""Import {
  Name: KERNEL32.dll
  Symbol: GetLastError (0)
  Symbol: MultiByteToWideChar (0)
}
Import {
  Name: api-ms-win-core-synch-l1-2-0.dll
  Symbol: WaitOnAddress (0)
}
Import {
  Name: msvcrt.dll
  Symbol: CompareStringW (0)
}
""")
    assert imp[1] == ("kernel32.dll", "MultiByteToWideChar") and len(imp) == 4, imp
    served = {"MultiByteToWideChar": "MultiByteToWideChar@24", "WaitOnAddress": "WaitOnAddress", "CompareStringW": "x"}
    assert self_imports("kernelbase", imp, served) == ["api-ms-win-core-synch-l1-2-0.dll!WaitOnAddress",
                                                       "kernel32.dll!MultiByteToWideChar"]
    assert self_imports("version", imp, served) == ["api-ms-win-core-synch-l1-2-0.dll!WaitOnAddress"]
    print("build-module selftest: ok")


def main():
    a = sys.argv[1:]
    if a == ["--selftest"]:
        return selftest()
    if not a or a[0].startswith("-"):
        die(__doc__)

    def opt(name, default=None):
        return a[a.index(name) + 1] if name in a else default

    module = a[0]
    crate = opt("--crate", CRATES.get(module, f"vmmate-{module}"))
    linux = opt("--linux")
    if linux:
        faces = opt("--faces", "x86_64,i386").split(",")
        bad = [f for f in faces if f not in LINUX_FACES]
        if bad:
            die(f"--linux faces are {', '.join(LINUX_FACES)}, not {', '.join(bad)}")
        if not os.path.isdir(os.path.join(linux, "dlls", module)):
            die(f"--linux {linux}: no dlls/{module} (a Wine build tree: scripts/wine-linux-build.sh)")
        if not crate_metadata_fallback(crate):
            die("--linux builds sets with a Wine fallback only")
        out = opt("--out", os.path.join(TGT, "modules-linux", module))
        shutil.rmtree(out, ignore_errors=True)
        build(module, crate, faces, out, None, linux=os.path.abspath(linux), llvm=opt("--llvm"),
              features=opt("--features"))
        if "--install" in a:
            install(out, opt("--install"))
            print(f"installed into {opt('--install')} (needs DllOverrides {module}=native,builtin)")
        return
    faces = opt("--faces", "aarch64,arm64ec,i386").split(",")
    no_fallback = no_fallback_mode(module, crate, "--no-fallback" in a,
                                   opt("--engine") or os.environ.get("VMMATE_WINE_APP") or find_engine())
    for f in faces:
        if f not in FACES:
            die(f"unknown face {f} ({', '.join(FACES)})")
        if f == "x86_64" and not no_fallback:
            die("the x86_64 face exists in --no-fallback mode only (the engines run x64 code as ARM64EC)")
    out = opt("--out", os.path.join(TGT, "modules", module))
    shutil.rmtree(out, ignore_errors=True)
    if "--beside-helpers" in a and not (no_fallback and sorted(faces) == ["aarch64", "arm64ec", "i386"]):
        die("--beside-helpers: a no-fallback set with the faces aarch64,arm64ec,i386 only")
    if no_fallback:
        build_no_fallback(module, crate, faces, out)
        if "--beside-helpers" in a:
            for t in beside_helpers(out, module):
                print(f"beside the helpers: {os.path.relpath(t, TGT)}")
    else:
        engine = opt("--engine") or os.environ.get("VMMATE_WINE_APP") or default_engine()
        build(module, crate, faces, out, engine)
    if "--install" in a:
        install(out, opt("--install"))
        print(f"installed into {opt('--install')} (needs DllOverrides {module}=native,builtin)")


if __name__ == "__main__":
    main()
