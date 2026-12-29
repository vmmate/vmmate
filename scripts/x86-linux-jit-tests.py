#!/usr/bin/env python3 -I
"""vmmate-x86's tests on Linux: the x86 emulator's JIT (aarch64 code generation, its signal-based
fault paths, the i386 harness) under qemu-aarch64 user mode on an x86_64 Linux host (lane X86L).

It builds vmmate-x86's test executables for aarch64-unknown-linux-gnu ('cargo test --no-run', linked
with aarch64-linux-gnu-gcc, RUSTFLAGS for apple-m1 as scripts/a64-tests.py), runs each under
'qemu-aarch64 -cpu neoverse-v1,sve=off -L /usr/aarch64-linux-gnu' in the crate's directory, and reads
libtest's own summary: a failed test, an executable that ended without its summary, a nonzero exit
after an ok summary, or fewer passed tests than MINIMUM fail the run. Written to be adopted by
scripts/a64-tests.py: its TABLE gains ("vmmate-x86", MINIMUM) with this file's
CPU, QEMU_MIN, EXCLUDE and SKIPS.

Why these settings:
- qemu 9.0 or newer (QEMU_MIN): qemu 8.2.2 (Ubuntu 24.04's qemu-user-static) reads LDAPUR with a
  negative offset wrongly ('ldapur x0, [x1, #-8]' gives 0), and Tso::Rcpc code is made of those.
  Point QEMU_AARCH64 at a newer build (a static 9.2 builds in ~90 s: configure
  --target-list=aarch64-linux-user --static); an older one is a named SKIP.
- sve=off: no Apple chip up to M4 has (non-streaming) SVE, and with it glibc's memcpy becomes one
  predicated ST1B that qemu performs all or nothing: a copy that faults on its second page writes
  nothing on its first, where Apple's libc writes the first part (smc_rep_writes depends on it).
- Tests that spawn themselves (fault_host_code, smc_*, tc_exit) start the aarch64 child through
  binfmt_misc: register qemu-aarch64 (Ubuntu: /usr/lib/binfmt.d/qemu-aarch64.conf) or they fail.
- VMMATE_X86_ORACLE_OPTIONAL=1: the Rosetta oracle does not exist here; golden data stands in where
  a test has it.

What qemu-user cannot show (Mac only): the ESR record of a fault (rebuilt from siginfo and the
faulting instruction, jit/host.rs synth_esr), misaligned LDAR/LDXR faults (the alignment back-patch),
FPCR trap enables (FTZ-alone traps), M-series flag behaviour under FZ, timings.

The tags pass (x86-emulator.md 10.46) runs TAGS_CORPUS again with VMMATE_X86_TAGS_CHECK=1: every
block those tests translate is translated with the wall profiler's cause tags off and on, and the two
codes must be the same word for word (a difference panics the test). --no-tags-check skips it. The same
pass runs the STATEMAP check (VMMATE_X86_STATEMAP_CHECK=1, TIER3 WP-A): every block translated with
Config::statemap off and on, and under fault_flags with and without a record at every producer (the
construction rule checked), must be the same code word for word.

--x87-bench prices the x87 fast paths (x86-emulator.md 10.43): host instructions and loads per
iteration of the i386_jit x87_bench kernels under each of CONFIGS (x87_carry, x87_pe_sticky,
x87_vcache, x87_screen_run), from qemu's TCG plugins (needs a
qemu built with --enable-plugins: QEMU_AARCH64 and QEMU_PLUGINS, the directory holding libinsn.so
and libmem.so; counts, not time).

Usage: python3 -I scripts/x86-linux-jit-tests.py [--jobs N] [--timeout S] [--max-wall S] [--plan] [--no-tags-check]
       python3 -I scripts/x86-linux-jit-tests.py --x87-bench [--kernel K ...]
Exit: 0 passed (or a named SKIP), 1 a test failed, 2 the build failed or usage.
CARGO_TARGET_DIR is honoured; logs go to $CARGO_TARGET_DIR/x86-linux-jit/.
"""
import argparse
import concurrent.futures
import json
import os
import re
import shutil
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CRATE = "vmmate-x86"
TARGET = "aarch64-unknown-linux-gnu"
SYSROOT = "/usr/aarch64-linux-gnu"
LINKER = "aarch64-linux-gnu-gcc"
CPU = "neoverse-v1,sve=off"
QEMU_MIN = (9, 0)
RUSTFLAGS = "-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts"
# passed tests over every executable, measured under qemu 9.2.4 with these settings (8 Nov 2026)
MINIMUM = 385
# the tags pass: the translation corpus run again with VMMATE_X86_TAGS_CHECK=1 (x86-emulator.md 10.46)
TAGS_CORPUS = ["i386_jit", "game_forms", "x87", "x87_pc64", "jit", "avx", "nan_defer", "mmx", "sse41_blendv",
               "pcmpistri", "adx", "aes", "x87_special", "ycache", "conformance", "native_forms"]
# the levers pass: test executables run again with every control-transfer and flag lever of
# x86-emulator.md 10.47 forced on (VMMATE_X86_LEVERS_FORCE=every: all nine); the tags check runs with them
# on the executables of TAGS_CORPUS
LEVERS_CORPUS = ["xcodegen", "i386_jit", "jit", "game_forms", "conformance", "exec_fuzz", "random", "x87",
                 "x87_pc64", "nan_defer", "avx", "mmx", "smc_self_patch", "smc_alias", "smc_race", "smc_owners",
                 "fault_host_code", "fault_slots", "x86_faults", "trapflag", "far", "deviations", "xattrib",
                 "tc_save", "tc_load", "tc_rebase", "ycache", "smc_rep_writes", "smc_lost_write",
                 "smc_alias_stale", "thread_churn", "x87_exact", "native_forms", "maskmovdqu",
                 "maskmov_fault", "flags_calls"]
# levers pass executables whose assertions count block shapes a lever changes: (levers, why)
LEVERS_SUBSET = {
    "tc_rebase": ("flags_calls,call_next,cf_incdec,ycache_loop,nzcv_jcc,zone_links,native_forms,maskmov",
                  "call_cont joins the call's continuation to its block: 3 blocks load, the test counts 4"),
}
# the inline-caches pass (x86-emulator.md 10.48): the levers corpus again with the inline caches forced on
# (VMMATE_X86_LEVERS_FORCE=ic: indirect calls and jumps; the levers of 10.47 stay off), the tags check on the
# executables of TAGS_CORPUS
IC_CORPUS = LEVERS_CORPUS + ["tc_exit", "xt1_ahead", "xt1_ahead32", "xt1_ic"]
# inline-caches pass executables whose assertions a cache changes: (levers, why)
IC_SUBSET = {}
# the tier-2 pass (docs/designs/x86-opt-tier.md 10.1): the levers corpus again with tier 2 forced on at one
# profiled iteration (VMMATE_X86_TIER2_FORCE=1: every linked back edge of 64-bit code tiers up; with
# VMMATE_X86_TIER2_I386_FORCE=1 32-bit code's too, docs/designs/x86-t2-i386.md, 913 T-L2), the tags check on
# the executables of TAGS_CORPUS
TIER2_CORPUS = LEVERS_CORPUS
# tier-2 pass executables whose assertions tier 2 changes: (profiled iterations, why); None: left out
TIER2_SUBSET = {}
# (executable, test) left out of the tier-2 pass: they count tier-1 shapes that a region replaces (its own
# code runs instead of the blocks, inline caches and helpers they count); every other test there still runs
TIER2_SKIPS = {
    ("xcodegen", "ic_callee_rewritten_x64"): "counts inline-cache fills; the region calls the callee inline",
    # (with VMMATE_X86_TIER2_I386_FORCE=1, 913 T-L2: the i386 twin of the one above)
    ("xcodegen", "ic_callee_rewritten_i386"): "counts inline-cache fills; the region calls the callee inline",
    ("xcodegen", "ic_gives_up_on_a_self_patching_target"): "counts inline-cache fills and give-ups",
    ("xcodegen", "ic_halves_the_indirect_lookups"): "counts table lookups of tier-1 blocks",
    ("xcodegen", "ycache_loop_takes_the_head"): "looks for tier 1's ycache loop head; the region owns the loop",
    ("xattrib", "helper_counts_on_four_threads_sum_exactly"): "counts tier-1 helper calls per instruction",
    ("xattrib", "the_sampler_finds_each_words_cause"): "tags tier-1 blocks; region code has no tags",
}
# executables left out: too slow under qemu (mutation: over 1200 s)
EXCLUDE = {"mutation"}
# (executable, test): why it cannot pass under qemu-user or on Linux; run on the Mac
SKIPS = {
    ("mxcsr_ctl", "ftz_alone_trap_storm_is_throttled"): "qemu implements no FPCR trap enables",
    ("mxcsr_ctl", "ftz_alone_traps_restart_exactly"): "qemu implements no FPCR trap enables",
    ("mxcsr_ctl", "mxcsr_controls_match_rosetta"): "qemu raises no IXC for a result FZ flushes (M-series does)",
    ("mxcsr_ctl", "split_controls_jit_matches_interpreter"): "qemu raises no IXC for a result FZ flushes",
    ("rdtscp", "profile_describes_the_counter"): "qemu's CNTFRQ_EL0 (24 MHz) is not its counter's rate (62.5 MHz)",
    ("flags_calls_noslot", "a_target_page_without_a_slot_keeps_the_callers_flags"):
        "needs a write that takes no fault (process_vm_writev): qemu-user answers ENOSYS",
    ("flags_calls_alias", "a_write_through_a_disarmed_view_during_the_translation_is_seen"):
        "needs a write that takes no fault (process_vm_writev): qemu-user answers ENOSYS",
    ("x87_exact", "exact_x87_matches_rosetta"): "golden keys hash the code bytes: Apple's assembler's encodings",
    ("vmmate_x86", "jit::tcfile::tests::v7_round_trip_and_merge"):
        "Linux has no maximum protection: a read-only file mapping can be made writable",
    # xcodegen is Linux-only, so this test runs nowhere else until its timing is fixed
    ("xcodegen", "other_thread_patches_its_callers_continuation"):
        "qemu timing: the writer releases the callee right after its write, before the drop is "
        "sure to be seen (2 of 12 runs fail bare, 7 of 8 under load)",
    ("xo1_bench", "xo1_tier2_rep_movs_fault_in_profile"):
        "load-dependent flake on the base too (913 T-L1), likely the qemu ESR WnR bit; run on the Mac under load",
}
KERNELS = ["transform", "accum", "mix", "sse"]
# x87-bench configurations: (name, environment of the x87_bench run)
CONFIGS = [
    ("base", {}),
    ("carry", {"X87_BENCH_CARRY": "1"}),
    ("pe_sticky", {"X87_BENCH_PE_STICKY": "1"}),
    ("carry+pe_sticky", {"X87_BENCH_CARRY": "1", "X87_BENCH_PE_STICKY": "1"}),
    ("carry+vcache", {"X87_BENCH_CARRY": "1", "X87_BENCH_VCACHE": "1"}),
    ("all three", {"X87_BENCH_CARRY": "1", "X87_BENCH_PE_STICKY": "1", "X87_BENCH_VCACHE": "1"}),
    ("carry+screen", {"X87_BENCH_CARRY": "1", "X87_BENCH_SCREEN": "1"}),
    ("all four", {"X87_BENCH_CARRY": "1", "X87_BENCH_PE_STICKY": "1", "X87_BENCH_VCACHE": "1",
                  "X87_BENCH_SCREEN": "1"}),
]

# cf-bench kernels (tests/xcodegen.rs) as bits/name, and lever sets: (name, CF_BENCH_LEVERS)
CF_KERNELS = [("32", k) for k in ["leaf", "leaf_lea", "chain", "vcall", "poly", "switch", "thunk", "flagret",
                                  "cfkeep", "slab", "tree", "cmp3", "callcmp",
                                  "subtree", "avxbr", "x87br", "x87lp", "x87sw", "x87ftz",
                                  "dpps", "ssse3", "cvt", "x87cw", "mxcw", "x87dot", "x87dot24",
                                  "x87dot64", "x87horn", "x87horn24", "x87horn64", "x87sqd", "x87sqd24",
                                  "x87sqd64"]] + \
             [("64", k) for k in ["leaf", "chain", "vcall", "poly", "switch", "cfkeep", "slab", "xform", "dot",
                                  "slab_sel", "tree", "cmp3", "x87lp", "dpps", "ssse3",
                                  "cvt", "x87cw", "mxcw"]]
CF_CONFIGS = [
    ("base", ""),
    # The x64 ABI rule (flags dead at x64 calls and returns), the old default
    ("x64 ABI rule", "x64_flags_calls_off"),
    ("flags_calls", "flags_calls"),
    ("call_cont", "call_cont"),
    ("call_next", "call_next"),
    ("flags_calls+call_cont", "flags_calls,call_cont"),
    ("cf_incdec", "cf_incdec"),
    ("all four", "flags_calls,call_cont,call_next,cf_incdec"),
    ("ycache_loop", "ycache_loop"),
    ("nzcv_jcc", "nzcv_jcc"),
    ("all four+nzcv_jcc", "flags_calls,call_cont,call_next,cf_incdec,nzcv_jcc"),
    ("zone_links", "zone_links"),
    ("all four+zone_links", "flags_calls,call_cont,call_next,cf_incdec,zone_links"),
    ("zone_links+nzcv_jcc", "zone_links,nzcv_jcc"),
    ("native_forms", "native_forms"),
    ("every", "every"),
    # D4: Config::fp_exceptions on, every exception masked (its cost while nothing is
    # unmasked: LDMXCSR and FLDCW +3 each, avx.rs lanes() +1 for a scalar float VEX form)
    ("fp_exceptions", "fp_exceptions"),
    # audit F3: the flags in a guest exception's context are exact (Config::fault_flags)
    ("fault_flags", "fault_flags"),
    # xtajit's x87 levers (x86-emulator.md 10.43-10.45), and the double runs beside them
    # (docs/designs/x86-x87-f64.md)
    ("x87_t1", "x87_t1"),
    ("x87_t1+x87_f64", "x87_t1,x87_f64"),
]

SUMMARY = re.compile(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored")
FAIL_NAME = re.compile(r"^    (\S+)$")


def parse(text):
    """An executable's output -> (passed, failed, ignored, failed names), None without a summary."""
    lines = text.splitlines()
    for end in range(len(lines) - 1, -1, -1):
        m = SUMMARY.search(lines[end])
        if m:
            break
    else:
        return None
    names = []
    for i in range(end - 1, -1, -1):
        if lines[i] == "failures:":
            names = [n.group(1) for n in map(FAIL_NAME.match, lines[i + 1:end]) if n]
            break
        if lines[i] and not FAIL_NAME.match(lines[i]):
            break
    return int(m.group(2)), int(m.group(3)), int(m.group(4)), names


def qemu():
    """(qemu path, None) or (None, why it cannot run)."""
    q = os.environ.get("QEMU_AARCH64") or shutil.which("qemu-aarch64-static") or shutil.which("qemu-aarch64")
    if not q:
        return None, "no qemu-aarch64 (apt qemu-user-static, or QEMU_AARCH64=<qemu 9+>)"
    try:
        out = subprocess.run([q, "--version"], stdout=subprocess.PIPE, text=True).stdout
    except OSError as e:
        return None, f"{q}: {e}"
    m = re.search(r"version (\d+)\.(\d+)", out)
    if not m or (int(m.group(1)), int(m.group(2))) < QEMU_MIN:
        v = m.group(0) if m else "unknown version"
        return None, f"{q} is {v}; needs {QEMU_MIN[0]}.{QEMU_MIN[1]}+ (8.2 misreads LDAPUR with a negative offset)"
    return q, None


def missing():
    if not shutil.which(LINKER) or not os.path.isdir(SYSROOT):
        return f"no {LINKER} or {SYSROOT} (apt gcc-aarch64-linux-gnu libc6-dev-arm64-cross)"
    have = subprocess.run(["rustup", "target", "list", "--installed"], stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True).stdout.split()
    if TARGET not in have:
        return f"rustup target {TARGET} not installed"
    return qemu()[1]


def target_dir():
    return os.path.join(ROOT, os.environ.get("CARGO_TARGET_DIR") or "target")


def build(test=None):
    """[(test name, executable)], or exits 2 when the build fails."""
    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", LINKER)
    env.setdefault("CC_aarch64_unknown_linux_gnu", LINKER)
    env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS", RUSTFLAGS)
    cmd = ["cargo", "test", "--no-run", "-p", CRATE, "--target", TARGET, "--message-format=json-render-diagnostics"]
    if test:
        cmd += ["--test", test]
    p = subprocess.run(cmd, cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode:
        print("FAIL  x86-linux-jit: the test build failed\n" + "\n".join(p.stderr.splitlines()[-30:]))
        sys.exit(2)
    exes = []
    for ln in p.stdout.splitlines():
        try:
            m = json.loads(ln)
        except ValueError:
            continue
        if m.get("reason") == "compiler-artifact" and m.get("profile", {}).get("test") and m.get("executable"):
            exes.append((m["target"]["name"].replace("-", "_"), m["executable"]))
    return exes


def run_env():
    return dict(os.environ, RUST_BACKTRACE="1", VMMATE_X86_ORACLE_OPTIONAL="1", QEMU_CPU=CPU,
                QEMU_LD_PREFIX=SYSROOT)


def run_one(q, name, exe, timeout, deadline, extra=None):
    left = deadline - time.monotonic()
    if left <= 0:
        return "", "capped"
    args = ["--exact"]
    for n, t in SKIPS:
        if n == name:
            args += ["--skip", t]
    if extra and "TIER2_PASS" in extra:
        args += [a for (n, t) in TIER2_SKIPS if n == name for a in ("--skip", t)]
    try:
        p = subprocess.run([q, "-cpu", CPU, "-L", SYSROOT, exe, *args], cwd=os.path.join(ROOT, "crates", CRATE),
                           env=dict(run_env(), **(extra or {})), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, timeout=min(timeout, left))
        return p.stdout.decode("utf-8", "replace"), p.returncode
    except subprocess.TimeoutExpired as e:
        return (e.stdout or b"").decode("utf-8", "replace"), "capped" if left < timeout else "timeout"


def tests(a):
    why = missing()
    if why:
        print(f"SKIP  x86-linux-jit: {why}")
        return 0
    if not os.path.exists("/proc/sys/fs/binfmt_misc/qemu-aarch64"):
        print("note: qemu-aarch64 is not registered with binfmt_misc: the self-spawning tests will fail")
    q = qemu()[0]
    t0 = time.monotonic()
    exes = [(n, e) for n, e in build() if n not in EXCLUDE and (not a.only or n in a.only)]
    tb = time.monotonic() - t0
    deadline = time.monotonic() + a.max_wall
    runs = [(n, e, None) for n, e in exes]
    if not a.no_tags_check:
        missing_corpus = sorted(set(TAGS_CORPUS) - {n for n, _ in exes})
        if missing_corpus and not a.only:
            print(f"FAIL  tags pass: no such test executables {missing_corpus}")
            return 1
        runs += [(n, e, {"VMMATE_X86_TAGS_CHECK": "1", "VMMATE_X86_STATEMAP_CHECK": "1"})
                 for n, e in exes if n in TAGS_CORPUS]
    if not a.no_levers:
        missing_corpus = sorted(set(LEVERS_CORPUS) - {n for n, _ in exes})
        if missing_corpus and not a.only:
            print(f"FAIL  levers pass: no such test executables {missing_corpus}")
            return 1
        # the tags check only where the tags pass runs it: it translates every block twice and
        # panics when a concurrent writer changes the code in between (smc_owners, thread_churn)
        runs += [(n, e, {"VMMATE_X86_LEVERS_FORCE": LEVERS_SUBSET.get(n, ("every",))[0]}
                  | ({"VMMATE_X86_TAGS_CHECK": "1"} if n in TAGS_CORPUS else {}))
                 for n, e in exes if n in LEVERS_CORPUS]
    if not a.no_ic:
        missing_corpus = sorted(set(IC_CORPUS) - {n for n, _ in exes})
        if missing_corpus and not a.only:
            print(f"FAIL  ic pass: no such test executables {missing_corpus}")
            return 1
        runs += [(n, e, {"VMMATE_X86_LEVERS_FORCE": IC_SUBSET.get(n, ("ic",))[0], "IC_PASS": "1"}
                  | ({"VMMATE_X86_TAGS_CHECK": "1"} if n in TAGS_CORPUS else {}))
                 for n, e in exes if n in IC_CORPUS]
    if not a.no_tier2:
        missing_corpus = sorted(set(TIER2_CORPUS) - {n for n, _ in exes})
        if missing_corpus and not a.only:
            print(f"FAIL  tier2 pass: no such test executables {missing_corpus}")
            return 1
        runs += [(n, e, {"VMMATE_X86_TIER2_FORCE": TIER2_SUBSET.get(n, ("1",))[0],
                         "VMMATE_X86_TIER2_I386_FORCE": "1", "TIER2_PASS": "1"}
                  | ({"VMMATE_X86_TAGS_CHECK": "1"} if n in TAGS_CORPUS else {}))
                 for n, e in exes if n in TIER2_CORPUS and TIER2_SUBSET.get(n, ("1",))[0] is not None]
    with concurrent.futures.ThreadPoolExecutor(max(1, a.jobs)) as pool:
        outs = list(pool.map(lambda x: run_one(q, x[0], x[1], a.timeout, deadline, x[2]), runs))
    logs = os.path.join(target_dir(), "x86-linux-jit")
    os.makedirs(logs, exist_ok=True)
    problems, total, tagged, levered, iced, tiered = [], [0, 0, 0], 0, 0, 0, 0
    for (name, exe, extra), (out, status) in zip(runs, outs):
        kind = ("tier2" if "TIER2_PASS" in extra else "ic" if "IC_PASS" in extra
                else "levers" if "VMMATE_X86_LEVERS_FORCE" in extra else "tags") if extra else "tags"
        with open(os.path.join(logs, name + (f".{kind}" if extra else "") + ".log"), "w") as f:
            f.write(out)
        if extra:
            r = None if isinstance(status, str) else parse(out)
            if status in ("timeout", "capped") or r is None or r[1] or status != 0 or r[0] == 0:
                problems.append(f"{name} ({kind} pass): " + (f"{r[1]} failed: " + ", ".join(r[3]) if r and r[1]
                                                             else f"status {status}"))
            elif kind == "levers":
                levered += r[0]
            elif kind == "ic":
                iced += r[0]
            elif kind == "tier2":
                tiered += r[0]
            else:
                tagged += r[0]
            continue
        r = None if isinstance(status, str) else parse(out)
        if status in ("timeout", "capped"):
            problems.append(f"{name}: {'hung (killed at its timeout)' if status == 'timeout' else 'cut by --max-wall'}")
        elif r is None:
            problems.append(f"{name}: no test summary (exit {status}: crash or hang)")
        else:
            total = [x + y for x, y in zip(total, r[:3])]
            if r[1]:
                problems.append(f"{name}: {r[1]} failed: " + (", ".join(r[3]) or "(names not printed)"))
            elif status != 0:
                problems.append(f"{name}: exit {status} after an ok summary")
    if not problems and total[0] < MINIMUM and not a.only:
        problems.append(f"{total[0]} passed, below the minimum {MINIMUM} (tests stopped running?)")
    for p in problems:
        print(f"FAIL  {p}")
    took = time.monotonic() - t0
    print(f"RESULT x86-linux-jit {'FAIL' if problems else 'PASS'}: {len(exes)} executables, {total[0]} passed, "
          f"{total[1]} failed, {total[2]} ignored, {len(SKIPS)} skipped by name, excluded {sorted(EXCLUDE)}, "
          f"tags pass {'skipped' if a.no_tags_check else f'{tagged} passed in {len(TAGS_CORPUS)} executables'}, "
          f"levers pass {'skipped' if a.no_levers else f'{levered} passed in {len(LEVERS_CORPUS)} executables'}, "
          f"ic pass {'skipped' if a.no_ic else f'{iced} passed in {len(IC_CORPUS)} executables'}, "
          f"tier2 pass {'skipped' if a.no_tier2 else f'{tiered} passed in {len(TIER2_CORPUS)} executables'} "
          f"(build {tb:.0f} s, total {took:.0f} s; logs {logs})")
    return 1 if problems else 0


def bench(a):
    q, why = qemu()
    plugins = os.environ.get("QEMU_PLUGINS")
    if why or not plugins or not os.path.exists(os.path.join(plugins, "libinsn.so")):
        print(f"SKIP  x87-bench: {why or 'QEMU_PLUGINS (a directory with libinsn.so and libmem.so) not set'}")
        return 0
    exe = dict(build("i386_jit"))["i386_jit"]

    def count(kernel, cfg, iters):
        env = dict(run_env(), X87_BENCH_KERNEL=kernel, X87_BENCH_ITERS=str(iters), **cfg)
        out = subprocess.run([q, "-cpu", CPU, "-L", SYSROOT, "-plugin", os.path.join(plugins, "libinsn.so"),
                              "-plugin", os.path.join(plugins, "libmem.so") + ",track=r,inline=on", "-d", "plugin",
                              exe, "--ignored", "--exact", "x87_bench", "--nocapture", "--test-threads=1"],
                             env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True).stdout
        insns = re.search(r"^total insns: (\d+)", out, re.M)
        loads = re.search(r"^mem accesses: (\d+)", out, re.M)
        bits = re.search(r"x87_bench .*: (\[.*\])", out)
        if not (insns and loads and bits):
            sys.exit(f"x87-bench: no counts for {kernel} {cfg}:\n{out[-2000:]}")
        return int(insns.group(1)), int(loads.group(1)), bits.group(1)

    lo, hi = 1000, 11000
    print(f"{'kernel':<12} {'config':<16} {'insns/iter':>11} {'loads/iter':>11}   (qemu TCG counts, {hi - lo} iterations)")
    for k in a.kernel or KERNELS:
        seen = set()
        for name, cfg in CONFIGS:
            i1, l1, _ = count(k, cfg, lo)
            i2, l2, bits = count(k, cfg, hi)
            seen.add(bits)
            print(f"{k:<12} {name:<16} {(i2 - i1) / (hi - lo):>11.2f} {(l2 - l1) / (hi - lo):>11.2f}")
        if len(seen) != 1:
            print(f"FAIL  {k}: the outputs depend on the configuration: {sorted(seen)}")
            return 1
    return 0


def cf_bench(a):
    """Control-transfer levers (x86-emulator.md 10.47): host instructions and loads per iteration of
    the xcodegen kernels under each lever set of CF_CONFIGS, and the dispatcher round trips."""
    q, why = qemu()
    plugins = os.environ.get("QEMU_PLUGINS")
    if why or not plugins or not os.path.exists(os.path.join(plugins, "libinsn.so")):
        print(f"SKIP  cf-bench: {why or 'QEMU_PLUGINS (a directory with libinsn.so and libmem.so) not set'}")
        return 0
    exe = dict(build("xcodegen"))["xcodegen"]

    def count(bits, kernel, levers, iters):
        env = dict(run_env(), CF_BENCH_KERNEL=kernel, CF_BENCH_BITS=bits, CF_BENCH_ITERS=str(iters),
                   CF_BENCH_LEVERS=levers)
        out = subprocess.run([q, "-cpu", CPU, "-L", SYSROOT, "-plugin", os.path.join(plugins, "libinsn.so"),
                              "-plugin", os.path.join(plugins, "libmem.so") + ",track=r,inline=on", "-d", "plugin",
                              exe, "--ignored", "--exact", "cf_bench", "--nocapture", "--test-threads=1"],
                             env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True).stdout
        insns = re.search(r"^total insns: (\d+)", out, re.M)
        loads = re.search(r"^mem accesses: (\d+)", out, re.M)
        res = re.search(r"cf_bench .*: result (\S+) dispatches (\d+)", out)
        if not (insns and loads and res):
            sys.exit(f"cf-bench: no counts for {bits}/{kernel} [{levers}]:\n{out[-2000:]}")
        return int(insns.group(1)), int(loads.group(1)), res.group(1), int(res.group(2))

    # (a wider spread than x87-bench's: these kernels are short, and the harness's own run-to-run
    # noise is a few thousand instructions)
    lo, hi = 1000, 101000
    print(f"{'kernel':<14} {'levers':<28} {'insns/iter':>11} {'loads/iter':>11} {'disp/iter':>10}   "
          f"(qemu TCG counts, {hi - lo} iterations)")
    for bits, k in [tuple(x.split("/", 1)) for x in a.kernel] if a.kernel else CF_KERNELS:
        seen = set()
        for name, levers in CF_CONFIGS:
            i1, l1, r1, d1 = count(bits, k, levers, lo)
            i2, l2, r2, d2 = count(bits, k, levers, hi)
            seen.add((r1, r2))
            print(f"{bits + '/' + k:<14} {name:<28} {(i2 - i1) / (hi - lo):>11.2f} {(l2 - l1) / (hi - lo):>11.2f} "
                  f"{(d2 - d1) / (hi - lo):>10.3f}")
        if len(seen) != 1:
            print(f"FAIL  {bits}/{k}: the result depends on the levers: {sorted(seen)}")
            return 1
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--timeout", type=int, default=1200, help="seconds per executable")
    ap.add_argument("--max-wall", type=int, default=3600, help="seconds for all runs (builds excluded)")
    ap.add_argument("--plan", action="store_true", help="print what would run and exit")
    ap.add_argument("--no-tags-check", action="store_true", help="skip the tags pass (VMMATE_X86_TAGS_CHECK)")
    ap.add_argument("--no-levers", action="store_true",
                    help="skip the levers pass (VMMATE_X86_LEVERS_FORCE=every with the tags check)")
    ap.add_argument("--no-ic", action="store_true",
                    help="skip the inline-caches pass (VMMATE_X86_LEVERS_FORCE=ic with the tags check)")
    ap.add_argument("--no-tier2", action="store_true",
                    help="skip the tier-2 pass (VMMATE_X86_TIER2_FORCE=1 with the tags check)")
    ap.add_argument("--only", action="append", help="run only these test executables (debugging; no MINIMUM)")
    ap.add_argument("--x87-bench", action="store_true")
    ap.add_argument("--cf-bench", action="store_true")
    ap.add_argument("--kernel", action="append",
                    help=f"x87-bench kernel ({', '.join(KERNELS)} or body:<asm>); cf-bench: bits/name (32/leaf)")
    a = ap.parse_args()
    if a.plan:
        why = missing()
        print(f"x86-linux-jit SKIP: {why}" if why else f"x86-linux-jit: {CRATE} under {qemu()[0]} -cpu {CPU}")
        return 0
    if a.cf_bench:
        return cf_bench(a)
    return bench(a) if a.x87_bench else tests(a)


if __name__ == "__main__":
    sys.exit(main())
