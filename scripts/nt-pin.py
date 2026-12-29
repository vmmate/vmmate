#!/usr/bin/env python3 -I
"""The contract VMMate's own kernel keeps with Wine's PE side (docs/designs/own-runtime.md section 1.4,
docs/designs/vmmate-nt.md "Pins"), pinned in engine/nt/pins.tsv and checked at every Wine update:

- syscall      every NT (table 0) and win32u (table 1) system call: id, name and argument bytes, for the
               64-bit and the 32-bit tables (dlls/ntdll/ntsyscalls.h, dlls/win32u/win32syscalls.h);
- assert       the layout facts the dispatchers and vmmate-nt rely on: the C_ASSERTs on
               ntdll_thread_data's syscall_table/syscall_trace offsets (dlls/ntdll/unix/unix_private.h) and
               SYSTEM_SERVICE_TABLE's fields (include/winternl.h);
- export       ntdll's Wine-private exports used by PE code (`__wine_*` in dlls/ntdll/ntdll.spec);
- unixabi      the ntdll.so symbols Wine's other unix libraries import (from an engine's binaries: the ABI
               a replacement kernel must export).

  nt-pin.py generate <wine-src> [--engine E] [--out engine/nt/pins.tsv]   write the pins
  nt-pin.py check <wine-src> [--engine E]                               diff a Wine tree (and an engine) against them
  nt-pin.py entries                                                     check vmmate-nt's served calls against the
                                                                        pins (name + argument count): a check.sh gate

E is an engine name under ~/.vmmate/engines or a Wine.app path. Exit 1 on any difference.
"""
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PINS = os.path.join(ROOT, "engine", "nt", "pins.tsv")
RX_ENTRY = re.compile(r"SYSCALL_ENTRY\w*\(\s*(0x[0-9a-fA-F]+),\s*(\w+),\s*(\d+)\s*\)")


def syscalls(src):
    rows = []
    for table, rel in ((0, "dlls/ntdll/ntsyscalls.h"), (1, "dlls/win32u/win32syscalls.h")):
        text = open(os.path.join(src, rel)).read()
        part32 = text.split("#define ALL_SYSCALLS32", 1)[1].split("#ifdef _WIN64", 1)[0]
        part64 = text.split("#ifdef _WIN64", 1)[1].split("#else", 1)[0]
        for bits, part in ((32, part32), (64, part64)):
            for m in RX_ENTRY.finditer(part):
                rows.append(("syscall", str(table), str(bits), m.group(1).lower(), m.group(2), m.group(3)))
    return rows


def asserts(src):
    rows = []
    up = open(os.path.join(src, "dlls/ntdll/unix/unix_private.h")).read()
    for ln in up.splitlines():
        if ln.startswith("C_ASSERT") and ("syscall_table" in ln or "syscall_trace" in ln or "syscall_frame" in ln):
            rows.append(("assert", "dlls/ntdll/unix/unix_private.h", re.sub(r"\s+", " ", ln.strip())))
    wt = open(os.path.join(src, "include/winternl.h")).read()
    m = re.search(r"typedef struct\s*\{([^{}]*)\}\s*SYSTEM_SERVICE_TABLE;", wt, re.S)
    if m:
        fields = ";".join(re.sub(r"\s+", " ", f.strip()) for f in m.group(1).split(";") if f.strip())
        rows.append(("assert", "include/winternl.h", "SYSTEM_SERVICE_TABLE {" + fields + "}"))
    return rows


def exports(src):
    rows = []
    for ln in open(os.path.join(src, "dlls/ntdll/ntdll.spec")):
        m = re.search(r"\b(__wine_\w+)", ln.split("#", 1)[0])
        if m and not ln.lstrip().startswith("#"):
            rows.append(("export", "ntdll.spec", m.group(1)))
    return sorted(set(rows))


def engine_unix_dir(e):
    app = e if e.endswith(".app") or "/" in e else os.path.expanduser(f"~/.vmmate/engines/{e}/Wine.app")
    man = json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
    arch = "aarch64-unix" if man.get("arch") == "arm64" else "x86_64-unix"
    return os.path.join(app, "Contents/Resources/wine/lib/wine", arch)


def nm(path, flags):
    r = subprocess.run(["nm", *flags, path], capture_output=True, text=True)
    return [ln.split()[-1] for ln in r.stdout.splitlines() if ln.strip()]


def unixabi(e):
    d = engine_unix_dir(e)
    defined = set(nm(os.path.join(d, "ntdll.so"), ["-gU"]))
    users = {}
    for f in sorted(os.listdir(d)):
        if not f.endswith(".so") or f == "ntdll.so":
            continue
        for sym in nm(os.path.join(d, f), ["-u"]):
            if sym in defined:
                users.setdefault(sym, []).append(f)
    return [("unixabi", s.lstrip("_"), ",".join(u)) for s, u in sorted(users.items())]


def collect(src, engine):
    rows = syscalls(src) + asserts(src) + exports(src)
    if engine:
        rows += unixabi(engine)
    return rows


def load():
    rows = []
    for ln in open(PINS):
        if ln.strip() and not ln.startswith("#"):
            rows.append(tuple(ln.rstrip("\n").split("\t")))
    return rows


def key(r):
    if r[0] == "syscall":
        return r[:4]
    if r[0] == "unixabi":
        return r[:2]
    return r


def value(r):
    """What must not change for a key: unixabi compares the symbol only (which libraries import it
    differs between engines)."""
    return r[:2] if r[0] == "unixabi" else r


def diff(old, new, kinds):
    o = {key(r): r for r in old if r[0] in kinds}
    n = {key(r): r for r in new if r[0] in kinds}
    out = []
    for k in sorted(set(o) | set(n)):
        if k not in n:
            out.append(f"- {chr(9).join(o[k])}")
        elif k not in o:
            out.append(f"+ {chr(9).join(n[k])}")
        elif value(o[k]) != value(n[k]):
            out.append(f"~ {chr(9).join(o[k])}  ->  {chr(9).join(n[k])}")
    return out


def entries():
    """vmmate-nt's Entry declarations (name, family, table, nargs) against the 64-bit pins."""
    src = ""
    d = os.path.join(ROOT, "crates/vmmate-nt/src")
    for dp, _, fs in os.walk(d):
        for f in fs:
            if f.endswith(".rs"):
                src += open(os.path.join(dp, f)).read()
    found = [e for e in re.findall(r'Entry::new\(\s*"(\w+)",\s*Family::\w+,\s*(\d+),\s*(\d+),', src)
             if e[0] not in ("NtB", "NtC", "NtD", "NtUserB")]  # table.rs's unit-test entries
    # entries declared through a family's macro (K3's sys/sync.rs: `xxx_entry!(STATIC, "NtX", nargs, ...)`,
    # always ntdll's table)
    found += [(n, "0", a) for n, a in re.findall(r'\w+_entry!\(\s*\w+,\s*"(\w+)",\s*(\d+),', src)]
    pins = {(r[1], r[4]): int(r[5]) for r in load() if r[0] == "syscall" and r[2] == "64"}
    bad = []
    for name, table, nargs in found:
        want = pins.get((table, name))
        if want is None:
            bad.append(f"{name}: not in table {table} of the pins")
        elif want != int(nargs) * 8:
            bad.append(f"{name}: {nargs} arguments in vmmate-nt, {want} argument bytes in the pins")
    return found, bad


def _tilde_path(p):
    home = os.path.expanduser("~").rstrip("/")
    if not home or not (p.startswith("/") or p.startswith("~")):
        return p
    ap = os.path.normpath(os.path.expanduser(p))
    if ap == home:
        return "~"
    if ap.startswith(home + "/"):
        return "~" + ap[len(home):]
    return p


def main(argv):
    if not argv:
        sys.exit(__doc__)
    cmd, rest = argv[0], argv[1:]
    engine, out = None, PINS
    pos = []
    it = iter(rest)
    for a in it:
        if a == "--engine":
            engine = next(it)
        elif a == "--out":
            out = next(it)
        else:
            pos.append(a)
    if cmd == "generate":
        rows = collect(pos[0], engine)
        with open(out, "w") as f:
            f.write("# vmmate-nt pins (scripts/nt-pin.py generate; docs/designs/vmmate-nt.md). kind<TAB>fields...\n")
            f.write(f"# from the Wine tree {_tilde_path(pos[0])}; unixabi from {_tilde_path(engine) if engine else '-'}\n")
            for r in rows:
                f.write("\t".join(r) + "\n")
        print(f"{out}: {len(rows)} pins ({sum(r[0] == 'syscall' for r in rows)} syscall rows)")
        return 0
    if cmd == "check":
        new = collect(pos[0], engine)
        kinds = {"syscall", "assert", "export"} | ({"unixabi"} if engine else set())
        d = diff(load(), new, kinds)
        found, bad = entries()
        for x in d + bad:
            print(x)
        print(f"{len(d)} pin differences, {len(bad)} served-call problems ({len(found)} served calls)")
        return 1 if d or bad else 0
    if cmd == "entries":
        found, bad = entries()
        for x in bad:
            print(x)
        print(f"nt pins: {len(found)} served calls checked, {len(bad)} problems")
        return 1 if bad else 0
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
