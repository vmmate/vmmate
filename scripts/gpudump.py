#!/usr/bin/env python3 -I
r"""gpudump.py: the executor's one-frame GPU dump, armed from a harness, collected, and diffed between two runs.

vmmate-gpu's frame dump (crates/vmmate-gpu/src/dump.rs, docs/designs/d3d12-ue3-pass-readback.md) copies the
outputs of a window of render passes and compute dispatches of one frame. It is armed by a request line in the
environment's C:\vmmate\gpu-dump, read by the GPU session once a second while VMMATE_D3D_PROFILE is on, and
writes C:\vmmate\dump\g<session>-f<frame>-p<pid>\ (events.tsv, captures.tsv, commands.txt, *.raw, DONE last).
Every host access to the environment goes through scripts/guestio.py (never through a link the guest planted).

  gpudump.py arm --env DIR --spec "120 0 0 d=0:100000 cap=512k" [--log ENGINE_LOG] [--wait-first 300]
      (with --log: waits for the executor's "first present" line, which also proves VMMATE_D3D_PROFILE reached the
      engine; exit 3 when it never comes), writes the request, then waits for the "dumping frame" answer (exit 4 when
      the request is refused or not answered)
  gpudump.py collect --env DIR --log ENGINE_LOG --out DIR [--wait 300]
      waits for "frame N dumped to", copies the dump folder out (regular files only, capped) and checks the copy
      against its DONE totals (exit 5: no dump, 6: incomplete copy)
  gpudump.py diff D3D12_DUMP D3D11_DUMP [--tol-rel 0.25] [--tol-abs 0.001] [--tol-nz 0.25] [--lines 60] [--json OUT]
      pairs the two runs' events by signature (the -dx11 run's extra passes are absorbed) and reports the first
      D3D12 event whose output is all zero (where D3D11's is not), has NaN/Inf (where D3D11's has none), or diverges
      from D3D11 beyond the tolerance, with that event's command-log lines on both sides
  gpudump.py selftest

d3d12-gate.py runs arm and collect itself when GATE_GPU_DUMP=<request> is set (it adds VMMATE_D3D_PROFILE to
BVS_KEEP_ENV, so the controller forwards it).
"""
import argparse
import difflib
import json
import math
import os
import re
import shutil
import struct
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import guestio  # noqa: E402

PROFILE = "VMMATE_D3D_PROFILE"
FIRST_RE = re.compile(r"winemagic gpu (\d+): first present")
ACK_RE = re.compile(r"winemagic gpu (\d+): dumping frame (\d+) \(presents now (\d+)\) to drive_c/vmmate/dump/([\w.-]+): (.*)")
REFUSED_RE = re.compile(r"winemagic gpu (\d+): gpu-dump request refused: (.*)")
DONE_RE = re.compile(r"winemagic gpu: frame (\d+) dumped to (.+?)/drive_c/vmmate/dump/([\w.-]+): (\d+) events, (\d+) files, (\d+) bytes")
NOTDUMPED_FOLDER_RE = re.compile(r"/drive_c/vmmate/dump/([\w.-]+) ")
NOTDUMPED_RE = re.compile(r"winemagic gpu: frame (\d+) not dumped: (.*)")
TOKEN_RE = re.compile(r"(d=\d+:\d+|what=[a-z,]+|cap=\d+[kmgKMG]?|budget=\d+[kmgKMG]?)")
COPY_LIMIT = 3 << 30  # the executor's budget is at most 2 GiB; the tsv files and the log at most ~64 MiB more


def check_spec(spec):
    """The request as the executor parses it (dump/plan.rs DumpRequest::parse), checked here first so a typo fails
    the run's start rather than its end."""
    w = spec.split()
    if len(w) < 3 or not all(x.isdigit() for x in w[:3]) or len(spec) > 256:
        raise ValueError(f"gpu-dump request needs '<ahead> <first pass> <passes> [options]': {spec!r}")
    for t in w[3:]:
        if not TOKEN_RE.fullmatch(t):
            raise ValueError(f"gpu-dump request: bad token {t!r}")
    return " ".join(w)


def gate_env(environ=None):
    """For a harness that starts the controller through bench-vs (which drops VMMATE*/VMMATE* unless BVS_KEEP_ENV
    names them): VMMATE_D3D_PROFILE on (5 s summaries unless already set) and named in BVS_KEEP_ENV."""
    env = os.environ if environ is None else environ
    env.setdefault(PROFILE, "5")
    keep = [k for k in env.get("BVS_KEEP_ENV", "").split(",") if k]
    if PROFILE not in keep:
        keep.append(PROFILE)
    env["BVS_KEEP_ENV"] = ",".join(keep)
    return env


def guest(env_dir, *parts, create=False):
    return guestio.GuestDir(env_dir, ("drive_c", "vmmate") + parts, create=create)


def arm(env_dir, spec):
    """Writes the request (a link planted as gpu-dump or as any folder on the way is never followed)."""
    guest(env_dir, create=True).write("gpu-dump", check_spec(spec) + "\n")


def scan(text):
    """What the engine log says about dumps: first presents, answers, refusals, completions."""
    return {
        "first": [int(m.group(1)) for m in FIRST_RE.finditer(text)],
        "acks": [{"session": int(m.group(1)), "frame": int(m.group(2)), "presents": int(m.group(3)),
                  "folder": m.group(4), "request": m.group(5)} for m in ACK_RE.finditer(text)],
        "refused": [m.group(2) for m in REFUSED_RE.finditer(text)],
        "done": [{"frame": int(m.group(1)), "folder": m.group(3), "events": int(m.group(4)),
                  "files": int(m.group(5)), "bytes": int(m.group(6))} for m in DONE_RE.finditer(text)],
        "not_dumped": [m.group(2) for m in NOTDUMPED_RE.finditer(text)],
    }


def settled(s):
    """Every answered request (one per GPU session: a launcher or a second device answers too) has its folder
    written or reported unwritable, and there was at least one."""
    ended = {d["folder"] for d in s["done"]}
    for line in s["not_dumped"]:
        m = NOTDUMPED_FOLDER_RE.search(line + " ")
        if m:
            ended.add(m.group(1))
    return bool(s["acks"]) and all(a["folder"] in ended for a in s["acks"])


class Tail:
    def __init__(self, path):
        self.path, self.pos, self.text = path, 0, ""

    def read(self):
        try:
            with open(self.path, "rb") as f:
                f.seek(self.pos)
                b = f.read(64 << 20)
                self.pos += len(b)
                self.text += b.decode(errors="replace")
        except OSError:
            pass
        return self.text


def wait_for(read, pred, timeout, step=1.0):
    """Polls read() (the log text so far) until pred(scan) is true or timeout seconds pass; the last scan."""
    end = time.monotonic() + timeout
    while True:
        s = scan(read())
        if pred(s) or time.monotonic() >= end:
            return s
        time.sleep(step)


def parse_done(text):
    out = {}
    for line in text.splitlines():
        k, _, v = line.partition(" ")
        out[k] = v
    return out


MARKER = ".gpudump-copy"  # in every folder collect writes: only such a folder (or an empty one) is emptied


def collect(env_dir, folder, out, limit=COPY_LIMIT):
    """Copies dump folder 'folder' to the host folder 'out' and checks it against its DONE totals. 'out' must be
    absent, an empty folder, or an earlier copy (holding MARKER), which is emptied first so a rerun under the same tag
    never mixes in old captures; anything else is refused, never removed."""
    if not re.fullmatch(r"[\w.-]+", folder or "") or folder in (".", ".."):
        return {"ok": False, "error": f"bad folder {folder!r}"}
    g = guest(env_dir, "dump")
    try:
        done = g.sub(folder).read("DONE", 1 << 16)
    except (OSError, RuntimeError, ValueError) as e:
        return {"ok": False, "error": f"DONE: {e}"[:200]}
    if not done:
        return {"ok": False, "error": "no DONE (interrupted, not written, or reached through a link)"}
    d = parse_done(done)
    if os.path.islink(out) or (os.path.lexists(out) and not os.path.isdir(out)):
        return {"ok": False, "error": f"{out} is not a folder: refused"}
    if os.path.isdir(out) and os.listdir(out):
        if not os.path.isfile(os.path.join(out, MARKER)):
            return {"ok": False, "error": f"{out} is not empty and holds no earlier dump copy ({MARKER}): refused"}
        shutil.rmtree(out)
    os.makedirs(out, exist_ok=True)
    with open(os.path.join(out, MARKER), "w") as fh:
        fh.write(f"gpudump.py collect of {folder}\n")
    n = g.copy_tree_out(folder, out, limit=limit, max_files=200000)
    raws = [f for f in os.listdir(out) if f.endswith(".raw")] if os.path.isdir(out) else []
    got = sum(os.path.getsize(os.path.join(out, f)) for f in raws)
    # (DONE is guest-writable: a planted one fails the check, never the caller)
    want_files, want_bytes = (int(v) if re.fullmatch(r"\d{1,15}", v) else -1
                              for v in (d.get("files", ""), d.get("bytes", "")))
    ok = len(raws) == want_files and got == want_bytes and all(
        os.path.isfile(os.path.join(out, f)) for f in ("events.tsv", "captures.tsv", "commands.txt", "DONE"))
    return {"ok": ok, "copied": n, "files": len(raws), "bytes": got, "want_files": want_files,
            "want_bytes": want_bytes, "done": d, "dir": out}


# ---------- decoding ----------

def _small_float(bits, mant):
    """An unsigned 11- or 10-bit float (5-bit exponent, mant mantissa bits)."""
    e, m = bits >> mant, bits & ((1 << mant) - 1)
    if e == 31:
        return math.inf if m == 0 else math.nan
    if e == 0:
        return m / (1 << mant) * 2.0 ** -14
    return (1 + m / (1 << mant)) * 2.0 ** (e - 15)


# Debug names of vmmate_metal::PixelFormat (and the dump's Stencil8): (struct code, channels, float?, unorm scale)
SIMPLE = {}
for _name, _code, _ch, _norm in [
    ("A8Unorm", "B", 1, 255), ("R8Unorm", "B", 1, 255), ("R8Snorm", "b", 1, 127), ("R8Uint", "B", 1, 0),
    ("R8Sint", "b", 1, 0), ("Stencil8", "B", 1, 0), ("R16Unorm", "H", 1, 65535), ("R16Snorm", "h", 1, 32767),
    ("R16Uint", "H", 1, 0), ("R16Sint", "h", 1, 0), ("R16Float", "e", 1, 0), ("Depth16Unorm", "H", 1, 65535),
    ("Rg8Unorm", "B", 2, 255), ("Rg8Snorm", "b", 2, 127), ("Rg8Uint", "B", 2, 0), ("Rg8Sint", "b", 2, 0),
    ("R32Uint", "I", 1, 0), ("R32Sint", "i", 1, 0), ("R32Float", "f", 1, 0), ("Depth32Float", "f", 1, 0),
    ("Rg16Unorm", "H", 2, 65535), ("Rg16Snorm", "h", 2, 32767), ("Rg16Float", "e", 2, 0), ("Rg16Uint", "H", 2, 0),
    ("Rg16Sint", "h", 2, 0), ("Rgba8Unorm", "B", 4, 255), ("Rgba8UnormSrgb", "B", 4, 255),
    ("Rgba8Snorm", "b", 4, 127), ("Rgba8Uint", "B", 4, 0), ("Rgba8Sint", "b", 4, 0), ("Bgra8Unorm", "B", 4, 255),
    ("Bgra8UnormSrgb", "B", 4, 255), ("Rg32Float", "f", 2, 0), ("Rg32Uint", "I", 2, 0), ("Rg32Sint", "i", 2, 0),
    ("Rgba16Unorm", "H", 4, 65535), ("Rgba16Snorm", "h", 4, 32767), ("Rgba16Uint", "H", 4, 0),
    ("Rgba16Sint", "h", 4, 0), ("Rgba16Float", "e", 4, 0), ("Rgba32Uint", "I", 4, 0), ("Rgba32Sint", "i", 4, 0),
    ("Rgba32Float", "f", 4, 0),
]:
    SIMPLE[_name] = (_code, _ch, _norm)
PACKED = {"Rgb10a2Unorm", "Bgr10a2Unorm", "Rgb10a2Uint", "Rg11b10Float", "Rgb9e5Float"}
RAW_WORDS = "words"  # untyped buffers: u32 words
MAX_TEXELS = 1 << 18  # sampled per capture for statistics (the nonfinite count reads every value)


def decodable(fmt):
    return fmt in SIMPLE or fmt in PACKED or fmt == RAW_WORDS


def decode(data, fmt, max_texels=MAX_TEXELS):
    """(per-channel value lists of at most ~max_texels evenly spaced texels, nonfinite count over every texel)."""
    if fmt in SIMPLE:
        code, ch, norm = SIMPLE[fmt]
        size = struct.calcsize(code)
        n = len(data) // (size * ch)
        used = memoryview(data)[: n * size * ch]
        step = max(1, n // max_texels)
        if code == "e":
            # (memoryview has no half-float cast before Python 3.12, and unpacking every texel costs ~19 bytes of
            # Python float per stored byte: only the sampled texels are unpacked)
            texel = struct.Struct(f"<{ch}e")
            vals = [v for i in range(0, n, step) for v in texel.unpack_from(used, i * size * ch)]
            sampled = True
        else:
            vals, sampled = used.cast(code), False
        nonfinite = 0
        if code == "e":
            nonfinite = sum(1 for v in used.cast("H") if (v & 0x7C00) == 0x7C00)
        elif code == "f":
            nonfinite = sum(1 for v in used.cast("I") if (v & 0x7F800000) == 0x7F800000)
        out = []
        for c in range(ch):
            col = list(vals[c::ch]) if sampled else list(vals[c::ch][::step])
            if norm:
                col = [max(v / norm, -1.0) for v in col]
            out.append(col)
        return out, nonfinite
    n = len(data) // 4
    words = memoryview(data)[: n * 4].cast("I")
    step = max(1, n // max_texels)
    sample = words[::step].tolist()
    if fmt == RAW_WORDS:
        return [sample], 0
    if fmt == "Rg11b10Float":
        nonfinite = sum(1 for v in words if (v & 0x7C0) == 0x7C0 or (v & 0x3E0000) == 0x3E0000
                        or (v & 0xF8000000) == 0xF8000000)
        return [[_small_float(v & 0x7FF, 6) for v in sample], [_small_float((v >> 11) & 0x7FF, 6) for v in sample],
                [_small_float(v >> 22, 5) for v in sample]], nonfinite
    if fmt == "Rgb9e5Float":
        def ch9(v, s):
            return ((v >> s) & 0x1FF) * 2.0 ** ((v >> 27) - 15 - 9)
        return [[ch9(v, 0) for v in sample], [ch9(v, 9) for v in sample], [ch9(v, 18) for v in sample]], 0
    scale = (1.0, 1.0, 1.0, 1.0) if fmt == "Rgb10a2Uint" else (1023.0, 1023.0, 1023.0, 3.0)
    return [[(v & 0x3FF) / scale[0] for v in sample], [((v >> 10) & 0x3FF) / scale[1] for v in sample],
            [((v >> 20) & 0x3FF) / scale[2] for v in sample], [(v >> 30) / scale[3] for v in sample]], 0


def stats(data, fmt):
    """Per-channel statistics of a capture (mean, min, max over finite sampled values; the non-zero fraction) and
    the whole capture's zero-ness and nonfinite count."""
    zero = data.count(0) == len(data)
    if not decodable(fmt):
        return {"zero": zero, "bytes": len(data), "nonfinite": 0, "ch": []}
    cols, nonfinite = decode(data, fmt)
    ch = []
    for col in cols:
        fin = [v for v in col if isinstance(v, int) or math.isfinite(v)]
        nz = sum(1 for v in col if v != 0)
        ch.append({"mean": (sum(fin) / len(fin)) if fin else 0.0, "min": min(fin) if fin else 0.0,
                   "max": max(fin) if fin else 0.0, "nonzero": nz / len(col) if col else 0.0, "n": len(col)})
    return {"zero": zero, "bytes": len(data), "nonfinite": nonfinite, "ch": ch, "cols": cols}


def diverges(a, b, tol_rel, tol_abs, tol_nz):
    """Why the statistics a (D3D12) differ from b (D3D11) beyond the tolerance, or None."""
    for i, (x, y) in enumerate(zip(a["ch"], b["ch"])):
        if abs(x["mean"] - y["mean"]) > tol_abs + tol_rel * max(abs(x["mean"]), abs(y["mean"])):
            return f"ch{i} mean {x['mean']:.6g} vs {y['mean']:.6g}"
        if abs(x["nonzero"] - y["nonzero"]) > tol_nz:
            return f"ch{i} non-zero {x['nonzero']:.3f} vs {y['nonzero']:.3f}"
    if not a["ch"] and a["zero"] != b["zero"]:
        return "zero-ness differs"
    return None


def texel_diff(a, b, tol_rel, tol_abs):
    """Fraction of sampled values that differ beyond the tolerance (same shape and sampling only)."""
    total = bad = 0
    for x, y in zip(a.get("cols", []), b.get("cols", [])):
        for u, v in zip(x, y):
            total += 1
            if isinstance(u, float) and (math.isnan(u) or math.isnan(v)):
                bad += math.isnan(u) != math.isnan(v)
            elif abs(u - v) > tol_abs + tol_rel * max(abs(u), abs(v)):
                bad += 1
    return bad / total if total else 0.0


# ---------- dumps ----------

def read_tsv(path):
    try:
        with open(path, errors="replace") as f:
            lines = f.read().splitlines()
    except OSError:
        return []
    if not lines:
        return []
    head = lines[0].split("\t")
    rows = [line.split("\t") for line in lines[1:] if line]
    # (a truncated file: its short last row is dropped; a row without a numeric seq too)
    return [dict(zip(head, r)) for r in rows
            if len(r) >= len(head) and ("seq" not in head or r[head.index("seq")].isdigit())]


def resolve(path):
    """The dump folder: path itself when it holds events.tsv, else its subfolder with the most events."""
    if os.path.isfile(os.path.join(path, "events.tsv")):
        return path, []
    subs = [os.path.join(path, d) for d in sorted(os.listdir(path))
            if os.path.isfile(os.path.join(path, d, "events.tsv"))] if os.path.isdir(path) else []
    if not subs:
        raise SystemExit(f"gpudump: no dump in {path} (no events.tsv)")
    subs.sort(key=lambda d: -len(read_tsv(os.path.join(d, "events.tsv"))))
    return subs[0], subs[1:]


class Dump:
    def __init__(self, path):
        self.dir, self.others = resolve(path)
        self.events = read_tsv(os.path.join(self.dir, "events.tsv"))
        self.complete = os.path.isfile(os.path.join(self.dir, "DONE"))
        self.captures = {}
        for c in read_tsv(os.path.join(self.dir, "captures.tsv")):
            self.captures.setdefault(int(c["seq"]), []).append(c)
        try:
            with open(os.path.join(self.dir, "commands.txt"), errors="replace") as f:
                self.commands = f.read().splitlines()
        except OSError:
            self.commands = []

    def data(self, cap):
        if cap.get("status") != "ok" or not re.fullmatch(r"[\w.-]+\.raw", cap.get("file", "")):
            return None
        try:
            with open(os.path.join(self.dir, cap["file"]), "rb") as f:
                return f.read()
        except OSError:
            return None

    def lines(self, seq, most):
        """The command-log lines of event seq: from after the previous EVENT line through its own."""
        mark = re.compile(rf"\] EVENT \w+ \d+ seq={seq} ")
        for i, line in enumerate(self.commands):
            if mark.search(line):
                j = i - 1
                while j >= 0 and "] EVENT " not in self.commands[j]:
                    j -= 1
                block = self.commands[j + 1: i + 1]
                return block[-most:]
        return []


def shape_sig(sig):
    """A signature without the shader hash (pairs dispatches whose bytecode differs between the faces)."""
    return re.sub(r"cs=[0-9a-f]+ ", "", sig)


def align(a, b):
    """Pairs (seq in a, seq in b): full signatures first, then shape-only ones inside unmatched blocks. autojunk off:
    a frame has hundreds of passes of the same size and formats, which difflib would otherwise treat as junk."""
    pairs = []

    def run(ia, ib, key, deeper):
        sm = difflib.SequenceMatcher(None, [key(a[i]) for i in ia], [key(b[i]) for i in ib], autojunk=False)
        for tag, i1, i2, j1, j2 in sm.get_opcodes():
            if tag == "equal":
                pairs.extend((ia[i1 + k], ib[j1 + k]) for k in range(i2 - i1))
            elif tag == "replace" and deeper:
                deeper(ia[i1:i2], ib[j1:j2])

    def by_shape(ia, ib):
        run(ia, ib, lambda e: e["kind"] + " " + shape_sig(e["sig"]), None)

    run(list(range(len(a))), list(range(len(b))), lambda e: e["kind"] + " " + e["sig"], by_shape)
    return sorted((int(a[i]["seq"]), int(b[j]["seq"])) for i, j in pairs)


def fmt_of(cap):
    f = cap.get("format", "-")
    if cap.get("shape") == "buffer":
        return f if f in SIMPLE or f in PACKED else RAW_WORDS
    return f


def pass_runs(a, b, pairs):
    """Runs of consecutive paired passes with one signature on both sides (an engine may split the same draws
    differently over them: UE's depth prepass is 39 passes of one signature, drawn instanced on D3D12 and merged on
    D3D11), as (first seq, last seq) in a. Only a run's end state is comparable."""
    by_b = {int(e["seq"]): e for e in b}
    runs, cur = [], None
    for e in a:
        seq, bseq = int(e["seq"]), pairs.get(int(e["seq"]))
        ok = e["kind"] == "pass" and bseq is not None and by_b[bseq]["sig"] == e["sig"]
        if ok and cur and cur["sig"] == e["sig"] and cur["last"] == seq - 1 and cur["blast"] == bseq - 1:
            cur["last"], cur["blast"] = seq, bseq
            continue
        if cur and cur["last"] > cur["first"]:
            runs.append((cur["first"], cur["last"]))
        cur = {"first": seq, "last": seq, "blast": bseq, "sig": e["sig"]} if ok else None
    if cur and cur["last"] > cur["first"]:
        runs.append((cur["first"], cur["last"]))
    return runs


def diff(pa, pb, tol_rel=0.25, tol_abs=1e-3, tol_nz=0.25, lines=60, per_pass=False):
    """per_pass: compare every pass of a same-signature run, not only its end state (pass_runs)."""
    A, B = Dump(pa), Dump(pb)
    pairs = dict(align(A.events, B.events))
    by_seq_b = {int(e["seq"]): e for e in B.events}
    # in a run, only the last pass captured on both sides is compared; run_of: seq -> (first, last, compared seq)
    run_of, folded = {}, 0
    for first_seq, last_seq in ([] if per_pass else pass_runs(A.events, B.events, pairs)):
        both = [q for q in range(first_seq, last_seq + 1) if A.captures.get(q) and B.captures.get(pairs[q])]
        if both:
            for q in range(first_seq, last_seq + 1):
                run_of[q] = (first_seq, last_seq, both[-1])
    flagged, compared, cb_words = [], 0, {}
    for e in A.events:
        seq = int(e["seq"])
        run = run_of.get(seq)
        if run and seq != run[2]:
            folded += len(A.captures.get(seq, []))
            continue
        bseq = pairs.get(seq)
        bcaps = {c["what"]: c for c in B.captures.get(bseq, [])} if bseq is not None else {}
        for c in A.captures.get(seq, []):
            if c["what"].startswith("cb"):
                # (what=srv) constant buffers: word by word, never flagged (time, jitter and frame numbers differ
                # between any two runs); listed for the reader
                cbw = cb_word_diff(A.data(c), B.data(bcaps[c["what"]]) if c["what"] in bcaps else None)
                if cbw:
                    cb_words.setdefault(seq, {})[c["what"]] = cbw
                continue
            da = A.data(c)
            if da is None:
                continue
            sa = stats(da, fmt_of(c))
            del da
            cb = bcaps.get(c["what"])
            db = B.data(cb) if cb else None
            sb = stats(db, fmt_of(cb)) if db is not None else None
            del db
            compared += 1
            why = []
            if sa["zero"] and (sb is None or not sb["zero"]):
                why.append("zero" if sb is not None else "zero (no D3D11 counterpart)")
            if sa["nonfinite"] and (sb is None or not sb["nonfinite"]):
                why.append(f"nonfinite {sa['nonfinite']}" + ("" if sb is not None else " (no D3D11 counterpart)"))
            px = None
            if sb is not None and not why:
                d = diverges(sa, sb, tol_rel, tol_abs, tol_nz)
                if d:
                    why.append("diverge: " + d)
                    if (c["sample"], c["w"], c["h"], c["d"]) == (cb["sample"], cb["w"], cb["h"], cb["d"]):
                        px = texel_diff(sa, sb, tol_rel, tol_abs)
            if why and run:
                why.append(f"end of a run of passes {run[0]}-{run[1]} (seq) with one signature"
                           + ("" if run[2] == run[1] else f", cut by the window at seq {run[2]}: the run's draws may "
                              "still be split differently there"))
            if why:
                flagged.append({
                    "seq": seq, "kind": e["kind"], "index": int(e["index"]), "sig": e["sig"], "what": c["what"],
                    "file": c["file"], "sample": c["sample"], "why": why, "texel_diff": px, "d3d11_seq": bseq,
                    "d3d11_event": by_seq_b.get(bseq, {}).get("sig") if bseq is not None else None,
                    "d3d12": {k: v for k, v in sa.items() if k != "cols"},
                    "d3d11": {k: v for k, v in sb.items() if k != "cols"} if sb else None,
                })
    # paired evidence first: an unpaired event (one only D3D12 has) is reported after every paired one
    ranked = [f for f in flagged if f["d3d11_seq"] is not None] + [f for f in flagged if f["d3d11_seq"] is None]
    first = ranked[0] if ranked else None
    paired_b = set(pairs.values())
    report = {
        "d3d12": A.dir, "d3d11": B.dir, "complete": [A.complete, B.complete],
        "events": [len(A.events), len(B.events)], "paired": len(pairs), "compared": compared,
        "runs_folded": {"runs": len({r[:2] for r in run_of.values()}), "captures_not_compared": folded},
        "cb_words": cb_words,
        "tolerance": {"rel": tol_rel, "abs": tol_abs, "nonzero": tol_nz},
        "first": first,
        "first_zero": next((f for f in ranked if f["why"][0].startswith("zero")), None),
        "first_nonfinite": next((f for f in ranked if any(w.startswith("nonfinite") for w in f["why"])), None),
        "first_diverge": next((f for f in ranked if f["why"][0].startswith("diverge")), None),
        "flagged": flagged[:50], "flagged_total": len(flagged),
        "unpaired_d3d12": [int(e["seq"]) for e in A.events if int(e["seq"]) not in pairs][:50],
        "unpaired_d3d11": [int(e["seq"]) for e in B.events if int(e["seq"]) not in paired_b][:50],
        "notes": ([f"several dumps in {pa}; using {A.dir}"] if A.others else [])
                 + ([f"several dumps in {pb}; using {B.dir}"] if B.others else []),
    }
    # each side's presented image (the executor captures the dumped frame's Present whatever the windows; older dumps:
    # the last colour output): a non-black D3D12 image while the game shows black means arming the dump changed
    # the result (the dumped frame ends encoders and turns pass merging and deferred stores off)
    report["final_image"] = {side: final_image(D) for side, D in (("d3d12", A), ("d3d11", B))}
    if first:
        report["first_lines"] = {"d3d12": A.lines(first["seq"], lines),
                                 "d3d11": B.lines(first["d3d11_seq"], lines) if first["d3d11_seq"] is not None else []}
    return report


def cb_word_diff(a, b, most=48):
    """Two captures of one constant buffer, as 32-bit words: how many, how many differ, and the first differing ones
    (index, both as hex and as floats)."""
    if a is None:
        return None
    wa = memoryview(a[: len(a) // 4 * 4]).cast("I")
    if b is None:
        return {"words": len(wa), "differ": None, "first": [], "note": "no D3D11 counterpart"}
    wb = memoryview(b[: len(b) // 4 * 4]).cast("I")
    n = min(len(wa), len(wb))
    idx = [i for i in range(n) if wa[i] != wb[i]]
    as_f = lambda w: round(struct.unpack("<f", struct.pack("<I", w))[0], 6)  # noqa: E731
    return {"words": n, "sizes": [len(wa), len(wb)], "differ": len(idx),
            "first": [[i, f"{wa[i]:08x}", f"{wb[i]:08x}", as_f(wa[i]), as_f(wb[i])] for i in idx[:most]]}


def final_image(D):
    # the Present capture; without one (an older dump, a skipped or truncated row) the last colour output
    presents = [e for e in D.events if e.get("kind") == "present"]
    for e in list(reversed(presents)) + list(reversed(D.events)):
        for c in D.captures.get(int(e["seq"]), []):
            if c["what"] == "c0" and c["status"] == "ok":
                data = D.data(c)
                if data is None:
                    continue
                st = stats(data, fmt_of(c))
                return {"seq": int(e["seq"]), "sig": e["sig"], "zero": st["zero"],
                        "mean": [round(x["mean"], 6) for x in st["ch"]]}
    return None


def print_report(r):
    for side, i in (("d3d12", 0), ("d3d11", 1)):
        print(f"{side} {r[side]} ({r['events'][i]} events{'' if r['complete'][i] else ', NO DONE: interrupted'})")
    print(f"paired {r['paired']} events (unpaired: d3d12 {len(r['unpaired_d3d12'])}, d3d11 {len(r['unpaired_d3d11'])}); "
          f"compared {r['compared']} captures; flagged {r['flagged_total']}; tolerance rel {r['tolerance']['rel']} "
          f"abs {r['tolerance']['abs']} non-zero {r['tolerance']['nonzero']}")
    for seq, cbs in sorted((r.get("cb_words") or {}).items(), key=lambda kv: int(kv[0])):
        for name, w in cbs.items():
            if w["differ"] is None:
                print(f"seq {seq} {name}: {w['words']} words, {w['note']}")
                continue
            head = ", ".join(f"[{i}] {fa} vs {fb}" for i, _, _, fa, fb in w["first"][:8])
            print(f"seq {seq} {name}: {w['differ']} of {w['words']} words differ{': ' + head if head else ''}")
    rf = r.get("runs_folded") or {}
    if rf.get("runs"):
        print(f"same-signature pass runs compared by their end state: {rf['runs']} ({rf['captures_not_compared']} "
              "captures inside them not compared; --per-pass compares every pass)")
    for n in r["notes"]:
        print("note:", n)
    for side, f in r["final_image"].items():
        if f:
            print(f"final image {side}: seq {f['seq']} [{f['sig']}] zero {f['zero']} mean {f['mean']}")
    for key in ("first", "first_zero", "first_nonfinite", "first_diverge"):
        f = r[key]
        if f:
            px = "" if f["texel_diff"] is None else f" texel_diff {f['texel_diff']:.3f}"
            print(f"{key}: seq {f['seq']} {f['kind']} {f['index']} {f['what']} ({f['sample']}) [{f['sig']}] -> "
                  f"{'; '.join(f['why'])}{px} (d3d11 seq {f['d3d11_seq']})")
    if not r["first"]:
        print("first: none (no D3D12 capture is zero, nonfinite or divergent beyond the tolerance)")
    for side in ("d3d12", "d3d11"):
        if r.get("first_lines", {}).get(side):
            print(f"--- {side} commands of the first flagged event")
            for line in r["first_lines"][side]:
                print("  " + line[:400])


# ---------- selftest ----------

def _half(x):
    return struct.pack("<e", x)


def _r11g11b10(r, g, b):
    def enc(x, mant):
        if x == 0:
            return 0
        e = math.floor(math.log2(x))
        m = round((x / 2.0 ** e - 1) * (1 << mant))
        return ((e + 15) << mant) | m
    return struct.pack("<I", enc(r, 6) | (enc(g, 6) << 11) | (enc(b, 5) << 22))


def _write_dump(d, events, caps, done=True):
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, "events.tsv"), "w") as f:
        f.write("seq\tkind\tindex\tpass\tsig\tcaptured\tinfo\n")
        for i, (kind, idx, sig) in enumerate(events):
            f.write(f"{i}\t{kind}\t{idx}\t0\t{sig}\t1\t\n")
    with open(os.path.join(d, "captures.tsv"), "w") as f:
        f.write("seq\tkind\tindex\twhat\tshape\tformat\tw\th\td\tfull_bytes\tbytes\tsample\tfile\tstatus\n")
        for seq, what, shape, fmt, w, h, data, sample in caps:
            kind, idx = events[seq][0], events[seq][1]
            name = f"s{seq}-{what}.raw"
            with open(os.path.join(d, name), "wb") as r:
                r.write(data)
            f.write(f"{seq}\t{kind}\t{idx}\t{what}\t{shape}\t{fmt}\t{w}\t{h}\t1\t{len(data)}\t{len(data)}\t{sample}\t"
                    f"{name}\tok\n")
    with open(os.path.join(d, "commands.txt"), "w") as f:
        for i, (kind, idx, sig) in enumerate(events):
            f.write(f"[p0 d0] SetShaderResources {{ seq: {i} }}\n[p0 d0] EVENT {kind} {idx} seq={i} {sig} \n")
    if done:
        with open(os.path.join(d, "DONE"), "w") as f:
            f.write("frame 1\n")


def selftest():
    import tempfile
    # decoding: RGBA16F, R11G11B10, R32F with NaN and Inf, unorm, words, 10:10:10:2
    st = stats(b"".join(_half(v) for v in (1.0, 0.5, 0.0, 1.0) * 4), "Rgba16Float")
    assert not st["zero"] and st["nonfinite"] == 0 and abs(st["ch"][0]["mean"] - 1.0) < 1e-6, st
    assert st["ch"][2]["nonzero"] == 0.0
    st = stats(_r11g11b10(1.0, 2.0, 0.5) * 3, "Rg11b10Float")
    assert [round(c["mean"], 3) for c in st["ch"]] == [1.0, 2.0, 0.5], st["ch"]
    assert stats(struct.pack("<I", 0x7C0) * 2, "Rg11b10Float")["nonfinite"] == 2
    st = stats(struct.pack("<4f", 1.0, float("nan"), float("inf"), 2.0), "R32Float")
    assert st["nonfinite"] == 2 and st["ch"][0]["mean"] == 1.5, st
    assert stats(b"".join(_half(v) for v in (1.0, float("inf"))), "R16Float")["nonfinite"] == 1
    assert stats(bytes(64), "Rgba8Unorm")["zero"] and stats(bytes(64), "Bc7RgbaUnorm")["zero"]
    assert stats(struct.pack("<2B", 255, 0), "R8Unorm")["ch"][0]["mean"] == 0.5
    assert stats(struct.pack("<2I", 7, 0), RAW_WORDS)["ch"][0]["nonzero"] == 0.5
    assert stats(struct.pack("<I", (1023 << 20) | 3 << 30), "Rgb10a2Unorm")["ch"][2]["mean"] == 1.0
    assert decodable("Rgb9e5Float") and not decodable("Bc7RgbaUnorm")
    big = struct.pack("<f", 1.0) * (MAX_TEXELS * 4)
    assert stats(big, "R32Float")["ch"][0]["n"] == MAX_TEXELS, "statistics sample large captures"
    # request checks and the forwarding environment
    assert check_spec(" 60 0  30 d=4:20 what=uav,depth cap=512k budget=1g\n") == \
        "60 0 30 d=4:20 what=uav,depth cap=512k budget=1g"
    for bad in ("60 0", "a 0 1", "1 0 1 cap=-1", "1 0 1 rm -rf", "1 0 1 " + "d=1:1 " * 60):
        try:
            check_spec(bad)
            raise AssertionError(f"accepted {bad!r}")
        except ValueError:
            pass
    env = gate_env({"BVS_KEEP_ENV": "VMMATE_D3D12_NYI2"})
    assert env["BVS_KEEP_ENV"] == f"VMMATE_D3D12_NYI2,{PROFILE}" and env[PROFILE] == "5"
    assert gate_env({PROFILE: "2", "BVS_KEEP_ENV": PROFILE}) == {PROFILE: "2", "BVS_KEEP_ENV": PROFILE}
    # the executor's log lines (vmmate-display gpu.rs and vmmate-gpu dump.rs format strings)
    log = ("winemagic gpu 3: first present (profile on: gpu-dump requests are read)\n"
           "winemagic gpu 3: dumping frame 130 (presents now 10) to drive_c/vmmate/dump/g3-f130-p77: passes 0+0 "
           "dispatches 0+100000 what=color,depth,uav cap=512k budget=1024m\n"
           "winemagic gpu: dump frame 130: dispatch 4 u0: R32Uint 16384x16384x1: 524288 of 1073741824 bytes "
           "(rows/2048x256): ok\n"
           "winemagic gpu: frame 130 dumped to /Users/x/.vmmate/envs/e1/drive_c/vmmate/dump/g3-f130-p77: 812 events, "
           "640 files, 335544320 bytes, 3 skipped or sampled-out, 0 failed\n"
           "winemagic gpu 4: gpu-dump request refused: bad token \"cap=9g\" (64k to 256m)\n"
           "winemagic gpu: frame 7 not dumped: /p/drive_c/vmmate/dump/g4-f7-p77-t1731490000123 exists already, cannot be made or is a link\n")
    s = scan(log)
    assert not settled(scan(log.replace("g3-f130-p77: 812", "g3-f130-p78: 812")))
    assert settled(s)
    assert scan(log.replace("/Users/x/", "/Volumes/External SSD/"))["done"], "a prefix with spaces"
    assert s["first"] == [3] and s["acks"][0]["folder"] == "g3-f130-p77" and s["acks"][0]["frame"] == 130, s
    assert s["done"] == [{"frame": 130, "folder": "g3-f130-p77", "events": 812, "files": 640, "bytes": 335544320}], s
    assert s["refused"] == ['bad token "cap=9g" (64k to 256m)'] and len(s["not_dumped"]) == 1
    with tempfile.TemporaryDirectory() as tmp:
        # alignment absorbs D3D11's extra 16384x16384 pass; the first bad D3D12 event is the zero pass after it
        col = b"".join(_half(v) for v in (0.25, 0.5, 0.75, 1.0)) * 16
        okf = struct.pack("<16f", *([0.5] * 16))
        ev12 = [("pass", 0, "8x8 c=Rgba16Float ds=- u="), ("dispatch", 0, "cs=00000000000000aa u=0:R32Float:8x8x1"),
                ("pass", 1, "8x8 c=Rgba16Float ds=Depth32Float u="), ("pass", 2, "4x4 c=Rg11b10Float ds=- u=")]
        ev11 = ev12[:2] + [("pass", 1, "16384x16384 c= ds=- u=R32Uint:16384x16384x1")] + [
            ("pass", 2, ev12[2][2]), ("pass", 3, ev12[3][2])]
        a, b = os.path.join(tmp, "a", "g1-f9-p1"), os.path.join(tmp, "b")
        _write_dump(a, ev12, [(0, "c0", "2d", "Rgba16Float", 8, 8, col, "full"),
                              (1, "u0", "2d", "R32Float", 8, 8, okf * 4, "full"),
                              (2, "c0", "2d", "Rgba16Float", 8, 8, bytes(len(col)), "full"),
                              (2, "depth", "2d", "Depth32Float", 8, 8, okf * 4, "full"),
                              (3, "c0", "2d", "Rg11b10Float", 4, 4, _r11g11b10(1.0, 2.0, 0.5) * 16, "full")])
        _write_dump(b, ev11, [(0, "c0", "2d", "Rgba16Float", 8, 8, col, "full"),
                              (1, "u0", "2d", "R32Float", 8, 8, okf * 4, "full"),
                              (3, "c0", "2d", "Rgba16Float", 8, 8, col, "full"),
                              (3, "depth", "2d", "Depth32Float", 8, 8, okf * 4, "full"),
                              (4, "c0", "2d", "Rg11b10Float", 4, 4, _r11g11b10(1.0, 2.0, 0.5) * 16, "full")])
        r = diff(os.path.join(tmp, "a"), b)
        assert r["paired"] == 4 and r["compared"] == 5 and r["unpaired_d3d11"] == [2], r
        f = r["first"]
        assert (f["seq"], f["what"], f["why"], f["d3d11_seq"]) == (2, "c0", ["zero"], 3), f
        assert r["first_lines"]["d3d12"][-1].endswith(f"seq=2 {ev12[2][2]} "), r["first_lines"]
        assert r["first_lines"]["d3d11"][0].startswith("[p0 d0] SetShaderResources { seq: 3 }")
        assert r["first_nonfinite"] is None and r["first_diverge"] is None and r["flagged_total"] == 1
        assert r["final_image"]["d3d12"]["seq"] == 3 and r["final_image"]["d3d11"]["seq"] == 4, r["final_image"]
        # a NaN in an earlier dispatch comes first; a divergence carries its texel difference
        nan = struct.pack("<16f", *([0.5] * 15 + [float("nan")]))
        _write_dump(a, ev12, [(1, "u0", "2d", "R32Float", 8, 8, nan * 4, "full"),
                              (3, "c0", "2d", "Rg11b10Float", 4, 4, _r11g11b10(1.0, 8.0, 0.5) * 16, "full")])
        r = diff(os.path.join(tmp, "a"), b)
        assert r["first"]["seq"] == 1 and r["first"]["why"] == ["nonfinite 4"], r["first"]
        dv = r["first_diverge"]
        assert dv["seq"] == 3 and dv["why"][0].startswith("diverge: ch1 mean 8 vs 2") and dv["texel_diff"] > 0.3, dv
        # a different shader hash on one side still pairs by shape; a dump without DONE is reported
        ev12b = [(k, i, s.replace("aa", "bb")) for k, i, s in ev12]
        c = os.path.join(tmp, "c")
        _write_dump(c, ev12b, [(1, "u0", "2d", "R32Float", 8, 8, okf * 4, "full")], done=False)
        r = diff(c, b)
        assert r["paired"] == 4 and r["first"] is None and r["complete"] == [False, True], r
        # dispatches pair by thread groups and UAV sizes when D3D11 has one more in front (the hashes all differ)
        shapes = [("8x1x1", 4096), ("16x1x1", 8192), ("4x4x1", 256)]
        d12 = [("dispatch", i, f"cs={0xb0 + i:016x} g={g} u=0:buf:{n}") for i, (g, n) in enumerate(shapes)]
        d11 = [("dispatch", 0, f"cs={0xa9:016x} g=1x1x1 u=0:buf:64")] + [
            ("dispatch", i + 1, f"cs={0xa0 + i:016x} g={g} u=0:buf:{n}") for i, (g, n) in enumerate(shapes)]
        assert align([{"seq": str(i), "kind": k, "sig": g} for i, (k, _, g) in enumerate(d12)],
                     [{"seq": str(i), "kind": k, "sig": g} for i, (k, _, g) in enumerate(d11)]) == [(0, 1), (1, 2), (2, 3)]
        # paired evidence ranks ahead of an all-zero event only D3D12 has; the Present capture is the final image;
        # a truncated captures.tsv loses its last row, never the diff
        e12 = [("pass", 0, "2x2 c=R32Float ds=- u="), ("pass", 1, "8x8 c=R32Float ds=- u="),
               ("present", 0, "8x8 c=R32Float")]
        e11 = e12[1:]
        p12, p11 = os.path.join(tmp, "p12"), os.path.join(tmp, "p11")
        _write_dump(p12, e12, [(0, "c0", "2d", "R32Float", 2, 2, bytes(16), "full"),
                               (1, "c0", "2d", "R32Float", 8, 8, struct.pack("<f", 9.0) * 64, "full"),
                               (2, "c0", "2d", "R32Float", 8, 8, okf * 4, "full")])
        _write_dump(p11, e11, [(0, "c0", "2d", "R32Float", 8, 8, okf * 4, "full"),
                               (1, "c0", "2d", "R32Float", 8, 8, okf * 4, "full")])
        r = diff(p12, p11)
        assert r["first"]["seq"] == 1 and r["first"]["why"][0].startswith("diverge"), r["first"]
        assert r["first_zero"]["seq"] == 0 and r["first_zero"]["d3d11_seq"] is None, r["first_zero"]
        assert r["final_image"]["d3d12"]["seq"] == 2 and r["final_image"]["d3d11"]["seq"] == 1, r["final_image"]
        # what=srv: an input texture that differs is flagged like an output; constant buffers are listed word by word
        sv = [("dispatch", 0, f"cs={0xd1:016x} g=1x1x1 u=0:R32Float:8x8x1")]
        s12, s11 = os.path.join(tmp, "s12"), os.path.join(tmp, "s11")
        cb12 = struct.pack("<4f", 1.0, 2.0, 3.0, 4.0)
        cb11 = struct.pack("<4f", 1.0, 2.5, 3.0, 4.0)
        _write_dump(s12, sv, [(0, "u0", "2d", "R32Float", 8, 8, okf * 4, "full"),
                              (0, "t1", "2d", "R32Float", 8, 8, struct.pack("<f", 0.0) * 64, "full"),
                              (0, "cb0", "buffer", "-", 4, 1, cb12, "full")])
        _write_dump(s11, sv, [(0, "u0", "2d", "R32Float", 8, 8, okf * 4, "full"),
                              (0, "t1", "2d", "R32Float", 8, 8, okf * 4, "full"),
                              (0, "cb0", "buffer", "-", 4, 1, cb11, "full")])
        r = diff(s12, s11)
        assert (r["first"]["what"], r["first"]["why"]) == ("t1", ["zero"]), r["first"]
        w = r["cb_words"][0]["cb0"]
        assert w["words"] == 4 and w["differ"] == 1 and w["first"][0][:2] == [1, "40000000"], w
        assert w["first"][0][3:] == [2.0, 2.5], w
        # a run of same-signature depth passes split differently (as UE's prepass is): only its end state counts;
        # --per-pass reports the split; an end that differs is flagged as the run's
        dsig = "8x8 c=- ds=Depth32Float u="
        run12 = [("dispatch", 0, f"cs={0xc1:016x} g=1x1x1 u=0:buf:64")] + [("pass", i, dsig) for i in range(3)]
        dep = [struct.pack("<f", v) * 64 for v in (0.1, 0.5, 0.5)]
        q12, q11 = os.path.join(tmp, "q12"), os.path.join(tmp, "q11")
        _write_dump(q12, run12, [(i + 1, "depth", "2d", "Depth32Float", 8, 8, d, "full") for i, d in enumerate(dep)])
        _write_dump(q11, run12, [(i + 1, "depth", "2d", "Depth32Float", 8, 8, d, "full")
                                 for i, d in enumerate([dep[0], dep[0], dep[2]])])
        r = diff(q12, q11)
        assert r["first"] is None and r["runs_folded"] == {"runs": 1, "captures_not_compared": 2}, r
        assert diff(q12, q11, per_pass=True)["first"]["seq"] == 2, "--per-pass compares every pass"
        _write_dump(q11, run12, [(i + 1, "depth", "2d", "Depth32Float", 8, 8, d, "full")
                                 for i, d in enumerate([dep[0], dep[1], struct.pack("<f", 0.9) * 64])])
        f = diff(q12, q11)["first"]
        assert f["seq"] == 3 and "end of a run of passes 1-3" in f["why"][-1] and "cut" not in f["why"][-1], f
        with open(os.path.join(p12, "captures.tsv"), "rb+") as fh:
            fh.truncate(len(fh.read()) - 9)
        r = diff(p12, p11)
        assert r["final_image"]["d3d12"]["seq"] == 1 and r["first"]["seq"] == 1, r
        # collect: links inside the dump are skipped, a linked dump folder is refused, the copy is checked
        env_dir = os.path.join(tmp, "env")
        dump = os.path.join(env_dir, "drive_c", "vmmate", "dump", "g1-f9-p1")
        _write_dump(dump, ev12, [(0, "c0", "2d", "Rgba16Float", 8, 8, col, "full")], done=False)
        with open(os.path.join(dump, "DONE"), "w") as fh:
            fh.write(f"frame 9\nfiles 1\nbytes {len(col)}\n")
        os.symlink("/etc/passwd", os.path.join(dump, "zz-leak.raw"))
        got = collect(env_dir, "g1-f9-p1", os.path.join(tmp, "out"))
        assert got["ok"] and got["files"] == 1, got
        assert not os.path.exists(os.path.join(tmp, "out", "zz-leak.raw"))
        got = collect(env_dir, "g1-f9-p1", os.path.join(tmp, "short"), limit=len(col) // 2)
        assert not got["ok"], "a truncated copy is not ok"
        with open(os.path.join(tmp, "out", "stale.raw"), "wb") as fh:
            fh.write(b"old")
        assert collect(env_dir, "g1-f9-p1", os.path.join(tmp, "out"))["ok"], "the destination is emptied first"
        assert not os.path.exists(os.path.join(tmp, "out", "stale.raw"))
        keep = os.path.join(tmp, "keep")
        os.makedirs(keep)
        with open(os.path.join(keep, "notes.txt"), "w") as fh:
            fh.write("mine")
        got = collect(env_dir, "g1-f9-p1", keep)
        assert not got["ok"] and "refused" in got["error"] and os.listdir(keep) == ["notes.txt"], got
        os.symlink(keep, os.path.join(tmp, "keeplink"))
        assert not collect(env_dir, "g1-f9-p1", os.path.join(tmp, "keeplink"))["ok"]
        assert collect(env_dir, "g1-f9-p1", os.path.join(tmp, "empty-new"))["ok"]
        with open(os.path.join(dump, "DONE"), "w") as fh:
            fh.write("files many\nbytes -1\n")
        assert not collect(env_dir, "g1-f9-p1", os.path.join(tmp, "o4"))["ok"], "a planted DONE fails the check"
        assert not collect(env_dir, "..", os.path.join(tmp, "o2"))["ok"]
        os.rename(dump, dump + "-real")
        os.symlink(dump + "-real", dump)
        assert collect(env_dir, "g1-f9-p1", os.path.join(tmp, "o3"))["error"].startswith("no DONE")
        # arm never writes through a link
        secret = os.path.join(tmp, "secret")
        with open(secret, "w") as fh:
            fh.write("keep")
        os.symlink(secret, os.path.join(env_dir, "drive_c", "vmmate", "gpu-dump"))
        arm(env_dir, "60 0 3")
        with open(secret) as fh:
            assert fh.read() == "keep"
        with open(os.path.join(env_dir, "drive_c", "vmmate", "gpu-dump")) as fh:
            assert fh.read() == "60 0 3\n"
        os.rename(os.path.join(env_dir, "drive_c", "vmmate"), os.path.join(tmp, "moved"))
        os.symlink(os.path.join(tmp, "moved"), os.path.join(env_dir, "drive_c", "vmmate"))
        try:
            arm(env_dir, "60 0 3")
            raise AssertionError("armed through a linked folder")
        except RuntimeError:
            pass
    print("gpudump selftest: PASS")


def main(argv):
    ap = argparse.ArgumentParser(prog="gpudump.py")
    sub = ap.add_subparsers(dest="cmd", required=True)
    a = sub.add_parser("arm")
    a.add_argument("--env", required=True)
    a.add_argument("--spec", required=True)
    a.add_argument("--log")
    a.add_argument("--wait-first", type=float, default=300)
    c = sub.add_parser("collect")
    c.add_argument("--env", required=True)
    c.add_argument("--log", required=True)
    c.add_argument("--out", required=True)
    c.add_argument("--wait", type=float, default=300)
    d = sub.add_parser("diff")
    d.add_argument("d3d12")
    d.add_argument("d3d11")
    d.add_argument("--tol-rel", type=float, default=0.25)
    d.add_argument("--tol-abs", type=float, default=1e-3)
    d.add_argument("--tol-nz", type=float, default=0.25)
    d.add_argument("--lines", type=int, default=60)
    d.add_argument("--json")
    d.add_argument("--per-pass", action="store_true",
                   help="compare every pass of a run of same-signature passes, not only its end state")
    sub.add_parser("selftest")
    args = ap.parse_args(argv)
    if args.cmd == "selftest":
        selftest()
        return 0
    if args.cmd == "arm":
        spec = check_spec(args.spec)
        tail = Tail(args.log) if args.log else None
        if tail:
            s = wait_for(tail.read, lambda s: s["first"], args.wait_first)
            if not s["first"]:
                print(f"gpudump arm: no 'first present' line in {args.wait_first:.0f} s: {PROFILE} not forwarded to "
                      "the engine, or no frame yet", flush=True)
                return 3
        before = len(scan(tail.read())["acks"]) if tail else 0
        arm(args.env, spec)
        print(f"gpudump arm: wrote '{spec}'", flush=True)
        if tail:
            s = wait_for(tail.read, lambda s: len(s["acks"]) > before or s["refused"], 15)
            if len(s["acks"]) <= before:
                print(f"gpudump arm: not answered: {s['refused'] or 'no dumping line in 15 s'}", flush=True)
                return 4
            print("gpudump arm:", json.dumps(s["acks"][-1]), flush=True)
        return 0
    if args.cmd == "collect":
        tail = Tail(args.log)
        s = wait_for(tail.read, lambda s: s["done"] or s["not_dumped"], args.wait)
        if not s["done"]:
            print(f"gpudump collect: no dump: {s['not_dumped'] or 'no dumped-to line'}; answers {s['acks']}",
                  flush=True)
            return 5
        got = collect(args.env, s["done"][-1]["folder"], args.out)
        print("gpudump collect:", json.dumps({k: v for k, v in got.items() if k != "done"}), flush=True)
        return 0 if got["ok"] else 6
    r = diff(args.d3d12, args.d3d11, args.tol_rel, args.tol_abs, args.tol_nz, args.lines, per_pass=args.per_pass)
    print_report(r)
    if args.json:
        with open(args.json, "w") as f:
            json.dump(r, f, indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
