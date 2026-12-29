#!/usr/bin/env python3 -I
"""Block XO1's tier-1/tier-2 measurement: host instructions and loads per iteration of the
tests/xo1_bench.rs kernels (64-bit x86 loops: virtual calls, call chains, stack arguments, a
bytecode switch, an integer diamond, SSE streaming, x87) under qemu-aarch64 with TCG plugins.

The method is scripts/x86-linux-jit-tests.py --x87-bench's (x86-emulator.md 10.43): the
xo1_bench test executable is built for aarch64-unknown-linux-gnu with that script's flags, each
kernel runs at LO and HI iterations under 'qemu-aarch64 -cpu neoverse-v1,sve=off' with libinsn,
libmem (track=r) and scripts/xo1-prof-plugin.c (libxo1prof: the same counts per vCPU and host
pc), and the per-iteration figures are (count at HI - count at LO) / (HI - LO), so translation
and setup cancel. Counts, not time. The figures are the test thread's (the vCPU with the most
instructions): libtest's main thread varies by up to ~25,000 instructions between runs, 2.5 per
iteration at these counts, and the test thread is exact to the instruction. The process totals
(libinsn's and libmem's, the 10.43 figures) must equal libxo1prof's sums, and go to --json too.
Guest instructions per iteration come from a run with Config::count_insns (XO1_COUNT=1). Every
configuration's result digest (GPRs, XMMs, the data area's output part) must equal the
interpreter's at both iteration counts, or the run fails.

Configurations are (name, extra environment) in CONFIGS (every kernel) and X87_CONFIGS (x87_*
kernels only); the test reads the environment in config_from_env(); "tier2" is the XO1 region
compiler with 32 profiled iterations (XO1_TIER2=1; the profile and the compile cancel in HI - LO).

--causes: where the host instructions go. The test (XO1_PROFILE=1) translates with cause tags on
(x86-emulator.md 10.46; the code is the same word for word) and prints each block's host range
and tag runs, VMMATE_X86_JIT_DUMP=1 prints the stubs' layout, and every host instruction the test
thread executed is attributed to its block word's cause/class, a stub, a symbol of the test
binary ('helper:<symbol>': interpreter and flag helpers) or a shared library. Also the
interpreter-helper forms per iteration (XO1_HELPERS=1).

--compile: what tier 2 costs, from a release build of the test (the compiler's own code at the
optimization it ships with; the generated code is the same), each kernel under libxo1prof:
compile = the count difference of XO1_T2_REPS=11 and =1 over 10 (region formation and lowering of
every attempt; install excluded); interp = the count difference of 16 and 8 profiled iterations
over 8 (both within the profile's budget of 4,096 guest instructions on every kernel), plus the
tier-2 iteration (what one profiled iteration costs in the interpreter); fixed =
the tier-2 run at LO minus the tier-1 run at LO, plus LO tier-2 savings (everything tier-up costs:
profile, compile, install, the slower start); break-even = fixed / the per-iteration saving.

Usage: python3 -I scripts/xo1-bench.py [--kernel K ...] [--causes | --compile] [--jobs N] [--json PATH]
Needs QEMU_AARCH64 (qemu 9+ built with --enable-plugins), QEMU_PLUGINS (the directory with
libinsn.so and libmem.so), and libxo1prof.so there or QEMU_INCLUDE (the qemu source's include/qemu,
to build it). Exit: 0 ok (or a named SKIP), 1 a digest or count check failed, 2 build or usage.
"""
import argparse
import bisect
import concurrent.futures
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile

_spec = importlib.util.spec_from_file_location(
    "x86_linux_jit_tests", os.path.join(os.path.dirname(os.path.abspath(__file__)), "x86-linux-jit-tests.py"))
xl = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(xl)

LO, HI = 1000, 11000
X87_ALL = {"VMMATE_X86_X87_CARRY": "1", "VMMATE_X86_X87_PE_STICKY": "1", "VMMATE_X86_X87_VCACHE": "1",
           "VMMATE_X86_X87_SCREEN_RUN": "1"}
# (name, extra environment of the xo1_bench run): every kernel
CONFIGS = [
    ("tier1", {}),
    ("tier2", {"XO1_TIER2": "1"}),
    # XC1's tier 1 (x86-emulator.md 10.47 every lever, and with 10.48's inline caches)
    ("tier1+xc1", {"XO1_LEVERS": "every"}),
    ("tier2+xc1", {"XO1_TIER2": "1", "XO1_LEVERS": "every"}),
    ("tier1+xc1+ic", {"XO1_LEVERS": "every,ic"}),
    ("tier2+xc1+ic", {"XO1_TIER2": "1", "XO1_LEVERS": "every,ic"}),
]
# the same for x87_* kernels only
X87_CONFIGS = [
    ("tier1+x87 four", X87_ALL),
]
DIGEST = re.compile(r"xo1_bench (\S+) iters (\d+): ([0-9a-f]{16})")


def configs_for(kernel):
    return CONFIGS + (X87_CONFIGS if kernel.startswith("x87") else [])


def run(q, exe, env, plugins=()):
    """The test's output (stdout and stderr) of one xo1_bench run."""
    args = [q, "-cpu", xl.CPU, "-L", xl.SYSROOT]
    for p in plugins:
        args += ["-plugin", p]
    if plugins:
        args += ["-d", "plugin"]
    args += [exe, "--ignored", "--exact", "xo1_bench", "--nocapture", "--test-threads=1"]
    p = subprocess.run(args, cwd=os.path.join(xl.ROOT, "crates", xl.CRATE), env=dict(xl.run_env(), **env),
                       stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                       timeout=1800)
    if p.returncode:
        sys.exit(f"xo1-bench: run failed ({' '.join(f'{k}={v}' for k, v in env.items())}):\n{p.stdout[-3000:]}")
    return p.stdout


def digest(out, kernel, iters):
    m = DIGEST.search(out)
    if not m or m.group(1) != kernel or int(m.group(2)) != iters:
        sys.exit(f"xo1-bench: no digest for {kernel} at {iters}:\n{out[-2000:]}")
    return m.group(3)


def need(out, pattern, what):
    m = re.search(pattern, out, re.M)
    if not m:
        sys.exit(f"xo1-bench: no {what}:\n{out[-2000:]}")
    return int(m.group(1))


def read_prof(path):
    """libxo1prof's file: ({cpu: (insns, reads)}, the test thread's cpu, [(pc, executions, reads)]
    of that cpu)."""
    cpus, recs = {}, []
    with open(path) as f:
        lines = f.read().splitlines()
    for ln in lines:
        m = re.match(r"# cpu (\d+) insns (\d+) reads (\d+)$", ln)
        if m:
            cpus[int(m.group(1))] = (int(m.group(2)), int(m.group(3)))
    if not cpus:
        sys.exit(f"xo1-bench: {path}: no per-cpu counts")
    test = max(cpus, key=lambda c: cpus[c][0])
    for ln in lines:
        if ln.startswith("#"):
            continue
        pc, c, e, r = ln.split()
        if int(c) == test:
            recs.append((int(pc, 16), int(e), int(r)))
    return cpus, test, recs


class Symbols:
    """The test binary's text symbols (nm -C), placed by the anchor the test prints."""

    def __init__(self, exe):
        out = subprocess.run(["nm", "-C", "--defined-only", exe], stdout=subprocess.PIPE, text=True).stdout
        syms = []
        for ln in out.splitlines():
            parts = ln.split(" ", 2)
            if len(parts) == 3 and parts[1] in "tTwW":
                syms.append((int(parts[0], 16), parts[2]))
        syms.sort()
        self.addrs = [a for a, _ in syms]
        self.names = [re.sub(r"::h[0-9a-f]{16}$", "", n) for _, n in syms]
        self.anchor = next((a for a, n in zip(self.addrs, self.names) if n == "vmmate_x86::jit::helper_profile"),
                           None)
        self.size = os.path.getsize(exe)

    def name(self, pc, base):
        off = pc - base
        if self.anchor is None or off < 0 or off >= self.size:
            return None
        k = bisect.bisect_right(self.addrs, off) - 1
        return self.names[k] if k >= 0 else None


def attribute(out, recs, syms):
    """{key: [executions, reads, most executions of one word]} of the test thread in one profile
    run; keys: '<cause>/<class>' (block words), 'stub:<name>', 'helper:<symbol>' (the test
    binary), 'lib' (shared libraries, the vDSO), and ('block', guest offset)."""
    blocks = []
    for m in re.finditer(r"xo1_block (0x[0-9a-f]+) (0x[0-9a-f]+) (\d+)((?: \d+:\S+)*)$", out, re.M):
        runs = [(int(w), t) for w, t in (x.split(":", 1) for x in m.group(4).split())]
        blocks.append((int(m.group(2), 16), int(m.group(3)), int(m.group(1), 16), runs))
    blocks.sort()
    starts = [b[0] for b in blocks]
    st = re.search(r"// stubs at (0x[0-9a-f]+): (.*)$", out, re.M)
    stubs = sorted((int(off, 16), name) for name, off in re.findall(r"(\w+) \+(0x[0-9a-f]+)", st.group(2))) if st else []
    stub_base = int(st.group(1), 16) if st else None
    stub_end = stub_base + stubs[-1][0] if st else None
    anchor = re.search(r"xo1_anchor (0x[0-9a-f]+)$", out, re.M)
    base = int(anchor.group(1), 16) - syms.anchor if anchor and syms.anchor is not None else None
    acc = {}

    def add(key, e, r):
        v = acc.setdefault(key, [0, 0, 0])
        v[0] += e
        v[1] += r
        v[2] = max(v[2], e)

    for pc, e, r in recs:
        k = bisect.bisect_right(starts, pc) - 1
        if k >= 0 and pc < blocks[k][0] + 4 * blocks[k][1]:
            host, _, guest, runs = blocks[k]
            j = bisect.bisect_right([w for w, _ in runs], (pc - host) // 4) - 1
            add(runs[j][1] if j >= 0 else "untagged", e, r)
            add(("block", guest), e, r)
        elif stub_base is not None and stub_base <= pc < stub_end:
            j = bisect.bisect_right([o for o, _ in stubs], pc - stub_base) - 1
            add("stub:" + (stubs[j][1] if j >= 0 else "head"), e, r)
        else:
            name = syms.name(pc, base) if base is not None else None
            add("helper:" + name if name else "lib", e, r)
    return acc


def prof_plugin(plugins):
    """libxo1prof.so: built from scripts/xo1-prof-plugin.c when QEMU_INCLUDE is set, else the one
    in QEMU_PLUGINS (None: neither)."""
    inc = os.environ.get("QEMU_INCLUDE")
    if not inc:
        pre = os.path.join(plugins, "libxo1prof.so")
        return pre if os.path.exists(pre) else None
    out = os.path.join(xl.target_dir(), "xo1-bench", "libxo1prof.so")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    glib = subprocess.run(["pkg-config", "--cflags", "glib-2.0"], stdout=subprocess.PIPE, text=True).stdout.split()
    src = os.path.join(xl.ROOT, "scripts", "xo1-prof-plugin.c")
    subprocess.run(["gcc", "-shared", "-fPIC", "-O2", "-I", inc, *glib, "-o", out, src], check=True)
    return out


def build_release():
    """The xo1_bench executable of a release build (xl.build's settings), or exits 2."""
    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", xl.LINKER)
    env.setdefault("CC_aarch64_unknown_linux_gnu", xl.LINKER)
    env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS", xl.RUSTFLAGS)
    cmd = ["cargo", "test", "--release", "--no-run", "-p", xl.CRATE, "--target", xl.TARGET, "--test", "xo1_bench",
           "--message-format=json-render-diagnostics"]
    p = subprocess.run(cmd, cwd=xl.ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode:
        print("FAIL  xo1-bench: the release build failed\n" + "\n".join(p.stderr.splitlines()[-30:]))
        sys.exit(2)
    for ln in p.stdout.splitlines():
        try:
            m = json.loads(ln)
        except ValueError:
            continue
        if m.get("reason") == "compiler-artifact" and m.get("profile", {}).get("test") and m.get("executable"):
            return m["executable"]
    print("FAIL  xo1-bench: no xo1_bench executable in the release build")
    sys.exit(2)


def compile_cost(a, q, exe, kernels, prof, tmp):
    """--compile (see the module doc): per kernel, the test thread's counts."""
    # (kernel, iterations, profiled iterations (0: tier 1), compile repetitions)
    runs = [(k, n, t2, reps) for k in kernels
            for (n, t2, reps) in ((LO, 0, 1), (HI, 0, 1), (LO, 32, 1), (HI, 32, 1), (LO, 32, 11), (LO, 8, 1),
                                  (LO, 16, 1))]

    def go(j):
        k, n, t2, reps = j
        path = os.path.join(tmp, "c-" + "-".join(map(str, j)) + ".prof")
        env = {"XO1_KERNEL": k, "XO1_ITERS": str(n), "XO1_TIER2": str(t2), "XO1_T2_REPS": str(reps)}
        out = run(q, exe, env, [prof + ",out=" + path])
        cpus, test, _ = read_prof(path)
        return out, cpus[test][0]

    with concurrent.futures.ThreadPoolExecutor(max(1, a.jobs)) as pool:
        res = dict(zip(runs, pool.map(go, runs)))
    per = HI - LO
    print(f"{'kernel':<14} {'regions':>7} {'words':>6} {'T1/iter':>8} {'T2/iter':>8} {'compile':>10} "
          f"{'interp/iter':>11} {'fixed':>10} {'break-even':>10}   (release build, qemu TCG counts, test thread)")
    results, failed = {}, []
    for k in kernels:
        stats = re.search(r"xo1_bench tier2: Tier2Stats \{ regions: (\d+), refused: (\d+), .*attempts: (\d+), "
                          r"guest_insts: (\d+), host_words: (\d+) \}", res[(k, LO, 32, 1)][0])
        if not stats:
            failed.append(f"{k}: no tier-2 stats line")
            continue
        regions, refused, attempts, ginsts, words = map(int, stats.groups())
        digests = {digest(res[j][0], k, j[1]) for j in runs if j[0] == k and j[1] == LO}
        if len(digests) != 1:
            failed.append(f"{k}: the digest at {LO} iterations depends on the configuration: {digests}")
        c = {j[1:]: res[j][1] for j in runs if j[0] == k}
        t1 = (c[(HI, 0, 1)] - c[(LO, 0, 1)]) / per
        t2 = (c[(HI, 32, 1)] - c[(LO, 32, 1)]) / per
        comp = (c[(LO, 32, 11)] - c[(LO, 32, 1)]) / 10
        interp = (c[(LO, 16, 1)] - c[(LO, 8, 1)]) / 8 + t2
        fixed = c[(LO, 32, 1)] - c[(LO, 0, 1)] + LO * (t1 - t2)
        even = fixed / (t1 - t2) if t1 > t2 else float("inf")
        results[k] = {"regions": regions, "refused": refused, "attempts": attempts, "guest_insts": ginsts,
                      "host_words": words, "t1_per_iter": t1, "t2_per_iter": t2, "compile_insns": comp,
                      "interp_per_iter": interp, "fixed_insns": fixed, "break_even_iters": even}
        print(f"{k:<14} {regions:>7} {words:>6} {t1:>8.2f} {t2:>8.2f} {comp:>10.0f} {interp:>11.1f} {fixed:>10.0f} "
              f"{even:>10.0f}")
    if a.json:
        with open(a.json, "w") as f:
            json.dump({"lo": LO, "hi": HI, "compile": results}, f, indent=1, sort_keys=True)
    for f in failed:
        print(f"FAIL  {f}")
    return 1 if failed else 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--kernel", action="append", help="a kernel of tests/xo1_bench.rs (default: all)")
    ap.add_argument("--causes", action="store_true", help="break each kernel's host instructions down by cause")
    ap.add_argument("--compile", action="store_true", help="tier 2's compile, profile and tier-up cost")
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--json", help="write the results here")
    a = ap.parse_args()
    q, why = xl.qemu()
    plugins = os.environ.get("QEMU_PLUGINS")
    if why or not plugins or not os.path.exists(os.path.join(plugins, "libinsn.so")):
        print(f"SKIP  xo1-bench: {why or 'QEMU_PLUGINS (a directory with libinsn.so and libmem.so) not set'}")
        return 0
    prof = prof_plugin(plugins)
    if not prof:
        print("SKIP  xo1-bench: no libxo1prof.so in QEMU_PLUGINS and no QEMU_INCLUDE to build it")
        return 0
    exe = build_release() if a.compile else dict(xl.build("xo1_bench"))["xo1_bench"]
    every = run(q, exe, {"XO1_KERNEL": "list"}).split("xo1_kernels ", 1)[1].split("\n", 1)[0].split()
    kernels = a.kernel or every
    bad = sorted(set(kernels) - set(every))
    if bad:
        print(f"xo1-bench: no such kernels {bad}; kernels: {' '.join(every)}")
        return 2
    tmp = tempfile.mkdtemp(prefix="xo1-bench-")
    if a.compile:
        return compile_cost(a, q, exe, kernels, prof, tmp)

    # (kernel, what, iterations, environment, libxo1prof output or None)
    jobs = []
    for k in kernels:
        for n in (LO, HI):
            jobs.append((k, "interp", n, {"XO1_MODE": "interp"}, None))
            jobs.append((k, "count", n, {"XO1_COUNT": "1"}, None))
            jobs.append((k, "helpers", n, {"XO1_HELPERS": "1"}, None))
            for name, cfg in configs_for(k):
                jobs.append((k, "cfg:" + name, n, cfg, os.path.join(tmp, f"{len(jobs)}.prof")))
                if a.causes:
                    jobs.append((k, "prof:" + name, n, dict(cfg, XO1_PROFILE="1", VMMATE_X86_JIT_DUMP="1"),
                                 os.path.join(tmp, f"{len(jobs)}.prof")))

    def go(j):
        k, what, n, env, path = j
        plug = []
        if what.startswith("cfg:"):
            plug = [os.path.join(plugins, "libinsn.so"), os.path.join(plugins, "libmem.so") + ",track=r,inline=on"]
        if path:
            plug.append(prof + ",out=" + path)
        out = run(q, exe, dict(env, XO1_KERNEL=k, XO1_ITERS=str(n)), plug)
        return out, read_prof(path) if path else None

    with concurrent.futures.ThreadPoolExecutor(max(1, a.jobs)) as pool:
        outs = dict(zip(((j[0], j[1], j[2]) for j in jobs), pool.map(go, jobs)))
    syms = Symbols(exe) if a.causes else None
    per = HI - LO
    results, failed = {}, []
    print(f"{'kernel':<14} {'config':<16} {'guest/iter':>10} {'host insns/iter':>16} {'loads/iter':>11} "
          f"{'host/guest':>11}   (qemu TCG counts, test thread, {per} iterations)")
    for k in kernels:
        ref = {n: digest(outs[(k, "interp", n)][0], k, n) for n in (LO, HI)}
        guest = (need(outs[(k, "count", HI)][0], r"xo1_bench guest insns: (\d+)", "guest count")
                 - need(outs[(k, "count", LO)][0], r"xo1_bench guest insns: (\d+)", "guest count")) / per
        hp = {}
        for n, sign in ((LO, -1), (HI, 1)):
            m = re.search(r"xo1_bench helpers: (\[.*\])$", outs[(k, "helpers", n)][0], re.M)
            for form, c in re.findall(r'\("((?:[^"\\]|\\.)*)", (\d+)\)', m.group(1) if m else ""):
                hp[form] = hp.get(form, 0) + sign * int(c)
        r = results[k] = {"guest_per_iter": guest, "interp_digest": ref,
                          "helpers_per_iter": {f: c / per for f, c in hp.items() if c}, "configs": {}}
        for name, _ in configs_for(k):
            counts = {}
            for n in (LO, HI):
                out, (cpus, test, _) = outs[(k, "cfg:" + name, n)]
                d = digest(out, k, n)
                if d != ref[n]:
                    failed.append(f"{k} {name} at {n} iterations: digest {d}, interpreter {ref[n]}")
                total = (need(out, r"^total insns: (\d+)", "insn count"), need(out, r"^mem accesses: (\d+)", "mem count"))
                if total != tuple(map(sum, zip(*cpus.values()))):
                    failed.append(f"{k} {name} at {n}: libinsn/libmem {total} differ from libxo1prof {cpus}")
                counts[n] = (cpus[test], total)
            ins = (counts[HI][0][0] - counts[LO][0][0]) / per
            lds = (counts[HI][0][1] - counts[LO][0][1]) / per
            c = r["configs"][name] = {
                "insns_per_iter": ins, "loads_per_iter": lds,
                "process_insns_per_iter": (counts[HI][1][0] - counts[LO][1][0]) / per,
                "process_loads_per_iter": (counts[HI][1][1] - counts[LO][1][1]) / per}
            print(f"{k:<14} {name:<16} {guest:>10.2f} {ins:>16.2f} {lds:>11.2f} {ins / guest if guest else 0:>11.2f}")
            if a.causes:
                a1, a2 = (attribute(outs[(k, "prof:" + name, n)][0], outs[(k, "prof:" + name, n)][1][2], syms)
                          for n in (LO, HI))
                diff = {}
                for key in set(a1) | set(a2):
                    v1, v2 = a1.get(key, [0, 0, 0]), a2.get(key, [0, 0, 0])
                    d = [(v2[i] - v1[i]) / per for i in range(3)]
                    if any(abs(x) >= 0.005 for x in d):
                        diff[key] = d
                c["causes"] = {key: d[:2] for key, d in diff.items() if isinstance(key, str)}
                c["blocks"] = {f"{key[1]:#x}": d for key, d in diff.items() if isinstance(key, tuple)}
    if a.causes:
        print()
        for k in kernels:
            r = results[k]
            for name, c in r["configs"].items():
                tot = sum(v[0] for v in c["causes"].values())
                print(f"{k} [{name}]: {c['insns_per_iter']:.2f} insns/iter (attributed {tot:.2f}), "
                      f"{r['guest_per_iter']:.2f} guest insns/iter")
                for key, (e, rd) in sorted(c["causes"].items(), key=lambda x: -x[1][0]):
                    print(f"    {key:<52} {e:>9.2f} insns {rd:>8.2f} loads")
                for g, (e, rd, runs) in sorted(c["blocks"].items(), key=lambda x: int(x[0], 16)):
                    print(f"    block +{g:<8} runs/iter {runs:>6.2f}   {e:>8.2f} insns {rd:>7.2f} loads")
            for form, n in sorted(r["helpers_per_iter"].items(), key=lambda x: -x[1]):
                print(f"    interpreter helper {form}: {n:.3f}/iter")
    if a.json:
        with open(a.json, "w") as f:
            json.dump({"lo": LO, "hi": HI, "kernels": results}, f, indent=1, sort_keys=True)
    for f in failed:
        print(f"FAIL  {f}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
