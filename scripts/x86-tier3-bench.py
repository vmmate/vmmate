#!/usr/bin/env python3 -I
"""TIER3 WP-G's kernel bench (plans/tier3-function-translation.md 3.3 G,
docs/designs/x86-tier3-bench.md): host instructions per iteration of the tier-3 kernels
(tests/tier3_bench.rs: x264 SATD, LZMA, Octane-style SMI code, a loop whose head lies below its
entry), the cf_bench kernels (tests/xcodegen.rs) and the XO1 kernels (tests/xo1_bench.rs) under
each tier-3 switch, under qemu-aarch64. Counts, not time.

Method ("trace", no TCG plugins needed, so it runs on every cloud machine and in the pregate):
each kernel runs at LO and HI iterations under 'qemu-aarch64 -cpu neoverse-v1,sve=off -d
exec,nochain,in_asm,page' (the settings of scripts/x86-linux-jit-tests.py). qemu prints every
translation block once with its code words (in_asm), and with chaining off it logs every block
execution with its vCPU ('Trace <cpu>:'). Summing each executed block's words per vCPU gives the
host instructions each thread ran; the figures are the test thread's (the vCPU with the most),
as scripts/xo1-bench.py does, because libtest's main thread varies between runs. Per iteration
= (count at HI - count at LO) / (HI - LO), so translation and setup cancel. A block that faults
part-way counts whole (the kernels do not fault in their loops); against qemu's libinsn plugin
the test thread's figure differs by under 0.03 % (cf_bench slab: 77.99 vs 78.01).

The same pass classifies each executed word: loads and stores (any A64 load/store encoding,
both for atomics), and CpuState traffic: loads and stores based on x28 (the guest state pointer
in generated code) outside the test executable's code (start_code..end_code from '-d page'), so
helpers in the executable that use x28 for something else do not count.

Arms: Config::with_levers lists (tests' T3_LEVERS, CF_BENCH_LEVERS, XO1_LEVERS). The default set
is arm A (tests/tier3_bench.rs ARM_A: the engine's tier-1 levers plus the 79b/79c switches) and
arm A with each tier-3 switch this build knows ('T3_KERNEL=list' prints them), ratios against
arm A. --arms replaces the set ('name=levers;name=levers', the first is the reference). Every
arm's result digest must equal the reference's at both iteration counts, or the run fails.

The summary has one row per shape and arm, in fixed order: x64, then
ARM64 (the native ceiling: scripts/x86-tier3-native.c, the same loop built by aarch64-linux-gnu-gcc
-O2 -march=armv8.4-a, no SVE, counted the same way: the same algorithm in C, not the x86 kernel's
instructions, and its checksum is not compared with the x86 digest) and ARM64EC (the ec shape: x64
code calling an ARM64EC function inline), then i386. A shape with no x64 or no i386 kernel names why (NOTE lines).
--detail adds every kernel's columns.

--pregate: the tier-3 shapes under arm A and A+func only; it fails when the build does not know the
func arm's levers. func is VMMATE_X86_FUNC=1 as levers: statemap,flags2,ywb,unit. The RESULT line
gives the wall time. The trace counting is Python in threads, so --jobs parallelises qemu, not the
counting.

The t3 kernels also print the JIT's blocks, dispatches and regions: they must be equal at both
iteration counts, or the run fails (the slope would include translation, a tier-up or dispatcher
round trips, not the steady loop).

On macOS (the Mac lanes' run; qemu-user does not exist there) the same kernels run natively: each
kernel's test process runs at MAC_LO and MAC_HI iterations under /usr/bin/time -l, whose
"instructions retired" and "cycles elapsed" are the process's fixed PMCs (no root, no plugin);
per iteration = (HI - LO) / (MAC_HI - MAC_LO), the minimum of --reps runs at each count, so the
process's start, translation and libtest cancel up to their run-to-run spread (a few thousand
instructions, under 1 per iteration at these counts). macOS test binaries run no i386 guest code
(__PAGEZERO), so the i386 column, the CpuState columns (they need the trace) and the cf/xo1
kernels (Linux-only test files) are Linux-only; the native ceiling is scripts/x86-tier3-native.c
built by clang -O2 -mcpu=apple-m1 and counted the same way. The digest checks are the same
(every arm against arm A and the interpreter). Exit 75 while ~/.vmmate/locks/quiet exists (no
measurement in an FPS window).
--bars: also check the work packages' definitions of done that are host-instruction counts
(3.3: FLAGS2 octane >= 20 % fewer, YWB satd >= 10 % fewer and >= 50 % fewer CpuState stores,
UNIT headbelow >= 20 % fewer); a bar whose arm is absent is SKIP, a miss is FAIL (exit 1), and
no bar measured at all is FAIL (a NOTE under --pregate, which runs no per-switch arm).

Usage: python3 -I scripts/x86-tier3-bench.py [--pregate] [--kernel SRC/NAME ...] [--arms SPEC]
       [--jobs N] [--json PATH] [--markdown] [--bars]
Kernels: t3/<name> (tests/tier3_bench.rs), cf/<32|64>/<name> (tests/xcodegen.rs), xo1/<name>.
Exit: 0 ok (or a named SKIP), 1 a digest or bar check failed, 2 build or usage.
"""
import argparse
import collections
import concurrent.futures
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

_spec = importlib.util.spec_from_file_location(
    "x86_linux_jit_tests", os.path.join(os.path.dirname(os.path.abspath(__file__)), "x86-linux-jit-tests.py"))
xl = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(xl)

LO, HI = 100, 1100
ARM_A = "every,ic,fault_flags,split_lock_exact,x87_t1,x87_f64,dispatch2,region,avxq,jitapp"
# tier-3 arms on top of arm A, each kept only when this build knows its levers
TIER3_ARMS = [("statemap", "statemap"), ("flags2", "statemap,flags2"), ("ywb", "statemap,ywb"),
              ("unit", "unit"), ("func", "statemap,flags2,ywb,unit")]
# shapes, reported x64 first, then ARM64 (native ceiling) and ARM64EC, then i386:
# (shape, x64 kernel, i386 kernel or why none, native arm64 kernel of scripts/x86-tier3-native.c or None, pregate)
SHAPES = [
    ("satd", "t3/satd", "t3/satd32", "satd", True),
    ("lzma", "t3/lzma", "t3/lzma32", "lzma", True),
    ("octane", "t3/octane", "t3/octane32", "octane", True),
    ("headbelow", "t3/headbelow", "t3/headbelow32", "headbelow", True),
    ("ec", "t3/ec", "x64 only: ARM64EC is the x64 emulator's ABI", "ec", True),
    ("cf tree", "cf/64/tree", "cf/32/tree", None, False),
    ("cf switch", "cf/64/switch", "cf/32/switch", None, False),
    ("cf chain", "cf/64/chain", "cf/32/chain", None, False),
    ("cf vcall", "cf/64/vcall", "cf/32/vcall", None, False),
    ("cf slab", "cf/64/slab", "cf/32/slab", None, False),
    ("cf xform", "cf/64/xform", "none in xcodegen (x64 YMM kernel)", None, False),
    ("cf flagret", "none in xcodegen (Delphi i386 shape)", "cf/32/flagret", None, False),
]
# the XO1 kernels: x64 only (tests/xo1_bench.rs runs in the 64-bit window alone)
XO1_SHAPES = ["vcall_mono", "callchain", "switch", "intdiamond", "sse_stream"]
NATIVE_SRC = os.path.join(xl.ROOT, "scripts", "x86-tier3-native.c")
# definitions of done in host instructions (3.3): (package, kernel, arm, column, max ratio to arm A)
BARS = [
    ("B FLAGS2", "t3/octane", "flags2", "insns", 0.80),
    ("C YWB", "t3/satd", "ywb", "insns", 0.90),
    ("C YWB", "t3/satd", "ywb", "cpu_st", 0.50),
    ("D UNIT", "t3/headbelow", "unit", "insns", 0.80),
]
SOURCES = {
    # source: (test executable, test name, environment of one run, digest pattern)
    "t3": ("tier3_bench", "tier3_bench",
           lambda k, n, lv: {"T3_KERNEL": k, "T3_ITERS": str(n), "T3_LEVERS": lv},
           re.compile(r"tier3_bench \S+ iters \d+ levers \[[^]]*\]: ([0-9a-f]{16})")),
    "cf": ("xcodegen", "cf_bench",
           lambda k, n, lv: {"CF_BENCH_BITS": k.split("/")[0], "CF_BENCH_KERNEL": k.split("/")[1],
                             "CF_BENCH_ITERS": str(n), "CF_BENCH_LEVERS": lv},
           re.compile(r"cf_bench .*: result (\S+) dispatches")),
    "xo1": ("xo1_bench", "xo1_bench",
            lambda k, n, lv: {"XO1_KERNEL": k, "XO1_ITERS": str(n), "XO1_LEVERS": lv},
            re.compile(r"xo1_bench \S+ iters \d+: ([0-9a-f]{16})")),
}
COLUMNS = ["insns", "jit", "loads", "stores", "cpu_ld", "cpu_st"]
# the t3 kernels' JIT counters: equal at both iteration counts, or the slope is not the steady loop
STATS = re.compile(r"\]: [0-9a-f]{16} blocks (\d+) dispatches (\d+) regions (\d+)")


def steady(kernel, outs, counted):
    """Raises unless every run's blocks, dispatches and regions (STATS) are equal; outs: the runs'
    outputs. counted: a source that prints the counters (tier3_bench) must print them in every
    run, so the check cannot pass by their absence; other sources pass."""
    found = [STATS.search(o) for o in outs]
    if counted and not all(found):
        raise RuntimeError(f"{kernel}: {sum(1 for m in found if not m)} of {len(outs)} runs printed no "
                           "blocks/dispatches/regions line")
    got = {m.groups() for m in found if m}
    if len(got) > 1:
        raise RuntimeError(f"{kernel}: blocks/dispatches/regions {sorted(got)} differ between the iteration "
                           "counts: translation, a tier-up or dispatches inside the measured span")


def classify(w):
    """(load, store, base register) of one A64 word; base None for a non-memory word. Prefetches
    count as neither; compare-and-swaps and the other atomics as both."""
    if (w & 0x0a000000) != 0x08000000:
        return 0, 0, None
    rn = (w >> 5) & 31
    if (w & 0x3b000000) == 0x18000000:
        # LDR (literal), pc-relative; opc 11 is PRFM (literal)
        return (0, 0, None) if w >> 30 == 3 else (1, 0, None)
    if (w & 0x3b200c00) == 0x38200000:
        # atomic memory operations: LDAPR (o3=1, opc=100) loads only, the rest read and write
        return (1, 0, rn) if (w >> 12) & 0xf == 0xc else (1, 1, rn)
    if (w & 0x3fa00000) == 0x08a00000 or (w & 0xbfa07c00) == 0x08207c00:
        return 1, 1, rn  # CAS{A,L}{B,H} (o2=1, L is the acquire bit), CASP (bit 31 clear, Rt2=31)
    if (w & 0x3f000000) == 0x08000000 or (w & 0x38000000) == 0x28000000:
        load = (w >> 22) & 1  # exclusives, LDAR/STLR; pairs (L bit)
    elif (w >> 26) & 1:
        load = (w >> 22) & 1  # SIMD&FP registers: opc 01/11 load, 00/10 store
    elif w >> 30 == 3 and (w >> 22) & 3 == 2 and (w & 0x3a000000) == 0x38000000:
        return 0, 0, rn  # PRFM/PRFUM (size 11, opc 10: immediate, register, unscaled)
    else:
        load = 1 if (w >> 22) & 3 else 0  # general registers: opc 00 store, else load
    return load, 1 - load, rn


def count_trace(stream):
    """Per vCPU: Counter of COLUMNS over the executed blocks of a '-d exec,nochain,in_asm,page'
    log read from stream (bytes lines). Raises ValueError on a log it cannot count exactly: a
    block executed before its words were seen, or a count-limited block (cflags' instruction
    count set: its words would stand for the normal block at the same pc)."""
    tbs = {}
    per = collections.defaultdict(collections.Counter)
    lo_code = hi_code = None
    pend = None
    words = []

    def close():
        exe = lo_code is not None and lo_code <= int(pend, 16) < hi_code
        c = collections.Counter(insns=len(words))
        if not exe:
            c["jit"] = len(words)
        for w in words:
            ld, st, rn = classify(w)
            c["loads"] += ld
            c["stores"] += st
            if rn == 28 and not exe:
                c["cpu_ld"] += ld
                c["cpu_st"] += st
        tbs[pend] = c

    for line in stream:
        if line.startswith(b"Trace "):
            if pend is not None:
                close()
                pend = None
            cpu = line[6:line.index(b":")]
            fields = line[line.index(b"[") + 1:line.index(b"]")].split(b"/")
            if int(fields[3], 16) & 0x1ff:
                raise ValueError(f"a count-limited block at {fields[1].decode()} (cflags {fields[3].decode()})")
            key = fields[1].lstrip(b"0") or b"0"
            if key not in tbs:
                raise ValueError(f"block {key.decode()} executed before its words were logged")
            per[cpu].update(tbs[key])
        elif line.startswith(b"OBJD-T: "):
            hexs = line[8:].strip()
            words.extend(int.from_bytes(bytes.fromhex(hexs[i:i + 8].decode()), "little")
                         for i in range(0, len(hexs) - 7, 8))
        elif line.startswith(b"0x") and line.rstrip().endswith(b":"):
            if pend is not None:
                close()
            pend = line[2:line.index(b":")].lstrip(b"0") or b"0"
            words = []
        elif line.startswith(b"start_code "):
            lo_code = int(line.split()[1], 16)
        elif line.startswith(b"end_code "):
            hi_code = int(line.split()[1], 16)
    if per and (lo_code is None or hi_code is None):
        raise ValueError("no start_code/end_code in the '-d page' output: the executable's code cannot be told from the JIT's")
    return per


def traced(q, argv, env, cwd=None):
    """(per-vCPU counters, output, exit code) of one qemu run of argv, the log streamed through a
    FIFO. If qemu ends before it opens the log, a writer open releases the reader; qemu is killed
    if counting fails."""
    with tempfile.TemporaryDirectory(prefix="t3bench-") as d:
        fifo = os.path.join(d, "log")
        os.mkfifo(fifo)
        p = subprocess.Popen([q, "-cpu", xl.CPU, "-L", xl.SYSROOT, "-d", "exec,nochain,in_asm,page", "-D", fifo,
                              *argv], cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT)
        out = []

        def drain():
            out.append(p.stdout.read())
            p.wait()
            for _ in range(200):
                try:
                    os.close(os.open(fifo, os.O_WRONLY | os.O_NONBLOCK))
                    return
                except OSError:
                    time.sleep(0.05)  # ENXIO: the reader has not opened yet, or is gone (then nothing waits)

        t = threading.Thread(target=drain)
        t.start()
        try:
            with open(fifo, "rb", buffering=1 << 20) as f:
                per = count_trace(f)
        except ValueError as e:
            p.kill()
            t.join()
            raise RuntimeError(f"{os.path.basename(argv[0])}: {e}")
        t.join()
        return per, out[0].decode("utf-8", "replace"), p.returncode


def per_iteration(a, b, what):
    """(b - a) / (HI - LO) per column; raises when the HI run did not count more instructions
    (a qemu whose in_asm prints no OBJD-T words counts nothing)."""
    if b["insns"] <= a["insns"]:
        raise RuntimeError(f"{what}: {b['insns']} instructions at {HI} iterations, {a['insns']} at {LO}: "
                           "nothing counted (qemu without OBJD-T in_asm output?)")
    return {c: (b[c] - a[c]) / (HI - LO) for c in COLUMNS}


def measure(q, exes, kernel, levers):
    """{column: per-iteration figure}, (digest at LO, digest at HI) of one kernel and arm."""
    src, name = kernel.split("/", 1)
    exe_name, test, envf, pat = SOURCES[src]
    res, outs = [], []
    for n in (LO, HI):
        per, out, rc = traced(q, [exes[exe_name], "--ignored", "--exact", test, "--nocapture", "--test-threads=1"],
                              dict(xl.run_env(), **envf(name, n, levers)), os.path.join(xl.ROOT, "crates", xl.CRATE))
        m = pat.search(out)
        if rc or not m or not per:
            raise RuntimeError(f"{kernel} [{levers}] at {n}: no result (exit {rc}):\n{out[-1500:]}")
        main = max(per, key=lambda c: per[c]["insns"])
        res.append((per[main], m.group(1)))
        outs.append(out)
    steady(f"{kernel} [{levers}]", outs, src == "t3")
    (a, da), (b, db) = res
    return per_iteration(a, b, f"{kernel} [{levers}]"), (da, db)


# sources whose test runs the interpreter too: the digests every arm must match (pattern as SOURCES)
INTERP = {"t3": {"T3_MODE": "interp"}, "xo1": {"XO1_MODE": "interp"}}


def interp_digests(q, exes, kernel):
    """(digest at LO, digest at HI) of the interpreter, run without tracing; None for a source
    without an interpreter mode (cf_bench)."""
    src, name = kernel.split("/", 1)
    if src not in INTERP:
        return None
    exe_name, test, envf, pat = SOURCES[src]
    res = []
    for n in (LO, HI):
        p = subprocess.run([q, "-cpu", xl.CPU, "-L", xl.SYSROOT, exes[exe_name], "--ignored", "--exact", test,
                            "--nocapture", "--test-threads=1"], cwd=os.path.join(xl.ROOT, "crates", xl.CRATE),
                           env=dict(xl.run_env(), **envf(name, n, ""), **INTERP[src]), stdin=subprocess.DEVNULL,
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        m = pat.search(p.stdout)
        if p.returncode or not m:
            raise RuntimeError(f"{kernel} interpreter at {n}: no result (exit {p.returncode}):\n{p.stdout[-1500:]}")
        res.append(m.group(1))
    return tuple(res)


def native_exe():
    """The native arm64 ceiling kernels (scripts/x86-tier3-native.c), built with the cross compiler."""
    out = os.path.join(xl.target_dir(), "x86-tier3-bench", "x86-tier3-native")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    subprocess.run([xl.LINKER, "-O2", "-march=armv8.4-a", "-o", out, NATIVE_SRC], check=True)
    return out


def measure_native(q, exe, kernel):
    """Host instructions per iteration of the native twin (its only thread)."""
    res = []
    for n in (LO, HI):
        per, out, rc = traced(q, [exe, kernel, str(n)], xl.run_env())
        if rc or not per:
            raise RuntimeError(f"native {kernel} at {n}: exit {rc}:\n{out[-500:]}")
        res.append(max(per.values(), key=lambda c: c["insns"]))
    return per_iteration(res[0], res[1], f"native {kernel}")["insns"]


def known_levers(q, exe):
    out = subprocess.run([q, "-cpu", xl.CPU, "-L", xl.SYSROOT, exe, "--ignored", "--exact", "tier3_bench",
                          "--nocapture"], cwd=os.path.join(xl.ROOT, "crates", xl.CRATE),
                         env=dict(xl.run_env(), T3_KERNEL="list"), stdout=subprocess.PIPE,
                         stderr=subprocess.STDOUT, text=True).stdout
    m = re.search(r"^tier3_levers ?(.*)$", out, re.M)
    if not m:
        sys.exit(f"x86-tier3-bench: no tier3_levers line:\n{out[-1500:]}")
    return set(m.group(1).split())


MAC_LO, MAC_HI = 1000, 21000
MAC_COUNT = re.compile(r"^\s*(\d+)\s+(instructions retired|cycles elapsed)$", re.M)


def mac_build():
    """The tier3_bench test executable, built natively through light-build (CARGO_TARGET_DIR as
    the caller set it)."""
    cmd = ["bash", os.path.join(xl.ROOT, "scripts", "with-lock.sh"), "light-build", "cargo", "test", "-p",
           "vmmate-x86", "--test", "tier3_bench", "--no-run", "--message-format=json"]
    p = subprocess.run(cmd, cwd=xl.ROOT, stdout=subprocess.PIPE, text=True)
    if p.returncode == 75:
        print("x86-tier3-bench: light-build busy or quiet (with-lock.sh exit 75)")
        sys.exit(75)
    if p.returncode != 0:
        sys.exit(f"x86-tier3-bench: build failed ({p.returncode})")
    for ln in p.stdout.splitlines():
        try:
            m = json.loads(ln)
        except ValueError:
            continue
        if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "tier3_bench" \
                and m.get("executable"):
            return m["executable"]
    sys.exit("x86-tier3-bench: no tier3_bench executable in cargo's output")


def mac_run(cmd, env, pat):
    """(instructions, cycles, digest, output) of one process under /usr/bin/time -l."""
    p = subprocess.run(["/usr/bin/time", "-l"] + cmd, env=env, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True)
    counts = {k: int(v) for v, k in MAC_COUNT.findall(p.stdout)}
    m = pat.search(p.stdout)
    if p.returncode != 0 or not m or len(counts) != 2:
        raise RuntimeError(f"{' '.join(cmd[-1:])} {env.get('T3_KERNEL', '')} exited {p.returncode}:\n"
                           + "\n".join(p.stdout.splitlines()[-15:]))
    return counts["instructions retired"], counts["cycles elapsed"], m.group(1), p.stdout


def mac_measure(cmd, env, pat, reps):
    """Per-iteration (instructions, cycles) and the (MAC_LO, MAC_HI) digests."""
    lo = [mac_run(cmd, dict(env, T3_ITERS=str(MAC_LO)), pat) for _ in range(reps)]
    hi = [mac_run(cmd, dict(env, T3_ITERS=str(MAC_HI)), pat) for _ in range(reps)]
    if len({r[2] for r in lo}) != 1 or len({r[2] for r in hi}) != 1:
        raise RuntimeError(f"{env.get('T3_KERNEL', '')}: digests differ between runs")
    steady(f"{env.get('T3_KERNEL', '')} [{env.get('T3_LEVERS', '')}]", [r[3] for r in lo + hi], True)
    dn = MAC_HI - MAC_LO
    return ((min(r[0] for r in hi) - min(r[0] for r in lo)) / dn,
            (min(r[1] for r in hi) - min(r[1] for r in lo)) / dn, (lo[0][2], hi[0][2]))


def quiet():
    if os.path.exists(os.path.expanduser("~/.vmmate/locks/quiet")):
        print("x86-tier3-bench: the quiet marker is up (FPS window): exit 75")
        return True
    return False


def mac_main(a):
    if quiet():
        return 75
    t0 = time.monotonic()
    exe = mac_build()
    pat = SOURCES["t3"][3]
    base = dict(os.environ, T3_TSO="rcpc")
    test = [exe, "--ignored", "--exact", "tier3_bench", "--nocapture", "--test-threads=1"]
    out = subprocess.run(test, env=dict(base, T3_KERNEL="list"), stdout=subprocess.PIPE,
                         stderr=subprocess.STDOUT, text=True).stdout
    kl = re.search(r"(?:^|\.\.\. )tier3_kernels (.*)$", out, re.M)
    lv = re.search(r"^tier3_levers ?(.*)$", out, re.M)
    if not kl or not lv:
        sys.exit(f"x86-tier3-bench: no kernel list:\n{out[-1500:]}")
    known = set(lv.group(1).split())
    shapes = [s for s in SHAPES if s[1].startswith("t3/") and s[1][3:] in kl.group(1).split()]
    if a.kernel:
        other = [k for k in a.kernel if k not in {s[1] for s in shapes}]
        if other:
            print(f"x86-tier3-bench: {' '.join(other)}: not a t3 kernel this macOS build runs (cf and xo1 are Linux-only)")
            return 2
        shapes = [s for s in shapes if s[1] in a.kernel]
    if a.arms:
        arms = [tuple(x.split("=", 1)) for x in a.arms.split(";") if x]
    else:
        arms = [("A", ARM_A)] + [(n, f"{ARM_A},{lv}") for n, lv in TIER3_ARMS
                                 if set(lv.split(",")) <= known and (not a.pregate or n == "func")]
    print(f"x86-tier3-bench (macOS, native counts): {len(shapes)} shapes x {len(arms)} arms "
          f"({', '.join(n for n, _ in arms)}); MAC_LO {MAC_LO} MAC_HI {MAC_HI}, min of {a.reps}; "
          f"rows: dev, software TSO (RCpc), 16 KiB")
    if a.pregate and len(arms) < 2:
        print(f"RESULT x86-tier3-bench FAIL: --pregate needs the func arm; tier-3 levers this build knows: "
              f"{' '.join(sorted(known)) or 'none'}")
        return 1
    _cache = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
    nexe = os.path.join(_cache, "tier3-bench/x86-tier3-native")
    os.makedirs(os.path.dirname(nexe), exist_ok=True)
    subprocess.run(["clang", "-O2", "-mcpu=apple-m1", "-o", nexe, NATIVE_SRC], check=True)
    npat = re.compile(r"native \S+ iters \d+: (\S+)")
    fail, rows, natv, interp = 0, {}, {}, {}
    for shape, k64, _, kn, _ in shapes:
        k = k64[3:]
        if quiet():
            return 75
        try:
            if kn:
                n_lo = [mac_run([nexe, kn, str(MAC_LO)], base, npat) for _ in range(a.reps)]
                n_hi = [mac_run([nexe, kn, str(MAC_HI)], base, npat) for _ in range(a.reps)]
                natv[shape] = (min(r[0] for r in n_hi) - min(r[0] for r in n_lo)) / (MAC_HI - MAC_LO)
            interp[k] = tuple(mac_run(test, dict(base, T3_KERNEL=k, T3_ITERS=str(n), T3_MODE="interp"), pat)[2]
                              for n in (MAC_LO, MAC_HI))
            for n, lvs in arms:
                rows[(k, n)] = mac_measure(test, dict(base, T3_KERNEL=k, T3_LEVERS=lvs), pat, a.reps)
        except RuntimeError as e:
            print(f"FAIL  {e}")
            fail = 1
    ref = arms[0][0]
    head = ["shape", "arm", "x64 insns/it", f"vs {ref}", "x64 cycles/it", "arm64 native insns/it", "i386"]
    print("| " + " | ".join(head) + " |\n|" + "---|" * len(head))
    for shape, k64, k32, _, _ in shapes:
        k = k64[3:]
        for n, _ in arms:
            if (k, n) not in rows:
                continue
            ins, cyc, d = rows[(k, n)]
            if d != interp.get(k):
                print(f"FAIL  {k}: arm {n}'s result {d} differs from the interpreter's {interp.get(k)}")
                fail = 1
            r0 = rows.get((k, ref), (None,))[0]
            ratio = f"{ins / r0:.3f}" if r0 else "-"
            nat = f"{natv[shape]:.1f}" if shape in natv else "-"
            i386 = "Linux only (no i386 window on macOS)" if "/" in k32 else k32
            print(f"| {shape} | {n} | {ins:.1f} | {ratio} | {cyc:.1f} | {nat} | {i386} |")
    if not rows:
        print("FAIL  nothing measured")
        fail = 1
    if a.bars:
        checked = 0
        for pkg, kk, n, col, mx in BARS:
            k = kk[3:]
            if col != "insns" or (k, n) not in rows or (k, ref) not in rows:
                print(f"SKIP  bar {pkg}: {kk} {col} under {n} (" + ("CpuState counts need the Linux trace)" if col != "insns" else "arm not measured)"))
                continue
            checked += 1
            got = rows[(k, n)][0] / rows[(k, ref)][0]
            ok = got <= mx
            print(f"{'PASS' if ok else 'FAIL'}  bar {pkg}: {kk} insns {got:.3f} of arm {ref} (needs <= {mx})")
            fail |= 0 if ok else 1
        fail |= no_bars(checked, a.pregate)
    if a.json:
        with open(a.json, "w") as f:
            json.dump(dict(host="macos", lo=MAC_LO, hi=MAC_HI, arms=arms, native=natv,
                           rows=[dict(kernel=k, arm=n, insns=v[0], cycles=v[1], digest=v[2][1])
                                 for (k, n), v in rows.items()]), f, indent=1)
    print(f"RESULT x86-tier3-bench {'FAIL' if fail else 'PASS'}: {len(rows)} rows in {time.monotonic() - t0:.0f} s")
    return fail


def no_bars(checked, pregate):
    """1 when --bars checked no bar outside --pregate (whose arms are A and func only)."""
    if checked:
        return 0
    if pregate:
        print("NOTE  --bars under --pregate: no per-switch arm runs, so no bar is checked (run without --pregate)")
        return 0
    print("FAIL  --bars checked no bar: no per-switch arm was measured")
    return 1


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--kernel", action="append", help="t3/<name>, cf/<bits>/<name> or xo1/<name>")
    ap.add_argument("--arms", help="'name=levers;name=levers' (the first is the reference)")
    ap.add_argument("--pregate", action="store_true", help="tier-3 kernels, arms A and A+func")
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--json", help="write every figure there")
    ap.add_argument("--markdown", action="store_true", help="print the table as Markdown")
    ap.add_argument("--bars", action="store_true", help="check the 3.3 host-instruction bars")
    ap.add_argument("--detail", action="store_true", help="also print every kernel's columns")
    ap.add_argument("--reps", type=int, default=3, help="macOS: runs per count (the minimum counts)")
    a = ap.parse_args()
    if sys.platform == "darwin":
        return mac_main(a)
    why = xl.missing()
    if why:
        print(f"SKIP  x86-tier3-bench: {why}")
        return 0
    q = xl.qemu()[0]
    t0 = time.monotonic()
    shapes = [s for s in SHAPES if s[4] or not a.pregate]
    if a.kernel:
        kernels = a.kernel
        shapes = []
    else:
        kernels = [k for s in shapes for k in s[1:3] if "/" in k and " " not in k]
        if not a.pregate:
            kernels += ["xo1/" + k for k in XO1_SHAPES]
            shapes += [("xo1 " + k, "xo1/" + k, "x64 only: tests/xo1_bench.rs has no i386 window", None, False)
                       for k in XO1_SHAPES]
    for k in kernels:
        if k.split("/", 1)[0] not in SOURCES:
            print(f"x86-tier3-bench: unknown kernel {k}")
            return 2
    exes = {}
    for src in sorted({k.split("/", 1)[0] for k in kernels} | {"t3"}):
        exes.update(xl.build(SOURCES[src][0]))
    known = known_levers(q, exes["tier3_bench"])
    if a.arms:
        arms = [tuple(x.split("=", 1)) for x in a.arms.split(";") if x]
    else:
        arms = [("A", ARM_A)] + [(n, f"{ARM_A},{lv}") for n, lv in TIER3_ARMS
                                 if set(lv.split(",")) <= known and (not a.pregate or n == "func")]
    fail = 0
    if a.pregate and len(arms) < 2:
        print(f"FAIL  --pregate needs the func arm; tier-3 levers this build knows: {' '.join(sorted(known)) or 'none'}")
        print("RESULT x86-tier3-bench FAIL: 0 rows")
        return 1
    print(f"x86-tier3-bench: {len(kernels)} kernels x {len(arms)} arms ({', '.join(n for n, _ in arms)}); "
          f"tier-3 levers known: {' '.join(sorted(known)) or 'none'}; qemu {q}; LO {LO} HI {HI}")
    jobs = {}
    nat = {}
    nexe = native_exe() if any(s[3] for s in shapes) else None
    with concurrent.futures.ThreadPoolExecutor(max_workers=a.jobs) as pool:
        for k in kernels:
            for n, lv in arms:
                jobs[(k, n)] = pool.submit(measure, q, exes, k, lv)
        for s in shapes:
            if s[3]:
                nat[s[3]] = pool.submit(measure_native, q, nexe, s[3])
        ref_jobs = {k: pool.submit(interp_digests, q, exes, k) for k in kernels}
    natv = {}
    for k, f in nat.items():
        try:
            natv[k] = f.result()
        except (RuntimeError, subprocess.CalledProcessError) as e:
            print(f"FAIL  {e}")
            fail = 1
    rows = {}
    for (k, n), f in jobs.items():
        try:
            rows[(k, n)] = f.result()
        except RuntimeError as e:
            print(f"FAIL  {e}")
            fail = 1
    interp = {}
    for k, f in ref_jobs.items():
        try:
            interp[k] = f.result()
        except RuntimeError as e:
            print(f"FAIL  {e}")
            fail = 1
    compared = 0
    for (k, n), (_, d) in rows.items():
        if interp.get(k) is None:
            continue
        compared += 1
        if d != interp[k]:
            print(f"FAIL  {k}: arm {n}'s result {d} differs from the interpreter's {interp[k]}")
            fail = 1
    if a.pregate and not compared:
        print("FAIL  no arm's result was compared with the interpreter's")
        fail = 1
    if len(arms) < 2:
        print(f"NOTE  one arm ({arms[0][0]}): no tier-3 lever known; every result is compared with the interpreter's")
    ref = arms[0][0]
    table = []
    for k in kernels:
        if (k, ref) not in rows:
            continue
        rv, rd = rows[(k, ref)]
        for n, _ in arms:
            if (k, n) not in rows:
                continue
            v, d = rows[(k, n)]
            if d != rd:
                print(f"FAIL  {k}: arm {n}'s result {d} differs from arm {ref}'s {rd}")
                fail = 1
            ratio = v["insns"] / rv["insns"] if rv["insns"] else float("nan")
            table.append(dict(kernel=k, arm=n, ratio=ratio, **{c: v[c] for c in COLUMNS}))
    # the summary: one row per shape and arm, x64, then ARM64 (native ceiling), then i386
    def cell(k, n, col):
        return rows[(k, n)][0][col] if (k, n) in rows else None

    def num(v, f="{:.2f}"):
        return "-" if v is None else f.format(v)

    summary = []
    for shape, k64, k32, kn, _ in shapes:
        for n, _ in arms:
            x, i = cell(k64, n, "insns"), cell(k32, n, "insns")
            xr, ir = cell(k64, ref, "insns"), cell(k32, ref, "insns")
            summary.append([shape, n, num(x), num(x / xr if x and xr else None, "{:.3f}"),
                            num(cell(k64, n, "cpu_ld")) + "/" + num(cell(k64, n, "cpu_st")),
                            num(natv.get(kn)), num(i), num(i / ir if i and ir else None, "{:.3f}"),
                            num(cell(k32, n, "cpu_ld")) + "/" + num(cell(k32, n, "cpu_st"))])
    shead = ["shape", "arm", "x64 insns/it", f"x64 vs {ref}", "x64 cpu ld/st", "arm64 native", "i386 insns/it",
             f"i386 vs {ref}", "i386 cpu ld/st"]
    if summary:
        if a.markdown:
            print("| " + " | ".join(shead) + " |\n|" + "---|" * len(shead))
            for r in summary:
                print("| " + " | ".join(r) + " |")
        else:
            print("  ".join(f"{h:>14}" for h in shead))
            for r in summary:
                print("  ".join(f"{c:>14}" for c in r))
        for shape, k64, k32, kn, _ in shapes:
            for k in (k64, k32):
                if "/" not in k or " " in k:
                    print(f"NOTE  {shape}: {k}")
    head = ["kernel", "arm"] + COLUMNS + ["ratio"]
    if summary and not a.detail:
        pass
    elif a.markdown:
        print("| " + " | ".join(head) + " |\n|" + "---|" * len(head))
        for r in table:
            print("| " + " | ".join([r["kernel"], r["arm"]] + [f"{r[c]:.2f}" for c in COLUMNS] +
                                    [f"{r['ratio']:.3f}"]) + " |")
    else:
        print(f"{'kernel':<16} {'arm':<9}" + "".join(f"{c + '/it':>11}" for c in COLUMNS) + f"{'vs ' + ref:>9}")
        for r in table:
            print(f"{r['kernel']:<16} {r['arm']:<9}" + "".join(f"{r[c]:>11.2f}" for c in COLUMNS) +
                  f"{r['ratio']:>9.3f}")
    if a.bars:
        checked = 0
        for pkg, k, n, col, mx in BARS:
            if (k, n) not in rows or (k, ref) not in rows:
                print(f"SKIP  bar {pkg}: {k} {col} under {n} (arm not measured)")
                continue
            checked += 1
            base = rows[(k, ref)][0][col]
            got = rows[(k, n)][0][col] / base if base else float("nan")
            ok = got <= mx
            print(f"{'PASS' if ok else 'FAIL'}  bar {pkg}: {k} {col} {got:.3f} of arm {ref} (needs <= {mx})")
            fail |= 0 if ok else 1
        fail |= no_bars(checked, a.pregate)
    if a.json:
        with open(a.json, "w") as f:
            json.dump(dict(lo=LO, hi=HI, arms=arms, rows=table, native=natv,
                           summary=[dict(zip(shead, r)) for r in summary]), f, indent=1)
    print(f"RESULT x86-tier3-bench {'FAIL' if fail else 'PASS'}: {len(table)} rows in {time.monotonic() - t0:.0f} s")
    return fail


if __name__ == "__main__":
    sys.exit(main())
