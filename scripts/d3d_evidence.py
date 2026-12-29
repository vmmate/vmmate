#!/usr/bin/env python3
r"""D3D evidence of one run: what vmmate's Direct3D did not do, from the logs every run already writes.

  nyi        methods an app called that vmmate-d3d does not implement ("not yet implemented <method>", com.rs nyi,
             once per method and process; vmmate DirectDraw's "ddraw: not implemented: <name>" as "ddraw: <name>")
  refusals   shader refusal classes with the largest count seen ("vmmate-gpu: refusal n=<n> <class>", logged by the
             executor at n = 1, 10, 100 ...; the parser d3d12-gate.py's census uses)
  failed     hand-written methods that failed ("<method> failed: 0x<hresult>", com.rs traced, once per method and code)
  crash      the first Wine "Unhandled exception" line
  d3d12_gaps the D3D12 gaps the app side logged ("vmmate-d3d: d3d12: ...")

Sources: the guest's C:\vmmate\d3d.log (lines "<pid> <message>") and the run's engine/controller log (lines
"vmmate-d3d: <message>" and "vmmate-gpu: ..."). Every read is bounded (READ_CAP: head and tail of a larger file);
a guest file is opened component by component under drive_c with O_NOFOLLOW (a symlink anywhere fails) and must be
a regular file. games-v1.py (and games-v2.py through it) and compat-v1.py put the result in every vmmate record as
d3d_evidence; their report commands write one internal table per suite between the d3d-evidence GENERATED
markers. VMMATE_D3D_EVIDENCE=0 turns the record field off (kill switch; reading the log changes no product
behaviour).

  d3d_evidence.py parse <log>...   evidence of the given logs as JSON (a file named *d3d.log is read as a d3d.log)
  d3d_evidence.py selftest
"""
import json
import os
import re
import stat
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import guestio  # noqa: E402

READ_CAP = 16 << 20  # bytes read from one log: the first and the last READ_CAP / 2 of a larger file
MAX_ITEMS = 64  # nyi methods, refusal classes, failures, gaps kept per record
MAX_ITEM = 200  # characters per item
SKIP_MARK = b"\n[d3d_evidence: %d bytes skipped]\n"

NYI_RE = re.compile(r"vmmate-d3d: (?:not yet implemented |(ddraw): not implemented: )([^\r\n]+)")
FAILED_RE = re.compile(r"vmmate-d3d: (\S{1,160}) failed: (0x[0-9a-fA-F]{8})")
REFUSAL_RE = re.compile(r"vmmate-gpu: refusal n=(\d{1,15}) (.+)")
# winemagic's line per refused shader with the executor's whole message (the refusal class is its first 7 words)
SHADER_MSG_RE = re.compile(r'Shader \{ id: \d{1,12}, msg: "((?:[^"\\\r\n]|\\.){1,600})" \}')
GAP_RE = re.compile(r"vmmate-d3d: d3d12: (.+)")
CRASH_RE = re.compile(r"(?:wine: Unhandled|Unhandled exception)[^\r\n]{0,200}")
PID_RE = re.compile(r"(?m)^[ \t]*\d{1,10} ")
SAFE_RUN_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
CLOEXEC = getattr(os, "O_CLOEXEC", 0)
GUEST_LOG = "vmmate/d3d.log"  # under drive_c: C:\vmmate\d3d.log (VMMATE_D3D_LOG, enabled by VMMATE_D3D_DIAG=1)


def enabled():
    return os.environ.get("VMMATE_D3D_EVIDENCE", "1") != "0"


def _read_fd(fd, cap, start):
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode):
        raise ValueError("not a regular file")
    size = st.st_size
    start = start if 0 <= start <= size else 0  # a log that shrank (recreated) is read from its start
    n = size - start
    spans = [(start, n)] if n <= cap else [(start, cap // 2), (size - cap // 2, cap // 2)]
    out = []
    for i, (off, want) in enumerate(spans):
        if i:
            out.append(SKIP_MARK % (n - cap))
        os.lseek(fd, off, os.SEEK_SET)
        while want > 0:
            b = os.read(fd, min(want, 1 << 20))
            if not b:
                break
            out.append(b)
            want -= len(b)
    return b"".join(out), {"bytes": size, "read_from": start, "truncated": n > cap}


def read_log(path, cap=READ_CAP, start=0):
    """(bytes, info) of a host log the harness owns (an engine log), at most cap bytes (head and tail around a skip
    marker), from offset start; the file itself must not be a link. Raises FileNotFoundError when absent, ValueError
    or OSError when refused."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | CLOEXEC)
    try:
        return _read_fd(fd, cap, start)
    finally:
        os.close(fd)


def read_guest_log(drive_c, cap=READ_CAP, start=0):
    """(bytes, info) of the guest's C:\\vmmate\\d3d.log, or (None, "absent" / "refused: ..."). Through
    guestio.GuestDir: every folder from the environment's directory down is opened O_NOFOLLOW, and the log must be a
    regular file with one link (no symlink, FIFO, device or hard link to a host file)."""
    drive_c = os.path.abspath(drive_c)
    g = guestio.GuestDir(os.path.dirname(drive_c), (os.path.basename(drive_c),))
    got = g.open_regular(GUEST_LOG)
    if got is None:
        if g.lstat(GUEST_LOG) is None and not os.path.islink(os.path.join(drive_c, "vmmate")):
            return None, "absent"
        return None, "refused: not a regular, singly linked file inside the environment"
    fd, _ = got
    try:
        return _read_fd(fd, cap, start)
    except (OSError, ValueError) as e:
        return None, f"refused: {e}"[:200]
    finally:
        os.close(fd)


def guest_log_path(drive_c):
    return os.path.join(drive_c, *GUEST_LOG.split("/"))


def guest_log_size(drive_c):
    """The guest d3d.log's size now (0 when absent or not a plain file): a run in a shared environment
    reads only what it appended (collect's d3d_start)."""
    drive_c = os.path.abspath(drive_c)
    st = guestio.GuestDir(os.path.dirname(drive_c), (os.path.basename(drive_c),)).lstat(GUEST_LOG)
    return st.st_size if st and stat.S_ISREG(st.st_mode) else 0


def engine_log_path(run_id):
    """The controller's engine log of a run id from a launch answer, or None for an id that is not a plain name."""
    if not isinstance(run_id, str) or not SAFE_RUN_ID.match(run_id):
        return None
    return os.path.expanduser(f"~/.vmmate/runs/{run_id}/record/engine.log")


def text_of(b):
    return b.decode("utf-8", errors="replace").replace("\x00", "")


def d3d_log_text(b):
    """A d3d.log's text with each "<pid> " line prefix written as the stderr prefix "vmmate-d3d: "."""
    return PID_RE.sub("vmmate-d3d: ", text_of(b))


def _add(seq, x):
    x = x.strip()[:MAX_ITEM]
    if x and x not in seq and len(seq) < MAX_ITEMS:
        seq.append(x)


def refusals(text):
    """{class: largest n} of the executor's refusal lines (d3d12-gate's census)."""
    out = {}
    for m in REFUSAL_RE.finditer(text):
        k = m.group(2).strip()[:MAX_ITEM]
        if k in out or len(out) < MAX_ITEMS:
            out[k] = max(out.get(k, 0), int(m.group(1)))
    return out


def _norm(s):
    return re.sub(r"\d", "#", " ".join(s.split()))


def refusal_texts(text, classes):
    """{class: the whole message of a shader refused under it}, from winemagic's "Shader { id, msg }" lines: the class
    the executor logs is the message's first 7 words (digits as #), so on its own it ends mid-sentence."""
    out = {}
    if not classes:
        return out
    for m in SHADER_MSG_RE.finditer(text):
        msg = m.group(1).replace('\\"', '"').replace("\\\\", "\\").strip()
        n = _norm(msg)
        for k in classes:
            # a stage prefix ("ps: ") the class carries and the message may not
            kk = k if n.startswith(k) or ": " not in k else k.split(": ", 1)[1]
            if k not in out and n.startswith(kk) and len(n) > len(kk):
                out[k] = msg[:MAX_ITEM]
        if len(out) == len(classes):
            break
    return out


def d3d12_gaps(text):
    gaps = []
    for m in GAP_RE.finditer(text):
        _add(gaps, m.group(1))
    return gaps


def parse(text):
    """The evidence fields of a log text (engine log, or a d3d.log through d3d_log_text)."""
    nyi, failed = [], []
    for m in NYI_RE.finditer(text):
        _add(nyi, f"{m.group(1)}: {m.group(2)}" if m.group(1) else m.group(2))
    for m in FAILED_RE.finditer(text):
        _add(failed, f"{m.group(1)} {m.group(2).lower()}")
    c = CRASH_RE.search(text)
    ref = refusals(text)
    out = {"nyi": sorted(nyi), "refusals": ref, "failed": sorted(failed),
           "crash": c.group(0).strip()[:MAX_ITEM] if c else None, "d3d12_gaps": d3d12_gaps(text)}
    texts = refusal_texts(text, ref)
    if texts:
        out["refusal_text"] = texts
    return out


def merge(evs):
    """One title's evidence over several runs: union of methods, failures and gaps, largest n per class, the first
    crash; runs counts the records that carried evidence."""
    out = {"nyi": [], "refusals": {}, "refusal_text": {}, "failed": [], "crash": None, "d3d12_gaps": [], "runs": 0}
    for e in evs:
        if not isinstance(e, dict):
            continue
        out["runs"] += 1
        for k in ("nyi", "failed", "d3d12_gaps"):
            for x in e.get(k) or []:
                _add(out[k], str(x))
        for k, n in (e.get("refusals") or {}).items():
            if isinstance(n, int) and (k in out["refusals"] or len(out["refusals"]) < MAX_ITEMS):
                out["refusals"][k] = max(out["refusals"].get(k, 0), n)
        for k, t in (e.get("refusal_text") or {}).items():
            if k in out["refusals"] and isinstance(t, str):
                out["refusal_text"].setdefault(k, t[:MAX_ITEM])
        out["crash"] = out["crash"] or e.get("crash")
    out["nyi"].sort()
    out["failed"].sort()
    return out


def collect(drive_c=None, engine_log=None, engine_text="", d3d_start=0):
    """(evidence, d3d.log bytes or None) of a finished run: the guest d3d.log under drive_c (from offset d3d_start),
    the engine log file(s) at engine_log (a host path the harness owns, or a list of them) and/or engine_text already
    in hand. A source that is absent or refused is named in sources, never raised."""
    sources, texts, raw = {}, [], None
    if drive_c:
        raw, sources["d3d_log"] = read_guest_log(drive_c, start=d3d_start)
        if raw is not None:
            texts.append(d3d_log_text(raw))
    infos = []
    for p in [engine_log] if isinstance(engine_log, str) else engine_log or []:
        try:
            b, info = read_log(p)
            infos.append(info)
            texts.append(text_of(b))
        except FileNotFoundError:
            infos.append("absent")
        except (OSError, ValueError) as e:
            infos.append(f"refused: {e}"[:200])
    if infos:
        sources["engine_log"] = infos[0] if isinstance(engine_log, str) else infos
    if engine_text:
        texts.append(engine_text[-READ_CAP:])
        sources["engine_text"] = len(engine_text)
    ev = parse("\n".join(texts))
    ev["sources"] = sources
    return ev, raw


def brief(ev):
    """A one-line summary for console tables: counts and the first items."""
    if not isinstance(ev, dict):
        return "not recorded"
    parts = []
    if ev.get("nyi"):
        parts.append(f"nyi {len(ev['nyi'])} ({ev['nyi'][0]}{', ...' if len(ev['nyi']) > 1 else ''})")
    if ev.get("refusals"):
        k = max(ev["refusals"], key=lambda c: ev["refusals"][c])
        parts.append(f"refusals {len(ev['refusals'])} ({k} n={ev['refusals'][k]})")
    if ev.get("failed"):
        parts.append(f"failed {len(ev['failed'])}")
    if ev.get("crash"):
        parts.append("crash")
    return "; ".join(parts) or "clean"


# ---------- internal report table ----------

def _cell(xs, limit=12):
    xs = [str(x) for x in xs]
    s = ", ".join(xs[:limit]) + (f", ... (+{len(xs) - limit})" if len(xs) > limit else "")
    return ((s or "-").replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace("|", "\\|")
            .replace("\r", " ").replace("\n", " ").replace("\x60", "'"))


def table(rows, suite):
    """Markdown lines: one row per (title, runtime) with every nyi method, refusal class (largest n), traced failure
    and the crash line; then each nyi method, refusal class and traced failure with the titles that hit it (phase 3
    sorts fixes by it). A refusal shows the shader's whole message when the log has it, else the executor's class.
    rows: (title, runtime, [d3d_evidence of each run, None for a record without the field])."""
    per, by_class, said = [], {}, {}
    for title, rt, evs in rows:
        m = merge(evs)
        per.append((title, rt, len(evs), m))
        for x in m["nyi"]:
            by_class.setdefault(("nyi", x), set()).add(title)
        for x in m["refusals"]:
            by_class.setdefault(("refusal", x), set()).add(title)
            said.setdefault(x, m["refusal_text"].get(x, x))
        for x in m["failed"]:
            by_class.setdefault(("failed", x), set()).add(title)
    L = [f"Generated from the {suite} records: a run without the field (recorded before d3d_evidence existed, "
         "or with VMMATE_D3D_EVIDENCE=0) counts under runs but not under with evidence.", "",
         "| title | runtime | runs (with evidence) | nyi methods | refusal classes (largest n) | traced failures | crash |",
         "|---|---|---|---|---|---|---|"]
    per.sort(key=lambda r: (-(len(r[3]["nyi"]) + len(r[3]["refusals"])), r[0], r[1]))
    for title, rt, n, m in per:
        refs = [f"{m['refusal_text'].get(k, k)} (n={v})"
                for k, v in sorted(m["refusals"].items(), key=lambda kv: (-kv[1], kv[0]))]
        L.append(f"| {_cell([title])} | {rt} | {n} ({m['runs']}) | {_cell(m['nyi'])} | {_cell(refs)} | "
                 f"{_cell(m['failed'], 6)} | {_cell([m['crash']] if m['crash'] else [])} |")
    L += ["", "| kind | method or class | titles | which |", "|---|---|---|---|"]
    for (kind, x), ts in sorted(by_class.items(), key=lambda kv: (-len(kv[1]), kv[0])):
        L.append(f"| {kind} | {_cell([said.get(x, x) if kind == 'refusal' else x])} | {len(ts)} | {_cell(sorted(ts))} |")
    if not by_class:
        L.append("| - | none seen | 0 | - |")
    return L


BEGIN = "<!-- GENERATED d3d-evidence by scripts/{suite} report: do not edit between these markers -->"
END = "<!-- END GENERATED d3d-evidence -->"


def splice(path, suite, lines, title="D3D evidence: nyi methods, shader refusals, crashes"):
    """Writes lines between the d3d-evidence markers of an internal page (appended as a new section when the page
    has none; the rest of the page is kept as it is)."""
    block = "\n".join([BEGIN.format(suite=suite), ""] + lines + ["", END])
    text = open(path).read() if os.path.isfile(path) else f"# {suite} internal (not for publishing)\n"
    a = text.find("<!-- GENERATED d3d-evidence")
    b = text.find(END)
    if a >= 0 and b > a:
        text = text[:a] + block + text[b + len(END):]
    else:
        text = text.rstrip("\n") + f"\n\n## {title}\n\n" + block + "\n"
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        f.write(text)
    os.replace(tmp, path)


def group(records, key):
    """[(title, runtime, [evidence...])] of the vmmate records, in first-seen order; key(rec) -> title."""
    out = {}
    for r in records:
        if r.get("runtime", "vmmate") != "vmmate":
            continue
        out.setdefault((key(r), "vmmate"), []).append(r.get("d3d_evidence"))
    return [(t, rt, evs) for (t, rt), evs in out.items()]


# ---------- selftest ----------

def selftest():
    import tempfile
    d3d = ("  412 not yet implemented ID3D11DeviceContext::DrawInstancedIndirect\n"
           "  412 not yet implemented ID3D11DeviceContext::DrawIndexedInstancedIndirect\n"
           "   88 not yet implemented ID3D11DeviceContext::DrawInstancedIndirect\n"
           "  412 ID3D11Device::CreateTexture2D failed: 0x80070057\n"
           "  412 d3d12: CheckFeatureSupport(99) not supported\n")
    eng = ("vmmate-gpu: refusal n=1 cs: msad\nvmmate-gpu: refusal n=10 cs: msad\n"
           "vmmate-gpu: refusal n=1 ps: double precision\r\n"
           "0024:err:seh:x Unhandled exception code c0000005 flags 0 addr 0x1234\n"
           "wine: Unhandled page fault on read access to 0000000000000000 at address 0x1\n"
           "vmmate-d3d: not yet implemented IDXGISwapChain1::GetHwnd\n"
           "vmmate-d3d: ddraw: not implemented: IDirectDraw7::GetGDISurface\n"
           "some app line: not yet implemented frobnicate\n")  # without the vmmate-d3d prefix: not counted
    e = parse(d3d_log_text(d3d.encode()) + "\n" + eng)
    assert e["nyi"] == ["ID3D11DeviceContext::DrawIndexedInstancedIndirect", "ID3D11DeviceContext::DrawInstancedIndirect",
                        "IDXGISwapChain1::GetHwnd", "ddraw: IDirectDraw7::GetGDISurface"], e
    assert parse(d3d_log_text(b"   9 ddraw: not implemented: IDirectDrawSurface7::Flip\n"))["nyi"] == \
        ["ddraw: IDirectDrawSurface7::Flip"]
    assert e["refusals"] == {"cs: msad": 10, "ps: double precision": 1}, e
    assert e["failed"] == ["ID3D11Device::CreateTexture2D 0x80070057"], e
    assert e["crash"].startswith("Unhandled exception code c0000005"), e
    assert e["d3d12_gaps"] == ["CheckFeatureSupport(99) not supported"], e
    assert parse("") == {"nyi": [], "refusals": {}, "failed": [], "crash": None, "d3d12_gaps": []}
    assert refusals("vmmate-gpu: refusal n=" + "9" * 5000 + " x\n") == {}  # no huge int from a hostile log
    # the class is the message's first 7 words: the whole message comes from winemagic's Shader line (FFXV, 6 Nov)
    cut = ('winemagic gpu 1: Shader { id: 6191, msg: "translate: Unsupported(\\"imm_atomic_alloc (append/consume '
           'counters need a hidden counter buffer; not implemented)\\")" }\n'
           'vmmate-gpu: refusal n=1 translate: Unsupported("imm_atomic_alloc (append/consume counters need a hidden\n'
           'vmmate-gpu: refusal n=1 ps: double precision\n')
    ce = parse(cut)
    assert ce["refusal_text"] == {'translate: Unsupported("imm_atomic_alloc (append/consume counters need a hidden':
                                  'translate: Unsupported("imm_atomic_alloc (append/consume counters need a hidden '
                                  'counter buffer; not implemented)")'}, ce
    cmd = "\n".join(table([("ffxv", "vmmate", [ce, e])], "x"))
    assert "counter buffer; not implemented)\") (n=1)" in cmd and "| refusal | translate: Unsupported(\"imm_atomic_alloc" \
        " (append/consume counters need a hidden counter buffer; not implemented)\") | 1 | ffxv |" in cmd, cmd
    assert "| failed | ID3D11Device::CreateTexture2D 0x80070057 | 1 | ffxv |" in cmd, cmd
    assert "refusal_text" not in e and "refusal_text" not in parse("")
    assert len(parse("".join(f"vmmate-d3d: not yet implemented M{i}\n" for i in range(500)))["nyi"]) == MAX_ITEMS
    assert len(parse("vmmate-d3d: not yet implemented " + "A" * 5000 + "\n")["nyi"][0]) == MAX_ITEM
    with tempfile.TemporaryDirectory() as d:
        dc = os.path.join(d, "drive_c")
        os.makedirs(os.path.join(dc, "vmmate"))
        assert collect(dc)[0]["sources"]["d3d_log"] == "absent"
        lp = guest_log_path(dc)
        open(lp, "w").write(d3d)
        el = os.path.join(d, "engine.log")
        open(el, "w").write(eng)
        ev, raw = collect(dc, engine_log=el)
        assert raw == d3d.encode() and ev["nyi"] == e["nyi"] and ev["refusals"] == e["refusals"], ev
        assert ev["sources"]["d3d_log"]["bytes"] == len(d3d) and not ev["sources"]["d3d_log"]["truncated"]
        assert collect(dc, engine_log=os.path.join(d, "none.log"))[0]["sources"]["engine_log"] == "absent"
        ev2 = collect(None, engine_log=[el, os.path.join(d, "none.log")])[0]
        assert ev2["refusals"] == e["refusals"] and ev2["sources"]["engine_log"][1] == "absent", ev2
        assert collect(None, engine_text=eng)[0]["refusals"] == e["refusals"]
        # a shared environment: only what the run appended
        start = guest_log_size(dc)
        open(lp, "a").write("    7 not yet implemented ID3D11Device::Later\n")
        assert collect(dc, d3d_start=start)[0]["nyi"] == ["ID3D11Device::Later"]
        assert len(collect(dc, d3d_start=10 ** 9)[0]["nyi"]) == 3  # a log that shrank: the whole file
        # huge: head and tail only, with the skip marker; the nyi at the head and the gap at the tail survive
        with open(lp, "wb") as f:
            f.write(b"    1 not yet implemented Head::Method\n")
            f.write(b"x" * (READ_CAP + 4096))
            f.write(b"\n    1 d3d12: tail gap\n")
        ev, raw = collect(dc)
        assert len(raw) <= READ_CAP + 64 and ev["sources"]["d3d_log"]["truncated"], len(raw)
        assert ev["nyi"] == ["Head::Method"] and ev["d3d12_gaps"] == ["tail gap"], ev
        # binary garbage: decoded with replacement, no exception, nothing invented
        open(lp, "wb").write(bytes(range(256)) * 64 + b"\x00\n    3 not yet implemented Bin::After\n")
        assert collect(dc)[0]["nyi"] == ["Bin::After"]
        # a symlinked file and a symlinked directory are refused, never followed out of drive_c
        secret = os.path.join(d, "secret.txt")
        open(secret, "w").write("    1 not yet implemented Secret::Leak\n")
        os.remove(lp)
        os.symlink(secret, lp)
        ev, raw = collect(dc)
        assert raw is None and ev["sources"]["d3d_log"].startswith("refused") and not ev["nyi"], ev
        os.remove(lp)
        os.rmdir(os.path.join(dc, "vmmate"))
        os.makedirs(os.path.join(d, "out"))
        os.symlink(secret, os.path.join(d, "out", "d3d.log"))
        os.symlink(os.path.join(d, "out"), os.path.join(dc, "vmmate"))
        ev, raw = collect(dc)
        assert raw is None and str(ev["sources"]["d3d_log"]).startswith("refused") and not ev["nyi"], ev
        os.remove(os.path.join(dc, "vmmate"))
        os.makedirs(os.path.join(dc, "vmmate"))
        os.mkfifo(lp)  # not a regular file: refused without blocking
        assert str(collect(dc)[0]["sources"]["d3d_log"]).startswith("refused")
        os.remove(lp)
        os.link(secret, lp)  # a hard link to a host file: refused too
        assert str(collect(dc)[0]["sources"]["d3d_log"]).startswith("refused")
        os.remove(lp)
        assert guest_log_size(dc) == 0 and collect(dc)[0]["sources"]["d3d_log"] == "absent"
        # the internal table: every nyi and class, merged per title, a record without the field counted
        rows = group([{"game": "a", "runtime": "vmmate", "d3d_evidence": e},
                      {"game": "a", "runtime": "vmmate", "d3d_evidence": {"nyi": ["X|Y"], "refusals": {"cs: msad": 100}}},
                      {"game": "b", "runtime": "vmmate"},  # an old record
                      {"game": "c", "runtime": "crossover", "d3d_evidence": e}], key=lambda r: r["game"])
        assert [(t, len(evs)) for t, _, evs in rows] == [("a", 2), ("b", 1)], rows
        md = "\n".join(table(rows, "games-v1.py"))
        assert "DrawInstancedIndirect" in md and "cs: msad (n=100)" in md and "X\\|Y" in md, md
        assert "| b | vmmate | 1 (0) | - | - | - | - |" in md, md
        assert "| refusal | cs: msad | 1 | a |" in md, md
        assert "none seen" in "\n".join(table([("b", "vmmate", [None])], "x"))
        assert brief(None) == "not recorded" and brief(parse("")) == "clean" and "nyi 4" in brief(e)
        # a guest string cannot close or open the GENERATED markers, nor split a row
        hostile = parse("vmmate-d3d: not yet implemented X <!-- END GENERATED d3d-evidence --> <b>\r| y\n")
        hmd = "\n".join(table([("t<x>\r", "vmmate", [hostile])], "x"))
        assert "<!--" not in hmd and "-->" not in hmd and "<b>" not in hmd and "\r" not in hmd, hmd
        assert "&lt;!-- END GENERATED d3d-evidence --&gt;" in hmd and "| t&lt;x&gt;  |" in hmd, hmd
        page2 = os.path.join(d, "h-internal.md")
        splice(page2, "x", table([("t", "vmmate", [hostile])], "x"))
        splice(page2, "x", ["again"])
        t2 = open(page2).read()
        assert t2.count(END) == 1 and "again" in t2 and "&lt;!--" not in t2, t2
        page = os.path.join(d, "x-internal.md")
        open(page, "w").write("# x\n\nkept text\n")
        splice(page, "games-v1.py", ["one"])
        splice(page, "games-v1.py", ["two"])
        t = open(page).read()
        assert t.count("<!-- GENERATED d3d-evidence") == 1 and t.count(END) == 1 and "two" in t and "one" not in t and "kept text" in t, t
        assert engine_log_path("../../x") is None and engine_log_path("r-123_a.b").endswith("r-123_a.b/record/engine.log")
    print("d3d_evidence selftest ok")


def main(argv):
    if argv[:1] == ["selftest"]:
        return selftest()
    if argv[:1] == ["parse"] and len(argv) > 1:
        texts = []
        for p in argv[1:]:
            b, _ = read_log(p)
            texts.append(d3d_log_text(b) if os.path.basename(p).endswith("d3d.log") else text_of(b))
        print(json.dumps(parse("\n".join(texts)), indent=1, sort_keys=True))
        return None
    sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
