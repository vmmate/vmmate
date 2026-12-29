#!/usr/bin/env python3
"""metal-trace: per-process Metal timeline counters from a system-wide Metal System Trace (xctrace; no TCC prompt and
no task port).
2026-10-30.

  metal-trace.py record OUT.trace [SECONDS]      system-wide recording (inside a gpu-tests hold, game warmed up)
  metal-trace.py summary TRACE "PROCESS (PID)"   GPU busy, idle gaps, encoders and command buffers per second, encode
                                                 threads and ms/s, encode concurrency, commit threads, presents,
                                                 Metal (de)allocations, residency sets, driver intervals
  metal-trace.py procs TRACE                     processes with GPU work in the trace

PROCESS is a substring of Instruments' "name (pid)", e.g. "wine (30376)" or "Godot_v4".
"""
import collections, re, subprocess, sys
import xml.etree.ElementTree as ET

def table(trace, schema):
    x = subprocess.run(["xcrun", "xctrace", "export", "--input", trace, "--xpath",
                        f'/trace-toc/run[@number="1"]/data/table[@schema="{schema}"]'],
                       capture_output=True, text=True).stdout
    if "<node" not in x:
        return [], [], {}
    root = ET.fromstring(x)
    cols = [c.findtext("mnemonic") for c in root.iter("col")]
    ids = {}
    def reg(e):
        for c in e.iter():
            if "id" in c.attrib:
                ids[c.attrib["id"]] = c
    out = []
    for row in root.iter("row"):
        vals = []
        for e in list(row):
            reg(e)
            if "ref" in e.attrib:
                e = ids.get(e.attrib["ref"], e)
            vals.append(e)
        out.append(vals)
    return cols, out, ids

def fmt(e):
    return e.attrib.get("fmt", e.text or "")

def num(e):
    try:
        return int(e.text)
    except Exception:
        return 0

def pid_of(e, ids):
    for c in e.iter():
        if c.tag == "pid":
            return c.text if "ref" not in c.attrib else ids[c.attrib["ref"]].text
    return None

def union(iv):
    iv.sort(); tot = 0; cs = ce = None
    for s, e in iv:
        if cs is None or s > ce:
            if cs is not None: tot += ce - cs
            cs, ce = s, e
        else:
            ce = max(ce, e)
    if cs is not None: tot += ce - cs
    return tot

def main(trace, procpat):
    res = {}
    cols, rows, ids = table(trace, "metal-gpu-intervals")
    ci = {c: i for i, c in enumerate(cols)}
    gpu = collections.defaultdict(list); chan = collections.defaultdict(lambda: collections.Counter())
    span = [1 << 62, 0]
    for r in rows:
        pe = r[ci["process"]]; pname = fmt(pe)
        s = num(r[ci["start"]]); d = num(r[ci["duration"]])
        span[0] = min(span[0], s); span[1] = max(span[1], s + d)
        gpu[pname].append((s, s + d)); chan[pname][fmt(r[ci["channel-name"]])] += d
    T = (span[1] - span[0]) / 1e9
    print(f"trace GPU span {T:.2f} s")
    for p, iv in sorted(gpu.items(), key=lambda kv: -union(list(kv[1]))):
        u = union(list(iv)) / 1e9
        if u / T < 0.01: continue
        print(f"GPU {p}: busy {100*u/T:.1f}%  by channel ms/s: " +
              ", ".join(f"{k} {v/1e6/T:.1f}" for k, v in chan[p].most_common()))
    cols, rows, ids = table(trace, "metal-application-encoders-list")
    ci = {c: i for i, c in enumerate(cols)}
    enc = collections.defaultdict(collections.Counter); thr = collections.defaultdict(collections.Counter)
    cbs = collections.defaultdict(set); frames = collections.defaultdict(set); encdur = collections.defaultdict(collections.Counter)
    labels = collections.defaultdict(collections.Counter)
    for r in rows:
        p = fmt(r[ci["process"]])
        if procpat not in p: continue
        ev = fmt(r[ci["event-type"]]); enc[p][ev] += 1
        t = fmt(r[ci["thread"]]); thr[p][t] += 1; encdur[p][t] += num(r[ci["duration"]])
        cbs[p].add(r[ci["cmdbuffer-id"]].text); frames[p].add(r[ci["frame-number"]].text)
        labels[p][re.sub(r"\d+", "#", fmt(r[ci["encoder-label"]]))[:50]] += 1
    for p in enc:
        n = sum(enc[p].values()); nf = max(1, len(frames[p]))
        print(f"ENC {p}: encoders {n} ({n/T:.0f}/s), cmdbufs {len(cbs[p])} ({len(cbs[p])/T:.0f}/s), frames {len(frames[p])} -> {n/nf:.1f} enc/frame, {len(cbs[p])/nf:.1f} cb/frame; events {dict(enc[p])}")
        for t, c in thr[p].most_common(8):
            print(f"   thread {t}: {c} encoders, encode time {encdur[p][t]/1e6/T:.1f} ms/s")
        print("   labels:", ", ".join(f"{k}={v}" for k, v in labels[p].most_common(12)))

def extra(trace, procpat):
    T = None
    # submissions
    cols, rows, ids = table(trace, "metal-application-command-buffer-submissions")
    ci = {c: i for i, c in enumerate(cols)}
    th = collections.Counter(); ne = collections.Counter(); ts = []
    for r in rows:
        if procpat not in fmt(r[ci["process"]]): continue
        th[re.sub(r" \(0x[0-9a-f]+\).*", "", fmt(r[ci["thread"]]))] += 1
        ne[num(r[ci["num-encoders"]])] += 1; ts.append(num(r[ci["start"]]))
    if ts:
        T = (max(ts) - min(ts)) / 1e9 or 1
        print(f"SUBMIT: {len(ts)} cmdbufs over {T:.2f}s; commit threads: {dict(th.most_common(6))}; encoders/cb: {sorted(ne.items())[:12]}")
    cols, rows, ids = table(trace, "metal-command-buffer-frame-assignment")
    ci = {c: i for i, c in enumerate(cols)}
    pres = [num(r[ci["timestamp"]]) for r in rows if procpat in fmt(r[ci["process"]]) and num(r[ci["has-present"]])]
    if len(pres) > 1:
        d = sorted((b - a) / 1e6 for a, b in zip(pres, pres[1:]))
        print(f"PRESENT: {len(pres)} presents, {1e9*(len(pres)-1)/(pres[-1]-pres[0]):.1f}/s, interval ms p50 {d[len(d)//2]:.1f} p90 {d[int(len(d)*.9)]:.1f}")
    # allocations
    cols, rows, ids = table(trace, "metal-resource-allocations")
    ci = {c: i for i, c in enumerate(cols)}
    al = collections.Counter(); ab = collections.Counter(); athr = collections.Counter()
    for r in rows:
        if procpat not in fmt(r[ci["process"]]): continue
        m = re.search(r"\(([^,]+), ([A-Za-z]+)\)", fmt(r[ci["event-label"]]) if ci.get("event-label") is not None else "")
        lab = fmt(r[ci["label"]]); et = fmt(r[ci["event-type"]]); rt = fmt(r[ci["resource-type"]])
        mm = re.search(r"\(([^()]*), ([A-Za-z]+)\)", lab + " " + fmt(r[ci["event-label"]]))
        key = (et, rt, mm.group(2) if mm else "?")
        al[key] += 1; ab[key] += num(r[ci["resource-size"]])
        athr[re.sub(r" \(0x[0-9a-f]+\).*", "", fmt(r[ci["thread"]]))] += 1
    if al:
        print("ALLOC (event, type, storage): " + "; ".join(f"{k}: {v} ({ab[k]/2**20:.1f} MiB)" for k, v in al.most_common(10)))
        print("   alloc threads:", dict(athr.most_common(5)))
    # CPU per thread
    try:
        cols, rows, ids = table(trace, "time-profile")
    except Exception:
        cols, rows, ids = [], [], {}
    ci = {c: i for i, c in enumerate(cols)}
    cpu = collections.Counter(); tmin = 1 << 62; tmax = 0
    for r in rows:
        t = num(r[ci["time"]]); tmin = min(tmin, t); tmax = max(tmax, t)
        if procpat not in fmt(r[ci["process"]]): continue
        if fmt(r[ci["thread-state"]]) != "Running": continue
        cpu[re.sub(r" \(0x[0-9a-f]+\)", "", fmt(r[ci["thread"]]).split(" (")[0] + " " + fmt(r[ci["thread"]]).split(" (")[1][:10])] += num(r[ci["weight"]])
    if cpu and rows:
        Tp = (tmax - tmin) / 1e9
        tot = sum(cpu.values()) / 1e9 / Tp
        print(f"CPU: total {100*tot:.0f}% of a core; top threads (% core): " + ", ".join(f"{k} {100*v/1e9/Tp:.0f}" for k, v in cpu.most_common(10)))
    # driver
    cols, rows, ids = table(trace, "metal-driver-intervals")
    ci = {c: i for i, c in enumerate(cols)}
    dr = collections.Counter()
    for r in rows:
        if procpat not in fmt(r[ci["process"]]): continue
        dr[fmt(r[ci["gpu-driver-name"]]) + "/" + fmt(r[ci["event-label"]])[:30]] += num(r[ci["duration"]])
    if dr and T:
        print("DRIVER ms/s: " + ", ".join(f"{k} {v/1e6/T:.1f}" for k, v in dr.most_common(6)))

def gpuenc(trace, procpat):
    cols, rows, ids = table(trace, "metal-gpu-intervals")
    ci = {c: i for i, c in enumerate(cols)}
    ench = collections.defaultdict(set); iv = []
    cbs = set()
    for r in rows:
        if procpat not in fmt(r[ci["process"]]): continue
        ench[fmt(r[ci["channel-name"]])].add(r[ci["encoder-id"]].text)
        cbs.add(r[ci["cmdbuffer-id"]].text)
        s = num(r[ci["start"]]); iv.append((s, s + num(r[ci["duration"]])))
    if not iv: return
    iv.sort(); T = (iv[-1][1] - iv[0][0]) / 1e9
    gaps = []; ce = iv[0][1]
    for s, e in iv[1:]:
        if s > ce: gaps.append((s - ce) / 1e6)
        ce = max(ce, e)
    gaps.sort(reverse=True)
    print(f"GPUENC: distinct encoders per channel /s: " + ", ".join(f"{k} {len(v)/T:.0f}" for k, v in ench.items()) +
          f"; cmdbufs on GPU {len(cbs)/T:.0f}/s; idle gaps: {len(gaps)} total {sum(gaps)/T:.0f} ms/s, largest {[round(g,1) for g in gaps[:6]]}")


def residency(trace, procpat):
    cols, rows, ids = table(trace, "metal-residency-set-interval")
    c = collections.Counter(fmt(dict(zip(cols, r))["event-label"]) for r in rows
                            if procpat in fmt(dict(zip(cols, r))["process"]))
    print("RESIDENCY:", sum(c.values()), "set commits;", c.most_common(3))


def concurrency(trace, procpat):
    cols, rows, ids = table(trace, "metal-application-encoders-list")
    ci = {c: i for i, c in enumerate(cols)}
    ev = []
    for r in rows:
        if procpat not in fmt(r[ci["process"]]):
            continue
        s = num(r[ci["start"]])
        ev += [(s, 1), (s + num(r[ci["duration"]]), -1)]
    ev.sort()
    cur, last, acc = 0, None, collections.Counter()
    for tm, k in ev:
        if last is not None:
            acc[cur] += tm - last
        cur += k
        last = tm
    tot = sum(v for c, v in acc.items() if c > 0) or 1
    print("ENCODE CONCURRENCY (share of encoding time by encoders open at once):",
          {c: round(v / tot, 3) for c, v in sorted(acc.items()) if c > 0})


if __name__ == "__main__":
    a = sys.argv[1:]
    if a[:1] == ["record"] and len(a) >= 2:
        sys.exit(subprocess.run(["xcrun", "xctrace", "record", "--template", "Metal System Trace", "--all-processes",
                                 "--time-limit", (a[2] if len(a) > 2 else "8") + "s", "--output", a[1],
                                 "--no-prompt"]).returncode)
    elif a[:1] == ["procs"] and len(a) == 2:
        main(a[1], "\x00no-process\x00")
    elif a[:1] == ["summary"] and len(a) == 3:
        main(a[1], a[2])
        gpuenc(a[1], a[2])
        extra(a[1], a[2])
        residency(a[1], a[2])
        concurrency(a[1], a[2])
    else:
        print(__doc__)
        sys.exit(2)
