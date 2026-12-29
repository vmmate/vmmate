#!/usr/bin/env python3
"""Write ground truth for the funcdisc corpus (stdlib only; run with python3 -I).

usage: python3 -I truth.py <corpus-dir> [name ...]

For every binary listed in <corpus-dir>/BUILD.tsv this writes, next to it:
  <name>.truth.tsv   header 'rva\tsize\tkind\tname', one row per code address, sorted by rva
  <name>.meta.json   arch, compiler, opt, flags, sections, sources and counts
Sources, best first: DWARF DW_TAG_subprogram extents (llvm-dwarfdump), PDB S_GPROC32 and
S_LPROC32 extents (llvm-pdbutil, CodeView builds), then COFF symbol-table function symbols
and PDB function publics (size '-'). Rows are deduplicated by rva.
Import thunks (jmp [IAT slot], always size 6) without a symbol are added by a byte scan
(8-byte aligned, after int3/nop padding, outside every sized function; named dll!import).
kind: func (function entry), cold (hot/cold split fragment), thunk (jmp [IAT] import thunk),
other (an untyped code symbol that no E8 call targets, e.g. __CTOR_LIST__ or an assembly
label; not necessarily a function). An untyped symbol that some direct call targets (assembly
functions such as ___chkstk_ms) is a func.
"""
import bisect
import glob
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys

COLD_RE = re.compile(r"\.cold(\.\d+)?$")


def find_tool(env, names, extra_dirs=()):
    """$env, then llvm-mingw's bin (newest first), then PATH."""
    if os.environ.get(env):
        return os.environ[env]
    for d in extra_dirs:
        for n in names:
            p = os.path.join(d, n)
            if os.access(p, os.X_OK):
                return p
    for n in names:
        p = shutil.which(n)
        if p:
            return p
    return None


def llvm_mingw_bins():
    cache = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
    work = os.environ.get("FUNCDISC_WORK") or os.path.join(cache, "funcdisc")
    return sorted(glob.glob(os.path.join(work, "toolchains", "llvm-mingw-*", "bin")), reverse=True)


def versioned(name):
    found = set()
    for d in os.environ.get("PATH", "").split(os.pathsep):
        found.update(os.path.basename(p) for p in glob.glob(os.path.join(d, name + "-[0-9]*")))
    return sorted(found, key=lambda s: int(s.rsplit("-", 1)[1]), reverse=True)


DWARFDUMP = find_tool("LLVM_DWARFDUMP", ["llvm-dwarfdump"] + versioned("llvm-dwarfdump"), llvm_mingw_bins())
PDBUTIL = find_tool("LLVM_PDBUTIL", ["llvm-pdbutil"] + versioned("llvm-pdbutil"), llvm_mingw_bins())


class PE:
    def __init__(self, path):
        self.data = open(path, "rb").read()
        d = self.data
        if d[:2] != b"MZ":
            raise ValueError(path + ": not MZ")
        pe = struct.unpack_from("<I", d, 0x3C)[0]
        if d[pe:pe + 4] != b"PE\0\0":
            raise ValueError(path + ": not PE")
        (self.machine, nsec, _, self.symptr, self.nsyms, optsz, self.characteristics) = struct.unpack_from("<HHIIIHH", d, pe + 4)
        opt = pe + 24
        magic = struct.unpack_from("<H", d, opt)[0]
        self.pe32plus = magic == 0x20B
        self.entry = struct.unpack_from("<I", d, opt + 16)[0]
        if self.pe32plus:
            self.image_base = struct.unpack_from("<Q", d, opt + 24)[0]
            ndir_off = opt + 108
        else:
            self.image_base = struct.unpack_from("<I", d, opt + 28)[0]
            ndir_off = opt + 92
        ndir = struct.unpack_from("<I", d, ndir_off)[0]
        self.dirs = [struct.unpack_from("<II", d, ndir_off + 4 + 8 * i) for i in range(min(ndir, 16))]
        self.strtab = b""
        if self.symptr and self.nsyms:
            st = self.symptr + 18 * self.nsyms
            if st + 4 <= len(d):
                n = struct.unpack_from("<I", d, st)[0]
                self.strtab = d[st:st + n]
        self.sections = []
        so = opt + optsz
        for i in range(nsec):
            raw = d[so + 40 * i:so + 40 * i + 40]
            name = raw[:8].rstrip(b"\0").decode("latin-1")
            vsize, va, rawsize, rawptr = struct.unpack_from("<IIII", raw, 8)
            ch = struct.unpack_from("<I", raw, 36)[0]
            if name.startswith("/") and name[1:].isdigit():
                name = self.cstr(self.strtab, int(name[1:]))
            self.sections.append({"name": name, "rva": va, "vsize": vsize, "raw_size": rawsize,
                                  "raw_ptr": rawptr, "characteristics": ch,
                                  "exec": bool(ch & 0x20000000 or ch & 0x20)})

    @staticmethod
    def cstr(buf, off):
        end = buf.find(b"\0", off)
        return buf[off:end if end >= 0 else len(buf)].decode("latin-1")

    def exec_section(self, rva):
        for s in self.sections:
            if s["exec"] and s["rva"] <= rva < s["rva"] + max(s["vsize"], s["raw_size"]):
                return s
        return None

    def read(self, rva, n):
        for s in self.sections:
            if s["rva"] <= rva < s["rva"] + s["raw_size"]:
                off = s["raw_ptr"] + rva - s["rva"]
                return self.data[off:off + n]
        return b""

    def section_bytes(self, s):
        return self.data[s["raw_ptr"]:s["raw_ptr"] + min(s["raw_size"], s["vsize"] or s["raw_size"])]

    def iat_slots(self):
        """Ranges [start, end) of import address table slots (rva); fills self.import_names."""
        rva, size = self.dirs[1] if len(self.dirs) > 1 else (0, 0)
        ptr = 8 if self.pe32plus else 4
        ranges = []
        self.import_names = {}
        if rva:
            off = rva
            while True:
                desc = self.read(off, 20)
                if len(desc) < 20 or desc == b"\0" * 20:
                    break
                oft, _, _, dll_rva, ft = struct.unpack_from("<IIIII", desc, 0)
                dll = self.cstr(self.read(dll_rva, 256), 0)
                lookup = oft or ft
                n = 0
                while True:
                    v = self.read(ft + n * ptr, ptr)
                    if len(v) < ptr or int.from_bytes(v, "little") == 0:
                        break
                    e = int.from_bytes(self.read(lookup + n * ptr, ptr), "little")
                    if e >> (ptr * 8 - 1):
                        imp = "#%d" % (e & 0xFFFF)
                    else:
                        imp = self.cstr(self.read(e + 2, 256), 0)
                    self.import_names[ft + n * ptr] = "%s!%s" % (dll, imp)
                    n += 1
                ranges.append((ft, ft + n * ptr))
                off += 20
        if len(self.dirs) > 12 and self.dirs[12][0]:
            ranges.append((self.dirs[12][0], self.dirs[12][0] + self.dirs[12][1]))
        return ranges

    def thunk_slot(self, rva, iat):
        """The IAT slot rva if the code at rva is jmp [IAT slot], else None."""
        b = self.read(rva, 6)
        if len(b) < 6 or b[0] != 0xFF or b[1] != 0x25:
            return None
        v = struct.unpack_from("<I", b, 2)[0]
        if self.pe32plus:
            target = (rva + 6 + (v - (1 << 32) if v & 0x80000000 else v)) & 0xFFFFFFFF
        else:
            target = (v - self.image_base) & 0xFFFFFFFF
        return target if any(a <= target < b_ for a, b_ in iat) else None

    def is_import_thunk(self, rva, iat):
        return self.thunk_slot(rva, iat) is not None

    def scan_thunks(self, iat):
        """Import thunks without a symbol: jmp [IAT] at an 8-byte aligned rva that follows
        padding (int3/nop) or starts the section. Tail jumps through the IAT inside a
        function follow an epilogue instead, and the caller drops hits inside sized functions."""
        out = {}
        for s in self.sections:
            if not s["exec"]:
                continue
            b = self.section_bytes(s)
            i = b.find(b"\xff\x25")
            while i >= 0:
                rva = s["rva"] + i
                if rva % 8 == 0 and (i == 0 or b[i - 1] in (0xCC, 0x90)):
                    slot = self.thunk_slot(rva, iat)
                    if slot is not None:
                        out[rva] = self.import_names.get(slot, "thunk_%x" % slot)
                i = b.find(b"\xff\x25", i + 1)
        return out

    def call_targets(self):
        """rvas that some E8 rel32 in an executable section calls (a byte scan, not a disassembly)."""
        out = set()
        for s in self.sections:
            if not s["exec"]:
                continue
            b = self.section_bytes(s)
            i = b.find(b"\xe8")
            while 0 <= i <= len(b) - 5:
                rel = struct.unpack_from("<i", b, i + 1)[0]
                out.add((s["rva"] + i + 5 + rel) & 0xFFFFFFFF)
                i = b.find(b"\xe8", i + 1)
        return out

    def coff_symbols(self):
        d = self.data
        out = []
        i = 0
        while i < self.nsyms:
            o = self.symptr + 18 * i
            if o + 18 > len(d):
                break
            raw = d[o:o + 8]
            if raw[:4] == b"\0\0\0\0":
                name = self.cstr(self.strtab, struct.unpack_from("<I", raw, 4)[0])
            else:
                name = raw.rstrip(b"\0").decode("latin-1")
            value, secnum, typ, scl, naux = struct.unpack_from("<IhHBB", d, o + 8)
            out.append((name, value, secnum, typ, scl, naux))
            i += 1 + naux
        return out


def parse_dwarf(path):
    """Return DIE dict offset -> {tag, attrs} from llvm-dwarfdump --debug-info."""
    p = subprocess.run([DWARFDUMP, "--debug-info", path], capture_output=True, text=True, errors="replace")
    if p.returncode != 0:
        raise RuntimeError("llvm-dwarfdump failed on %s: %s" % (path, p.stderr[:500]))
    dies = {}
    cur = None
    attr = None
    die_re = re.compile(r"^(0x[0-9a-f]+):\s+(DW_TAG_\w+|NULL)")
    attr_re = re.compile(r"^\s+(DW_AT_\w+)\s*\((.*)$")
    for line in p.stdout.splitlines():
        m = die_re.match(line)
        if m:
            cur = {"tag": m.group(2), "attrs": {}}
            dies[int(m.group(1), 16)] = cur
            attr = None
            continue
        if cur is None:
            continue
        m = attr_re.match(line)
        if m:
            attr = m.group(1)
            cur["attrs"][attr] = m.group(2)
        elif attr and line.strip().startswith("["):
            cur["attrs"][attr] += "\n" + line.strip()
        elif not line.strip():
            attr = None
    return dies


def strip_paren(v):
    return v[:-1] if v.endswith(")") else v


def dwarf_ref(v):
    m = re.match(r"\s*(0x[0-9a-f]+)", v)
    return int(m.group(1), 16) if m else None


def dwarf_str(v):
    m = re.match(r'\s*(?:0x[0-9a-f]+\s+)?"(.*)"\)?\s*$', v, re.S)
    return m.group(1) if m else None


def dwarf_name(dies, die, depth=0):
    a = die["attrs"]
    for k in ("DW_AT_linkage_name", "DW_AT_MIPS_linkage_name"):
        if k in a:
            return dwarf_str(a[k])
    if depth < 8:
        for k in ("DW_AT_specification", "DW_AT_abstract_origin"):
            if k in a:
                ref = dwarf_ref(a[k])
                if ref in dies:
                    n = dwarf_name(dies, dies[ref], depth + 1)
                    if n:
                        return n
                if dwarf_str(a[k]):
                    return dwarf_str(a[k])
    if "DW_AT_name" in a:
        return dwarf_str(a["DW_AT_name"])
    return None


def dwarf_functions(path, image_base):
    """Concrete subprograms: {ranges: [(lo, hi) rva], entry: rva or None, name}."""
    dies = parse_dwarf(path)
    out = []
    for die in dies.values():
        if die["tag"] != "DW_TAG_subprogram":
            continue
        a = die["attrs"]
        ranges = []
        if "DW_AT_low_pc" in a:
            lo = int(strip_paren(a["DW_AT_low_pc"]).split()[0], 16)
            hi = int(strip_paren(a.get("DW_AT_high_pc", "0x0")).split()[0], 16)
            if hi < lo:
                hi = lo + hi
            ranges = [(lo, hi)]
        elif "DW_AT_ranges" in a:
            ranges = [(int(x, 16), int(y, 16)) for x, y in
                      re.findall(r"\[(0x[0-9a-f]+), (0x[0-9a-f]+)\)", a["DW_AT_ranges"])]
        ranges = [(lo, hi) for lo, hi in ranges if lo and hi > lo]
        if not ranges:
            continue
        entry = None
        if "DW_AT_entry_pc" in a:
            m = re.match(r"\s*(0x[0-9a-f]+)", a["DW_AT_entry_pc"])
            if m:
                entry = int(m.group(1), 16)
        out.append({"ranges": [(lo - image_base, hi - image_base) for lo, hi in ranges],
                    "entry": None if entry is None else entry - image_base,
                    "name": dwarf_name(dies, die) or "sub_?"})
    return out


def pdb_functions(pdb):
    p = subprocess.run([PDBUTIL, "dump", "-symbols", "-publics", pdb], capture_output=True, text=True, errors="replace")
    if p.returncode != 0:
        raise RuntimeError("llvm-pdbutil failed on %s: %s" % (pdb, p.stderr[:500]))
    procs, pubs = [], []
    lines = p.stdout.splitlines()
    head = re.compile(r"^\s*\d+ \| (S_GPROC32|S_LPROC32|S_PUB32|S_GPROC32_ID|S_LPROC32_ID) \[size = \d+\] \x60(.*)\x60$")
    for i, line in enumerate(lines):
        m = head.match(line)
        if not m or i + 1 >= len(lines):
            continue
        nxt = lines[i + 1]
        am = re.search(r"addr = (\d+):(\d+)", nxt)
        if not am:
            continue
        sec, off = int(am.group(1)), int(am.group(2))
        if m.group(1) == "S_PUB32":
            if "function" in nxt:
                pubs.append((sec, off, m.group(2)))
        else:
            sm = re.search(r"code size = (\d+)", nxt)
            procs.append((sec, off, int(sm.group(1)) if sm else None, m.group(2)))
    return procs, pubs


def section_rva(pe, secnum):
    if 1 <= secnum <= len(pe.sections):
        return pe.sections[secnum - 1]["rva"]
    return None


def truth_for(corpus, row):
    path = os.path.join(corpus, row["file"])
    pe = PE(path)
    iat = pe.iat_slots()
    entries = {}
    dropped = 0

    def add(rva, size, kind, name, source, prio):
        nonlocal dropped
        if pe.exec_section(rva) is None:
            dropped += 1
            return
        if kind == "func" and name and COLD_RE.search(name):
            kind = "cold"
        e = entries.get(rva)
        if e is None or prio < e["prio"]:
            new = {"size": size, "kind": kind, "name": name, "source": source, "prio": prio}
            if e is not None and e["kind"] == "thunk":
                new["kind"] = "thunk"
            if e is not None and size is None:
                new["size"] = e["size"]
            entries[rva] = new
        elif e["size"] is None and size is not None:
            e["size"] = size

    sym_at = {}
    coff_rows = []
    for name, value, secnum, typ, scl, naux in (pe.coff_symbols() if pe.symptr and pe.nsyms else []):
        if scl not in (2, 3) or secnum <= 0:
            continue
        base = section_rva(pe, secnum)
        if base is None:
            continue
        is_func = (typ & 0x30) == 0x20
        if not is_func and (name.startswith(".") or naux):
            continue
        coff_rows.append((base + value, name, is_func))
        if is_func:
            sym_at.setdefault(base + value, []).append(name)

    sources = {"dwarf": 0, "pdb_proc": 0, "pdb_public": 0, "coff": 0}
    if any(s["name"] == ".debug_info" for s in pe.sections):
        if not DWARFDUMP:
            raise RuntimeError("llvm-dwarfdump not found (set LLVM_DWARFDUMP)")
        for f in dwarf_functions(path, pe.image_base):
            rs = f["ranges"]
            if f["entry"] is not None and any(lo == f["entry"] for lo, _ in rs):
                main = next(r for r in rs if r[0] == f["entry"])
            else:
                hot = [r for r in rs if any(not COLD_RE.search(n) for n in sym_at.get(r[0], []))]
                main = hot[0] if hot else rs[0]
            add(main[0], main[1] - main[0], "func", f["name"], "dwarf", 0)
            sources["dwarf"] += 1
            for lo, hi in rs:
                if (lo, hi) == main:
                    continue
                cold_names = [n for n in sym_at.get(lo, []) if COLD_RE.search(n)]
                add(lo, hi - lo, "cold", cold_names[0] if cold_names else f["name"] + ".cold", "dwarf", 0)
                sources["dwarf"] += 1

    pdb = row.get("pdb", "-")
    if pdb and pdb != "-":
        if not PDBUTIL:
            raise RuntimeError("llvm-pdbutil not found (set LLVM_PDBUTIL)")
        procs, pubs = pdb_functions(os.path.join(corpus, pdb))
        pub_at = {}
        for sec, off, name in pubs:
            base = section_rva(pe, sec)
            if base is not None:
                pub_at.setdefault(base + off, name)
        for sec, off, size, name in procs:
            base = section_rva(pe, sec)
            if base is None:
                continue
            rva = base + off
            best = pub_at[rva] if ("::" in name or "<" in name or " " in name) and rva in pub_at else name
            add(rva, size, "func", best, "pdb_proc", 1)
            sources["pdb_proc"] += 1
        for rva, name in sorted(pub_at.items()):
            thunk = pe.is_import_thunk(rva, iat)
            add(rva, 6 if thunk else None, "thunk" if thunk else "func", name, "pdb_public", 2)
            sources["pdb_public"] += 1

    called = None
    for rva, name, is_func in coff_rows:
        if pe.is_import_thunk(rva, iat):
            add(rva, 6, "thunk", name, "coff", 3)
            sources["coff"] += 1
            continue
        if is_func:
            kind = "func"
        else:
            if called is None:
                called = pe.call_targets()
            kind = "func" if rva in called else "other"
        add(rva, None, kind, name, "coff", 3 if is_func else 4)
        sources["coff"] += 1

    sized = sorted((rva, e["size"]) for rva, e in entries.items() if e["size"])
    starts = [r for r, _ in sized]
    sources["scan_thunk"] = 0
    for rva, name in sorted(pe.scan_thunks(iat).items()):
        if rva in entries:
            continue
        k = bisect.bisect_right(starts, rva) - 1
        if k >= 0 and sized[k][0] <= rva < sized[k][0] + sized[k][1]:
            continue
        add(rva, 6, "thunk", name, "scan_thunk", 5)
        sources["scan_thunk"] += 1

    base = os.path.splitext(path)[0]
    with open(base + ".truth.tsv", "w") as f:
        f.write("rva\tsize\tkind\tname\n")
        for rva in sorted(entries):
            e = entries[rva]
            f.write("0x%x\t%s\t%s\t%s\n" % (rva, "-" if e["size"] is None else e["size"], e["kind"],
                                            (e["name"] or "").replace("\t", " ")))

    stripped = os.path.join(corpus, row["stripped"])
    spe = PE(stripped)
    code_same = all(
        any(t["name"] == s["name"] and t["rva"] == s["rva"] and t["vsize"] == s["vsize"]
            and spe.section_bytes(t) == pe.section_bytes(s) for t in spe.sections)
        for s in pe.sections if s["exec"])
    kinds = {}
    for e in entries.values():
        kinds[e["kind"]] = kinds.get(e["kind"], 0) + 1
    exact = sum(1 for e in entries.values() if e["size"] is not None)
    func_exact = sum(1 for e in entries.values() if e["size"] is not None and e["kind"] in ("func", "cold"))
    text = next((s for s in pe.sections if s["name"] == ".text"), None)
    meta = {
        "name": row["name"], "file": row["file"], "stripped": row["stripped"],
        "stripped_sha256": hashlib.sha256(open(stripped, "rb").read()).hexdigest(),
        "pdb": None if pdb in ("", "-") else pdb,
        "arch": {0x8664: "x86_64", 0x14C: "i386"}.get(pe.machine, hex(pe.machine)),
        "kind": row["kind"], "lang": row["lang"],
        "compiler": row["compiler"], "compiler_version": row["compiler_version"],
        "opt": row["opt"], "variant": None if row["variant"] == "-" else row["variant"],
        "flags": row["flags"],
        "image_base": "0x%x" % pe.image_base, "entry_rva": "0x%x" % pe.entry,
        "text": {"rva": "0x%x" % text["rva"], "size": text["vsize"]} if text else None,
        "exec_sections": [{"name": s["name"], "rva": "0x%x" % s["rva"], "size": s["vsize"]}
                          for s in pe.sections if s["exec"]],
        "sections": [{"name": s["name"], "rva": "0x%x" % s["rva"], "vsize": s["vsize"],
                      "characteristics": "0x%08x" % s["characteristics"]} for s in pe.sections],
        "stripped_code_identical": code_same,
        "truth": {"rows": len(entries), "exact_size": exact, "func_cold_exact_size": func_exact, "kinds": kinds, "sources": sources,
                  "dropped_outside_code": dropped},
    }
    with open(base + ".meta.json", "w") as f:
        json.dump(meta, f, indent=1, sort_keys=True)
        f.write("\n")
    return meta


def main():
    if len(sys.argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    corpus = sys.argv[1]
    only = set(sys.argv[2:])
    with open(os.path.join(corpus, "BUILD.tsv")) as f:
        header = f.readline().rstrip("\n").split("\t")
        rows = [dict(zip(header, line.rstrip("\n").split("\t"))) for line in f if line.strip()]
    summary = []
    bad = 0
    for row in rows:
        if only and row["name"] not in only:
            continue
        m = truth_for(corpus, row)
        t = m["truth"]
        if not m["stripped_code_identical"]:
            bad += 1
            print("WARNING %s: stripped code differs from the unstripped binary" % row["name"], file=sys.stderr)
        summary.append((row["name"], t["rows"], t["exact_size"], t["func_cold_exact_size"], t["kinds"].get("func", 0),
                        t["kinds"].get("cold", 0), t["kinds"].get("thunk", 0), t["kinds"].get("other", 0)))
    if not only:
        with open(os.path.join(corpus, "SUMMARY.tsv"), "w") as f:
            f.write("name\trows\texact_size\tfunc_cold_exact\tfunc\tcold\tthunk\tother\n")
            for s in summary:
                f.write("\t".join(map(str, s)) + "\n")
    tot = [sum(s[i] for s in summary) for i in range(1, 8)]
    print("truth: %d binaries, %d rows (%d exact size, %d of them func/cold; func %d, cold %d, thunk %d, other %d)"
          % ((len(summary),) + tuple(tot)))
    print("tools: dwarfdump=%s pdbutil=%s" % (DWARFDUMP, PDBUTIL))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
