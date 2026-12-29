#!/usr/bin/env python3 -I
"""C2Rust translation of one Wine unit for vmmate's module faces (
docs/designs/c2rust-pilot.md).

  scripts/c2rust/translate.py <unit> [--faces aarch64,arm64ec,i386] [--src WSRC] [--out DIR]
        [--cc COMPILE_COMMANDS.json] [--c2rust BIN] [--c2rust-args 'ARGS'] [--max-secs N]

<unit> is a key of UNITS below (Wine source file, the module it serves, the spec file). Steps:
  1. the unit's real compile command per face is taken from the reference build's
     compile_commands.json (read only, never built there), its paths moved to WSRC (a copy of
     Wine's include/ and the unit's dlls/<dir> made with `copy-src`), the llvm-mingw driver replaced
     by Homebrew clang with --target=<PE triple> so LLP64 `long`, 16-bit WCHAR, packing and
     #ifdef __aarch64__/__i386__ resolve as in Wine's PE build; scripts/c2rust/wine-debug-off.h
     (-include) replaces wine/debug.h, so every debug channel macro is a no-op (no __wine_dbg_*
     or variadic inline helpers); the unit is preprocessed (clang -E) and the .i file translated;
  2. `c2rust transpile` per face into DIR/<face>/;
  3. scripts/c2rust/postprocess.py turns each output into a module crate's source
     (crates/vmmate-<module>/src/c2r_<face>.rs), see its docstring.
Prints per-phase wall times and peak memory (JSON on the last line) for the pilot's measurements.
"""
import json
import re
import os
import resource
import shlex
import signal
import subprocess
import sys
import time
sys.path.insert(0, os.path.join(os.path.dirname(os.path.realpath(__file__)), ".."))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
HOME = os.path.expanduser("~")
REF_BUILD = os.path.join(HOME, ".vmmate/wine-ref/build")
REF_SRC = os.path.join(HOME, ".vmmate/wine-ref/cx/sources/wine")
WSRC = os.path.join(HOME, ".vmmate/work/c2rust/wsrc")
# pinned: upstream commit ac687698b6 (2026-10-26); crates.io 0.22.1 does not build against LLVM 22+
# (ElaboratedType removed): cargo install --git https://github.com/immunant/c2rust --rev ac687698b6 c2rust
C2RUST = os.path.join(HOME, ".vmmate/tools/c2rust-git-ac687698b6/bin/c2rust")
LLVM = "/opt/homebrew/opt/llvm"

# face -> (clang target, Wine's object dir in the reference build)
FACES = {
    "aarch64": ("aarch64-w64-mingw32", "aarch64-windows"),
    "arm64ec": ("arm64ec-w64-mingw32", "arm64ec-windows"),
    "i386": ("i686-w64-mingw32", "i386-windows"),
}

# unit -> (Wine source relative to the source root, module, spec relative to the source root)
UNITS = {
    "snmpapi": ("dlls/snmpapi/main.c", "snmpapi", "dlls/snmpapi/snmpapi.spec"),
    "iccvid": ("dlls/iccvid/iccvid.c", "iccvid", "dlls/iccvid/iccvid.spec"),
    "lz32": ("dlls/kernel32/lzexpand.c", "lz32", "dlls/lz32/lz32.spec"),
}

# flags of Wine's PE command line that only concern code generation or the mingw driver
DROP_PREFIX = ("-W", "-g", "-O", "-fuse-ld", "-ffunction-sections", "-ffp-exception-behavior", "-fms-hotpatch",
               "-fno-omit-frame-pointer", "--no-default-config", "-c")
# The unit is preprocessed first (clang -E, line markers kept) and the .i file is translated: on
# the raw file, the AST exporter's macro tracking loses the types of the functions Wine's headers
# declare through attribute macros (HeapAlloc, snprintf, _strdup: "Missing type ...
# TagFunctionDecl", then a panic in TypedAstContext; the pilot's failure class F1). No macro is
# rebuilt (none would be kept anyway). Edition 2024 as the workspace.
C2RUST_FLAGS = ["--translate-const-macros", "none", "--translate-fn-macros", "none", "--edition", "2024"]
# R0 (before translation): Wine's NtCurrentTeb header inline (per-arch inline asm) becomes an
# extern declaration, served by vmmate_modrt::teb through postprocess.py. With Wine's headers in
# scope, C2Rust does not finish translating any caller of the inline (GetProcessHeap, GetLastError,
# GetCurrentThreadId, ...: 100 % CPU and 4 GB in the relooper; the pilot's failure class F2), and
# the asm made every face's translation differ.
# The declaration returns void *: the header inlines only cast it (no field of struct _TEB is
# read), and a typed return would pull in the whole TEB layout, with bitfields (the
# c2rust-bitfields crate) that no unit uses.
TEB_INLINE = re.compile(r"static inline __attribute__\(\(always_inline\)\) struct _TEB \* __attribute__\(\(__stdcall__\)\) "
                        r"NtCurrentTeb\(void\)\s*\{.*?\n\}", re.S)


# R0b: __stdcall is dropped from the unit before translation (stdcall_names reads it from the
# unrewritten i386 copy, postprocess.py R4 puts it back as extern "system"). C2Rust drops it anyway,
# and on a function-pointer type it panics (convert_type.rs: "ctype parameter must be a function
# instead of Attributed": lz32's LZCopy `typedef UINT (WINAPI *_readfun)(...)`; failure class F3).
STDCALL_ATTR = "__attribute__((__stdcall__))"


def rewrite_pre(text):
    return TEB_INLINE.sub("void *NtCurrentTeb(void);", text).replace(STDCALL_ATTR, "")


EXTRA = ["-DWINE_NO_TRACE_MSGS", "-DWINE_NO_DEBUG_MSGS", "-Wno-everything"]


def die(msg):
    sys.exit(f"c2rust-translate: {msg}")


def opt(a, n, d=None):
    return a[a.index(n) + 1] if n in a else d


def ref_command(cc_json, src_rel, face):
    want = os.path.join(REF_SRC, src_rel)
    objdir = FACES[face][1]
    for e in json.load(open(cc_json)):
        if e["file"] == want:
            args = e.get("arguments") or shlex.split(e["command"])
            if f"/{objdir}/" in " ".join(args):
                return e["directory"], args
    die(f"no compile command for {src_rel} ({face}) in {cc_json}")


def retarget(directory, args, face, wsrc):
    """Wine's PE compile command -> a clang command on the copied sources."""
    out = [f"{LLVM}/bin/clang", f"--target={FACES[face][0]}", "-nostdinc"]
    skip = False
    for x in args[1:]:
        if skip:
            skip = False
            continue
        if x == "-o":
            skip = True
            continue
        if x.startswith(DROP_PREFIX) or x.endswith(".c"):
            continue
        if x.startswith("-I"):
            p = x[2:]
            p = p if os.path.isabs(p) else os.path.join(directory, p)
            p = p.replace(REF_SRC, wsrc).replace(REF_BUILD, os.path.join(wsrc, "build"))
            out.append("-I" + p)
            continue
        out.append(x)
    # clang's own headers (stddef.h, stdarg.h) after Wine's msvcrt ones, as the mingw driver does
    res = subprocess.run([f"{LLVM}/bin/clang", "-print-resource-dir"], capture_output=True, text=True,
                         check=True).stdout.strip()
    return out + ["-isystem", os.path.join(res, "include"), *EXTRA, "-include", os.path.join(HERE, "wine-debug-off.h")]


AST_DECL = re.compile(r"-(FunctionDecl|TypedefDecl) 0x[0-9a-f]+ .*? (\w+) '([^']*)'")


def stdcall_names(i386_pre):
    """The functions and function-pointer typedefs that are stdcall in the i386 build: c2rust
    drops calling-convention attributes (every function becomes extern "C", i.e. cdecl on i386),
    so postprocess.py makes these extern "system" on every face (the same as "C" on aarch64 and
    ARM64EC). From clang's AST dump of the preprocessed unit."""
    r = subprocess.run([f"{LLVM}/bin/clang", "--target=i686-w64-mingw32", "-Wno-everything", "-fsyntax-only",
                        "-Xclang", "-ast-dump", i386_pre], capture_output=True, text=True)
    fns, tds = set(), set()
    for line in r.stdout.splitlines():
        m = AST_DECL.search(line)
        if m and "__attribute__((stdcall))" in m.group(3):
            (fns if m.group(1) == "FunctionDecl" else tds).add(m.group(2))
    return {"functions": sorted(fns), "typedefs": sorted(tds)}


def copy_src(unit):
    """Copy the unit's sources and Wine's headers out of the reference tree (read only there)."""
    src_rel, module, spec = UNITS[unit]
    for rel in ("include", os.path.dirname(src_rel), os.path.dirname(spec)):
        dst = os.path.join(WSRC, rel)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        subprocess.run(["rsync", "-a", os.path.join(REF_SRC, rel) + "/", dst + "/"], check=True)
    subprocess.run(["rsync", "-a", os.path.join(REF_BUILD, "include") + "/", os.path.join(WSRC, "build/include") + "/"],
                   check=True)


def main():
    a = sys.argv[1:]
    if not a or a[0] not in UNITS and a[0] != "copy-src":
        sys.exit(__doc__)
    if a[0] == "copy-src":
        for u in a[1:] or UNITS:
            copy_src(u)
        return
    unit = a[0]
    src_rel, module, _ = UNITS[unit]
    faces = opt(a, "--faces", "aarch64,arm64ec,i386").split(",")
    wsrc = os.path.abspath(os.path.expanduser(opt(a, "--src", WSRC)))
    out = os.path.abspath(os.path.expanduser(opt(a, "--out", os.path.join(HOME, ".vmmate/work/c2rust/out", unit))))
    cc_json = opt(a, "--cc", os.path.join(REF_BUILD, "compile_commands.json"))
    c2rust = opt(a, "--c2rust", C2RUST)
    extra = opt(a, "--c2rust-args", "").split()
    limit = int(opt(a, "--max-secs", "300"))
    times = {}
    for face in faces:
        d, args = ref_command(cc_json, src_rel, face)
        cmd = retarget(d, args, face, wsrc)
        fdir = os.path.join(out, face)
        os.makedirs(fdir, exist_ok=True)
        src = os.path.join(wsrc, src_rel)
        pre = os.path.join(fdir, os.path.basename(src)[:-2] + ".i.c")
        r = subprocess.run([*cmd, "-E", "-o", pre, src], cwd=os.path.join(wsrc, "build"), capture_output=True, text=True)
        if r.returncode:
            die(f"preprocessing {src} ({face}) failed: {r.stderr[-2000:]}")
        text = open(pre).read()
        open(pre[:-4] + ".orig.i", "w").write(text)
        text2 = rewrite_pre(text)
        if re.search(r"static inline[^;{]*NtCurrentTeb\(void\)\s*\{", text2):
            die(f"{src_rel} ({face}): Wine's NtCurrentTeb inline changed shape; update TEB_INLINE (rule R0)")
        open(pre, "w").write(text2)
        db = [{"directory": fdir, "file": pre,
               "arguments": [cmd[0], cmd[1], "-nostdinc", "-Wno-everything", "-fno-strict-aliasing", "-c", pre]}]
        json.dump(db, open(os.path.join(fdir, "compile_commands.json"), "w"), indent=1)
        t0 = time.time()
        # own session: on the time limit the whole group we started (c2rust and its c2rust-transpile
        # child) is stopped; the relooper can blow up (lz32's LZRead: 4 GB, no end)
        p = subprocess.Popen([c2rust, "transpile", os.path.join(fdir, "compile_commands.json"), "-o", fdir,
                              "--overwrite-existing", *C2RUST_FLAGS, *extra], stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, text=True, start_new_session=True)
        try:
            out_text, _ = p.communicate(timeout=limit)
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)
            p.wait()
            die(f"c2rust transpile of {unit} ({face}) did not finish in {limit} s")
        r = subprocess.CompletedProcess(p.args, p.returncode, out_text, "")
        times[face] = round(time.time() - t0, 2)
        open(os.path.join(fdir, "transpile.log"), "w").write(r.stdout + r.stderr)
        if r.returncode:
            print(r.stderr[-3000:], file=sys.stderr)
            die(f"c2rust transpile failed for {unit} ({face}), log {fdir}/transpile.log")
        print(f"{unit} {face}: transpiled in {times[face]} s -> {fdir}", flush=True)
    if "i386" in faces:
        abi = stdcall_names(os.path.join(out, "i386", os.path.basename(src_rel)[:-2] + ".orig.i"))
        json.dump(abi, open(os.path.join(out, "abi.json"), "w"), indent=1)
        print(f"{unit}: {len(abi['functions'])} stdcall functions, {len(abi['typedefs'])} stdcall typedefs", flush=True)
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss  # bytes on macOS
    print(json.dumps({"unit": unit, "transpile_s": times, "peak_rss_mb": round(peak / 2**20, 1)}))


if __name__ == "__main__":
    main()
