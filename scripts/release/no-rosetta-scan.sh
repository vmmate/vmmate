#!/bin/bash
# No-Rosetta scan of a vmmate release: the evidence for the v1 claim "Native Apple Silicon, no Rosetta"
# (docs/designs/v1-release-plan-2026-11.md, R2; docs/release/rc1-runbook.md steps B4 and E).
#
# Static mode reads files only. It never runs, mounts or unpacks anything (a zip is read in place), so it is
# safe on a quarantined download and runs on Linux too.
#   scripts/release/no-rosetta-scan.sh <vmmate.app | vmmate-X.zip | dir>
# It fails (exit 1) on:
#   - a Mach-O (thin, universal, or an object inside a static archive) with any slice that is not arm64:
#     x86_64 and i386 above all, the code Rosetta would run;
#   - an Info.plist whose LSArchitecturePriority names x86_64 or i386, or a top-level .app whose
#     Info.plist does not set LSRequiresNativeExecution to true (with it the system never offers Rosetta);
#   - a script (#!) that runs `arch -x86_64`, `arch -arch x86_64` or the i386 forms;
#   - finding no Mach-O or no top-level .app at all (the wrong input).
# Windows PE files are counted by machine type and never fail: vmmate runs x86_64 and i386 Windows code
# in its own emulator inside arm64 processes, not under Rosetta. Symlinks are counted and not followed.
#
# An Info.plist named <x>/Contents/Info.plist that does not parse fails the scan wherever it is (a nested
# .dSYM or resource bundle too): fail safe, fix or drop the file. The script check covers files that start
# with #! or are named *.sh, *.command, *.py, *.pl or *.rb, and the arch(1) forms of X86_SCRIPT (a word, a
# quoted word or a list item "arch", "-x86_64"); a command assembled at run time (variables, string joins)
# is not caught. A thin archive (!<thin>) holds no code (its members are separate files, scanned as such).
#
# Live mode (macOS only) checks the running processes of ours for Rosetta:
#   scripts/release/no-rosetta-scan.sh --live <root>... [--require <role,...>] [--record <file>]
#   scripts/release/no-rosetta-scan.sh --live <root>... --table <file> [--require <role,...>] [--record <file>]
# A process is ours when the kernel's path of its executable (proc_pidpath; never the command line, which
# Wine rewrites to the Windows program's path) lies under one of the roots (the app bundle, the data home
# with its engines and libexec/envhost copies), or when one of its ancestors is ours (an x86_64 helper an
# arm64 process of ours starts from anywhere is ours too). Roots must exist (exit 2 otherwise) and are matched
# after realpath and NFC on both sides, ignoring case when the root's volume does (APFS's default). The scan's own
# process, its ancestors (the shell, timeout, sudo) and its descendants (ps) are never ours; an ancestor that is
# ours (the scan started from inside the app) is exit 2, since it could not be checked. Each process of ours is
# listed with its role (from
# the names the app gives its processes: controller, envhost, leader, statusbar, presenter, engine,
# wineserver, server, gpuhost, helper; child for a descendant with another name, other for any other file
# under a root) and its architecture: "x86_64 under Rosetta" when the kernel's P_TRANSLATED flag is set (ps
# flags, as scripts/games-v1.py translated_pids), else "arm64 native"; and the CPU slices of its executable
# (arm64e told apart; read from the file when a --table row has none). Every translated process that is not ours is listed (OTHER) by pid and executable.
# It fails (exit 1) when one of ours is translated, runs untranslated from a binary without an arm64 slice (an
# impossible native process: the method is wrong, so the scan does not pass), or has a binary it cannot read (no
# exception), or when any process's executable is unknown (proc_pidpath failed, so it cannot tell whether that
# one is ours; zombies, which run no code, and processes that exited before the lookup are counted, not failed).
# A failed ps, an empty table or one without the scan's own pid is exit 2. It fails with exit 3,
# "NO-ROSETTA SCAN FAIL (nothing to check)", when no process of ours runs or a --require'd role is missing.
# --record writes the rows it judged that matter (tab-separated: pid, ppid, flags in hex, executable slices,
# executable, command; "# self <pid>" first): ours in full; the scan's own tree, translated and unknown processes
# with "-" for the command line (another app's can hold a secret); no other process. --table judges such a file
# (re-judging a record gives the same verdict) instead of the live
# system (the selftest's recorded tables, Linux too). It reads no other process's memory (no task_for_pid).
#
# Ends "NO-ROSETTA SCAN PASS: ..." or "NO-ROSETTA SCAN FAIL (...): ...". Exit 0 pass, 1 fail, 2 usage, an
# unreadable input, a missing root, a bad process table or the scan inside ours, 3 nothing of ours to check. Test: scripts/release/test-no-rosetta-scan.sh.
set -uo pipefail
exec python3 -I - "$@" <<'PY'
import ctypes, os, plistlib, re, stat, struct, subprocess, sys, unicodedata, zipfile

CPU = {7: "i386", 0x01000007: "x86_64", 12: "arm", 0x0100000C: "arm64", 0x0200000C: "arm64_32",
       18: "ppc", 0x01000012: "ppc64"}
ARM64 = 0x0100000C
THIN = {b"\xcf\xfa\xed\xfe": "<", b"\xce\xfa\xed\xfe": "<", b"\xfe\xed\xfa\xcf": ">", b"\xfe\xed\xfa\xce": ">"}
FAT = {b"\xca\xfe\xba\xbe": 20, b"\xca\xfe\xba\xbf": 32}
PE_MACHINE = {0x8664: "x86_64/ARM64EC", 0x14C: "i386", 0xAA64: "arm64/ARM64X", 0xA641: "ARM64EC"}
P_TRANSLATED = 0x20000
X86_SCRIPT = re.compile(rb"(?:^|[\s/;|&(`'\"\[,])arch['\"]?[\s,][^\n]*?['\"]?-(?:arch['\"]?[\s,]+['\"]?)?(?:x86_64h?|i386)\b")
SCRIPT_EXT = (".sh", ".command", ".py", ".pl", ".rb")
HEAD = 4096


def usage():
    print("usage: no-rosetta-scan.sh <vmmate.app | vmmate-X.zip | dir>\n"
          "       no-rosetta-scan.sh --live <root>... [--require <role,...>] [--table <file>] [--record <file>]",
          file=sys.stderr)
    sys.exit(2)


def cpu_name(c):
    return CPU.get(c, f"cpu 0x{c:x}")


def macho_cpus(head):
    """CPU types of every slice if head starts a Mach-O, else None."""
    m = head[:4]
    if m in THIN and len(head) >= 8:
        return [struct.unpack(THIN[m] + "I", head[4:8])[0]]
    if m in FAT and len(head) >= 8:
        n = struct.unpack(">I", head[4:8])[0]
        step = FAT[m]
        # Java class files share 0xcafebabe; their "count" is the class file version (45 and up)
        if not 0 < n < 45 or len(head) < 8 + n * step:
            return None
        return [struct.unpack(">I", head[8 + i * step:12 + i * step])[0] for i in range(n)]
    return None


def pe_machine(head):
    if head[:2] != b"MZ" or len(head) < 0x40:
        return None
    off = struct.unpack("<I", head[0x3C:0x40])[0]
    if off + 6 > len(head) or head[off:off + 4] != b"PE\0\0":
        return None
    return struct.unpack("<H", head[off + 4:off + 6])[0]


def skip(f, n):
    while n > 0:
        b = f.read(min(n, 1 << 20))
        if not b:
            return
        n -= len(b)


def ar_members(f):
    """(member name, first bytes, CPU types) of each Mach-O member of a static archive; f is past the 8-byte magic."""
    out = []
    while True:
        h = f.read(60)
        if len(h) < 60:
            return out
        name = h[:16].decode("latin-1").strip()
        try:
            size = int(h[48:58].decode("latin-1").strip())
        except ValueError:
            return out
        left = size
        if name.startswith("#1/"):
            try:
                nl = int(name[3:])
            except ValueError:
                return out
            name = f.read(nl).rstrip(b"\0").decode("utf-8", "replace")
            left -= nl
        head = f.read(min(HEAD, max(left, 0)))
        cpus = macho_cpus(head)
        if cpus is not None:
            out.append((name, head, cpus))
        skip(f, left - len(head) + (size & 1))


class Scan:
    def __init__(self):
        self.fails, self.machos, self.fat, self.pe = [], 0, 0, {}
        self.links, self.plists, self.scripts, self.thin = 0, 0, 0, 0
        self.apps_seen, self.apps_native = set(), set()

    def fail(self, msg):
        self.fails.append(msg)

    def check_macho(self, rel, head, cpus, what="Mach-O"):
        self.machos += 1
        if head[:4] in FAT:
            self.fat += 1
        bad = [cpu_name(c) for c in cpus if c != ARM64]
        if bad:
            self.fail(f"{what} with {', '.join(bad)} code: {rel} (slices: {', '.join(cpu_name(c) for c in cpus)})")

    def file(self, rel, head, rest):
        """rel: path inside the scan; head: its first bytes; rest(at): a stream positioned at byte at."""
        cpus = macho_cpus(head)
        if cpus is not None:
            self.check_macho(rel, head, cpus)
            return
        if head[:8] == b"!<thin>\n":
            self.thin += 1
            return
        if head[:8] == b"!<arch>\n":
            for name, mhead, c in ar_members(rest(8)):
                self.check_macho(f"{rel}({name})", mhead, c, "static archive member")
            return
        m = pe_machine(head)
        if m is not None:
            k = PE_MACHINE.get(m, f"machine 0x{m:x}")
            self.pe[k] = self.pe.get(k, 0) + 1
            return
        if head[:2] == b"#!" or rel.endswith(SCRIPT_EXT):
            self.scripts += 1
            if X86_SCRIPT.search(rest(0).read(1 << 16)):
                self.fail(f"script runs x86 code through arch(1), i.e. Rosetta: {rel}")
            return
        parts = rel.split("/")
        if parts[-1] == "Info.plist" and len(parts) >= 3 and parts[-2] == "Contents":
            self.plist(rel, parts, rest(0).read(1 << 20))

    def plist(self, rel, parts, data):
        self.plists += 1
        try:
            p = plistlib.loads(data)
        except Exception as e:
            self.fail(f"unreadable Info.plist: {rel} ({e.__class__.__name__})")
            return
        if not isinstance(p, dict):
            return
        prio = p.get("LSArchitecturePriority") or []
        if isinstance(prio, list) and any(a in ("x86_64", "x86_64h", "i386") for a in prio):
            self.fail(f"LSArchitecturePriority asks for Intel code: {rel} ({prio})")
        apps = [i for i, c in enumerate(parts) if c.endswith(".app")]
        if apps and apps[0] == len(parts) - 3:
            top = "/".join(parts[:apps[0] + 1])
            self.apps_seen.add(top)
            if p.get("LSRequiresNativeExecution") is True:
                self.apps_native.add(top)
            else:
                self.fail(f"top-level app without LSRequiresNativeExecution = true: {rel}")

    def dir(self, root):
        base = os.path.basename(os.path.normpath(root))
        for d, dirs, files in os.walk(root):
            dirs.sort()
            self.links += sum(1 for x in dirs if os.path.islink(os.path.join(d, x)))
            for n in sorted(files):
                p = os.path.join(d, n)
                if os.path.islink(p):
                    self.links += 1
                    continue
                if not os.path.isfile(p):
                    continue
                with open(p, "rb") as f:
                    def rest(at, f=f):
                        f.seek(at)
                        return f
                    self.file(os.path.join(base, os.path.relpath(p, root)), f.read(HEAD), rest)

    def zip(self, path):
        with zipfile.ZipFile(path) as z:
            for i in z.infolist():
                if stat.S_ISLNK(i.external_attr >> 16):
                    self.links += 1
                    continue
                if i.is_dir():
                    continue
                opened = [z.open(i)]

                def rest(at, i=i, opened=opened):
                    g = z.open(i)
                    opened.append(g)
                    skip(g, at)
                    return g
                try:
                    self.file(i.filename.rstrip("/"), opened[0].read(HEAD), rest)
                finally:
                    for g in opened:
                        g.close()

    def report(self):
        if self.machos == 0:
            self.fail("no Mach-O found: is this a vmmate.app or its zip?")
        if not self.apps_seen:
            self.fail("no top-level .app found (<name>.app/Contents/Info.plist): is this a vmmate.app or its zip?")
        if self.fails:
            for m in self.fails:
                print(f"FAIL  {m}")
            print(f"NO-ROSETTA SCAN FAIL ({len(self.fails)}): {len(self.fails)} finding(s) above")
            return 1
        pe = ", ".join(f"{k} {v}" for k, v in sorted(self.pe.items())) or "none"
        print(f"NO-ROSETTA SCAN PASS: {self.machos} Mach-O files, all arm64 only ({self.fat} universal), 0 x86_64; "
              f"{len(self.apps_native)} top-level app(s) with LSRequiresNativeExecution; {self.plists} Info.plists and "
              f"{self.scripts} scripts checked; {self.thin} thin archives; {self.links} symlinks not followed; Windows PE files (run by "
              f"vmmate's own emulator, not Rosetta): {pe}")
        return 0


EXACT = {"vmmate": "controller", "envhost": "envhost", "vmmate-leader": "leader",
         "envhost.leader": "leader", "vmmate-statusbar": "statusbar",
         "vmmate-present": "presenter", "wine": "engine", "wine64": "engine",
         "wine-preloader": "engine", "wine64-preloader": "engine", "wineserver": "wineserver",
         "vmmate-server": "server", "vmmate-gpu-host": "gpuhost", "vmmate-pads": "helper",
         "vmmate-filepanel": "helper", "vmmate-volumes": "helper", "vmmate-playinput": "helper",
         "vmmate-ntlm-auth": "helper"}
ROLES = sorted(set(EXACT.values()) | {"child", "other"})


def role_of(exe):
    """The role the app's name for an executable gives it (crates/vmmate/src/maccrash.rs is_our_process,
    envhost.rs HOST_COPY, leader.rs, vmmate-display gpuproc.rs, scripts/package.sh's bundle layout)."""
    n = os.path.basename(exe)
    if n in EXACT:
        return EXACT[n]
    if n.startswith("envhost-"):
        return "leader" if n.endswith(".leader") else "envhost"
    return None


def under(path, roots):
    return any(path == r or path.startswith(r + "/") for r in roots)


def macho_slices(head):
    """Slice names of a Mach-O, arm64e told apart from arm64 (cpusubtype 2), else None."""
    m = head[:4]
    if m in THIN and len(head) >= 12:
        pairs = [struct.unpack(THIN[m] + "Ii", head[4:12])]
    elif m in FAT and macho_cpus(head) is not None:
        step = FAT[m]
        pairs = [struct.unpack(">Ii", head[8 + i * step:16 + i * step])
                 for i in range(struct.unpack(">I", head[4:8])[0])]
    else:
        return None
    return ["arm64e" if c == ARM64 and s & 0xFFFFFF == 2 else cpu_name(c) for c, s in pairs]


ZOMBIE, GONE = "(zombie)", "(exited)"


def collect():
    """The live process table: (rows, own pid). Rows: dicts pid, ppid, flags, exe ("" unknown), cmd."""
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    libc.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
    ps = subprocess.run(["/bin/ps", "-axww", "-o", "pid=,ppid=,flags=,stat=,command="], capture_output=True,
                        text=True, errors="replace", timeout=30)
    if ps.returncode != 0:
        raise ValueError(f"/bin/ps exited {ps.returncode}: {ps.stderr.strip()[:200]}")
    rows = []
    buf = ctypes.create_string_buffer(4096)
    for line in ps.stdout.splitlines():
        f = line.split(None, 4)
        if len(f) < 4:
            continue
        try:
            pid, ppid, flags = int(f[0]), int(f[1]), int(f[2], 16)
        except ValueError:
            continue
        n = libc.proc_pidpath(pid, buf, len(buf))
        exe = buf.raw[:n].decode("utf-8", "replace") if n > 0 else (ZOMBIE if f[3].startswith("Z") else "")
        if not exe and pid > 0:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                exe = GONE
            except OSError:
                pass
        rows.append({"pid": pid, "ppid": ppid, "flags": flags, "exe": exe, "cmd": f[4] if len(f) > 4 else "",
                     "slices": None})
    return rows, os.getpid()


def load_table(path):
    rows, me = [], None
    for line in open(path, errors="replace").read().splitlines():
        if line.startswith("# self "):
            me = int(line.split()[2])
            continue
        if not line.strip() or line.startswith("#"):
            continue
        f = line.split("\t", 5)
        if len(f) < 6:
            raise ValueError(f"bad table line (want 6 tab-separated fields): {line[:80]}")
        rows.append({"pid": int(f[0]), "ppid": int(f[1]), "flags": int(f[2], 16),
                     "slices": None if f[3] == "-" else [s for s in f[3].split(",") if s],
                     "exe": "" if f[4] == "-" else f[4], "cmd": f[5]})
    if me is None:
        raise ValueError("no '# self <pid>' line")
    return rows, me


def exe_slices(exe):
    try:
        with open(exe, "rb") as f:
            return macho_slices(f.read(HEAD))
    except OSError:
        return None


def case_blind(root):
    """Whether root's volume ignores case (APFS and HFS+ by default): the case-swapped path is the same file."""
    s = root.swapcase()
    try:
        return s != root and os.path.samefile(root, s)
    except OSError:
        return False


def live(roots, rows, me, require):
    """(rc, ours, skip, other translated, unknown): judge the table. rc 0 pass, 1 fail, 2 cannot judge, 3 nothing."""
    keys = []
    for r in roots:
        r = os.path.normpath(os.path.abspath(os.path.expanduser(r)))
        if not os.path.exists(r):
            print(f"NO-ROSETTA SCAN FAIL (bad root): {r} does not exist (a mistyped app or data path)")
            return 2, {}, set(), [], []
        keys.append((unicodedata.normalize("NFC", os.path.realpath(r)), case_blind(r), r))

    def key(path, blind):
        p = unicodedata.normalize("NFC", os.path.realpath(path))
        return p.casefold() if blind else p

    def own(r):
        path = r["exe"]
        if not path:
            cmd = re.sub("/+", "/", unicodedata.normalize("NFC", r["cmd"]))
            return any(cmd == k or cmd.startswith(k + "/") for real, _, given in keys for k in (real, given))
        if path in (ZOMBIE, GONE):
            return False
        return any(under(key(path, b), [k.casefold() if b else k]) for k, b, _ in keys)

    by = {r["pid"]: r for r in rows}
    if not rows or me not in by:
        print(f"NO-ROSETTA SCAN FAIL (bad table): {len(rows)} processes listed and the scan's own pid {me} "
              f"{'is not' if rows else 'cannot be'} among them")
        return 2, {}, set(), [], []
    kids = {}
    for r in rows:
        kids.setdefault(r["ppid"], []).append(r["pid"])
    skip, anc, p = set(), [], me
    while p in by and p not in skip and p > 1:
        skip.add(p)
        anc.append(p)
        p = by[p]["ppid"]
    todo = [me]
    while todo:
        p = todo.pop()
        skip.add(p)
        todo += [k for k in kids.get(p, []) if k not in skip]
    inside = [a for a in anc if a != me and own(by[a])]
    if inside:
        a = by[inside[0]]
        print(f"NO-ROSETTA SCAN FAIL (inside ours): the scan runs under {a['pid']} {a['exe'] or a['cmd'][:120]}, "
              f"a process of ours it would have to skip; run it from a Terminal the app did not start")
        return 2, {}, skip, [], []

    ours = {r["pid"]: r for r in rows if r["pid"] not in skip and own(r)}
    todo = list(ours)
    while todo:
        for k in kids.get(todo.pop(), []):
            if k not in ours and k not in skip and by[k]["exe"] not in (ZOMBIE, GONE):
                ours[k] = by[k]
                todo.append(k)
    fails, roles = [], {}
    for pid in sorted(ours):
        r = ours[pid]
        role = role_of(r["exe"]) if r["exe"] else None
        role = role or ("other" if own(r) else "child")
        roles[role] = roles.get(role, 0) + 1
        if r["slices"] is None and r["exe"]:
            r["slices"] = exe_slices(r["exe"])
        sl = ",".join(r["slices"]) if r["slices"] else "unknown"
        if r["flags"] & P_TRANSLATED:
            arch = "x86_64 under Rosetta"
            fails.append(f"under Rosetta: {pid} {role} {r['exe'] or '?'} | {r['cmd'][:160]}")
        else:
            arch = "arm64 native"
            if not r["slices"]:
                fails.append(f"binary unreadable or not a Mach-O, its slices cannot be checked: {pid} {role} "
                             f"{r['exe'] or '(executable unknown)'}")
            elif not {"arm64", "arm64e"} & set(r["slices"]):
                fails.append(f"not translated, yet its binary has no arm64 slice ({sl}): {pid} {role} {r['exe']}")
        print(f"OURS  {pid} {role}: {arch}; binary {sl}; {r['exe'] or '(executable unknown)'} | {r['cmd'][:120]}")
    rest = [r for r in rows if r["pid"] not in ours and r["pid"] not in skip]
    others = [r for r in rest if r["flags"] & P_TRANSLATED]
    unknown = [r for r in rest if not r["exe"] and r["pid"] > 0]
    zombies = sum(1 for r in rest if r["exe"] == ZOMBIE)
    gone = sum(1 for r in rest if r["exe"] == GONE)
    for r in others:
        print(f"OTHER {r['pid']}: x86_64 under Rosetta, not ours; {r['exe'] or '(executable unknown)'}")
    for r in unknown:
        fails.append(f"executable unknown (proc_pidpath failed), cannot tell whether it is ours: {r['pid']}")
    print(f"SKIP  {len(skip)} processes of the scan itself (pid {me}, its parents and its children); "
          f"{zombies} zombies (run no code); {gone} exited between ps and the path lookup")
    for m in fails:
        print(f"FAIL  {m}")
    summary = ", ".join(f"{k} {v}" for k, v in sorted(roles.items()))
    if fails:
        print(f"NO-ROSETTA SCAN FAIL ({len(fails)}): {len(fails)} finding(s) above; {len(ours)} processes of ours")
        return 1, ours, skip, others, unknown
    if not ours:
        print(f"NO-ROSETTA SCAN FAIL (nothing to check): no vmmate process is running under "
              f"{' or '.join(k for k, _, _ in keys)} (start the app and an app in it first)")
        return 3, ours, skip, others, unknown
    missing = [x for x in require if x not in roles]
    if missing:
        print(f"NO-ROSETTA SCAN FAIL (nothing to check): no {', '.join(missing)} process of ours is running "
              f"(running: {summary}; an app opened from a quarantined download runs translocated, outside its root: "
              f"move it to Applications first)")
        return 3, ours, skip, others, unknown
    print(f"NO-ROSETTA SCAN PASS: {len(ours)} processes of ours running, 0 under Rosetta ({summary}; "
          f"{len(others)} other processes on this Mac are translated; not ours, listed above)")
    return 0, ours, skip, others, unknown


def record(path, rows, me, ours, skip, others, unknown):
    """Our rows in full; the scan's own tree, translated and unknown processes without their command lines
    (another app's command line can hold a secret); every other process left out."""
    keep = set(ours) | skip | {r["pid"] for r in others + unknown}
    with open(path, "w") as f:
        f.write(f"# self {me}\n")
        for r in rows:
            if r["pid"] not in keep:
                continue
            sl = ",".join(r["slices"]) if r["slices"] else "-"
            cmd = r["cmd"].replace(chr(9), " ") if r["pid"] in ours or r["pid"] == me else "-"
            f.write(f"{r['pid']}\t{r['ppid']}\t{r['flags']:x}\t{sl}\t{r['exe'] or '-'}\t{cmd}\n")


def live_main(args):
    opts = {}
    for o in ("--require", "--record", "--table"):
        if o in args:
            i = args.index(o)
            if i + 1 >= len(args):
                usage()
            opts[o] = args[i + 1]
            args = args[:i] + args[i + 2:]
    if not args or any(a.startswith("--") for a in args):
        usage()
    require = [x for x in opts.get("--require", "").split(",") if x]
    bad = [x for x in require if x not in ROLES]
    if bad:
        print(f"no-rosetta-scan.sh: unknown role {', '.join(bad)} (roles: {', '.join(ROLES)})", file=sys.stderr)
        return 2
    try:
        if "--table" in opts:
            rows, me = load_table(opts["--table"])
        elif sys.platform != "darwin":
            print("no-rosetta-scan.sh: --live reads macOS processes (use --table <file> elsewhere)", file=sys.stderr)
            return 2
        else:
            rows, me = collect()
    except (OSError, ValueError, subprocess.SubprocessError, AttributeError) as e:
        print(f"no-rosetta-scan.sh: cannot read the process table: {e}", file=sys.stderr)
        return 2
    rc, ours, skip, others, unknown = live(args, rows, me, require)
    if "--record" in opts:
        record(opts["--record"], rows, me, ours, skip, others, unknown)
    return rc


def main(argv):
    if not argv:
        usage()
    if argv[0] == "--live":
        return live_main(argv[1:])
    if len(argv) != 1:
        usage()
    target = argv[0]
    s = Scan()
    try:
        if os.path.isdir(target):
            s.dir(target)
        elif os.path.isfile(target) and zipfile.is_zipfile(target):
            s.zip(target)
        else:
            print(f"no-rosetta-scan.sh: {target} is neither a directory nor a zip", file=sys.stderr)
            return 2
    except (OSError, zipfile.BadZipFile, RuntimeError, NotImplementedError) as e:
        print(f"no-rosetta-scan.sh: cannot read {target}: {e}", file=sys.stderr)
        return 2
    return s.report()


sys.exit(main(sys.argv[1:]))
PY
