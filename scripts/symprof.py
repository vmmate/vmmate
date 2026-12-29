#!/usr/bin/env python3
"""symprof.py: aggregate a macOS `sample` text into running self and inclusive time per function.

Our stripped Mach-O images are symbolised from kept dSYMs, found by UUID in a symbol store (scripts/keep-dsyms.sh layout:
<store>/by-uuid/<UUID>/<name>.dSYM); frames in unknown binaries are mapped to PE modules with a vmmap of the same process and,
when --pe-dir holds the module's .dll and .pdb (a snapshot's target/arm64ec-pc-windows-msvc/release), symbolised from the PDB.
A sample is "running" unless its leaf is a blocking wait (IDLE below, plus IOKit traps under a Metal event or present wait).

usage: symprof.py SAMPLE.txt [--vmmap VMMAP.txt] [--store DIR] [--pe-dir DIR] [--top N] [--json OUT] [--callers a,b]"""
import argparse, collections, json, os, re, subprocess, sys
LLVM = "/opt/homebrew/opt/llvm/bin/"
IDLE = {"__ulock_wait2", "__ulock_wait", "__psynch_cvwait", "kevent", "kevent_id", "kevent64", "mach_msg2_trap",
        "__workq_kernreturn", "__semwait_signal", "semaphore_wait_trap", "semaphore_timedwait_trap",
        "semaphore_wait_signal_trap", "__psynch_mutexwait", "__select", "__sigsuspend", "poll", "__wait4",
        "__psynch_rw_rdlock", "__psynch_rw_wrlock", "start_wqthread", "__read_nocancel", "read", "__pselect",
        "thread_start", "__accept", "recvfrom", "__recvfrom", "__recvmsg", "recvmsg", "__open", "pread"}
SPIN = {"swtch_pri", "thread_switch", "cthread_yield", "sched_yield", "__pthread_yield"}
_BULK = ""
_BULK = os.environ.get("VMMATE_BULK_ROOT", _BULK)
_DEFAULT_STORE = os.environ.get("VMMATE_SYMBOLS") or (os.path.join(_BULK, "symbols") if _BULK else "")
ap = argparse.ArgumentParser(); ap.add_argument("sample"); ap.add_argument("--vmmap"); ap.add_argument("--store", default=_DEFAULT_STORE)
ap.add_argument("--pe-dir")
ap.add_argument("--top", type=int, default=40); ap.add_argument("--json"); ap.add_argument("--label", default="")
ap.add_argument("--callers", default="", help="comma-separated leaf names: print their callers (running self samples)")
ap.add_argument("--thread", default="", help="only this thread: its tid (e.g. 130974441) or its exact name (AudioOut, or dq:<queue>)")
ap.add_argument("--buckets", action="store_true", help="split running samples by owning component (rules in BUCKETS)")
ap.add_argument("--bucket-detail", default="", help="with --buckets: print the leaf and the nearest ntdll/our frames for samples of the bucket whose name starts with this")
a = ap.parse_args()
L = open(a.sample, errors="replace").read().split("\n")
proc = next((l.split(":", 1)[1].strip() for l in L if l.startswith("Process:")), "?")
imgs = []
bi = next(i for i, l in enumerate(L) if l.startswith("Binary Images:"))
rx_img = re.compile(r"^\s*(0x[0-9a-f]+)\s+-\s+(0x[0-9a-f]+)\s+\+?(\S.*?)\s+\(.*?\)\s+<([0-9A-F-]+)>\s+(\S.*)$")
for l in L[bi + 1:]:
    m = rx_img.match(l)
    if m:
        imgs.append((int(m.group(1), 16), int(m.group(2), 16), m.group(3).strip(), m.group(4), m.group(5)))
regions = []
if a.vmmap and os.path.exists(a.vmmap):
    rx_v = re.compile(r"^(\S.*?)\s+([0-9a-f]{6,})-([0-9a-f]{6,})\s+\[.*?\]\s+\S+\s+\S+\s*(.*)$")
    for l in open(a.vmmap, errors="replace"):
        m = rx_v.match(l)
        if m:
            regions.append((int(m.group(2), 16), int(m.group(3), 16), m.group(1).strip(), m.group(4).strip()))
    regions.sort()
cg = next(i for i, l in enumerate(L) if l.startswith("Call graph:"))
end = next(i for i, l in enumerate(L) if i > cg and l.startswith("Total number in stack"))
rx = re.compile(r"^(\s*[+!:| ]*)(\d+) (.*)$")
rx_fr = re.compile(r"^(.*?)\s+\(in (.*?)\)(.*?)\[(0x[0-9a-f]+)")
class N:
    __slots__ = ("depth", "count", "fr", "kids", "par", "thread")
nodes, stack, threads = [], [], collections.OrderedDict()
for l in L[cg + 1:end]:
    m = rx.match(l)
    if not m:
        continue
    d, c, rest = len(m.group(1)), int(m.group(2)), m.group(3)
    n = N(); n.depth, n.count, n.kids = d, c, []
    while stack and stack[-1].depth >= d:
        stack.pop()
    if not stack or rest.startswith("Thread_"):
        stack = []
        name = rest.split("DispatchQueue")[0].strip()
        tn = name.split(":", 1)[1].strip() if ":" in name else "(unnamed)"
        if "DispatchQueue" in rest:
            tn = "dq:" + rest.split(":", 2)[-1].split("(")[0].strip()
        if a.thread and a.thread not in (rest.split()[0].rstrip(":")[len("Thread_"):], tn, tn[3:] if tn.startswith("dq:") else None):
            tn = "(filtered)"
        n.fr, n.par, n.thread = None, None, tn
        if tn != "(filtered)":
            threads[id(n)] = n
    else:
        fm = rx_fr.match(rest)
        if fm:
            n.fr = (fm.group(1).strip(), fm.group(2), int(fm.group(4), 16))
        else:
            n.fr = (rest.strip(), "?", 0)
        n.par = stack[-1]; n.thread = n.par.thread; n.par.kids.append(n)
    stack.append(n)
    if n.thread != "(filtered)":
        nodes.append(n)
OURS = ("ntdll.so", "libvmmate_display.dylib", "vmmate_x64.so", "xtajit.so", "libvmmate_d3d_ndll.dylib", "vmmate-gpu-host", "winemagic.so",
        "win32u.so", "libvmmate_gdi.dylib", "libvmmate_media.dylib", "libvmmate_vkdrv.dylib", "wine", "wineserver",
        "vmmate-server", "winecoreaudio.so")
def img_of(addr):
    for s, e, name, uuid, path in imgs:
        if s <= addr < e:
            return s, name
    return None, None
def region_of(addr):
    import bisect
    i = bisect.bisect_right(regions, (addr, 1 << 64)) - 1
    if i >= 0 and regions[i][0] <= addr < regions[i][1]:
        return regions[i]
    return None
def dwarf_for(uuid):
    if not a.store:
        return None
    d = os.path.join(a.store, "by-uuid", uuid)
    for root, _dirs, files in os.walk(d):
        if root.endswith("Contents/Resources/DWARF") and files:
            return os.path.join(root, files[0])
    return None
def text_vmaddr(path):
    out = subprocess.run(["otool", "-l", path], capture_output=True, text=True).stdout.split("\n")
    for i, l in enumerate(out):
        if l.strip() == "segname __TEXT":
            return int(out[i + 1].split()[1], 16)
    return 0
want = collections.defaultdict(set)
img_uuid = {}
for s, e, name, uuid, path in imgs:
    img_uuid[name] = (s, uuid)
for n in nodes:
    if n.fr and n.fr[1] in img_uuid:
        s, _ = img_of(n.fr[2])
        if s is not None:
            want[n.fr[1]].add(n.fr[2] - s)
sym = {}
for im, offs in want.items():
    p = dwarf_for(img_uuid[im][1])
    if not p:
        continue
    base = text_vmaddr(p)
    offs = sorted(offs)
    inp = "\n".join(hex(o + base) for o in offs)
    out = subprocess.run([LLVM + "llvm-symbolizer", "--obj=" + p, "--demangle", "--inlining", "--output-style=JSON"],
                         input=inp, capture_output=True, text=True).stdout
    for o, line in zip(offs, out.strip().split("\n")):
        try:
            fr = json.loads(line)["Symbol"]
            outer, inner = fr[-1], fr[0]
            sym[(im, o)] = (outer["FunctionName"], inner["FunctionName"], "%s:%s" % (os.path.basename(inner["FileName"]), inner["Line"]))
        except Exception:
            pass
dem_cache = {}
def demangle(names):
    todo = [x for x in names if x not in dem_cache]
    if todo:
        out = subprocess.run([LLVM + "llvm-cxxfilt"], input="\n".join(todo), capture_output=True, text=True).stdout.split("\n")
        for x, y in zip(todo, out):
            dem_cache[x] = re.sub(r"::h[0-9a-f]{16}$", "", y)
    return [dem_cache[x] for x in names]
def short(fn):
    fn = re.sub(r"<impl [^>]*>|\[[0-9a-f]{16}\]", "", fn)
    return fn[:150]
def key(n):
    name, im, addr = n.fr
    s, _ = img_of(addr)
    if s is not None and (im, addr - s) in sym:
        o, i, fl = sym[(im, addr - s)]
        return (im, short(o), short(i) + " @" + fl if i != o else fl)
    if im == "<unknown binary>":
        r = region_of(addr) if regions else None
        if r and r[3]:
            mod = os.path.basename(r[3])
            f = pe_sym(mod, addr)
            if f:
                return ("pe:" + mod, short(f[0]), short(f[1]) if f[1] != f[0] else "")
            return ("pe:" + mod, mod, "")
        return ("jit/anon", r[2] if r else "?", "")
    if name == "???" and s is not None:
        return (im, "%s+0x%x" % (im, addr - s), "")
    return (im, name, "")
pe_base, pe_cache = {}, {}
for s0, e0, kind, path in regions:
    if path:
        b = os.path.basename(path)
        pe_base[b] = min(pe_base.get(b, s0), s0)
def pe_file(mod):
    for m in (mod, mod.replace("_ec.dll", ".dll")):
        if a.pe_dir and os.path.exists(os.path.join(a.pe_dir, m)):
            return os.path.join(a.pe_dir, m)
    return None
def pe_sym(mod, addr):
    if not pe_file(mod):
        return None
    k = (mod, addr)
    if k not in pe_cache:
        pe_todo[mod].add(addr)
        return None
    return pe_cache[k]
pe_todo = collections.defaultdict(set)
for n in nodes:
    if n.fr and n.fr[1] == "<unknown binary>" and regions:
        r = region_of(n.fr[2])
        if r and r[3]:
            pe_sym(os.path.basename(r[3]), n.fr[2])
for mod, addrs in pe_todo.items():
    dll = pe_file(mod); pdb = os.path.splitext(dll)[0] + ".pdb"
    args = [LLVM + "llvm-symbolizer", "--obj=" + dll, "--relative-address", "--demangle", "--inlining", "--output-style=JSON"]
    if os.path.isfile(pdb):
        args.append("--pdb=" + pdb)
    addrs = sorted(addrs)
    out = subprocess.run(args, input="\n".join(hex(x - pe_base[mod]) for x in addrs), capture_output=True, text=True).stdout
    for x, line in zip(addrs, out.strip().split("\n")):
        try:
            fr = json.loads(line)["Symbol"]
            pe_cache[(mod, x)] = (fr[-1]["FunctionName"], fr[0]["FunctionName"]) if fr[-1]["FunctionName"] else None
        except Exception:
            pe_cache[(mod, x)] = None
allnames = set(n.fr[0] for n in nodes if n.fr and n.fr[0].startswith("_R"))
demangle(sorted(allnames))
def disp(k):
    im, f, d = k
    if f.startswith("_R"):
        f = short(dem_cache.get(f, f))
    return im, f, d
run = {}
def idle_leaf(n):
    if not n.fr:
        return False
    if n.fr[0] in IDLE:
        return True
    if n.fr[0] == "iokit_user_client_trap":
        p, d = n.par, 0
        while p is not None and p.fr and d < 12:
            if any(w in p.fr[0] for w in ("waitUntil", "SharedEvent", "IOGPUCommandQueueWait", "WaitForEvent")) or (p.fr[1] == "libvmmate_display.dylib" and d < 6):
                return True
            p, d = p.par, d + 1
    return False
def subtree_running(n):
    if not n.kids:
        r = 0 if idle_leaf(n) else n.count
    else:
        r = sum(subtree_running(k) for k in n.kids)
        own = n.count - sum(k.count for k in n.kids)
        if own > 0 and not idle_leaf(n):
            r += own
    run[id(n)] = r
    return r
sys.setrecursionlimit(100000)
selfc, inclc, innerc = collections.Counter(), collections.Counter(), collections.Counter()
thr_run, thr_tot = collections.Counter(), collections.Counter()
spin = collections.Counter()
for t in threads.values():
    subtree_running(t)
    thr_run[t.thread] += run[id(t)]; thr_tot[t.thread] += t.count
def walk(n, seen):
    if n.fr:
        k = disp(key(n))
        own = n.count - sum(c.count for c in n.kids)
        if own > 0 and not idle_leaf(n):
            selfc[(k[0], k[1])] += own
            if k[2]:
                innerc[(k[0], k[1], k[2])] += own
        if (k[0], k[1]) not in seen:
            inclc[(k[0], k[1])] += run[id(n)]
            seen = seen | {(k[0], k[1])}
    for c in n.kids:
        walk(c, seen)
for t in threads.values():
    walk(t, frozenset())
total_run = sum(thr_run.values()); total = sum(thr_tot.values())
print("# %s %s: %d samples, %d running (%.1f %%)" % (a.label, proc, total, total_run, 100.0 * total_run / max(1, total)))
print("## threads by running samples")
for t, c in thr_run.most_common(25):
    print("%7d %5.1f%%  %s" % (c, 100.0 * c / max(1, total_run), t))
print("## self (running) top %d" % a.top)
for (im, f), c in selfc.most_common(a.top):
    print("%7d %5.1f%%  [%s] %s" % (c, 100.0 * c / max(1, total_run), im, f))
print("## inclusive (running), our images only, top %d" % a.top)
k = [(x, c) for x, c in inclc.most_common() if x[0] in OURS or x[0].startswith("pe:")]
for (im, f), c in k[:a.top]:
    print("%7d %5.1f%%  [%s] %s" % (c, 100.0 * c / max(1, total_run), im, f))
print("## hot inlined leaves (self) top 25")
for (im, f, d), c in innerc.most_common(25):
    print("%7d %5.1f%%  [%s] %s <- %s" % (c, 100.0 * c / max(1, total_run), im, d, f[:80]))
if a.callers:
    tg = set(a.callers.split(","))
    print("## callers of", a.callers)
    paths = collections.Counter()
    def cw(n, path):
        if n.fr:
            k = disp(key(n))
            if k[0] in OURS or k[0].startswith("pe:") or k[0] in ("Metal", "AGXMetalG14G", "IOGPU", "libdispatch.dylib", "libsystem_malloc.dylib", "libsystem_pthread.dylib", "libsystem_c.dylib"):
                path = path + [k[1].split("::")[-1][:60] if k[0] in OURS else k[1][:40]]
            own = n.count - sum(c.count for c in n.kids)
            if own > 0 and (n.fr[0] in tg or any(t in k[1] for t in tg if len(t) > 6)):
                paths[(k[1][:40], n.thread, " < ".join(reversed(path[-8:])))] += own
        for c in n.kids:
            cw(c, path)
    for t in threads.values():
        cw(t, [])
    for (leaf, th, pth), c in paths.most_common(40):
        print("%6d %-22s %-18s %s" % (c, leaf[:22], th[:18], pth[:260]))

# (name, test on (thread, [(image, function) leaf first])): the first rule any frame of the stack matches wins
BUCKETS = [
    ("generated x86 code (958/949)", lambda th, st: st[0][0] == "jit/anon"),
    ("yield/delay spin (950)", lambda th, st: any(f in SPIN or f.endswith("nt_delay_execution") or f.endswith("nt_yield_execution") for _, f in st[:6])),
    ("Metal shader cache writer (947)", lambda th, st: th.startswith("dq:fscache") or any("MTLCompilerFSCache" in f for _, f in st)),
    ("shader compile, prewarm (939/947)", lambda th, st: th.startswith("vmmate-prewarm") or "MTLCompilerConnection" in th or any("prewarm::" in f or "shader::build" in f or "compile_library" in f for _, f in st)),
    ("D3D front, vmmate_d3d (959)", lambda th, st: any(im == "pe:vmmate_d3d.dll" for im, _ in st)),
    ("executor encode (960)", lambda th, st: th.startswith("vmmate-gpu-exec") or any("vmmate_gpu::Executor" in f for _, f in st)),
    ("Metal submit queue (960)", lambda th, st: "CommandQueueDispatch" in th or "CompletionQueue" in th),
    ("present, fence threads (955)", lambda th, st: th in ("vmmate-present", "vmmate-fence")),
    ("x86 runtime: compile, link, helpers (958/908)", lambda th, st: any(im in ("vmmate_x64.so", "xtajit.so", "pe:vmmate_x64.dll", "pe:xtajit.dll", "pe:xtajit64.dll") for im, _ in st)),
    ("our CRT (vmmate_*crt*, ucrtbase)", lambda th, st: any(im.startswith("pe:vmmate_") and ("crt" in im or "ucrtbase" in im) for im, _ in st)),
    ("vmmate-nt sync and syscalls", lambda th, st: any(im == "ntdll.so" for im, _ in st)),
    ("audio (CoreAudio, game mixer)", lambda th, st: "audio" in th.lower() or th == "AudioOut"),
]
if a.buckets:
    bc, bdet = collections.Counter(), collections.Counter()
    def bw(n, stack):
        if n.fr:
            im, f = disp(key(n))[:2]
            stack = [(im.replace("_ec.dll", ".dll") if im.startswith("pe:") else im, f)] + stack
            own = n.count - sum(c.count for c in n.kids)
            if own > 0 and not idle_leaf(n):
                for name, test in BUCKETS:
                    if test(n.thread, stack):
                        bc[name] += own
                        if a.bucket_detail and name.startswith(a.bucket_detail):
                            ours = [f.split("::")[-1][:50] for im, f in stack if im in OURS or im.startswith("pe:")][:4]
                            bdet[(stack[0][1][:40], " < ".join(ours))] += own
                        break
                else:
                    bc["other (system, Wine C, unattributed)"] += own
        for c in n.kids:
            bw(c, stack)
    for t in threads.values():
        bw(t, [])
    print("## running samples by component (%d)" % total_run)
    for name, c in bc.most_common():
        print("%7d %5.1f%%  %s" % (c, 100.0 * c / max(1, total_run), name))
    for (leaf, pth), c in bdet.most_common(30):
        print("   %5d  %-40s %s" % (c, leaf, pth[:200]))

if a.json:
    json.dump({"label": a.label, "proc": proc, "total": total, "running": total_run,
               "threads": thr_run.most_common(), "self": [[im, f, c] for (im, f), c in selfc.most_common(400)],
               "incl": [[im, f, c] for (im, f), c in inclc.most_common(800)],
               "inner": [[im, f, d, c] for (im, f, d), c in innerc.most_common(400)],
               "buckets": bc.most_common() if a.buckets else []}, open(a.json, "w"))
