#!/usr/bin/env python3
"""Release guard: no thread-local access in the x86 emulator's signal handlers.

A Mach-O thread-local's first access on a thread makes dyld allocate that thread's storage
(_tlv_get_addr -> instantiateVariable -> malloc). Inside a signal handler on a thread that never
touched one (a Wine or plain pthread), that allocation can deadlock a thread interrupted inside
malloc. A release build (fat LTO, one codegen unit) computes a thread-local's address wherever
LLVM likes, before the branch that was meant to guard it, so a guard in the source proves
nothing: this script checks the machine code.

It disassembles the signal entry points of the shipped xtajit library, with the code inlined
into them (a function's symbol range holds its inlined callees), follows their direct calls into
our own crates, and fails on any access to a thread-local variable in a function reached: an
adrp+ldr/add pair whose target lies in __DATA,__thread_vars (the TLV descriptors; the access then
calls the descriptor's thunk). The handlers reach their thread state through the READY_KEY
pthread key only (vmmate-x86 jit::ThreadBlock). The walk stops only at READY_ONLY: functions a
handler calls for a thread of ours alone (each entry says why); a thread-local inlined out of one
of them into a handler is reached through the handler's own range and fails.

Symbols: the library is stripped (strip = true); its packed .dSYM (split-debuginfo = "packed" for
vmmate-xtajit in Cargo.toml) keeps the full symbol table, so the functions are found by their
v0-mangled paths there and disassembled in the shipped file itself.

usage: check-signal-tls.py <libvmmate_xtajit.dylib> [--dsym <x.dSYM or its DWARF file>]
       check-signal-tls.py --self-test   (three clang-built samples: a thread-local in the handler
                                          or in a callee fails; one behind a ready-only boundary passes)
"""
import os
import re
import subprocess
import sys
import tempfile

# The signal-context entry points: Rust v0 symbol path suffixes (no crate hash).
HANDLERS = [
    ("vmmate_x86 fault handler", r"10vmmate_x863jit5fault7handler$"),
    ("vmmate_x86 wine_hook", r"10vmmate_x863jit5fault9wine_hook$"),
    ("xtajit suspend handler", r"13vmmate_xtajit7suspend7handler$"),
    ("xtajit suspend_hook", r"13vmmate_xtajit7suspend12suspend_hook$"),
    ("xtajit usr1", r"13vmmate_xtajit7suspend4usr1$"),
    ("xtajit quit_handler", r"13vmmate_xtajit7suspend12quit_handler$"),
]


# Functions a handler reaches only for a thread that is ours (ready, its thread-locals exist):
# the walk does not enter them. Each needs its reason; keep the list short.
READY_ONLY = [
    # entered after on_fault_once's readiness test (jit::signals_ready: the ThreadBlock exists)
    r"3smc16on_tracked_fault$",
    # every handler path that locks a translator is a thread the fault registry knows
    # (fault::lookup: it ran Jit::run, so it is ready): smc_fault's running branch, backpatch,
    # redirect_guest_fault / redirect_exit, the SIGILL trace
    r"9SharedJit4lock$",
    r"9SharedJit8try_lock$",
    r"8JitGuard.*4Drop4drop$",
    # only with a translator's lock held (the above)
    r"9CodeCache5write$",
    # xtajit usr1/deliver_*: this thread's own XtThread (suspend::current() non-null: ready)
    r"5btcpu17context_from_i386$",
    r"5btcpu15context_to_i386$",
]
# the walk follows calls into our own crates only (std's are behind trace switches)
OURS = r"vmmate"


def run(cmd):
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit("check-signal-tls: %s failed: %s" % (cmd[0], p.stderr.strip()[:400]))
    return p.stdout


def dwarf_file(dsym):
    if os.path.isdir(dsym):
        d = os.path.join(dsym, "Contents", "Resources", "DWARF")
        names = os.listdir(d)
        if len(names) != 1:
            raise SystemExit("check-signal-tls: %s: expected one DWARF file" % d)
        return os.path.join(d, names[0])
    return dsym


def symbols(path):
    """Sorted (address, name) of the text symbols in path's symbol table."""
    out = []
    for line in run(["nm", "-n", path]).splitlines():
        f = line.split()
        if len(f) == 3 and f[1] in ("t", "T"):
            out.append((int(f[0], 16), f[2]))
    return out


def tlv_range(path):
    """[lo, hi) of __DATA,__thread_vars in path (None: the image has no thread-locals)."""
    lines = run(["otool", "-l", path]).splitlines()
    for i, line in enumerate(lines):
        if line.split() == ["sectname", "__thread_vars"]:
            addr = size = None
            for l2 in lines[i + 1:i + 6]:
                f = l2.split()
                if f and f[0] == "addr":
                    addr = int(f[1], 16)
                elif f and f[0] == "size":
                    size = int(f[1], 16)
            if addr is not None and size is not None:
                return addr, addr + size
    return None


INSN = re.compile(r"^\s*([0-9a-f]+):\s+(\S+)\s*(.*)$")
ADRP = re.compile(r"^(x\d+),\s*(0x[0-9a-f]+|\d+)")
BASE_OFF = re.compile(r"^(x\d+),\s*\[?(x\d+),\s*#(0x[0-9a-f]+|-?\d+)")
# mnemonics whose first operand is not a destination register
NO_DST = ("st", "cmp", "cmn", "tst", "cb", "tb", "b", "ret", "nop", "dmb", "dsb", "isb", "prfm", "hint")


def tlv_hits(text, tlv):
    """Instructions of a disassembly whose adrp-based address lies in the TLV descriptors."""
    pages = {}
    hits = []
    for line in text.splitlines():
        m = INSN.match(line)
        if not m:
            continue
        at, op, args = int(m.group(1), 16), m.group(2), m.group(3)
        if op == "adrp":
            a = ADRP.match(args)
            if a:
                pages[a.group(1)] = int(a.group(2), 0)
            continue
        b = BASE_OFF.match(args)
        if op in ("ldr", "add") and b and b.group(2) in pages:
            target = pages[b.group(2)] + int(b.group(3), 0)
            if tlv[0] <= target < tlv[1]:
                hits.append("%#x: %s %s (thread-local descriptor %#x)" % (at, op, args.strip(), target))
        dst = args.split(",")[0].strip()
        if dst in pages and not op.startswith(NO_DST):
            del pages[dst]
    return hits


# calls and tail calls (a b to another function's first instruction)
BL = re.compile(r"^\s*[0-9a-f]+:\s+bl?\s+(0x[0-9a-f]+)", re.M)


def check(lib, dsym, roots, stops=(), ours=OURS, quiet=False):
    """Walk from the roots through direct calls; True when no function reached reads a
    thread-local. Returns (ok, roots found)."""
    syms = symbols(dwarf_file(dsym) if dsym else lib)
    starts = {a: i for i, (a, _) in enumerate(syms)}
    tlv = tlv_range(lib)
    stop = [re.compile(s) for s in stops]
    failed = False
    found = 0
    queue = []
    for label, pat in roots:
        r = re.compile(pat)
        idx = [i for i, (_, n) in enumerate(syms) if r.search(n)]
        if not idx:
            print("FAIL  %s: symbol not found (%s)" % (label, pat))
            failed = True
        found += len(idx)
        queue += [(i, [label]) for i in idx]
    seen = set()
    while queue:
        i, path = queue.pop(0)
        if i in seen:
            continue
        seen.add(i)
        lo = syms[i][0]
        hi = next((a for a, _ in syms[i + 1:] if a > lo), lo + 0x10000)
        text = run(["objdump", "-d", "--no-show-raw-insn",
                    "--start-address=%#x" % lo, "--stop-address=%#x" % hi, lib])
        hits = tlv_hits(text, tlv) if tlv else []
        if hits:
            failed = True
            print("FAIL  %s: %d thread-local access(es) (%#x..%#x)" % (" > ".join(path), len(hits), lo, hi))
            for h in hits[:8]:
                print("        " + h)
        for m in BL.finditer(text):
            j = starts.get(int(m.group(1), 16))
            if j is None or j in seen:
                continue
            name = syms[j][1]
            if not re.search(ours, name) or any(s.search(name) for s in stop):
                continue
            queue.append((j, path + [name]))
    if not quiet:
        print("%s: %d function(s) walked from %d entry point(s), %d ready-only boundaries"
              % ("FAIL" if failed else "ok   ", len(seen), found, len(stops)))
    return (not failed), found


def self_test():
    tls = "__thread int x;\n"
    helper = "__attribute__((noinline)) int %s(int s) { x += s; return x; }\n"
    bad = tls + "__attribute__((noinline)) int handler(int s) { if (s == 11) return 0; x += s; return x; }\n"
    callee = tls + helper % "helper" + "__attribute__((noinline)) int handler(int s) { return s == 11 ? 0 : helper(s); }\n"
    good = tls + helper % "ready_only" + "__attribute__((noinline)) int handler(int s) { return s == 11 ? 0 : ready_only(s); }\n"
    pat = [("sample handler", r"^_handler$")]
    ok = True
    with tempfile.TemporaryDirectory() as d:
        for name, src, want in (("bad", bad, False), ("callee", callee, False), ("good", good, True)):
            c = os.path.join(d, name + ".c")
            so = os.path.join(d, name + ".dylib")
            with open(c, "w") as f:
                f.write(src)
            run(["clang", "-O2", "-dynamiclib", "-arch", "arm64", "-o", so, c])
            got, n = check(so, None, pat, stops=[r"^_ready_only$"], ours=".", quiet=True)
            if n != 1 or got != want:
                print("self-test: the %s sample: expected %s, got %s (%d symbol(s))"
                      % (name, "pass" if want else "fail", "pass" if got else "fail", n))
                ok = False
    print("check-signal-tls self-test: " + ("PASS" if ok else "FAIL"))
    return ok


def main(argv):
    if argv[1:] == ["--self-test"]:
        return 0 if self_test() else 1
    if len(argv) not in (2, 4) or (len(argv) == 4 and argv[2] != "--dsym"):
        print("usage: check-signal-tls.py <dylib> [--dsym <dSYM>] | --self-test", file=sys.stderr)
        return 2
    lib = argv[1]
    dsym = argv[3] if len(argv) == 4 else lib + ".dSYM"
    if not os.path.exists(dsym):
        print("FAIL  no %s: the guard needs the packed .dSYM (split-debuginfo)" % dsym)
        return 1
    ok, _ = check(lib, dsym, HANDLERS, READY_ONLY)
    print("signal TLS guard: " + ("PASS" if ok else "FAIL"))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
