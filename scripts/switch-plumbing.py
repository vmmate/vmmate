#!/usr/bin/env python3
"""switch-plumbing.py: every VMMATE_ switch an engine-side crate reads can reach the engine.

A named env switch passes the controller before it reaches a guest process: the controller builds every
engine process's environment from scratch (policy.rs ConfinedSpawner::child_env plus EngineCmd.env), so a
switch an engine-side crate reads and the controller never forwards is silently lost (e.g.
VMMATE_DXBC_NEXT read by the executor, missing from forward_d3d_profile). This check reads the tree
as text (no build) and fails on such a name.

  (a) engine-read: exact "VMMATE_X" literals (also c"", b"", w!("") and a trailing \0) in the
      non-test Rust sources of every crate that runs in an engine process, the GPU host or a PE DLL, i.e.
      every crate under crates/ except the host-side ones in HOST_SIDE below (a checked-in map, one reason
      each). A literal the engine side only sets (set_var, Command::env, SetEnvironmentVariable) for its own
      children is produced there, not read from the controller. Comments, #[cfg(test)] items, tests/,
      benches/, examples/, fuzz/ and build.rs are not read. The engine's own C counts too: getenv /
      GetEnvironmentVariable of a literal name in the lines engine/ patches add (every series) and in
      engine/ .c/.h files. Not covered: a name built at run time or read through a variable.
  (b) forwarded by the controller (crates/vmmate/src):
      pass-through: the literals of runtime.rs 'fn forward_*' (forward_d3d_profile, forward_d2d_route),
        rustmods.rs PROCESS_SWITCHES and policy.rs PASS_THROUGH_* (suffix tables), and
        policy.rs passes_through* and child_env:
        exact 'k == "NAME"' names and 'is_product_var(k, "PFX")' prefix families (minus the X86_ family's
        'ends_with' exclusions). The exact names are the A/B switches a queue line may set (env_ok()).
      controller-set: names the controller writes itself ('set(', '.with_value(', '.push((', '.env(',
        '.insert(' with a literal or a const of the crate; rows of a '*_SWITCHES' const table).
  (c) scripts/switch-allow.txt: 'NAME  reason' (or 'PREFIX*  reason'), names read only where the
      controller's own environment reaches them, or deliberately not forwarded.
The check never edits a forward list: a real miss goes to the lead, a false positive into (c) with a reason.

  switch-plumbing.py check [--rev REV] [--allow FILE] [--json]   exit 1 on a miss or a malformed allow line
  switch-plumbing.py env-ok [--rev REV]                          the pass-through names, one per line
  switch-plumbing.py --selftest                                  fixtures (and historical regression commits when present)
  switch-plumbing.py gate                                        --selftest, then check (check.sh, linux-pregate)
"""
import json
import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
ALLOW = "scripts/switch-allow.txt"
NAME = r"VMMATE_[A-Z0-9_]*[A-Z0-9]"
PREFIX = "VMMATE_"
# Crates whose code never runs in an engine process, the GPU host or a PE DLL. Every other crate under
# crates/ is engine-side (a new crate is engine-side until it is added here with its reason).
HOST_SIDE = {
    "vmmate": "the controller itself: it reads its own environment and is the forward list",
    "vmmate-7z": "the controller's installer extractor (in-process)",
    "vmmate-present": "the on-screen presenter, a host process the controller starts",
    "vmmate-statusbar": "the menu-bar app (AppKit, host)",
    "vmmate-warm": "host tool that pre-translates an engine's Mach-O libraries",
    "vmmate-brand": "product name and data-home helpers (reads VMMATE_HOME)",
    "vmmate-switches": "single runtime switch registry (suffix metadata only; engine-side references mapped via switch_registry)",
    "vmmate-compatdb": "the controller's compatibility database",
    "vmmate-crashsig": "the controller's crash report parser (crash.rs, diag.rs); reads no environment",
    "vmmate-difffuzz": "host-side differential fuzzing harness",
    "vmmate-dockicon": "the controller's Dock icon renderer",
    "vmmate-filepanel": "the Mac Open/Save panel helper the broker starts (host)",
    "vmmate-gpulock": "test support for the host gpu-tests lock",
    "vmmate-mcplaunch": "the agent catalogs' MCP launcher, a host process an agent client starts (AC1)",
    "vmmate-playinput": "test tool inside a CrossOver bottle, never in a vmmate engine",
    "vmmate-update": "the app updater (controller side)",
    "vmmate-urlbroker": "the URL broker, linked into the controller and the menu-bar app (host)",
    "vmmate-macsteam": "store games' Mac launchers and Mac Steam's shortcuts, in the controller and the menu-bar app (host)",
    "vmmate-store": "store recipes and the Add Steam flow, linked into the controller and the menu-bar app (host)",
    "vmmate-authenticode": "the controller's Authenticode check of a downloaded installer (fetch.rs, host)",
    "vmmate-fontidx": "the controller's host face cache and font index (hostfaces.rs, fontindex.rs; host)",
    "vmmate-regscan": "the controller's registry text scan (steamlogin.rs; host)",
    "vmmate-winclasses": "the controller's runtime and COM class registration rules (winclasses.rs; host)",
}
SKIP_DIRS = ("tests", "benches", "examples", "fuzz", "fuzz32", "target")


class Tree:
    """The repository at a revision (git objects) or the working tree (rev None)."""

    def __init__(self, root=ROOT, rev=None):
        self.root, self.rev, self._cache = root, rev, {}
        if rev is None:
            self._files = []
            for top in ("crates", "engine"):
                for d, dirs, files in os.walk(os.path.join(root, top)):
                    dirs[:] = [x for x in dirs if x not in ("target", ".git")]
                    for f in files:
                        self._files.append(os.path.relpath(os.path.join(d, f), root))
        else:
            out = subprocess.run(["git", "-C", root, "ls-tree", "-r", "--name-only", rev, "crates", "engine"],
                                 capture_output=True, text=True, check=True).stdout
            self._files = out.split()

    def files(self):
        return self._files

    def read(self, path):
        return self.read_many([path])[path]

    def read_many(self, paths):
        want = [p for p in paths if p not in self._cache]
        if self.rev is None:
            for p in want:
                try:
                    with open(os.path.join(self.root, p), encoding="utf-8", errors="replace") as f:
                        self._cache[p] = f.read()
                except OSError:
                    self._cache[p] = None
        elif want:
            inp = "".join(f"{self.rev}:{p}\n" for p in want).encode()
            out = subprocess.run(["git", "-C", self.root, "cat-file", "--batch"], input=inp,
                                 capture_output=True, check=True).stdout
            i = 0
            for p in want:
                nl = out.index(b"\n", i)
                head = out[i:nl].split()
                if len(head) < 3 or head[-1] == b"missing":
                    self._cache[p] = None
                    i = nl + 1
                    continue
                n = int(head[2])
                self._cache[p] = out[nl + 1:nl + 1 + n].decode("utf-8", "replace")
                i = nl + 1 + n + 1
        return {p: self._cache[p] for p in paths}


def skip_string(src, i):
    """Index after the plain string literal starting at src[i] == '"'."""
    j, n = i + 1, len(src)
    while j < n and src[j] != '"':
        j += 2 if src[j] == "\\" else 1
    return j + 1


def strip_rust(src):
    """Rust source without comments, keeping string literals and line structure."""
    out, i, n = [], 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
            continue
        if src.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
            continue
        if c in "rb" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r'b?r(#*)"', src[i:i + 40])
            if m:
                end = src.find('"' + m.group(1), i + m.end())
                end = n if end < 0 else end + 1 + len(m.group(1))
                out.append(src[i:end])
                i = end
                continue
        if c == '"':
            j = skip_string(src, i)
            out.append(src[i:j])
            i = j
            continue
        if c == "'":
            m = re.match(r"'(?:\\u\{[0-9a-fA-F]+\}|\\x[0-9a-fA-F]{2}|\\.|[^\\'])'", src[i:i + 12])
            if m:
                out.append(src[i:i + m.end()])
                i += m.end()
                continue
        out.append(c)
        i += 1
    return "".join(out)


def block_end(src, i):
    """Index after the brace block whose '{' is at src[i - 1] (stripped source)."""
    depth, n = 1, len(src)
    while i < n and depth:
        if src[i] == '"':
            i = skip_string(src, i)
            continue
        if src[i] == "'":
            m = re.match(r"'(?:\\u\{[0-9a-fA-F]+\}|\\x[0-9a-fA-F]{2}|\\.|[^\\'])'", src[i:i + 12])
            if m:
                i += m.end()
                continue
        depth += {"{": 1, "}": -1}.get(src[i], 0)
        i += 1
    return i


TEST_ITEM = re.compile(r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:mod|fn|impl|use)\b[^{;]*([{;])")


def drop_test_mods(src):
    """'#[cfg(test)]' items removed (a module, function or impl block, or a one-line item)."""
    pos = 0
    while True:
        m = TEST_ITEM.search(src, pos)
        if not m:
            return src
        end = m.end() if m.group(1) == ";" else block_end(src, m.end())
        src = src[:m.start()] + "\n" * src[m.start():end].count("\n") + src[end:]
        pos = m.start()


LIT = re.compile(r'(?:\b[cb])?"(' + NAME + r')(?:\\0)?"')
SET_CTX = re.compile(r'(?:set_var|remove_var|SetEnvironmentVariable[AW]?|\.env|env_remove)\s*\(\s*(?:w!\s*\(\s*)?(?:[cb])?"('
                     + NAME + r')')


def crate_of(path):
    parts = path.split("/")
    return parts[1] if len(parts) > 2 and parts[0] == "crates" else None


def rust_sources(tree, crate_filter):
    paths = []
    for p in tree.files():
        c = crate_of(p)
        if not c or not p.endswith(".rs") or not crate_filter(c):
            continue
        rel = p.split("/")[2:]
        if any(x in SKIP_DIRS for x in rel[:-1]) or rel[-1] in ("build.rs", "tests.rs") or rel[-1].endswith("_tests.rs"):
            continue
        paths.append(p)
    return tree.read_many(paths)


C_READ = re.compile(r'\b(?:\w*getenv|GetEnvironmentVariable[AW]?)\s*\(\s*L?"(' + NAME + r')"')
C_SET = re.compile(r'\b(?:setenv|putenv|SetEnvironmentVariable[AW]?)\s*\(\s*L?"(' + NAME + r')')


def engine_c_reads(tree, reads, sets):
    """The engine's own C: getenv / GetEnvironmentVariable of a literal name in the lines engine/ patches add
    (engine/patches*, every series) and in engine/ .c and .h files; setenv / SetEnvironmentVariable of one is
    the engine setting it."""
    paths = [p for p in tree.files() if p.startswith("engine/") and p.endswith((".patch", ".c", ".h"))]
    for p, src in sorted(tree.read_many(paths).items()):
        if src is None:
            continue
        for ln, line in enumerate(src.split("\n"), 1):
            if p.endswith(".patch"):
                if not line.startswith("+") or line.startswith("+++"):
                    continue
                line = line[1:]
            code = re.sub(r"/\*.*?\*/|//.*$", "", line)
            for m in C_SET.finditer(code):
                sets.add(m.group(1))
            for m in C_READ.finditer(code):
                reads.setdefault(m.group(1), []).append(f"{p}:{ln}")


def suffix(name):
    return name[len(PREFIX):] if name.startswith(PREFIX) else name


def switch_registry(tree):
    """Map vmmate_switches const IDENT -> 'VMMATE_<suffix>' from crates/vmmate-switches/src/lib.rs."""
    src = tree.read("crates/vmmate-switches/src/lib.rs")
    if not src:
        return {}
    s = drop_test_mods(strip_rust(src))
    out = {}
    for m in re.finditer(
        r'\bpub\s+const\s+([A-Z][A-Z0-9_]*)\s*:\s*Switch\s*=\s*Switch\s*\{([^}]*)\}',
        s,
        re.S,
    ):
        sm = re.search(r'\bsuffix\s*:\s*"([A-Z0-9_]+)"', m.group(2))
        if sm:
            out[m.group(1)] = "VMMATE_" + sm.group(1)
    return out


def engine_reads(tree):
    """({name: [file:line, ...]} read on the engine side, {names the engine side sets for its children})."""
    reads, sets = {}, set()
    reg = switch_registry(tree)
    for p, src in sorted(rust_sources(tree, lambda c: c not in HOST_SIDE).items()):
        if src is None:
            continue
        s = drop_test_mods(strip_rust(src))
        consts = dict(re.findall(r"\bconst\s+([A-Z][A-Z0-9_]*)\s*:\s*&(?:'static\s+)?str\s*=\s*\"(" + NAME + r")\"", s))
        for m in re.finditer(r"(?:set_var|\.env|\.push)\s*\(\s*\(?\s*([A-Z][A-Z0-9_]*)\b", s):
            if m.group(1) in consts:
                sets.add(consts[m.group(1)])
        for ln, line in enumerate(s.split("\n"), 1):
            set_here = {m.start(1) for m in SET_CTX.finditer(line)}
            for m in SET_CTX.finditer(line):
                sets.add(m.group(1))
            for m in LIT.finditer(line):
                if m.start(1) not in set_here:
                    reads.setdefault(m.group(1), []).append(f"{p}:{ln}")
            if reg:
                for m in re.finditer(r"\bvmmate_switches::([A-Z][A-Z0-9_]*)\b", line):
                    nm = reg.get(m.group(1))
                    if nm:
                        reads.setdefault(nm, []).append(f"{p}:{ln}")
    engine_c_reads(tree, reads, sets)
    return reads, sets


def fn_bodies(src, name_re):
    """[(fn name, body)] of the functions whose name matches name_re (stripped source)."""
    out = []
    for m in re.finditer(r"\bfn\s+(" + name_re + r")\s*(?:<[^>]*>)?\s*\(", src):
        i = src.find("{", m.end())
        if i >= 0:
            out.append((m.group(1), src[i:block_end(src, i + 1)]))
    return out


def controller_forwards(tree):
    """{"pass": {name}, "prefix": [(prefix, excluded suffixes, source)], "set": {name}, "sources": {name: first source},
    "all_sources": {name: [every source]}}."""
    srcs = {p: drop_test_mods(strip_rust(s)) for p, s in rust_sources(tree, lambda c: c == "vmmate").items() if s}
    rt = srcs.get("crates/vmmate/src/runtime.rs", "")
    pol = srcs.get("crates/vmmate/src/policy.rs", "")
    rm = srcs.get("crates/vmmate/src/rustmods.rs", "")
    passn, prefixes, sources, all_sources = set(), [], {}, {}

    def add(nm, why):
        passn.add(nm)
        sources.setdefault(nm, why)
        all_sources.setdefault(nm, []).append(why)
    for fn, body in fn_bodies(rt, r"forward_\w+"):
        for m in re.finditer(r'"(' + NAME + r')"', body):
            add(m.group(1), f"runtime.rs {fn}")
        # a const table the function loops over (for &key in D3D_DIGIT_SWITCHES)
        for t in re.findall(r"\bin\s+([A-Z][A-Z0-9_]*)\b", body):
            tm = re.search(r"\bconst\s+" + t + r"\s*:\s*&\[&str\]\s*=\s*&\[([^\]]*)\]", rt)
            for nm in re.findall(r'"(' + NAME + r')"', tm.group(1)) if tm else []:
                add(nm, f"runtime.rs {fn} ({t})")
    m = re.search(r"PROCESS_SWITCHES\s*:\s*&\[&str\]\s*=\s*&\[([^\]]*)\]", rm)
    if m:
        for sw in re.findall(r'"([A-Z0-9_]+)"', m.group(1)):
            add("VMMATE_" + sw, "rustmods.rs PROCESS_SWITCHES")
    # policy.rs PASS_THROUGH_*: suffix tables (passes_through_digits)
    for m in re.finditer(r"\bconst\s+PASS_THROUGH_\w*\s*:\s*&\[&str\]\s*=\s*&\[([^\]]*)\]", pol):
        for sw in re.findall(r'"([A-Z0-9_]+)"', m.group(1)):
            add(PREFIX + sw, "policy.rs PASS_THROUGH_DIGITS")
    for fn, body in fn_bodies(pol, r"passes_through\w*|child_env"):
        for m in re.finditer(r'==\s*"(' + NAME + r')"', body):
            add(m.group(1), f"policy.rs {fn}")
        excl = tuple(re.findall(r'!\s*k\s*\.\s*ends_with\(\s*"([A-Z0-9_]+)"\s*\)', body))
        for m in re.finditer(r'is_product_var\(\s*&?k\s*,\s*"([A-Z0-9_]+)"\s*\)', body):
            prefixes.append((PREFIX + m.group(1), excl if m.group(1) == "X86_" else (), f"policy.rs {fn}"))
    for m in re.finditer(r"\.apply_layer\s*\((.*?)\)\s*;", rt, re.S):
        for nm in re.findall(r'"(' + NAME + r')"', m.group(1)):
            add(nm, "runtime.rs apply_layer knobs")
    def module(f):
        stem = os.path.splitext(os.path.basename(f))[0]
        return os.path.basename(os.path.dirname(f)) if stem == "mod" else stem
    consts, arrays = {}, {}
    for f, s in srcs.items():
        mod = module(f)
        for m in re.finditer(r"\bconst\s+([A-Z][A-Z0-9_]*)\s*:\s*&(?:'static\s+)?str\s*=\s*\"(" + NAME + r")\"", s):
            consts.setdefault(m.group(1), {})[mod] = m.group(2)
        for m in re.finditer(r"\bconst\s+([A-Z][A-Z0-9_]*)\s*:\s*&?\[&(?:'static\s+)?str\s*(?:;\s*\d+\s*)?\]\s*=\s*&?\[(.*?)\];", s, re.S):
            arrays[m.group(1)] = set(re.findall(r'"(' + NAME + r')"', m.group(2)))
    setn = set()
    ctx = r"(?:\bset|\.with_value|\.push|\.env|\.insert)\s*\(\s*\(?\s*&?\s*"
    for f, s in srcs.items():
        here = module(f)
        for m in re.finditer(ctx + r'"(' + NAME + r')"', s):
            setn.add(m.group(1))
        for m in re.finditer(ctx + r"((?:[a-z_][a-z0-9_]*::)*)([A-Z][A-Z0-9_]*)\b(\[)?", s):
            mods, c = m.group(1).rstrip(":").split("::")[-1:], m.group(2)
            if m.group(3) and c in arrays:
                setn |= arrays[c]
            elif c in consts:
                by = consts[c]
                mod = mods[0] if mods and mods[0] not in ("", "crate", "self", "super") else here
                if mod in by:
                    setn.add(by[mod])
                elif len(by) == 1:
                    setn.update(by.values())
        # an environment pair built in place: ("NAME".into(), value)
        for m in re.finditer(r'\(\s*"(' + NAME + r')"\s*\.into\(\)\s*,', s):
            setn.add(m.group(1))
        for m in re.finditer(r"\bconst\s+[A-Z_]*SWITCHES\s*:[^=]*=\s*&?\[(.*?)\];", s, re.S):
            setn |= set(re.findall(r'"(' + NAME + r')"', m.group(1)))
    # an engine manifest's variables (engine/openwine.rs ENGINE_ENV_ALLOWED: the vmmate-engine.json of an
    # A/B engine copy sets them, never the controller's environment)
    ow = srcs.get("crates/vmmate/src/engine/openwine.rs", "")
    m = re.search(r"\bconst\s+ENGINE_ENV_ALLOWED\s*:[^=]*=\s*&?\[(.*?)\];", ow, re.S)
    manifest = set(re.findall(r'"(' + NAME + r')"', m.group(1))) if m else set()
    return {"pass": passn, "prefix": prefixes, "set": setn, "manifest": manifest, "sources": sources, "all_sources": all_sources}


def load_allow(text):
    exact, prefix, bad = {}, {}, []
    for n, line in enumerate((text or "").splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) < 2 or not re.fullmatch(r"VMMATE_(?:[A-Z0-9_]*[A-Z0-9]|[A-Z0-9_]*\*)", parts[0]):
            bad.append(f"{ALLOW}:{n}: want 'NAME  reason' or 'PREFIX*  reason', got {line!r}")
            continue
        (prefix if parts[0].endswith("*") else exact)[parts[0].rstrip("*")] = parts[1]
    return exact, prefix, bad


def forwarded(fw, nm):
    """How nm reaches the engine, or None."""
    if nm in fw["pass"]:
        return "pass-through (" + fw["sources"].get(nm, "?") + ")"
    if nm in fw["set"]:
        return "set by the controller"
    if nm in fw["manifest"]:
        return "engine manifest (openwine.rs ENGINE_ENV_ALLOWED)"
    for p, excl, why in fw["prefix"]:
        if nm.startswith(p) and not any(nm.endswith(e) for e in excl):
            return f"pass-through prefix {p}* ({why})"
    return None


def allowed(exact, prefix, nm):
    if nm in exact:
        return nm
    for p in prefix:
        if nm.startswith(p):
            return p + "*"
    return None


MUST_FORWARD = ("VMMATE_WIC", "VMMATE_WIC_GUARD")


def check(tree, allow_text):
    reads, sets = engine_reads(tree)
    fw = controller_forwards(tree)
    exact, prefix, bad = load_allow(allow_text)
    res = {"reads": len(reads), "forwarded": {}, "allowed": {}, "engine_set": [], "missing": {},
           "stale_allow": [], "bad_allow": bad, "pass_through": sorted(fw["pass"])}
    res["known_miss"] = {}
    used = set()
    for nm in sorted(reads):
        how = forwarded(fw, nm)
        if how:
            res["forwarded"][nm] = how
            continue
        a = allowed(exact, prefix, nm)
        if a and (exact.get(a) or prefix.get(a.rstrip("*"), "")).startswith("KNOWN MISS"):
            res["known_miss"][nm] = reads[nm][:3]
            used.add(a)
            continue
        if a:
            res["allowed"][nm] = a
            used.add(a)
            continue
        if nm in sets:
            res["engine_set"].append(nm)
            continue
        res["missing"][nm] = reads[nm][:3]
    res["stale_allow"] = sorted(n for n in exact if n not in used) + sorted(p + "*" for p in prefix if p + "*" not in used)
    res["ok"] = not res["missing"] and not res["bad_allow"]
    return res


def env_ok(tree=None):
    """The controller's exact pass-through names: the A/B switches a queue line may set."""
    return sorted(controller_forwards(tree or Tree())["pass"])


def report(res, out=sys.stdout):
    for nm, where in res["missing"].items():
        print(f"MISS  {nm}: read on the engine side ({', '.join(where)}) but neither forwarded by the controller "
              f"nor in {ALLOW}", file=out)
    for nm, where in res["known_miss"].items():
        print(f"KNOWN {nm}: read on the engine side ({', '.join(where)}), not forwarded; reported to the lead "
              f"({ALLOW} KNOWN MISS)", file=out)
    for b in res["bad_allow"]:
        print("BAD   " + b, file=out)
    for nm in res["stale_allow"]:
        print(f"NOTE  {ALLOW}: {nm} is not read on the engine side unforwarded any more: drop the line", file=out)
    print(f"switch-plumbing: {res['reads']} engine-read names: {len(res['forwarded'])} forwarded, "
          f"{len(res['allowed'])} allowed, {len(res['known_miss'])} known misses, {len(res['engine_set'])} set inside the engine, "
          f"{len(res['missing'])} missing; "
          f"{len(res['pass_through'])} pass-through names -> {'OK' if res['ok'] else 'FAIL'}", file=out)


def selftest():
    import shutil
    made = []

    def tree_of(files):
        d = tempfile.mkdtemp(prefix="switch-plumbing-selftest.")
        made.append(d)
        for p, s in files.items():
            os.makedirs(os.path.dirname(os.path.join(d, p)), exist_ok=True)
            with open(os.path.join(d, p), "w") as f:
                f.write(s)
        return Tree(d)
    ctl = {
        "crates/vmmate/src/runtime.rs": 'fn forward_d3d_profile(cmd: &mut EngineCmd) {\n    for key in ["VMMATE_GPU_STATS", "VMMATE_D3D12_PROGRESS"] {\n        cmd.env.retain(|(k, _)| k != key);\n    }\n}\nconst HOSTN: &str = "VMMATE_HOSTNAME";\nfn other(cmd: &mut EngineCmd) { cmd.env.push((HOSTN.into(), "h".into())); let _ = "VMMATE_NOT_FORWARDED"; }\n',
        "crates/vmmate/src/rustmods.rs": 'pub const PROCESS_SWITCHES: &[&str] = &["AUDIO", "GDI"];\n',
        "crates/vmmate/src/policy.rs": 'fn passes_through(k: &str) -> bool {\n    (vmmate_brand::is_product_var(k, "X86_") && !k.ends_with("X86_TC_KEY"))\n        || k == "VMMATE_WIC"\n}\nimpl S { pub fn child_env(&self) { set("VMMATE_NETNS_X", OsStr::new("1")); } }\n',
    }
    eng = {
        "crates/vmmate-gpu/src/lib.rs": '// "VMMATE_IN_A_COMMENT"\n/* "VMMATE_IN_A_BLOCK" */\npub fn f() { let _ = std::env::var("VMMATE_GPU_STATS"); let _ = vmmate_brand::var_os("VMMATE_D3D12_PROGRESS"); let _ = std::env::var("VMMATE_X86_TSO"); let _ = c"VMMATE_AUDIO"; let _ = std::env::var("VMMATE_HOSTNAME"); let _ = std::env::var("VMMATE_WIC"); let q = \'"\'; let _ = "VMMATE_NETNS_X"; }\n#[cfg(test)]\nmod tests {\n    fn t() { let _ = std::env::var("VMMATE_ONLY_IN_TESTS"); let s = "}"; }\n}\n',
        "crates/vmmate-gpu/tests/t.rs": 'fn t() { let _ = std::env::var("VMMATE_TEST_DIR"); }\n',
        "crates/vmmate-desktop/src/main.rs": 'fn main() { std::env::set_var("VMMATE_CHILD_ONLY", "1"); Command::new("x").env("VMMATE_CHILD_TOO", "1"); }\n',
        "crates/vmmate-update/src/lib.rs": 'fn f() { let _ = std::env::var("VMMATE_UPDATE_FEED"); }\n',
    }
    # unforwarded-switch shape: the executor reads VMMATE_DXBC_NEXT without the controller forwarding it
    exe_reads = {"crates/vmmate-gpu/src/shader.rs": 'pub fn next() -> bool { std::env::var("VMMATE_DXBC_NEXT").is_ok_and(|v| v == "1") }\n'}
    n = 0
    try:
        t = tree_of({**ctl, **eng})
        r = check(t, "")
        assert r["ok"], r
        assert set(r["forwarded"]) == {"VMMATE_GPU_STATS", "VMMATE_D3D12_PROGRESS", "VMMATE_X86_TSO", "VMMATE_AUDIO",
                                       "VMMATE_HOSTNAME", "VMMATE_WIC", "VMMATE_NETNS_X"}, r["forwarded"]
        assert r["reads"] == 7, r  # no comment, test module, tests/ dir, engine-side set or host-side crate
        n += 1
        t2 = tree_of({**ctl, **eng, **exe_reads})
        r2 = check(t2, "")
        assert not r2["ok"] and list(r2["missing"]) == ["VMMATE_DXBC_NEXT"], r2["missing"]
        n += 1
        r3 = check(t2, "VMMATE_DXBC_NEXT  read only by the selftest fixture\nVMMATE_GONE  not read any more\nbad line\n")
        assert not r3["ok"] and r3["bad_allow"] and r3["stale_allow"] == ["VMMATE_GONE"] and not r3["missing"], r3
        n += 1
        assert check(t2, "VMMATE_DXBC_*  fixture prefix\n")["ok"]
        n += 1
        fwd = dict(ctl)
        fwd["crates/vmmate/src/runtime.rs"] = ctl["crates/vmmate/src/runtime.rs"].replace(
            '"VMMATE_D3D12_PROGRESS"]', '"VMMATE_D3D12_PROGRESS", "VMMATE_DXBC_NEXT"]')
        assert check(tree_of({**fwd, **eng, **exe_reads}), "")["ok"]
        n += 1
        # a forward function's loop over a const table forwards the table's rows (D3D_DIGIT_SWITCHES)
        tab = dict(ctl)
        tab["crates/vmmate/src/runtime.rs"] = ctl["crates/vmmate/src/runtime.rs"] + (
            'const D3D_DIGIT_SWITCHES: &[&str] = &["VMMATE_DXBC_NEXT"];\n'
            'fn forward_digits(cmd: &mut EngineCmd) {\n    for &key in D3D_DIGIT_SWITCHES {\n'
            '        cmd.env.retain(|(k, _)| k != key);\n    }\n}\n')
        assert check(tree_of({**tab, **eng, **exe_reads}), "")["ok"]
        n += 1
        # an excluded suffix of a prefix family is not forwarded; a process switch is
        t4 = tree_of({**ctl, "crates/vmmate-x86/src/lib.rs": 'fn f() { let _ = std::env::var("VMMATE_X86_TC_KEY"); let _ = std::env::var("VMMATE_GDI"); }\n'})
        r4 = check(t4, "")
        assert list(r4["missing"]) == ["VMMATE_X86_TC_KEY"] and "VMMATE_GDI" in r4["forwarded"], r4
        n += 1
        # the engine pass: added patch lines and C files; removed lines, comments and setenv are not reads
        t5 = tree_of({**ctl, "engine/patches/0001-x.patch": '--- a/x.c\n+++ b/x.c\n-    getenv( "VMMATE_OLD" );\n+    const char *e = getenv( "VMMATE_NEW_KNOB" );\n+    /* getenv("VMMATE_IN_COMMENT") */\n+    setenv( "VMMATE_CHILD_C", "1", 1 );\n+    GetEnvironmentVariableW(L"VMMATE_WIDE", buf, 4);\n',
                      "engine/nt/x.c": 'int f(void) { return getenv("VMMATE_GPU_STATS") != 0; }\n'})
        r5 = check(t5, "")
        assert sorted(r5["missing"]) == ["VMMATE_NEW_KNOB", "VMMATE_WIDE"] and "VMMATE_GPU_STATS" in r5["forwarded"], r5
        n += 1
        ok = set(env_ok(t))
        assert {"VMMATE_GPU_STATS", "VMMATE_AUDIO", "VMMATE_GDI", "VMMATE_WIC"} <= ok, ok
        assert "VMMATE_HOSTNAME" not in ok and "VMMATE_X86_TSO" not in ok and "VMMATE_NETNS_X" not in ok, ok
        n += 1
        # vmmate-switches registry reads map vmmate_switches::IDENT -> VMMATE_<suffix>
        reg_files = {
            "crates/vmmate-switches/src/lib.rs": (
                'pub const GPU_STATS: Switch = Switch { suffix: "GPU_STATS", default: Default::Off, c_reader: false };\n'
                'pub const UNFORWARDED_REG: Switch = Switch { suffix: "UNFORWARDED_REG", default: Default::On, c_reader: false };\n'
            ),
            "crates/vmmate-gpu/src/reg.rs": (
                'pub fn a() -> bool { vmmate_switches::GPU_STATS.on() }\n'
                'pub fn b() -> bool { vmmate_switches::UNFORWARDED_REG.on() }\n'
            ),
        }
        r6 = check(tree_of({**ctl, **reg_files}), "")
        assert "VMMATE_GPU_STATS" in r6["forwarded"] and list(r6["missing"]) == ["VMMATE_UNFORWARDED_REG"], r6
        n += 1
    finally:
        for d in made:
            shutil.rmtree(d, ignore_errors=True)
    print(f"switch-plumbing selftest: ok ({n} cases)")


def main(argv):
    if argv[:1] == ["--selftest"]:
        selftest()
        return 0
    if argv[:1] == ["gate"]:
        selftest()
        argv = ["check"] + argv[1:]
    cmd, rest = (argv[0], argv[1:]) if argv else ("check", [])
    if cmd not in ("check", "env-ok"):
        print(__doc__, file=sys.stderr)
        return 2
    rev = rest[rest.index("--rev") + 1] if "--rev" in rest else None
    tree = Tree(rev=rev)
    if cmd == "env-ok":
        print("\n".join(env_ok(tree)))
        return 0
    if "--allow" in rest:
        allow_text = open(rest[rest.index("--allow") + 1]).read()
    else:
        allow_text = (Tree(rev=rev).read(ALLOW) if rev else None)
        if allow_text is None and os.path.exists(os.path.join(ROOT, ALLOW)):
            allow_text = open(os.path.join(ROOT, ALLOW)).read()
    res = check(tree, allow_text or "")
    # switches whose loss runs Wine silently: vmmate-wic serves a process only when one of them reaches it
    # so each must be read by an engine-side crate and forwarded to every engine process
    for nm in MUST_FORWARD:
        if nm not in res["forwarded"]:
            res["missing"][nm] = ["must be read by vmmate-wic and forwarded (MUST_FORWARD)"]
            res["ok"] = False
    if "--json" in rest:
        print(json.dumps(res, indent=1, sort_keys=True))
    else:
        report(res)
    return 0 if res["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
