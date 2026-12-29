#!/usr/bin/env python3
"""Fail when a Rust #[test] that can reach the GPU lacks vmmate_gpulock::gpu_test_guard!()
as its first statement.

GPU tests run outside the gpu-tests lock wedged the host GPU twice (2026-10-17, 2026-10-18).
The guard (crates/vmmate-gpulock) makes a test skip unless the lock's token is held, so it
must be the test's first statement, before anything opens a GPU client.

Structural rule (no list of helper names to keep growing):
  * A GPU API is one of GPU_APIS (Metal device creation and enumeration, CGL contexts and
    pixel formats, IOSurface creation and lookup, Core Animation Metal layers, VideoToolbox
    decompression sessions, winemagic's GL/GPU entry points), found in code, never in comments
    or strings; Objective-C class names (STRING_APIS, e.g. CAMetalLayer) also count inside
    string literals, where class!() passes them.
  * A function is GPU-capable when its body uses a GPU API, calls a GPU-capable function, or
    carries the doc tag `/// gpu-test-helper`. Calls are resolved by name:
      - `name(`: a free function, the calling file's own first, then its Cargo crate's (each
        tests/<name>.rs is a crate of its own; tests/<dir>/ modules are shared by them);
      - `Type::name(` / `Self::name(`: associated functions, and `module::name(`: module
        functions, of the calling crate or, when it has none of that name, of its path
        dependencies;
      - `.name(` (a method call): only in integration tests, to methods of the helper types
        in the same tests/ crate or tests/<dir>/ (the receiver's type is unknown here, so
        library methods are not followed).
    The tag is for what this cannot follow: library methods, macros, FFI, and constructors of
    objects that open a GPU client later in a method (a video decoder whose session opens at
    its first frame).
  * A #[test] is a GPU test when its body uses a GPU API or calls a GPU-capable function. It
    needs `gpu_test_guard!(...)` as its first statement (comments before it are fine). A test
    that is not GPU-capable may still carry the guard (CPU tests in GPU crates), but wherever a
    test has a guard it must be the first statement.
  * A function that reaches the GPU only behind a condition tests never meet says so in its
    docs: `/// gpu-test-gated: <condition>`; the chain stops there (it must not use a GPU
    API itself). --report lists these and every waiver.
  * A test the lint wrongly considers GPU-capable can say so with a comment at the start of its
    body: `// gpu-test-guard: cpu-only: <reason>` (the reason is required).

Comments, strings and character literals are lexed (nested block comments, raw strings with
any number of #s, byte and C strings, char literals vs lifetimes), so braces inside them do not
split bodies. Files come from `git ls-files -z --cached --others --exclude-standard` (untracked
files included). A file that is not UTF-8 is reported as an error.

  check-gpu-guards.py              check crates/
  check-gpu-guards.py --self-test  run the lint on synthetic cases (check.sh runs both)
  check-gpu-guards.py --report     counts, and guarded tests the lint does not see as GPU
                                   (CPU tests in GPU crates, or a blind spot to tag)
"""
import os
import re
import subprocess
import sys

GPU_APIS = re.compile(
    r"\b(?:Device::system_default|system_default_device|MTLCreateSystemDefaultDevice"
    r"|MTLCopyAllDevices|CGLCreateContext|CGLChoosePixelFormat|CGLCreatePBuffer"
    r"|IOSurfaceCreate|IOSurfaceLookup|CAMetalLayer|VTDecompressionSessionCreate|VTCompressionSessionCreate"
    r"|vmm_gl_context_create|vmm_gl_pbuffer_create|vmm_gpu_attach)\b"
)
# Objective-C class names reach the runtime as strings (class!("CAMetalLayer")): these count
# inside string literals too; every other GPU API only in code
STRING_APIS = re.compile(
    r"\b(?:CAMetalLayer|MTLSharedEvent|IOSurface\w*Create|MTLCopyAllDevices"
    r"|MTLCreateSystemDefaultDevice|Metal\.framework/Metal)\b"
)
GUARD = re.compile(r"(?:\bvmmate_gpulock\s*::\s*)?\bgpu_test_guard\s*!\s*\(")
TAG = "gpu-test-helper"
# A function that reaches the GPU only behind a condition tests never meet (data a test home
# never holds) stops the chain at it: `/// gpu-test-gated: <the condition>`. It must not use a
# GPU API itself, and the reason is required.
GATED = re.compile(r"gpu-test-gated:\s*(\S.*)?")
WAIVER = re.compile(r"//\s*gpu-test-guard:\s*cpu-only:\s*\S")


# ------------------------------------------------------------------ lexing

class Lexed:
    """`code`: the source with comments, strings and chars blanked (newlines kept), for
    structure. `apis`: comments blanked only (string contents kept), for GPU API names.
    `comments`: (start, end, text) of every comment."""

    def __init__(self, src):
        n = len(src)
        code = list(src)
        apis = list(src)
        comments = []
        i = 0

        def blank(buf, a, b):
            for k in range(a, min(b, len(buf))):
                if buf[k] != "\n":
                    buf[k] = " "

        start = re.compile(r"""//|/\*|(?:br|rb|cr|r)(#*)"|b'|[bc]?"|'""")
        while i < n:
            m = start.search(src, i)
            if not m:
                break
            s, t = m.start(), m.group(0)
            if t[0] in "rbc" and s > 0 and (src[s - 1].isalnum() or src[s - 1] == "_"):
                i = s + 1  # the end of an identifier, not a literal prefix
                continue
            if t == "//":
                e = src.find("\n", s)
                e = n if e < 0 else e
                comments.append((s, e, src[s:e]))
                blank(code, s, e)
                blank(apis, s, e)
                i = e
            elif t == "/*":
                depth, k = 1, s + 2
                while k < n and depth:
                    if src.startswith("/*", k):
                        depth, k = depth + 1, k + 2
                    elif src.startswith("*/", k):
                        depth, k = depth - 1, k + 2
                    else:
                        k += 1
                comments.append((s, k, src[s:k]))
                blank(code, s, k)
                blank(apis, s, k)
                i = k
            elif t.endswith("'"):
                q = m.end() - 1  # the quote
                if src[q + 1:q + 2] == "\\":
                    k = q + 3  # past the backslash and the escaped character
                    while k < n and src[k] != "'":
                        k += 2 if src[k] == "\\" else 1
                    blank(code, s, k + 1)
                    i = k + 1
                elif q + 2 < n and src[q + 2] == "'":
                    blank(code, s, q + 3)
                    i = q + 3
                else:
                    i = q + 1  # a lifetime (or a label)
            elif m.group(1) is not None:
                close = '"' + m.group(1)
                e = src.find(close, m.end())
                e = n if e < 0 else e + len(close)
                blank(code, s, e)
                i = e
            else:
                k = m.end()
                while k < n and src[k] != '"':
                    k += 2 if src[k] == "\\" else 1
                e = min(k + 1, n)
                blank(code, s, e)
                i = e
        self.src = src
        self.code = "".join(code)
        self.apis = "".join(apis)
        self.comments = comments
        # by end, also without trailing blanks: the walk back to a comment skips whitespace
        # (a `//` comment's span keeps trailing spaces and a CRLF file's `\r`)
        self.comment_by_end = {}
        for (s0, e, t) in comments:
            self.comment_by_end[e] = (s0, e, t)
            self.comment_by_end[s0 + len(t.rstrip())] = (s0, e, t)

    def line(self, pos):
        return self.src.count("\n", 0, pos) + 1


def match_close(text, i, open_ch, close_ch):
    """Index just past the bracket closing the one at `i`, in comment-free `text`."""
    depth, k, n = 0, i, len(text)
    while k < n:
        c = text[k]
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return k + 1
        k += 1
    return n


# ------------------------------------------------------------------ items

FN = re.compile(r"\bfn\s+(\w+)\s*(<)?")
IMPL = re.compile(r"\bimpl\b")
ATTR = re.compile(r"#\s*!?\s*\[")
CALL = re.compile(r"(?<![\w.])(?:(\w+)\s*::\s*)?(\w+)\s*(?:::\s*<[^()]*?>\s*)?\(")
METHOD = re.compile(r"\.\s*(\w+)\s*(?:::\s*<[^()]*?>\s*)?\(")
KEYWORDS = {"if", "while", "for", "match", "loop", "return", "fn", "let", "in", "as", "move",
            "unsafe", "Some", "Ok", "Err", "None", "Box", "Vec", "assert", "assert_eq"}


class Func:
    def __init__(self, crate, path, name, owner, start, body, test, line, tagged, gated):
        self.crate, self.path, self.name, self.owner = crate, path, name, owner
        self.start, self.body, self.test, self.line, self.tagged = start, body, test, line, tagged
        self.gated = gated  # None, or the reason text ("" when missing)
        self.gpu = False
        self.why = None  # what made it GPU-capable


def crate_of(path):
    parts = path.split("/")
    return parts[1] if len(parts) > 2 and parts[0] == "crates" else path


def module_of(path):
    """The path segment a `segment::f(` call names this file's free functions by: the file
    or directory module, and for a crate root (src/lib.rs) the crate's name."""
    base = os.path.basename(path)
    if base in ("lib.rs", "main.rs") and path.count("/") == 3 and path.split("/")[2] == "src":
        return crate_of(path).replace("-", "_")
    if base in ("mod.rs", "lib.rs", "main.rs"):
        return os.path.basename(os.path.dirname(path))
    return base[:-3] if base.endswith(".rs") else base


def impl_ranges(lx):
    """(start, end, type name) of impl blocks."""
    out = []
    for m in IMPL.finditer(lx.code):
        k = m.end()
        # the header up to its body
        brace = lx.code.find("{", k)
        semi = lx.code.find(";", k)
        if brace < 0 or (0 <= semi < brace):
            continue
        header = lx.code[k:brace]
        header = re.sub(r"\bwhere\b.*", "", header, flags=re.S)
        if " for " in f" {header} ":
            header = re.split(r"\bfor\b", header)[-1]
        # drop generics, keep the last path segment
        depth, plain = 0, []
        for c in header:
            if c == "<":
                depth += 1
            elif c == ">":
                depth -= 1
            elif depth == 0:
                plain.append(c)
        names = re.findall(r"\w+", "".join(plain))
        if not names:
            continue
        out.append((brace, match_close(lx.code, brace, "{", "}"), names[-1]))
    return out


def preceding_attrs_and_docs(lx, pos):
    """The attribute texts and comments directly before `pos` (only whitespace between)."""
    attrs, docs = [], []
    k = pos
    while True:
        j = k
        while j > 0 and lx.src[j - 1] in " \t\r\n":
            j -= 1
        # a comment ending at j (comments are blanked in code: indexed by their end)
        hit = lx.comment_by_end.get(j)
        if hit:
            docs.append(hit[2])
            k = hit[0]
            continue
        # an attribute ending at j?
        if j > 0 and lx.code[j - 1] == "]":
            depth, a = 0, j - 1
            while a >= 0:
                if lx.code[a] == "]":
                    depth += 1
                elif lx.code[a] == "[":
                    depth -= 1
                    if depth == 0:
                        break
                a -= 1
            h = a - 1
            while h >= 0 and lx.code[h] in " \t!":
                h -= 1
            if h >= 0 and lx.code[h] == "#":
                attrs.append(lx.code[h:j])
                k = h
                continue
        return attrs, docs


def functions(path, lx):
    crate = crate_of(path)
    impls = impl_ranges(lx)
    out = []
    for m in FN.finditer(lx.code):
        k = m.end()
        if m.group(2):  # generic parameters: skip to their closing `>` (they may hold `(`)
            depth = 1
            while k < len(lx.code) and depth:
                c = lx.code[k]
                depth += (c == "<") - (c == ">")
                if c == "-" and lx.code[k + 1:k + 2] == ">":
                    k += 1  # `->` in `Fn(..) -> T` is not a closing bracket
                k += 1
        while k < len(lx.code) and lx.code[k] in " \t\r\n":
            k += 1
        if lx.code[k:k + 1] != "(":
            continue
        params_end = match_close(lx.code, k, "(", ")")
        # the body, or none (a declaration)
        k, depth = params_end, 0
        while k < len(lx.code):
            c = lx.code[k]
            if c in "([":
                depth += 1
            elif c in ")]":
                depth -= 1
            elif depth == 0 and c in "{;":
                break  # (a `;` inside `-> [u8; 4]` is not the end)
            k += 1
        if k >= len(lx.code) or lx.code[k] == ";":
            continue
        end = match_close(lx.code, k, "{", "}")
        owner = None
        best = None
        for (a, b, ty) in impls:
            if a < m.start() < b and (best is None or a > best[0]):
                best = (a, b, ty)
        if best:
            owner = best[2]
        # the item start: back over `pub`, `unsafe`, `async`, `extern "C"`, `const`
        head = m.start()
        attrs, docs = preceding_attrs_and_docs(lx, item_start(lx, head))
        test = any(re.match(r"#\s*\[\s*(?:\w+\s*::\s*)*test\b", a) for a in attrs)
        tagged = any(TAG in d for d in docs if d.startswith("///"))
        gated = next(((g.group(1) or "").strip() for d in docs if d.startswith("///")
                      for g in [GATED.search(d)] if g), None)
        out.append(Func(crate, path, m.group(1), owner, k + 1, (k + 1, end - 1), test,
                        lx.line(m.start()), tagged, gated))
    return out


def item_start(lx, fn_pos):
    k = fn_pos
    while True:
        j = k
        while j > 0 and lx.code[j - 1] in " \t\r\n":
            j -= 1
        w = re.search(r"(pub(?:\s*\([^)]*\))?|unsafe|async|const|extern(?:\s*\"[^\"]*\")?|default)$",
                      lx.code[max(0, j - 40):j])
        if w and w.group(0):
            k = j - len(w.group(0))
            continue
        # `extern "C"`: the string is blanked in code; look at the source
        w = re.search(r"extern\s*\"[^\"]*\"$", lx.src[max(0, j - 40):j])
        if w:
            k = j - len(w.group(0))
            continue
        return k


# ------------------------------------------------------------------ analysis

GATED_SEEN = []  # for --report

def scope_of(path):
    """Where a free function's name resolves. Each tests/<name>.rs file is its own crate in
    Cargo (scope `crate:tests/<name>`), sharing the modules in tests/<dir>/ (common/,
    support/, ...: scope `crate:tests-common`);
    everything under src/ is one scope (`crate:src`)."""
    crate = crate_of(path)
    parts = path.split("/")
    if len(parts) > 3 and parts[2] == "tests":
        if parts[3] == "common" or len(parts) > 4:
            return f"{crate}:tests-common"  # tests/<dir>/: modules the test files share
        stem = parts[3][:-3] if parts[3].endswith(".rs") else parts[3]
        return f"{crate}:tests/{stem}"
    return f"{crate}:src"


def resolve_order(scope):
    """The scopes a free call in `scope` looks through, nearest first (Rust shadowing)."""
    crate, kind = scope.split(":", 1)
    if kind == "src":
        return [scope]
    return [scope, f"{crate}:tests-common", f"{crate}:src"]


def analyze(files, deps=None, report=None):
    """files: {path: source text}; deps: {crate dir: crate dirs it depends on (path
    dependencies, dev-dependencies included)}, None = every crate may use every other.
    Returns error lines."""
    errors = []
    lexed = {}
    funcs = []
    for path, src in sorted(files.items()):
        if src is None:
            errors.append(f"{path}:0: not UTF-8: cannot check its tests")
            continue
        if isinstance(src, OSError):
            errors.append(f"{path}:0: cannot read: {src}")
            continue
        lx = Lexed(src)
        lexed[path] = lx
        funcs += functions(path, lx)

    by_file = {}      # (path, name) -> [Func]: a file's own free functions shadow the rest
    by_free = {}      # (scope, name) -> [Func]
    by_module = {}    # (module, name) -> [Func]
    by_method = {}    # (scope, name) -> [Func]: methods of an integration test's own helpers
    by_assoc = {}     # (crate, type, name) -> [Func]
    types = {}        # type -> set of crates defining impls of it
    for f in funcs:
        f.scope = scope_of(f.path)
        if f.owner:
            by_assoc.setdefault((f.crate, f.owner, f.name), []).append(f)
            if ":tests" in f.scope:
                by_method.setdefault((f.scope, f.name), []).append(f)
            types.setdefault(f.owner, set()).add(f.crate)
        else:
            by_file.setdefault((f.path, f.name), []).append(f)
            by_free.setdefault((f.scope, f.name), []).append(f)
            by_module.setdefault((module_of(f.path), f.name), []).append(f)

    def visible(crate, owners):
        """Of the crates in `owners`, those `crate` can name: itself when it is one, else
        its dependencies."""
        if crate in owners:
            return {crate}
        return set(owners) if deps is None else set(owners) & deps.get(crate, set())

    def type_crates(crate, ty):
        """The crates whose `ty` a call from `crate` means."""
        return visible(crate, types.get(ty, set()))

    def calls(f):
        lx = lexed[f.path]
        a, b = f.body
        named = set()  # types this body names (`Type::f(`): their methods are followed
        out = []
        for m in CALL.finditer(lx.code, a, b):
            q, name = m.group(1), m.group(2)
            if name in KEYWORDS:
                continue
            if q == "Self" and f.owner:
                q = f.owner
            if q in ("super", "self", "crate"):
                q = None  # a free function of this crate
            if q and q in types:
                named.add(q)
            out.append((q, name))
        if f.owner:
            named.add(f.owner)  # `self.method(` of its own type
        for m in METHOD.finditer(lx.code, a, b):
            out.append((".", m.group(1)))
        f.named = named
        return out

    call_lists = {id(f): calls(f) for f in funcs}

    for f in funcs:
        lx = lexed[f.path]
        a, b = f.body
        api = GPU_APIS.search(lx.code, a, b) or STRING_APIS.search(lx.apis, a, b)
        if f.gated is not None:
            where = f"{f.path}:{f.line}: {f.name}"
            if api:
                errors.append(f"{where}: gpu-test-gated but uses {api.group(0)} itself")
            elif not f.gated:
                errors.append(f"{where}: gpu-test-gated needs its condition")
            continue
        if f.tagged or api:
            f.gpu = True
            f.why = f"uses {api.group(0)}" if api else "is tagged gpu-test-helper"
    changed = True
    while changed:
        changed = False
        for f in funcs:
            if f.gpu or f.gated is not None:
                continue
            for q, name in call_lists[id(f)]:
                hits = []
                if q == ".":
                    # method calls, by name: in integration tests, methods of their own helper
                    # types (tests/*.rs and tests/<dir>/); anywhere, methods of the types the
                    # body names (`let v = Vt::new(); v.decode(..)`)
                    if ":tests" in f.scope:
                        hits = [h for sc in (f.scope, f.scope.split(":")[0] + ":tests-common")
                                for h in by_method.get((sc, name), [])]
                    for ty in f.named:
                        hits += [h for c in type_crates(f.crate, ty)
                                 for h in by_assoc.get((c, ty, name), [])]
                elif q is None:
                    hits = by_file.get((f.path, name), [])
                    for sc in [] if hits else resolve_order(f.scope):
                        hits = by_free.get((sc, name), [])
                        if hits:
                            break
                else:
                    owners = type_crates(f.crate, q)
                    hits = [h for c in owners for h in by_assoc.get((c, q, name), [])]
                    mods = by_module.get((q, name), [])
                    seen = visible(f.crate, {h.crate for h in mods})
                    hits += [h for h in mods if h.crate in seen]
                h = next((h for h in hits if h.gpu), None)
                if h:
                    f.gpu = changed = True
                    shown = f".{name}" if q == "." else f"{q}::{name}" if q else name
                    f.why = f"calls {shown} ({h.path}:{h.line}, which {h.why})"
                    break

    GATED_SEEN[:] = [f for f in funcs if f.gated]
    in_file = {}
    for g in funcs:
        in_file.setdefault(g.path, []).append(g)
    for f in funcs:
        if not f.test:
            continue
        lx = lexed[f.path]
        a, b = f.body
        # the test's own statements: nested fn items' bodies blanked
        own = list(lx.code[a:b])
        for g in in_file[f.path]:
            if g is not f and a <= g.body[0] and g.body[1] <= b:
                for k in range(g.body[0] - a, g.body[1] - a):
                    own[k] = " "
        own = "".join(own)
        first = own.lstrip()
        guarded_first = bool(GUARD.match(first))
        has_guard = bool(GUARD.search(own))
        lead = lx.src[a:a + (len(own) - len(first))]
        waived = bool(WAIVER.search(lead))
        where = f"{f.path}:{f.line}: {f.name}"
        direct = GPU_APIS.search(own) or STRING_APIS.search(lx.apis, a, b)
        if waived and direct and not guarded_first:
            errors.append(f"{where}: uses {direct.group(0)} itself: a cpu-only waiver cannot "
                          "apply; it needs gpu_test_guard!() as its first statement")
            continue
        f.waived = waived
        if report is not None:
            report.append((f, guarded_first))
        if has_guard and not guarded_first:
            errors.append(f"{where}: gpu_test_guard!() is not the first statement")
        elif f.gpu and not guarded_first and not waived:
            errors.append(f"{where}: {f.why}, without gpu_test_guard!() as its first statement")
        if re.search(r"//\s*gpu-test-guard:\s*cpu-only:?\s*$", lead, re.M):
            errors.append(f"{where}: a cpu-only waiver needs a reason")
    return errors


# ------------------------------------------------------------------ files

def repo_files():
    out = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "crates/"],
        capture_output=True, check=True,
    ).stdout
    files = {}
    for raw in out.split(b"\0"):
        if not raw.endswith(b".rs"):
            continue
        path = raw.decode("utf-8", "replace")  # for messages; the file is opened by its bytes
        try:
            with open(raw, "rb") as fh:
                data = fh.read()
        except FileNotFoundError:
            continue  # deleted in the work tree
        except OSError as e:
            files[path] = OSError(e.strerror or str(e))
            continue
        try:
            files[path] = data.decode("utf-8")
        except UnicodeDecodeError:
            files[path] = None
    return files


def repo_deps():
    """Path dependencies of every crate under crates/ (all dependency tables)."""
    deps = {}
    root = "crates"
    for name in sorted(os.listdir(root)):
        manifest = os.path.join(root, name, "Cargo.toml")
        try:
            text = open(manifest, encoding="utf-8").read()
        except OSError:
            continue
        deps[name] = set(re.findall(r'path\s*=\s*"\.\./([\w.-]+)"', text))
    # a sibling crate named as a dependency without a path (e.g. `workspace = true`) would be
    # invisible here: refuse rather than silently drop cross-crate resolution
    crates = set(deps)
    for name in crates:
        text = open(os.path.join(root, name, "Cargo.toml"), encoding="utf-8").read()
        for other in crates - {name} - deps[name]:
            if re.search(rf'^\s*{re.escape(other)}\s*=', text, re.M):
                raise SystemExit(f"crates/{name}/Cargo.toml: dependency {other} has no "
                                 f"path = \"../{other}\": extend repo_deps()")
    return deps


# ------------------------------------------------------------------ self-test

def self_test():
    G = "vmmate_gpulock::gpu_test_guard!();"
    cases = {
        # a helper in the same crate reaches Metal: the test needs the guard
        "crates/a/tests/helper.rs": (
            "fn rig() -> u32 { let d = Device::system_default(); 1 }\n"
            "#[test]\nfn uses_rig() { let _ = rig(); }\n", 1),
        # guarded properly, with a comment and a multi-line attribute in between
        "crates/a/tests/ok.rs": (
            "fn rig() -> u32 { MTLCreateSystemDefaultDevice(); 1 }\n"
            "#[test]\n// a note\n#[cfg_attr(\n  feature = \"x\",\n  ignore\n)]\nfn guarded() {\n"
            f"    // why\n    {G}\n    rig();\n}}\n", 0),
        # the guard exists but not first
        "crates/a/tests/late.rs": (
            f"#[test]\nfn late() {{ let x = 1; {G} let _ = x; }}\n", 1),
        # a GPU name inside a comment or a string of a CPU test: no GPU use
        "crates/a/tests/strings.rs": (
            "#[test]\nfn cpu() { let s = \"} { Device::system_default()\"; /* { CGLCreateContext */ "
            "let c = '}'; let r = r#\"}\"{\"#; assert!(s.len() > 0 && c == '}' && !r.is_empty()); }\n"
            "#[test]\nfn after() { let _ = 2; }\n", 0),
        # but an Objective-C class name in a string is a GPU API (class!(\"CAMetalLayer\"))
        "crates/b/src/layer.rs": (
            "pub struct MetalLayer;\nimpl MetalLayer {\n"
            "    pub fn new_offscreen() -> Self { let _c = class!(\"CAMetalLayer\"); MetalLayer }\n"
            "    pub fn size(&self) -> u32 { 0 }\n}\n"
            "#[cfg(test)]\nmod tests {\n    use super::*;\n"
            "    #[test]\n    fn layer() { let l = MetalLayer::new_offscreen(); }\n"
            "    #[test]\n    fn cpu() { assert_eq!(1, 1); }\n}\n", 1),
        # a constructor tagged gpu-test-helper (its session opens later, in a method)
        "crates/c/src/vt.rs": (
            "pub struct Vt { s: u32 }\nimpl Vt {\n    /// gpu-test-helper: the session opens at the first frame\n"
            "    pub fn new() -> Vt { Vt { s: 0 } }\n"
            "    pub fn size(&self) -> u32 { self.s }\n"
            "    fn open(&mut self) { VTDecompressionSessionCreate(); }\n}\n", 0),
        "crates/c/tests/vt.rs": (
            "#[test]\nfn decodes() { let v = Vt::new(); }\n#[test]\nfn other() { let _ = 1; }\n", 1),
        # a tagged helper (reaches the GPU through a method the lint cannot see)
        "crates/d/tests/tagged.rs": (
            "/// Builds the scene.\n/// gpu-test-helper\nfn scene() -> u32 { 1 }\n"
            "#[test]\nfn uses_scene() { scene(); }\n", 1),
        # a waiver with a reason passes; without a reason fails
        "crates/d/tests/waived.rs": (
            "fn rig() { Device::system_default(); }\n"
            "#[test]\nfn waived() {\n    // gpu-test-guard: cpu-only: only reads the format table\n    let _ = 1;\n}\n"
            "#[test]\nfn bare() {\n    // gpu-test-guard: cpu-only:\n    rig();\n}\n", 2),
        # free functions resolve within their crate only
        "crates/e/tests/other_crate.rs": (
            "#[test]\nfn calls_rig_of_another_crate() { rig(); }\n", 0),
        # nested block comments and lifetimes do not confuse the lexer
        "crates/f/src/lib.rs": (
            "/* outer /* inner } */ { */\nfn f<'a>(x: &'a str) -> &'a str { x }\n"
            "#[test]\nfn t() { MTLCopyAllDevices(); }\n", 1),
        # each tests/*.rs is its own crate: a same-named helper in another test file is not it
        "crates/h/tests/gpu_one.rs": (
            "fn vs() { Device::system_default(); }\n#[test]\nfn g() { vs(); }\n", 1),
        "crates/h/tests/cpu_one.rs": (
            "fn vs() -> u32 { 1 }\n#[test]\nfn c() { vs(); }\n", 0),
        # but tests/common is shared
        "crates/h/tests/common/mod.rs": (
            "pub fn rig() { MTLCreateSystemDefaultDevice(); }\n", 0),
        "crates/h/tests/uses_common.rs": (
            "mod common;\nuse common::*;\n#[test]\nfn r() { rig(); }\n", 1),
        # a same-named type of another crate is not this crate's
        "crates/i/src/lib.rs": (
            "pub struct Device;\nimpl Device { pub fn open() -> Device { Device } }\n"
            "#[test]\nfn cpu_device() { let _ = Device::open(); }\n", 0),
        "crates/j/src/lib.rs": (
            "pub struct Device;\nimpl Device { pub fn system() { MTLCreateSystemDefaultDevice(); } }\n", 0),
        # a guard inside a nested helper fn does not count as misplaced
        "crates/k/src/lib.rs": (
            "#[test]\nfn nested() { fn inner() -> Result<(), ()> { "
            "vmmate_gpulock::gpu_test_guard!(Ok(())); Ok(()) } let _ = inner(); }\n", 0),
        # another crate's GPU type is reached only through a dependency
        "crates/m/src/lib.rs": (
            "pub enum Check { Supported(u32) }\nimpl Check { pub fn probe() { MTLCopyAllDevices(); } }\n", 0),
        "crates/l/src/lib.rs": (
            "#[test]\nfn no_dep() { let _ = Check::Supported(1); }\n", 0),
        "crates/n/src/lib.rs": (
            "#[test]\nfn with_dep() { Check::probe(); }\n", 1),
        # integration tests follow methods of their own helper types
        "crates/p/tests/common/mod.rs": (
            "pub struct Case;\nimpl Case {\n    pub fn ps() -> Case { Case }\n"
            "    pub fn check(&self) { MTLCreateSystemDefaultDevice(); }\n}\n", 0),
        "crates/p/tests/alu.rs": (
            "mod common;\nuse common::*;\n#[test]\nfn mov() { Case::ps().check(); }\n", 1),
        # in src, a file's own helper shadows a same-named GPU one elsewhere in the crate
        "crates/o/src/gpu.rs": ("pub fn fixture() { MTLCopyAllDevices(); }\n", 0),
        "crates/o/src/fetch.rs": (
            "fn fixture() -> u32 { 1 }\n#[test]\nfn local() { fixture(); }\n", 0),
        # a return type with an array length is not a declaration
        "crates/q/src/lib.rs": (
            "fn px() -> [u8; 4] { MTLCreateSystemDefaultDevice(); [0; 4] }\n"
            "#[test]\nfn uses_px() { px(); }\n", 1),
        # escaped char literals: '\\', b'\\', '\'' must not swallow the following code
        "crates/r/src/lib.rs": (
            "fn sep(c: char) -> bool { c == '\\\\' || c == '\\'' || c as u8 == b'\\\\' }\n"
            "fn gpu() { MTLCreateSystemDefaultDevice(); }\n"
            "#[test]\nfn after_chars() { if sep('{') { gpu(); } }\n", 1),
        # super::/self::/crate:: calls are this crate's free functions
        "crates/s/src/lib.rs": (
            "pub fn gpu() { MTLCopyAllDevices(); }\n"
            "mod tests {\n    #[test]\n    fn via_super() { super::gpu(); }\n"
            "    #[test]\n    fn via_crate() { crate::gpu(); }\n}\n", 2),
        # item forms: pub(crate), async, unsafe, extern "C", generics holding parens, a
        # #[tokio::test]-like path attribute, #[should_panic(expected = "...")]
        "crates/t/src/lib.rs": (
            "pub(crate) async unsafe extern \"C\" fn a() { MTLCopyAllDevices(); }\n"
            "fn with<F: Fn(&u32) -> u32>(f: F) { MTLCopyAllDevices(); }\n"
            "#[tokio::test]\nasync fn t1() { a(); }\n"
            "#[test]\n#[should_panic(expected = \"}\")]\nfn t2() { with(|x| *x); }\n", 2),
        # a waiver cannot silence a GPU API the test uses itself
        "crates/u/tests/direct.rs": (
            "#[test]\nfn d() {\n    // gpu-test-guard: cpu-only: claims so\n    MTLCopyAllDevices();\n}\n", 1),
        # gpu-test-gated stops the chain; it needs its condition and no API of its own
        "crates/v/src/lib.rs": (
            "fn native() { MTLCopyAllDevices(); }\n"
            "/// gpu-test-gated: only with a cached match the test home never has\n"
            "pub fn for_engine() { native(); }\n"
            "/// gpu-test-gated:\npub fn bare() { native(); }\n"
            "/// gpu-test-gated: says so\npub fn lying() { MTLCopyAllDevices(); }\n"
            "#[test]\nfn gated() { for_engine(); }\n", 2),
        # src method calls follow the types the body names
        "crates/w/src/lib.rs": (
            "pub struct Vt;\nimpl Vt {\n    pub fn new() -> Vt { Vt }\n"
            "    pub fn decode(&self) { VTDecompressionSessionCreate(); }\n}\n"
            "#[test]\nfn decodes() { let v = Vt::new(); v.decode(); }\n", 1),
        # an unreadable file
        "crates/x/src/gone.rs": (OSError("Permission denied"), 1),
        # trailing blanks and CRLF after a comment between #[test] and fn
        "crates/y/tests/crlf.rs": (
            "fn g() { MTLCopyAllDevices(); }\r\n#[test]\r\n// note  \r\nfn t() { g(); }\r\n", 1),
        # not UTF-8
        "crates/g/src/bad.rs": (None, 1),
    }
    failures = 0
    crates = {p.split("/")[1] for p in cases}
    deps = {c: ({"m"} if c == "n" else set()) for c in crates}
    errs = analyze({p: s for p, (s, _) in cases.items()}, deps)
    for path, (src, want) in cases.items():
        got = [e for e in errs if e.startswith(path + ":")]
        if len(got) != want:
            failures += 1
            print(f"self-test FAIL {path}: want {want} error(s), got {len(got)}: {got}")
    if failures:
        return 1
    print(f"self-test: {len(cases)} cases OK")
    return 0


def main(argv):
    if argv[1:] == ["--self-test"]:
        return self_test()
    if argv[1:] == ["--report"]:
        rows = []
        analyze(repo_files(), repo_deps(), rows)
        gpu = sum(1 for f, _ in rows if f.gpu)
        guarded = sum(1 for _, g in rows if g)
        blind = [f for f, g in rows if g and not f.gpu]
        waived = [f for f, _ in rows if getattr(f, "waived", False)]
        gated = list(GATED_SEEN)
        print(f"{len(rows)} tests, {gpu} GPU-capable, {guarded} guarded; "
              f"{len(blind)} guarded tests the lint cannot see reach the GPU:")
        for f in blind:
            print(f"  {f.path}:{f.line}: {f.name}")
        print(f"{len(waived)} tests waived as cpu-only:")
        for f in waived:
            print(f"  {f.path}:{f.line}: {f.name}")
        print(f"{len(gated)} functions marked gpu-test-gated:")
        for f in gated:
            print(f"  {f.path}:{f.line}: {f.name}: {f.gated}")
        return 0
    if argv[1:]:
        print(__doc__)
        return 2
    errors = analyze(repo_files(), repo_deps())
    for e in errors:
        print(e)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
