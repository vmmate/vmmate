#!/usr/bin/env python3 -I
"""Wine's gdi32 conformance tests against vmmate-gdi on Linux Wine.

  scripts/gdi-wine-tests.py [--dir DIR] [--arch x86_64,i386] [--arms off,gdi,gdi-dc] [--units a,b]
        [--timeout SEC] [--out DIR] [--jobs N] [--display :N [--label +x11]] [--no-build] [--write]
  scripts/gdi-wine-tests.py --from RESULTS.json --write [--dir DIR]   table from an earlier run's results
  scripts/gdi-wine-tests.py --print-dir     the patched build's directory (DIR/build), nothing built
  scripts/gdi-wine-tests.py --selftest      the arm checks, the comparison and the table (no Wine)

DIR (default $VMMATE_GDI_WINE_DIR or ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/gdi-parity/wine-linux-gdi) holds one Linux Wine 11.18 build
whose win32u carries the engine's GDI glue as it is: engine/patches 0216 (primitive slots), 0217 (DC table),
0219 (object table) and 0220 (full-handle dec), applied in order to the pinned tarball before
scripts/wine-linux-build.sh --dir DIR builds it (its pins, its configure; a rerun is incremental, and a
change to the patches re-extracts the sources). One Linux shim, until the lead amends 0216: glibc declares
dladdr and Dl_info only under _GNU_SOURCE, so it is defined at the top of dibdrv/dc.c when 0216 does not.
vmmate-gdi is built as a Linux cdylib and installed beside win32u.so as libvmmate_gdi.dylib, the name the glue
dlopen()s (the extension is not checked); i386 test exes reach the same LP64 win32u.so through new WoW64, as on
the Mac.

Every unit of gdi32_test.exe runs in three arms, each in its own fresh prefix: "off" (no switch: Wine's DIB
engine, the glue inert), "gdi" (VMMATE_GDI=1) and "gdi-dc" (VMMATE_GDI=1 VMMATE_GDI_DC=1). VMMATE_GDI_LOG=1 makes
the library print what it took over, so an arm whose output lacks "vmmate-gdi: funcs_" (and, for gdi-dc,
"vmmate-gdi: DC table on") is "not-loaded", and an off run that prints either fails the harness. Results are
compared with scripts/face-wine-tests.py's parser and verdicts (off = the baseline, each switch arm = the
face): same, shared, face-better, face-only; a failure text (site plus message, e.g. dib.c's hash) the switch
arm prints more often than off makes it face-only too. --no-build (the pregate) never builds Wine: a missing
build, or one older than the current glue, is a named SKIP. A face-only site listed in KNOWN with its reason is accepted;
any other one fails the run (exit 1). --display runs every arm on that X server (DIR must then hold a
build configured with X, e.g. one configured before wine-linux-build.sh ran; FP1's own configure is
--without-x, where gdi32:dc and clipping cannot create windows); its rows are labelled "<arch>+x11".
--write merges into docs/compat/gdi-parity.json and regenerates
docs/compat/gdi-parity.md. Linux x86_64 only; the build, prefixes and logs are scratch, never committed.
"""
import hashlib
import importlib.util
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from collections import Counter

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, "docs", "compat", "gdi-parity.json")
TABLE = os.path.join(ROOT, "docs", "compat", "gdi-parity.md")
WLB = os.path.join(ROOT, "scripts", "wine-linux-build.sh")
GLUE = ["0216-win32u-dibdrv-vmmate-gdi.patch", "0217-win32u-vmmate-gdi-dc-table.patch",
        "0219-win32u-vmmate-gdi-object-table.patch", "0220-win32u-gdi-dec-full-handle.patch"]

_spec = importlib.util.spec_from_file_location("face_wine_tests", os.path.join(ROOT, "scripts", "face-wine-tests.py"))
fwt = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(fwt)

ARCHES = {"x86_64": "x86_64-windows", "i386": "i386-windows"}
# arm -> (environment, the VMMATE_GDI_LOG lines that prove the library took over)
ARMS = {
    "off": ({}, ()),
    "gdi": ({"VMMATE_GDI": "1", "VMMATE_GDI_LOG": "1"}, ("vmmate-gdi: funcs_", "!vmmate-gdi: DC table on")),
    "gdi-dc": ({"VMMATE_GDI": "1", "VMMATE_GDI_DC": "1", "VMMATE_GDI_LOG": "1"},
               ("vmmate-gdi: funcs_", "vmmate-gdi: DC table on")),
}
# "<arm> <arch> <unit> <site>" (arm and arch may be "*") -> why the face-only failure is accepted
KNOWN = {}
# font: Linux fonts differ from the Mac's and FP1's build has no FreeType, so it is recorded, never chased
RECORD_ONLY = {"font"}


def die(msg, code=2):
    print(f"gdi-wine-tests: {msg}", file=sys.stderr)
    sys.exit(code)


def pins():
    text = open(WLB).read()
    ver = re.search(r'^WINE_VERSION=(\S+)', text, re.M).group(1)
    url = re.search(r'^WINE_URL="(\S+)"', text, re.M).group(1).replace("${WINE_VERSION}", ver)
    sha = re.search(r'^WINE_SHA256=(\w+)', text, re.M).group(1)
    return ver, url, sha


def glue_digest():
    h = hashlib.sha256()
    for p in GLUE:
        h.update(p.encode() + b"\0" + open(os.path.join(ROOT, "engine", "patches", p), "rb").read())
    return h.hexdigest()


def gnu_source_shim(dc_c):
    """Define _GNU_SOURCE at the top of dibdrv/dc.c unless the glue already does -> True when added."""
    text = open(dc_c).read()
    if "_GNU_SOURCE" in text:
        return False
    i = text.index("#include")
    with open(dc_c, "w") as f:
        f.write(text[:i] + "#ifndef _GNU_SOURCE\n#define _GNU_SOURCE\n#endif\n" + text[i:])
    return True


def prepare(d, jobs, build_wine=True):
    """Patched sources and the build -> (build dir, shim added). Without build_wine (--no-build) nothing is
    built: a build that is missing or predates the current glue is a named SKIP (exit 0)."""
    ver, url, sha = pins()
    os.makedirs(d, exist_ok=True)
    tarball = os.path.join(d, f"wine-{ver}.tar.xz")
    src = os.path.join(d, f"wine-{ver}")
    marker = os.path.join(d, "glue.sha256")
    want = glue_digest()
    have = open(marker).read().strip() if os.path.isfile(marker) else None
    if not build_wine:
        if have != want or not os.access(os.path.join(d, "build", "wine"), os.X_OK):
            print(f"SKIP  gdi parity: the patched build in {d} is "
                  + ("missing" if have is None else "stale (engine/patches 0216-0220 changed)")
                  + "; run scripts/gdi-wine-tests.py once to rebuild it (about an hour)", flush=True)
            sys.exit(0)
        return os.path.join(d, "build"), open(os.path.join(d, "shim.txt")).read().strip() == "_GNU_SOURCE"
    if have != want or not os.path.isfile(os.path.join(src, "configure")):
        if not os.path.isfile(tarball):
            subprocess.run(["curl", "-fsSL", "--retry", "3", "-o", tarball + ".part", url], check=True)
            os.rename(tarball + ".part", tarball)
        got = hashlib.sha256(open(tarball, "rb").read()).hexdigest()
        if got != sha:
            die(f"sha256 mismatch for {tarball}: {got} (want {sha})")
        shutil.rmtree(src, ignore_errors=True)
        # a fresh tree keeps the tarball's mtimes, so a file the new glue no longer patches would look
        # older than its object: rebuild from scratch (wine-linux-build.sh reconfigures an empty dir)
        shutil.rmtree(os.path.join(d, "build"), ignore_errors=True)
        if os.path.exists(marker):
            os.remove(marker)
        subprocess.run(["tar", "-C", d, "-xf", tarball], check=True)
        for p in GLUE:
            r = subprocess.run(["patch", "-p1", "--no-backup-if-mismatch", "-i",
                                os.path.join(ROOT, "engine", "patches", p)], cwd=src, capture_output=True, text=True)
            if r.returncode:
                die(f"{p} does not apply to wine-{ver}: {r.stdout[-1500:]}{r.stderr[-500:]}")
        with open(os.path.join(d, "shim.txt"), "w") as f:
            f.write("_GNU_SOURCE\n" if gnu_source_shim(os.path.join(src, "dlls", "win32u", "dibdrv", "dc.c")) else "")
        with open(marker, "w") as f:
            f.write(want + "\n")
    r = subprocess.run([WLB, "--dir", d, "--jobs", str(jobs)], capture_output=True, text=True)
    if r.returncode:
        die(f"wine-linux-build.sh --dir {d} failed: {r.stdout[-1000:]}{r.stderr[-2000:]}")
    build = os.path.join(d, "build")
    shim = open(os.path.join(d, "shim.txt")).read().strip() == "_GNU_SOURCE"
    return build, shim


def install_cdylib(d, build):
    env = dict(os.environ, CARGO_TARGET_DIR=os.path.join(d, "target"))
    r = subprocess.run(["cargo", "rustc", "-q", "-p", "vmmate-gdi", "--release", "--crate-type", "cdylib"],
                       cwd=ROOT, env=env, capture_output=True, text=True)
    if r.returncode:
        die(f"cargo rustc vmmate-gdi cdylib failed: {r.stdout[-1000:]}{r.stderr[-2000:]}")
    lib = os.path.join(d, "target", "release", "libvmmate_gdi.so")
    dst = os.path.join(build, "dlls", "win32u", "libvmmate_gdi.dylib")
    if not os.path.isfile(os.path.join(build, "dlls", "win32u", "win32u.so")):
        die(f"no win32u.so in {build}/dlls/win32u")
    shutil.copyfile(lib, dst)
    return hashlib.sha256(open(dst, "rb").read()).hexdigest()


def loaded(text, arm):
    """True when every proof line of the arm is in its output; off proves the reverse (None: harness error)."""
    if arm == "off":
        return None if "vmmate-gdi: " in text else True
    return all((p[1:] not in text) if p.startswith("!") else (p in text) for p in ARMS[arm][1])


def run_unit(build, prefix, exe, unit, arm, timeout, out, arch, display=None):
    env = fwt.wine_env(build, prefix, "", dict(ARMS[arm][0], **({"DISPLAY": display} if display else {})))
    text, to = fwt.run([os.path.join(build, "wine"), exe, unit], env, timeout, cwd=os.path.dirname(exe))
    fwt.wineserver_wait(build, prefix)
    log = os.path.join(out, "logs", arch, f"{arm}_{unit}.log")
    os.makedirs(os.path.dirname(log), exist_ok=True)
    with open(log, "w") as f:
        f.write(text)
    p = fwt.parse_output(text, unit)
    p["messages"] = messages(text)
    p["timeout"] = to
    ld = loaded(text, arm)
    if ld is None:
        die(f"{arch} {unit}: the off arm loaded vmmate-gdi ({log})")
    if arm != "off":
        p["loaded"] = ld
    p["status"] = fwt.status(p)
    return p


FAILED_TEXT = re.compile(r"([\w.\-]+\.c):(\d+):(?:\d+:)?\s*Test failed: (.*)")


NUMBER = re.compile(r"\b(?![0-9a-f]{32,}\b)(?:0x[0-9a-fA-F]+|-?\d+)\b")


def messages(text):
    """Every failure as "file:line: message" (with repeats): dib.c funnels all its hash checks through one
    ok() site, so a site list cannot tell one failing hash from another. Numbers other than hashes (32+ hex
    digits) are masked: Wine's own failures print uninitialised values and pointers that differ per run."""
    return sorted(f"{m.group(1)}:{m.group(2)}: {NUMBER.sub('#', m.group(3).strip())}"
                  for m in map(FAILED_TEXT.search, text.splitlines()) if m)


def compare(off, face):
    """face-wine-tests' verdict, then the failure texts: a failure the switch arm prints and off does not
    (more often) is face-only even where the site and the counts agree."""
    v, only, shared = fwt.compare(off, face)
    if v == "face-only":
        return v, only, shared
    extra = sorted((Counter(face.get("messages", [])) - Counter(off.get("messages", []))).elements())
    if extra:
        return "face-only", extra[:5] + ([f"+{len(extra) - 5} more differing failure texts"] if len(extra) > 5 else []), shared
    return v, only, shared


def known(arm, arch, unit, site):
    arch = arch.split("+")[0]
    for k in (f"{arm} {arch} {unit} {site}", f"* {arch} {unit} {site}", f"{arm} * {unit} {site}",
              f"* * {unit} {site}"):
        if k in KNOWN:
            return KNOWN[k]
    return None


def run_all(build, arches, arms, units_filter, timeout, out, lib, display=None, label=""):
    prefixes = {arm: os.path.join(out, "pfx", arm) for arm in arms}
    for prefix in prefixes.values():
        shutil.rmtree(prefix, ignore_errors=True)
        fwt.make_prefix(build, prefix)
    rows = {}
    for arch in arches:
        exe = os.path.join(build, "dlls", "gdi32", "tests", ARCHES[arch], "gdi32_test.exe")
        if not os.path.isfile(exe):
            die(f"{exe} missing (scripts/wine-linux-build.sh builds the tests)")
        listed = fwt.list_units(build, prefixes[arms[0]], exe)
        if units_filter and units_filter - set(listed):
            die(f"{arch}: no unit {', '.join(sorted(units_filter - set(listed)))} in {exe}")
        units = [u for u in listed if not units_filter or u in units_filter]
        row = {}
        for unit in units:
            res = {arm: run_unit(build, prefixes[arm], exe, unit, arm, timeout, out, arch, display) for arm in arms}
            u = dict(res, record_only=unit in RECORD_ONLY, lib=lib[:16])
            line = f"gdi32 {arch}{label} {unit}: off {res['off']['status']} {res['off']['failures']}/{res['off']['executed']}"
            for arm in arms[1:]:
                v, only, shared = compare(res["off"], res[arm])
                u[f"{arm}_verdict"], u[f"{arm}_only"], u[f"{arm}_shared"] = v, only, shared
                tag = ""
                if v == "face-only":
                    tag = " (record only)" if unit in RECORD_ONLY else (
                        " (known)" if all(known(arm, arch, unit, s) for s in only) else " (OPEN)")
                line += (f" | {arm} {v}{tag} {res[arm]['failures']}/{res[arm]['executed']}"
                         + (f" only: {', '.join(only)}" if only else ""))
            print(line, flush=True)
            row[unit] = u
        rows[arch + label] = row
    return rows


def no_baseline(data):
    """Units whose off arm crashed or timed out: every switch arm compares against nothing there, so their
    "shared" verdicts are no evidence (gdi32:dc and clipping without an X server, for one)."""
    return [f"{arch} {unit} (off {u['off']['status']})" for arch, row in sorted(data.items())
            for unit, u in sorted(row.items()) if u["off"]["status"] in ("crash", "timeout")]


def open_failures(data, required=()):
    """Open face-only failures, plus every unit named in required (--units) that has no baseline."""
    bad = [f"no baseline: {n}" for n in no_baseline(data) if n.split()[1] in required]
    for arch, row in data.items():
        for unit, u in row.items():
            if u.get("record_only"):
                continue
            for k in u:
                if not k.endswith("_verdict") or u[k] != "face-only":
                    continue
                arm = k[:-8]
                bad += [f"{arm} {arch} {unit} {s}" for s in u[f"{arm}_only"] if not known(arm, arch, unit, s)]
    return bad


def cell(r):
    return f"{r['status']} {r['failures']}/{r['executed']}" + (f" s{r['skipped']}" if r["skipped"] else "")


def render(data, meta):
    out = ["# GDI parity: Wine's gdi32 tests against vmmate-gdi (Linux Wine)", "",
           "Generated by `scripts/gdi-wine-tests.py --write` from `gdi-parity.json`; do not edit by hand.",
           f"Wine {meta['wine']} built by scripts/wine-linux-build.sh with the engine's GDI glue (engine/patches "
           f"{', '.join(p[:4] for p in GLUE)}){' plus the Linux _GNU_SOURCE shim for 0216' if meta.get('shim') else ''};",
           "vmmate-gdi as a Linux cdylib beside win32u.so. x86_64 and i386 (new WoW64, the same LP64 win32u.so).",
           "Arms: off (Wine's DIB engine, glue inert), gdi (VMMATE_GDI=1), gdi-dc (VMMATE_GDI=1 VMMATE_GDI_DC=1), each in",
           "its own prefix; an arm whose output lacks the VMMATE_GDI_LOG proof lines is not-loaded. Cells: status",
           "failures/checks executed (sN: N skipped). Verdicts against off: same, shared, face-better, face-only (open",
           "unless listed with a reason in the script's KNOWN). font is recorded only (Linux fonts, no FreeType).",
           "Upstream Wine 11.18 is not the reference engine's base (CrossOver 26.3, Wine 11.0): 11.18's HALFTONE is",
           "fixed point, vmmate-gdi follows 26.3's float code. The Mac confirms on ref1 with scripts/winetest.py.",
           "Library sha256 prefixes in these rows: "
           + ", ".join(sorted({u.get("lib", "?") for row in data.values() for u in row.values()}))
           + f"; table written at commit {meta.get('commit', '?')}.",
           "No baseline (Wine's own DIB engine crashed or timed out, so the switch arms compare against nothing; "
           "not evidence): " + ("; ".join(no_baseline(data)) or "none") + ".", "",
           "| arch | unit | off | gdi | gdi-dc | gdi verdict | gdi-dc verdict | face-only sites |",
           "|---|---|---|---|---|---|---|---|"]
    for arch in sorted(data):
        for unit in sorted(data[arch]):
            u = data[arch][unit]
            only = sorted({s for a in ("gdi", "gdi-dc") for s in u.get(f"{a}_only", [])})
            notes = []
            for s in only:
                why = known("gdi", arch, unit, s) or known("gdi-dc", arch, unit, s)
                notes.append(s + (f" (known: {why})" if why else ""))
            rec = " (record only)" if u.get("record_only") else ""
            out.append(f"| {arch} | {unit}{rec} | {cell(u['off'])} | "
                       + " | ".join(cell(u[a]) if a in u else "-" for a in ("gdi", "gdi-dc")) + " | "
                       + " | ".join(u.get(f"{a}_verdict", "-") for a in ("gdi", "gdi-dc"))
                       + f" | {'; '.join(notes)} |")
    return "\n".join(out) + "\n"


def merge(data, results):
    for arch, row in results.items():
        data.setdefault(arch, {}).update(row)
    return data


def selftest():
    ok = "dib: 5 tests executed (0 marked as todo, 0 failures), 0 skipped.\n"
    log = "vmmate-gdi: funcs_8888: 18 of 18 primitives in Rust\n"
    assert loaded(ok, "off") is True and loaded(log + ok, "off") is None
    assert loaded(log + ok, "gdi") and not loaded(ok, "gdi")
    assert not loaded(log + "vmmate-gdi: DC table on (sizeof(DC) 1, 2 slots)\n", "gdi")
    assert not loaded(log + ok, "gdi-dc") and loaded(log + "vmmate-gdi: DC table on (sizeof(DC) 1, 2 slots)\n", "gdi-dc")
    t = tempfile.mkdtemp(prefix="gdi-wine-tests-selftest-")
    try:
        dc = os.path.join(t, "dc.c")
        with open(dc, "w") as f:
            f.write("/* x */\n#include <dlfcn.h>\nDl_info i;\n")
        assert gnu_source_shim(dc) and not gnu_source_shim(dc)
        assert open(dc).read().startswith("/* x */\n#ifndef _GNU_SOURCE\n#define _GNU_SOURCE\n#endif\n#include")
    finally:
        shutil.rmtree(t, ignore_errors=True)
    ver, url, sha = pins()
    assert url.endswith(f"wine-{ver}.tar.xz") and len(sha) == 64, (ver, url)
    assert len(glue_digest()) == 64
    base = dict(fwt.parse_output(ok, "dib"), status="ok")
    bad = dict(fwt.parse_output("dib.c:12: Test failed: hash\n" + ok.replace("0 failures", "1 failure"), "dib"),
               status="failures", loaded=True)
    v, only, shared = fwt.compare(base, bad)
    assert (v, only) == ("face-only", ["dib.c:12"]), (v, only)
    h1, h2, h3 = "e4f110504dd3e4e34f960a39ba91a91c67bf26af", "cb9ede882c812b18e5933ccbb75e27562f41dcfa", "8f7a0af421101952e674f37154c1e8c4646ea2d2"
    one = f"0024:dib.c:1462: Test failed: 24: wide pen: expected hash {h1} got %s at 0x7f12\r\n" + ok.replace("0 failures", "1 failure")
    hoff = dict(fwt.parse_output(one % h2, "dib"), messages=messages(one % h2))
    hsame = dict(fwt.parse_output(one % h2, "dib"), messages=messages((one % h2).replace("0x7f12", "0x7f99")), loaded=True)
    hdiff = dict(fwt.parse_output(one % h3, "dib"), messages=messages(one % h3), loaded=True)
    assert hoff["messages"] == [f"dib.c:1462: #: wide pen: expected hash {h1} got {h2} at #"], hoff
    assert fwt.compare(hoff, hdiff)[0] == "shared" and compare(hoff, hsame)[0] == "shared"
    assert compare(hoff, hdiff) == ("face-only", [f"dib.c:1462: #: wide pen: expected hash {h1} got {h3} at #"], ["dib.c:1462"])
    assert messages("metafile.c:158: Test failed: pass 0: dx[24] (0) didn't match -31045472\n") == [
        "metafile.c:158: pass #: dx[#] (#) didn't match -#"]
    row = {"x86_64": {"dib": {"off": base, "gdi": bad, "gdi-dc": dict(base, loaded=True), "record_only": False,
                              "gdi_verdict": v, "gdi_only": only, "gdi_shared": shared,
                              "gdi-dc_verdict": "same", "gdi-dc_only": [], "gdi-dc_shared": []}}}
    assert open_failures(row) == ["gdi x86_64 dib dib.c:12"]
    KNOWN["* * dib dib.c:12"] = "selftest reason"
    try:
        assert open_failures(row) == []
        md = render(row, {"wine": "11.18", "shim": True, "lib": "ab" * 32, "commit": "c0ffee"})
        assert "| x86_64 | dib | ok 0/5 | failures 1/5 | ok 0/5 | face-only | same | dib.c:12 (known: selftest reason) |" in md, md
        assert "_GNU_SOURCE shim" in md and "No baseline (" in md and "none." in md, md
    finally:
        del KNOWN["* * dib dib.c:12"]
    rec = {"x86_64": {"font": dict(row["x86_64"]["dib"], record_only=True)}}
    assert open_failures(rec) == []
    dead = {"x86_64": {"dc": dict(row["x86_64"]["dib"], off=dict(base, status="crash"), gdi_verdict="shared",
                                  gdi_only=[])}}
    assert no_baseline(dead) == ["x86_64 dc (off crash)"]
    assert open_failures(dead) == [] and open_failures(dead, {"dc"}) == ["no baseline: x86_64 dc (off crash)"]
    assert known("gdi", "x86_64+x11", "dib", "dib.c:12") is None
    merged = merge({"x86_64": {"old": {}}}, row)
    assert sorted(merged["x86_64"]) == ["dib", "old"]
    print("gdi-wine-tests selftest: ok")


def main():
    a = sys.argv[1:]
    if a == ["--selftest"]:
        return selftest()

    def opt(name, default=None):
        return a[a.index(name) + 1] if name in a else default

    _cache = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
    d = os.path.abspath(opt("--dir", os.environ.get("VMMATE_GDI_WINE_DIR") or
                                                    os.path.join(_cache, "gdi-parity/wine-linux-gdi")))
    if "--print-dir" in a:
        print(os.path.join(d, "build"))
        return
    if not sys.platform.startswith("linux"):
        die("Linux only (the Mac runs scripts/winetest.py against an engine)")
    arches = opt("--arch", ",".join(ARCHES)).split(",")
    arms = opt("--arms", ",".join(ARMS)).split(",")
    for x in arches:
        if x not in ARCHES:
            die(f"unknown arch {x} ({', '.join(ARCHES)})")
    if arms[0] != "off" or any(x not in ARMS for x in arms):
        die(f"--arms must start with off and name only {', '.join(ARMS)}")
    units = set(opt("--units").split(",")) if opt("--units") else None
    out = os.path.abspath(opt("--out", os.path.join(_cache, "gdi-parity/gdi-tests")))
    os.makedirs(out, exist_ok=True)
    if opt("--from"):
        build = os.path.join(d, "build")
        shim = open(os.path.join(d, "shim.txt")).read().strip() == "_GNU_SOURCE"
        lib = hashlib.sha256(open(os.path.join(build, "dlls", "win32u", "libvmmate_gdi.dylib"), "rb").read()).hexdigest()
        results = json.load(open(opt("--from")))
        for row in results.values():
            for u in row.values():
                u.setdefault("lib", "unknown")
    else:
        # own process group: a timeout's SIGTERM takes make, cargo, wine and the test's children with it,
        # then every prefix's wineserver (it detaches into its own session)
        os.setpgrp()
        pfx = os.path.join(out, "pfx")

        def stop(sig, _frame):
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            os.killpg(os.getpgrp(), signal.SIGTERM)
            ws = os.path.join(d, "build", "server", "wineserver")
            for arm in ARMS if os.path.isfile(ws) else ():
                env = {k: v for k, v in os.environ.items() if not k.startswith("WINE")}
                subprocess.run([ws, "-k"], env=dict(env, WINEPREFIX=os.path.join(pfx, arm)), timeout=60)
            print(f"gdi-wine-tests: stopped by signal {sig}", file=sys.stderr, flush=True)
            os._exit(124)

        signal.signal(signal.SIGTERM, stop)
        build, shim = prepare(d, int(opt("--jobs", str(os.cpu_count() or 4))), "--no-build" not in a)
        lib = install_cdylib(d, build)
        display = opt("--display")
        results = run_all(build, arches, arms, units, int(opt("--timeout", "900")), out, lib, display,
                          opt("--label", "+x11" if display else ""))
        with open(os.path.join(out, "results.json"), "w") as f:
            json.dump(results, f, indent=1, sort_keys=True)
    if "--write" in a:
        mk = open(os.path.join(build, "Makefile")).read()
        m = re.search(r"^PACKAGE_VERSION = (\S+)", mk, re.M)
        commit = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True,
                                text=True).stdout.strip()
        if subprocess.run(["git", "status", "--porcelain", "--", "crates/vmmate-gdi"], cwd=ROOT, capture_output=True,
                          text=True).stdout.strip():
            commit += " (vmmate-gdi dirty)"
        data = merge(json.load(open(DATA)) if os.path.isfile(DATA) else {}, results)
        with open(DATA, "w") as f:
            json.dump(data, f, indent=1, sort_keys=True)
            f.write("\n")
        with open(TABLE, "w") as f:
            f.write(render(data, {"wine": m.group(1) if m else "?", "shim": shim, "lib": lib, "commit": commit}))
        print(f"wrote {os.path.relpath(DATA, ROOT)} and {os.path.relpath(TABLE, ROOT)}")
    nb = no_baseline(results)
    if not any(results.values()):
        die("no unit ran")
    bad = open_failures(results, units or ())
    print(f"gdi-wine-tests: {'FAIL' if bad else 'PASS'} ({len(bad)} open; {len(nb)} units without a baseline"
          + (f": {', '.join(nb)}" if nb else "") + ")")
    for b in bad:
        print(f"  OPEN {b}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
