#!/usr/bin/env python3 -I
"""Build the DXIL test corpus for vmmate-dxil: compile HLSL sources with a native DXC.

  dxil-corpus.py build dgs     DirectX-Graphics-Samples (MIT) shaders
  dxil-corpus.py build dir:<name>=<path>   every .hlsl under <path> (entry points by name)
  dxil-corpus.py stats         what each set holds

Sources:  ~/.vmmate/cache/dxil-corpus/src/<set>/   (fetched by the dxil-v1 lane; DGS at
          e5975f9b0744fc5096dd593ed72bf8f5c004164f)
Output:   ~/.vmmate/cache/dxil-corpus/out/<set>/<relpath>.<entry>.<profile>.cso and
          manifest.json (per source: target, profile tried, dxc's error if none compiled)
DXC:      $VMMATE_DXC or ~/.vmmate/cache/tools/dxc/build/bin/dxc (v1.9.2609 built natively by
          the lane: NCSA licence; a test-corpus tool only, never shipped)

Targets per source file, in order:
1. a <FxCompile Include=...> item of a .vcxproj next to it (ShaderType, EntryPointName,
   ShaderModel; MiniEngine's default type is Compute);
2. the file name's suffix (...CS.hlsl, ...PS.hlsl, ...VS.hlsl, ...GS/HS/DS/MS/AS);
3. functions named VSMain / PSMain / CSMain / GSMain / HSMain / DSMain / MSMain / ASMain.
Each target compiles at the lowest shader model that works among 6.0, 6.2, 6.5, 6.6.
Library (ray tracing) targets are recorded and skipped.
"""
import concurrent.futures
import json
import os
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

ROOT = os.path.expanduser("~/.vmmate/cache/dxil-corpus")
DXC = os.environ.get("VMMATE_DXC", os.path.expanduser("~/.vmmate/cache/tools/dxc/build/bin/dxc"))
TYPES = {"Vertex": "vs", "Pixel": "ps", "Compute": "cs", "Geometry": "gs", "Hull": "hs",
         "Domain": "ds", "Mesh": "ms", "Amplification": "as", "Library": "lib"}
SUFFIX = re.compile(r"(CS|PS|VS|GS|HS|DS|MS|AS)(\d*)\.hlsl$")
ENTRY = re.compile(r"\b(VS|PS|CS|GS|HS|DS|MS|AS)Main\s*\(")
MODELS = ["6_0", "6_2", "6_5", "6_6"]


def vcxproj_items(src):
    """(abs path) -> (profile prefix, entry, model) from every .vcxproj under src."""
    out = {}
    for d, _, files in os.walk(src):
        for f in files:
            if not f.endswith(".vcxproj"):
                continue
            path = os.path.join(d, f)
            try:
                tree = ET.parse(path)
            except ET.ParseError:
                continue
            ns = {"m": "http://schemas.microsoft.com/developer/msbuild/2003"}
            default_type = "Compute" if "MiniEngine" in path else None
            for item in tree.getroot().iter("{%s}FxCompile" % ns["m"]):
                inc = item.get("Include")
                if not inc:
                    continue
                t = item.find("m:ShaderType", ns)
                e = item.find("m:EntryPointName", ns)
                sm = item.find("m:ShaderModel", ns)
                stype = t.text if t is not None and t.text else default_type
                if stype is None:
                    continue
                full = os.path.normpath(os.path.join(d, inc.replace("\\", "/")))
                out[full] = (TYPES.get(stype, "?"), (e.text if e is not None and e.text else "main"),
                             (sm.text if sm is not None and sm.text else None))
    return out


def targets(path, items):
    if path in items:
        p, e, _ = items[path]
        return [(p, e)]
    try:
        text = open(path, encoding="utf-8", errors="replace").read()
    except OSError:
        return []
    m = SUFFIX.search(os.path.basename(path))
    if m and re.search(r"\bmain\s*\(", text):
        return [(m.group(1).lower(), "main")]
    found = []
    for m in ENTRY.finditer(text):
        t = (m.group(1).lower(), m.group(1).upper() + "Main")
        if t not in found:
            found.append(t)
    return found


def compile_one(job):
    path, prefix, entry, out_base = job
    if prefix == "lib":
        return {"src": path, "entry": entry, "profile": "lib", "result": "skipped: library"}
    err = ""
    for m in MODELS:
        if prefix in ("ms", "as") and m < "6_5":
            continue
        prof = f"{prefix}_{m}"
        out = f"{out_base}.{entry}.{prof}.cso"
        incs = []
        d = os.path.dirname(path)
        for _ in range(4):  # shared headers sit up to a few levels above the shader
            incs += ["-I", d]
            d = os.path.dirname(d)
        cmd = [DXC, "-nologo", "-T", prof, "-E", entry, "-HV", "2021", *incs, "-Fo", out, path]
        try:
            r = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
        except subprocess.TimeoutExpired:
            err = "timeout"
            continue
        if r.returncode == 0 and os.path.exists(out):
            return {"src": path, "entry": entry, "profile": prof, "result": "ok", "out": out}
        err = (r.stderr or r.stdout).strip().splitlines()[:3]
    return {"src": path, "entry": entry, "profile": prefix, "result": "dxc failed", "error": err}


def build(setname, src):
    if not os.path.exists(DXC):
        sys.exit(f"no dxc at {DXC} (build it or set VMMATE_DXC)")
    out_dir = os.path.join(ROOT, "out", setname)
    os.makedirs(out_dir, exist_ok=True)
    items = vcxproj_items(src)
    jobs = []
    for d, _, files in os.walk(src):
        for f in sorted(files):
            if not f.lower().endswith(".hlsl"):
                continue
            path = os.path.join(d, f)
            rel = os.path.relpath(path, src)
            base = os.path.join(out_dir, rel.replace("/", "__"))
            for prefix, entry in targets(path, items):
                jobs.append((path, prefix, entry, base))
    with concurrent.futures.ThreadPoolExecutor(4) as ex:
        results = list(ex.map(compile_one, jobs))
    ok = sum(1 for r in results if r["result"] == "ok")
    json.dump({"set": setname, "src": src, "dxc": DXC, "results": results},
              open(os.path.join(out_dir, "manifest.json"), "w"), indent=1)
    print(f"{setname}: {len(jobs)} targets, {ok} compiled, "
          f"{sum(1 for r in results if r['result'].startswith('skipped'))} skipped, "
          f"{sum(1 for r in results if r['result'] == 'dxc failed')} dxc failures")


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    if sys.argv[1] == "build":
        for s in sys.argv[2:]:
            if s == "dgs":
                build("dgs", os.path.join(ROOT, "src", "dgs"))
            elif s.startswith("dir:") and "=" in s:
                name, path = s[4:].split("=", 1)
                build(name, os.path.abspath(path))
            else:
                sys.exit(f"unknown set {s}")
    elif sys.argv[1] == "stats":
        out = os.path.join(ROOT, "out")
        for s in sorted(os.listdir(out)) if os.path.isdir(out) else []:
            m = os.path.join(out, s, "manifest.json")
            if os.path.exists(m):
                r = json.load(open(m))["results"]
                print(s, len(r), "targets,", sum(1 for x in r if x["result"] == "ok"), "compiled")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
