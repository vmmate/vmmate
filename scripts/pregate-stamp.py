#!/usr/bin/env python3 -I
"""pregate-stamp.py: the PREGATE PASS stamp. A cloud lane's scripts/linux-pregate.sh writes one
when it passes; scripts/check.sh --fast, --precheck and --static then skip the gates it proves on Linux, so the Mac
does not run them a second time. The merge gate (check.sh with no mode) never reads a stamp.

The stamp is a commit under refs/pregate/<tree>, where <tree> is the git tree the pregate ran on (HEAD^{tree}
of a clean checkout). The commit's own tree is that tree, so a stamp cannot name another tree by accident, and
its message holds the record: the commit the run started from, branch, time, host, toolchain, the sha256 of
linux-pregate.sh, this file and check.sh, the Python version, every gate that passed and every named skip, the
check.sh gates those passes prove, and a sha256 digest of all of it (a hand edit that does not recompute it is refused; the digest
is a checksum against accidents, not a signature). Why a ref: it costs the lane branch nothing (no commit on
it, no file in the tree, nothing a train merges), it is looked up by tree hash in one fetch, and it is per tree,
so lanes never contend for it the way they would for one shared refs/notes/pregate (notes also attach to
commits, and a rebase that keeps the tree would lose them). origin's default refspec never fetches it.
A re-stamp of the same tree is a child of the old stamp, so pushing it is a fast-forward (never a force push).

  pregate-stamp.py write --tree T --commit C --static-log F [--wall S] [--push] <stream outputs...>
                                   linux-pregate.sh after PREGATE PASS: refs/pregate/T (no stamp, and why, when the
                                   checkout is dirty or HEAD's tree is no longer T)
  pregate-stamp.py check --mode fast|precheck|static
                                   check.sh: the gates a valid stamp for this tree proves in that mode, one per
                                   line on stdout; INFO lines (the plan, or why no stamp is used) on stderr
  pregate-stamp.py show [rev]      the stamp of rev's tree (default HEAD)
  pregate-stamp.py prune --days N  delete this clone's stamps older than N days (never origin's)
  pregate-stamp.py --selftest
Only linux-pregate.sh pushes a stamp (PREGATE_PUSH_STAMP=1, after PREGATE PASS): never by hand.

check: the working tree must be clean (git status, untracked files included), refs/pregate/<HEAD^{tree}> must
exist (fetched from origin in at most 20 s when missing; VMMATE_PREGATE_FETCH=0 never fetches), its commit's tree
and its tree line must be HEAD's tree, the digest must match, and rustc, clippy and rustfmt must report the same
versions here. Each refusal is one line saying why, and then nothing is skipped. A gate is proven only when the
stamp's passes derive it through PROVES or STATIC_PROVES (below) and the stamp also claims it; a claim nothing
derives is ignored with a line. A gate whose command runs Python (check.sh's line names python or a .py file, or
runs a shell script that calls python3) is proven only when this python3 has the stamp's major.minor version.
VMMATE_PREGATE_STAMP=0 (check.sh) turns stamps off.
"""
import calendar
import hashlib
import os
import platform
import re
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REF = "refs/pregate/"
MAGIC = "vmmate-pregate-stamp v2"
SUBJECT = "pregate stamp v2"
SCRIPTS = ("scripts/linux-pregate.sh", "scripts/pregate-stamp.py", "scripts/check.sh")
STATIC = "check.sh --static: "
DARWIN = " (aarch64-apple-darwin)"
A64, EC, I686, X64 = "aarch64-pc-windows-gnullvm", "arm64ec-pc-windows-msvc", "i686-pc-windows-gnu", "x86_64-pc-windows-gnu"

# Static gates whose Linux run is not the Mac's: never proven by a stamp (each runs on the Mac as before).
STATIC_MAC = {
    "engine entitlements": "plutil -lint on the Mac, Python's plistlib elsewhere",
    "engine scripts syntax": "bash -n under the Mac's bash, which is not Linux's",
    "engine patch series selftest (lane glue arm64-only)": "patch-series.sh under the Mac's bash 3.2, which runs it for the builds",
    "sign-engine selftest (dry run)": "Mach-O signing tools on the Mac",
    "env scrub (no secret reaches a detach.sh/with-lock.sh/queue-runner job; fail-safe)":
        "drives detach.sh and with-lock.sh, whose lock-lib.sh takes BSD stat, date and sysctl branches on the Mac",
    "engine patch series": "git apply --check under GNU patch, patch -F0 under the Mac's BSD patch, and each host "
                           "applies with its own patch",
    "source drop LGPL glue rule": "its hostile-archive cases branch on GNU tar here and bsdtar on the Mac",
    "whole-app source archive selftest (pins, carried paths, hostile archives)":
        "its build proof uses sandbox-exec, which only the Mac has",
    "one data home (no script starts a second ~/.vmmate)":
        "drives with-lock.sh, whose lock-lib.sh takes BSD branches on the Mac, under the Mac's bash 3.2",
    "dxbc opcodes generated": "reads the Mac's TPF header ($TPF), absent on Linux",
    "pregate stamp selftest (written, honoured, refused)": "drives the host's git, which the Mac's stamp check uses",
    "pgo profile provenance (profiles/pgo)": "the profile is for aarch64-apple-darwin builds: the Mac's rustc LLVM decides use or off",
    "feed upload selftest (URL, immutable zip+read-back, feed-only renewal, guards)":
        "runs feed-upload-r2.sh under the Mac's bash 3.2 and checks macOS target-dir and private-copy semantics",
    "release package policy fixtures":
        "exercises macOS private filesystem, flock, and symlink/durability semantics for release state and staging",
    "release notary resume & recovery-image no-leak selftest":
        "runs extracted package.sh and test-recovery-image.sh helpers under the Mac's bash 3.2 and BSD grep",
    "build parts selftest (a failed, killed or missing build step fails the round)":
        "runs check.sh's parallel build phase under the Mac's bash 3.2 and BSD ps, pgrep, mktemp and sed",
    "ntmem relink rule self-test": "a shell script (shasum, mktemp) under the Mac's bash and BSD tools",
    "no-Rosetta scan selftest (fixtures: Mach-O slices, archives, plists, scripts, zip, live)":
        "a shell script under the Mac's bash 3.2 and BSD cp, find, sed and mktemp",
    "FFmpeg subset licence gate": "awk and grep -o over LICENSE.md: the Mac's BSD awk and grep",
    "macos floor: engine/macos-floor.sh = cli.rs": "sed under bash -c: the Mac's BSD sed and bash",
    "macos floor: engine/media build scripts source it": "find and grep under bash -c: the Mac's BSD tools and bash",
    "no variable as a server error name": "grep -E under bash -c: the Mac's BSD grep",
    "notices table": "a shell script under the Mac's bash and BSD mktemp",
    "engine stamp self-test": "drives the host's git and patch-series.sh under the Mac's bash 3.2 with Darwin semantics",
    "engine Mach-O load paths and deployment target": "checks the Darwin release gate and path confinement on the Mac's filesystem",
    "engine dependency copy and search-path isolation": "exercises arm64 build staging with the Mac's bash and install",
    "package integrity self-test": "drives the host's git, symlinks, directory/ZIP modes, and APFS file/case-alias semantics",
    "gpu gate deadline selftest (a slow step that prints passes, a silent one is hung)":
        "a shell script under the Mac's bash 3.2 and BSD wc and mktemp; gpu_run runs only in the Mac's GPU gates",
    "updater e2e selftest (harness path follows CARGO_TARGET_DIR)": "a shell script under the Mac's bash and BSD "
                                                                   "mktemp",
    "build flags (LTO crate types, arm64 Windows target features)": "BLD1, not yet shown equal on Linux",
    "build flags self-test": "BLD1, not yet shown equal on Linux",
    "arm64ec bridges self-test (exit thunks of compiler-made C runtime calls)": "not yet shown equal on Linux",
    "private C runtime probe self-test": "not yet shown equal on Linux",
    "macho_insn self-test (crypto instruction counter for the bundled GnuTLS/nettle)":
        "BLD1, not yet shown equal on Linux",
    "public export selftest (list, scans, strip)":
        "private-repo export selftest (uses the Mac's git and filesystem semantics)",
    "engine source pin (one tarball, one sha256)":
        "a shell script (sed, shasum) under the Mac's bash 3.2 and BSD tools",
}
# Static gates a Linux PASS proves (an allow list; the selftest puts every check.sh sgate in exactly one
# of STATIC_PROVES and STATIC_MAC, so a new sgate runs on the Mac until someone classifies it). All but fmt run
# Python, so they are proven only for the stamp's Python major.minor.
STATIC_PROVES = frozenset((
    "fmt", "ffi header", "brand names (no old product name in any spelling)", "compat database",
    "public compatibility list selftest", "public compatibility list", "vkdrv registry facts up to date", 'games scorecard (card rules, no "1% low" in the lists)',
    "games lists in step with the results", "release claims (claims-rules.md: drafts, known-gaps table, privacy hosts)",
    "gpu test guards self-test", "gpu test guards", "d3d generated", "d3d retval guards generated", "d3d9 generated",
    "text tables up to date", "urlbroker punctuation table up to date", "vkrec tables and winevulkan glue up to date",
    "engine change notices up to date",
    "nt pins", "licence texts", "notice texts table", "wine protocol = vmmate-server", "test summary checker",
    "d3d-wine-tests selftest (executor skips fail on the engine)",
    "d3d-native-fs-test selftest (native log and fallback guards)",
    "customer-path sim selftest (storestate path follows CARGO_TARGET_DIR)", "check-times selftest",
    "bench-guard selftest (noise classes, ABBA, reruns, CI, verdict)", "affected crates selftest",
    "compat-v1 selftest (panel, resume)", "customer-path selftest (scoring, probes, config)",
    "agent recipe checker selftest (docs/agents/recipe-v1.md)", "compat-v1 panel file",
    "workflow files: allow list, workflow_dispatch only",
    "engine-probes --only names (unknown names exit 2 before the run; every caller's names known)",
    "switch plumbing (every engine-side switch forwarded, set, allowed or a known miss)",
    "private text in the carried source (names, home paths, keys)",
    "wine.inf time self-test",
))
# clippy host on the Mac also lints vmmate-gdi's tests/oracle.rs (cfg(wine_oracle): host == target and the ref10 Wine
# tree), which the cross clippy for aarch64-apple-darwin never compiles: the pregate lints it on x86_64-linux too
GDI_ORACLE_CLIPPY = "clippy gdi oracle tests (x86_64-linux)"


def _proves():
    """check.sh gate -> (phase, the linux-pregate.sh gates whose PASSes together prove it). Only gates whose pregate run is
    the same command (the Mac's own target, or a non-host target with the same flags) on platform-neutral code."""
    p = {"clippy host": ("build", "clippy host" + DARWIN, GDI_ORACLE_CLIPPY)}
    for g in ("clippy controller dev features", "clippy display gpu",
              "clippy present test-hooks", "clippy statusbar"):
        p[g] = ("build", g + DARWIN)
    for t in (X64, I686):
        p["clippy " + t] = ("build", "clippy " + t)
        p["clippy mci " + t] = ("build", "clippy mci " + t)
    for short, pkg in (("svchost", "vmmate-svchost"), ("playinput", "vmmate-playinput"), ("desktop", "vmmate-desktop"),
                       ("coremsg", "vmmate-coremsg"), ("uianimation", "vmmate-uianimation"), ("dcomp", "vmmate-dcomp")):
        p["clippy " + short] = ("build", "clippy " + pkg)
    for g in ("clippy d3d", "clippy d3d i686", "clippy " + A64, "clippy d3d aarch64", "clippy d3d arm64ec",
              "clippy vkrec arm64ec"):
        p[g] = ("build", g)
    # not i686: vmmate-modrt's build.rs sets vmmate_sjlj_eh for the Mac's SJLJ mingw only, so the
    # modules' i686 clippy checks other code on Ubuntu's DWARF mingw
    for t in (A64, EC):
        for m in ("modrt+version", "dsound+dsmix", "text+gdi32", "marta+ndrtl+msiref+cosec", "sppc", "appx"):
            p["clippy %s %s" % (m, t)] = ("build", "clippy %s %s" % (m, t))
    for t in (A64, EC):
        p["clippy crt+ucrtbase+msvcrt " + t] = ("build", "clippy crt+ucrtbase+msvcrt " + t)
    for t in (A64, EC, X64):
        p["clippy offreg " + t] = ("build", "clippy offreg " + t)
    for g in ("test-par selftest (deadline, process groups, watchdog)",
              "flaky-retry selftest (quarantine: one retry alone, never a skip)",
              "PE import tables self-test",
              "mac crash reports selftest",
              "d3d-bench selftest",
              "d3d12-gate selftest (PNG decode, outcome, gate verdict)",
              "gpudump selftest (frame dump arm, collect without links, D3D12 vs D3D11 pass diff)",
              "d3d_evidence selftest (nyi, refusal classes, hostile logs, internal table)",
              "cpu-bench selftest",
              "perf-cliff selftest (sample attribution, PE symbols, live NT counters)",
              "base-pro selftest",
              "launchers selftest (classifier, PNG decode, results redaction)",
              "wine-share selftest (module ownership, blocked-thread rules)",
              "mem-floor selftest",
              "gameplay selftest (phases, idle/play compare, play ratio only when both runtimes got the input)",
              "scoreboard selftest (frame files)",
              "job registry (jobs.py: lock slots, deadlines, reap)",
              "build-module selftest",
              "docs copy (tester docs quote copy.rs and the CLI help verbatim)"):
        p[g] = ("run", g)
    return p


PROVES = _proves()
MODES = {"static": ("static",), "precheck": ("static", "build"), "fast": ("static", "build", "run")}


def git(*args, check=True, cwd=None, env=None, timeout=None, stdin=None):
    r = subprocess.run(["git"] + list(args), cwd=cwd or ROOT, capture_output=True, text=True, env=env,
                       timeout=timeout, input=stdin)
    if check and r.returncode != 0:
        raise RuntimeError("git %s: %s" % (" ".join(args), r.stderr.strip()))
    return r.stdout


def info(msg):
    print("INFO  pregate stamp: " + msg, file=sys.stderr)


def head_tree(cwd=None):
    return git("rev-parse", "HEAD^{tree}", cwd=cwd).strip()


def dirty(cwd=None):
    return [l for l in git("status", "--porcelain", "--untracked-files=all", cwd=cwd).splitlines() if l.strip()]


def sha256_blob(tree, path, cwd=None):
    r = subprocess.run(["git", "cat-file", "blob", "%s:%s" % (tree, path)], cwd=cwd or ROOT, capture_output=True)
    return hashlib.sha256(r.stdout).hexdigest() if r.returncode == 0 else "missing"


def toolchain():
    out = []
    for cmd in (["rustc", "--version"], ["cargo", "clippy", "--version"], ["rustfmt", "--version"]):
        try:
            r = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
            out.append(r.stdout.strip() if r.returncode == 0 else "%s: missing" % cmd[-2])
        except (OSError, subprocess.TimeoutExpired):
            out.append("%s: missing" % cmd[-2])
    return out


def python_version():
    return "%d.%d.%d" % sys.version_info[:3]


def python_gates(cwd=None):
    """The check.sh gates of this checkout whose command runs Python: its line names python or a .py file, or runs
    a shell script (scripts/... or engine/...) that calls python3."""
    root = cwd or ROOT
    with open(os.path.join(root, "scripts", "check.sh"), errors="replace") as f:
        text = f.read()
    out = set()
    for m in GATE_LINE.finditer(text):
        name, cmd = re.sub(r"\\(.)", r"\1", m.group(1)), m.group(2)
        py = "python" in cmd or ".py" in cmd
        for sh in re.findall(r"(?:scripts|engine)/[\w./-]+\.sh", cmd):
            try:
                with open(os.path.join(root, sh), errors="replace") as f:
                    py = py or "python3" in f.read()
            except OSError:
                py = True
        if py:
            out.add(name)
    return out


def static_gates(cwd=None):
    """Every check.sh static gate (sgate) of this checkout, by name."""
    with open(os.path.join(cwd or ROOT, "scripts", "check.sh"), errors="replace") as f:
        return [re.sub(r"\\(.)", r"\1", n) for n in re.findall(r'\bsgate\s+"((?:[^"\\]|\\.)*)"', f.read())]


GATE_LINE = re.compile(r'\b(?:sgate|gate|rgate|tgate|gpu_gate)\s+"((?:[^"\\]|\\.)*)"\s+(.*)$', re.M)


def digest(body_lines):
    return "sha256:" + hashlib.sha256((MAGIC + "\n" + "\n".join(body_lines) + "\n").encode()).hexdigest()


GATE = re.compile(r"^(PASS|SKIP)  (.+?)(?: \(\d+ s(?:;[^)]*)?\))?$")
STATIC_PASS = re.compile(r"^PASS  (.+?)(?: \(quarantined test passed alone on retry\))?$")


def parse_streams(texts, static_log):
    """(passes, skips) from linux-pregate.sh's stream outputs and its check.sh --static log; only lines at column
    0 (the indented lines under a gate are its details)."""
    passes, skips = [], []
    for text in texts:
        for line in text.splitlines():
            m = GATE.match(line.rstrip())
            if not m:
                continue
            (passes if m.group(1) == "PASS" else skips).append(m.group(2))
    for line in static_log.splitlines():
        if "(pregate stamp" in line:
            raise ValueError("the check.sh --static log skipped a gate on a stamp: " + line.strip())
        m = STATIC_PASS.match(line.rstrip())
        if m:
            passes.append(STATIC + m.group(1))
    return sorted(set(passes)), sorted(set(skips))


def derive(passes):
    """check.sh gate -> (phase, proof) for every gate these passes prove."""
    have, out = set(passes), {}
    for g, (phase, *needs) in PROVES.items():
        if all(n in have for n in needs):
            out[g] = (phase, " + ".join(needs))
    for p in passes:
        if p.startswith(STATIC) and p[len(STATIC):] in STATIC_PROVES:
            out[p[len(STATIC):]] = ("static", p)
    return out


def make_message(tree, commit, branch, wall, passes, skips, cwd=None, python=None):
    body = ["tree " + tree, "commit " + commit, "branch " + branch,
            "time " + time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "host %s %s %s %d CPUs" % (socket.gethostname(), platform.system(), platform.machine(), os.cpu_count() or 0),
            "wall %s" % wall]
    body += ["toolchain " + t for t in toolchain()]
    body += ["python " + (python or python_version())]
    body += ["script %s %s" % (sha256_blob(tree, s, cwd), s) for s in SCRIPTS]
    body += ["pass " + p for p in passes]
    body += ["skip " + s for s in skips]
    body += ["proves " + g for g in sorted(derive(passes))]
    return body, "%s: PREGATE PASS on tree %s (%d passes)\n\n%s\ndigest %s\n" % (
        SUBJECT, tree[:12], len(passes), "\n".join(body), digest(body))


def parse_message(msg):
    """(fields, body lines, digest); fields maps a key to its list of values. Lines after the digest are ignored."""
    lines = msg.splitlines()
    if not lines or not lines[0].startswith(SUBJECT + ":"):
        raise ValueError("not a %s message" % SUBJECT)
    body, dg = [], None
    for line in lines[2:]:
        if line.startswith("digest "):
            dg = line[len("digest "):].strip()
            break
        body.append(line)
    if dg is None:
        raise ValueError("no digest line")
    fields = {}
    for line in body:
        k, _, v = line.partition(" ")
        fields.setdefault(k, []).append(v)
    return fields, body, dg


def fetch(tree, cwd=None, timeout=20):
    """Fetches refs/pregate/<tree> alone (no FETCH_HEAD, no auto gc, no tags); None, or why not. On a timeout the
    whole process group goes (git's remote helper included)."""
    if os.environ.get("VMMATE_PREGATE_FETCH", "1") == "0":
        return "not fetched (VMMATE_PREGATE_FETCH=0)"
    if "origin" not in git("remote", cwd=cwd, check=False).split():
        return "no origin remote"
    env = dict(os.environ, GIT_TERMINAL_PROMPT="0")
    p = subprocess.Popen(["git", "-c", "gc.auto=0", "fetch", "--no-write-fetch-head", "--no-tags", "--quiet", "origin",
                          "+%s%s:%s%s" % (REF, tree, REF, tree)], cwd=cwd or ROOT, env=env, text=True,
                         stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    try:
        _, err = p.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(p.pid, 9)
        except OSError:
            pass
        p.communicate()
        return "fetch from origin timed out after %d s" % timeout
    if p.returncode == 0:
        return None
    err = " ".join(l.strip() for l in err.splitlines() if l.strip())
    if "couldn't find remote ref" in err:
        return "not on origin either"
    return "fetch from origin failed (exit %d): %s" % (p.returncode, err[:300] or "no message")


def resolve(tree, cwd=None):
    sha = git("rev-parse", "--verify", "-q", REF + tree + "^{commit}", cwd=cwd, check=False).strip()
    return sha or None


def validate(tree, cwd=None, local_toolchain=None, local_python=None):
    """(proven gates {gate: (phase, proof)}, fields, notes) of the stamp for tree; raises ValueError with the
    reason when there is none or it is refused."""
    sha = resolve(tree, cwd)
    if not sha:
        why = fetch(tree, cwd)
        sha = resolve(tree, cwd)
        if not sha:
            raise ValueError("no stamp for tree %s (%s): a cloud lane's scripts/linux-pregate.sh with "
                             "PREGATE_PUSH_STAMP=1 writes and pushes one" % (tree[:12], why))
    stree = git("rev-parse", sha + "^{tree}", cwd=cwd).strip()
    if stree != tree:
        raise ValueError("%s%s points at a commit of tree %s, not this tree" % (REF, tree[:12], stree[:12]))
    fields, body, dg = parse_message(git("cat-file", "commit", sha, cwd=cwd).partition("\n\n")[2])
    if dg != digest(body):
        raise ValueError("refused: the stamp's digest does not match its contents (hand-edited or damaged)")
    if fields.get("tree") != [tree]:
        raise ValueError("refused: the stamp names tree %s" % ",".join(fields.get("tree", ["none"])))
    tc = local_toolchain if local_toolchain is not None else toolchain()
    if fields.get("toolchain") != tc:
        raise ValueError("refused: toolchain differs (stamp: %s; here: %s)"
                         % ("; ".join(fields.get("toolchain", [])), "; ".join(tc)))
    derived = derive(fields.get("pass", []))
    claimed = set(fields.get("proves", []))
    notes = ["stamp claims '%s', which nothing it passed proves under this check.sh: ignored" % g
             for g in sorted(claimed - set(derived))]
    for g in sorted(set(derived) - claimed):
        notes.append("'%s' is not claimed by the stamp: not skipped" % g)
        derived.pop(g)
    for p in fields.get("pass", []):
        g = p[len(STATIC):] if p.startswith(STATIC) else None
        if g in STATIC_MAC:
            notes.append("'%s' passed on Linux but runs here (%s)" % (g, STATIC_MAC[g]))
        elif g is not None and g not in STATIC_PROVES:
            notes.append("'%s' passed on Linux but is in neither STATIC_PROVES nor STATIC_MAC: runs here" % g)
    theirs = (fields.get("python") or ["none"])[0]
    here = local_python or python_version()
    if theirs.split(".")[:2] != here.split(".")[:2]:
        py = sorted(set(derived) & python_gates(cwd))
        for g in py:
            derived.pop(g)
        if py:
            notes.append("Python %s on Linux, %s here: the %d gates that run Python run here" % (theirs, here, len(py)))
    return derived, fields, notes


def cmd_check(mode, cwd=None, local_toolchain=None, local_python=None):
    if mode not in MODES:
        info("none used: check.sh mode '%s' never honours a stamp (only --fast, --precheck and --static)" % mode)
        return []
    try:
        d = dirty(cwd)
        if d:
            info("none used: the working tree differs from HEAD in %d paths (%s%s); a stamp names a committed tree "
                 "only" % (len(d), ", ".join(x[3:] for x in d[:3]), ", ..." if len(d) > 3 else ""))
            return []
        tree = head_tree(cwd)
        proven, fields, notes = validate(tree, cwd, local_toolchain, local_python)
    except ValueError as e:
        info("none used: %s" % e)
        return []
    except (RuntimeError, OSError, IndexError, KeyError, subprocess.SubprocessError) as e:
        info("none used: the stamp could not be read (%s: %s)" % (type(e).__name__, str(e).splitlines()[0] if str(e)
                                                                    else "no message"))
        return []
    when = (fields.get("time") or ["?"])[0]
    age = ""
    try:
        age = " (%.1f h ago)" % ((time.time() - calendar.timegm(time.strptime(when, "%Y-%m-%dT%H:%M:%SZ"))) / 3600)
    except ValueError:
        pass
    plan = sorted((g, pr) for g, (ph, pr) in proven.items() if ph in MODES[mode])
    info("%s%s: PREGATE PASS at %s%s on %s, from %s on %s; %d passes, %d named skips" % (
        REF, tree[:12], when, age, (fields.get("host") or ["?"])[0], (fields.get("commit") or ["?"])[0][:10],
        (fields.get("branch") or ["?"])[0], len(fields.get("pass", [])), len(fields.get("skip", []))))
    for n in notes:
        info(n)
    info("--%s skips %d gates proven on Linux (the merge gate never does; VMMATE_PREGATE_STAMP=0 runs them):"
         % (mode, len(plan)))
    for g, pr in plan:
        print("INFO      plan: %s  <- %s" % (g, pr), file=sys.stderr)
    return [g for g, _ in plan]


def cmd_write(argv):
    a = {"--tree": None, "--commit": None, "--static-log": None, "--wall": "?", "--push": False}
    files, i = [], 0
    while i < len(argv):
        if argv[i] == "--push":
            a["--push"] = True
        elif argv[i] in a and i + 1 < len(argv):
            a[argv[i]] = argv[i + 1]
            i += 1
        else:
            files.append(argv[i])
        i += 1
    if not a["--tree"] or not a["--commit"] or not a["--static-log"]:
        print("usage: pregate-stamp.py write --tree T --commit C --static-log F [--wall S] [--push] <streams...>",
              file=sys.stderr)
        return 64
    tree = a["--tree"]
    d = dirty()
    if d:
        print("INFO  no stamp: the working tree changed while the pregate ran or was not clean (%d paths, %s)"
              % (len(d), ", ".join(x[3:] for x in d[:3])))
        return 0
    if head_tree() != tree:
        print("INFO  no stamp: HEAD's tree is no longer the one the pregate started on (%s)" % tree[:12])
        return 0
    texts = [open(f, errors="replace").read() for f in files]
    try:
        passes, skips = parse_streams(texts, open(a["--static-log"], errors="replace").read())
    except (OSError, ValueError) as e:
        print("INFO  no stamp: %s" % e)
        return 0
    branch = git("rev-parse", "--abbrev-ref", "HEAD").strip()
    body, msg = make_message(tree, a["--commit"], branch, a["--wall"], passes, skips)
    write_ref(tree, msg)
    n = sum(1 for l in body if l.startswith("proves "))
    print("INFO  stamp %s%s: %d passes, %d named skips, proves %d check.sh gates (Python %s)"
          % (REF, tree[:12], len(passes), len(skips), n, python_version()))
    if not a["--push"]:
        print("INFO  stamp not pushed: PREGATE_PUSH_STAMP=1 makes linux-pregate.sh push it after PREGATE PASS")
        return 0
    rc = push(tree)
    if rc != 0:
        print("INFO  stamp %s%s is written here, but the push to origin failed (exit %d)" % (REF, tree[:12], rc))
    return 0


def write_ref(tree, msg, cwd=None):
    if not resolve(tree, cwd):
        fetch(tree, cwd)
    prev = resolve(tree, cwd)
    args = ["commit-tree", tree] + (["-p", prev] if prev else [])
    sha = git(*args, cwd=cwd, stdin=msg).strip()
    git("update-ref", REF + tree, sha, prev or "0" * 40, cwd=cwd)
    return sha


def prune(days, cwd=None, now=None):
    """Deletes this clone's stamps whose commit is older than days (never origin's); returns how many."""
    cut = (now or time.time()) - days * 86400
    n = 0
    for line in git("for-each-ref", "--format=%(refname) %(objectname) %(committerdate:unix)", REF, cwd=cwd).splitlines():
        ref, sha, when = line.split()
        if int(when) < cut:
            git("update-ref", "-d", ref, sha, cwd=cwd)
            n += 1
    return n


def push(tree, cwd=None):
    r = subprocess.run(["git", "push", "--quiet", "origin", "%s%s:%s%s" % (REF, tree, REF, tree)], cwd=cwd or ROOT,
                       env=dict(os.environ, GIT_TERMINAL_PROMPT="0"), timeout=120)
    if r.returncode == 0:
        print("INFO  pushed %s%s to origin" % (REF, tree))
    return r.returncode


def selftest():
    import shutil
    real_tc = ["rustc 1.0.0 (t)", "clippy 0.1.0 (t)", "rustfmt 1.0.0 (t)"]
    t = tempfile.mkdtemp(prefix="pregate-stamp-")
    try:
        def run(*a, cwd=t):
            subprocess.run(list(a), cwd=cwd, check=True, capture_output=True)

        run("git", "init", "-q", "-b", "main")
        run("git", "config", "user.name", "selftest")
        run("git", "config", "user.email", "selftest@example.invalid")
        run("git", "config", "status.showUntrackedFiles", "no")
        os.makedirs(os.path.join(t, "scripts"))
        for s in SCRIPTS:
            with open(os.path.join(t, s), "w") as f:
                f.write("# %s v1\n" % s)
        # this tree's check.sh: which gates run Python (python_gates reads it)
        with open(os.path.join(t, "scripts", "check.sh"), "a") as f:
            f.write('sgate "fmt" cargo fmt --all --check\nsgate "licence texts" python3 -I scripts/check-licences.py\n'
                    'sgate "notices table" scripts/notices.sh\nsgate "switch plumbing (every engine-side switch '
                    'forwarded, set, allowed or a known miss)" python3 -I scripts/switch-plumbing.py gate\n'
                    'rgate "docs copy (tester docs quote copy.rs and the CLI help verbatim)" '
                    'python3 -I scripts/docs-copy-check.py --selftest\n'
                    'for t in a b; do\n  gate "clippy $t" cargo clippy --target "$t"\ndone\n')
        with open(os.path.join(t, "scripts", "notices.sh"), "w") as f:
            f.write("#!/bin/sh\npython3 -I - <<'PY'\nPY\n")
        run("git", "add", "-A")
        run("git", "commit", "-q", "-m", "one")
        tree = head_tree(t)
        streams = ["PASS  check.sh --static (61 s)\n      SKIP  dxbc opcodes generated\n"
                   "PASS  docs copy (tester docs quote copy.rs and the CLI help verbatim) (19 s)\n",
                   "PASS  clippy host (aarch64-apple-darwin) (174 s)\nPASS  tests portable crates (300 s)\n"
                   "SKIP  darwin stage: something\nPASS  %s (40 s)\n" % GDI_ORACLE_CLIPPY,
                   "PASS  clippy d3d (11 s)\nFAIL  clippy d3d i686 (3 s)\nPASS  clippy text+gdi32 %s (2 s)\n"
                   "PASS  clippy text+gdi32 %s (2 s)\n" % (I686, A64)]
        static_log = ("PASS  fmt\nPASS  licence texts\n"
                      "PASS  switch plumbing (every engine-side switch forwarded, set, allowed or a known miss)\n"
                      "PASS  engine entitlements\nPASS  engine patch series\n"
                      "PASS  source drop LGPL glue rule\nPASS  a new static gate nobody classified\n"
                      "SKIP  something else\nFAIL  gpu test guards\n")
        passes, skips = parse_streams(streams, static_log)
        assert "clippy host" + DARWIN in passes and STATIC + "fmt" in passes and "clippy d3d i686" not in passes, passes
        assert STATIC + "gpu test guards" not in passes and "darwin stage: something" in skips, (passes, skips)
        try:
            parse_streams([], "SKIP  fmt (pregate stamp abc: proven on Linux)\n")
            raise AssertionError("a stamp-skipped static gate was recorded")
        except ValueError:
            pass

        def stamp(passes=passes, edit=None, redigest=False, python="3.12.3", cwd=t, msg=None):
            body, m = make_message(tree, git("rev-parse", "HEAD", cwd=t).strip(), "lane/x", 99, passes, skips,
                                   cwd=t, python=python)
            if edit:
                old = m.rsplit("digest ", 1)[1].strip()
                body = [edit(l) for l in body]
                m = "%s: PREGATE PASS on tree %s (x)\n\n%s\ndigest %s\n" % (
                    SUBJECT, tree[:12], "\n".join(body), digest(body) if redigest else old)
            return write_ref(tree, msg or m, cwd=cwd)

        def check(mode="fast", tc=None, py="3.12.9", cwd=t):
            return cmd_check(mode, cwd=cwd, local_toolchain=tc or real_tc, local_python=py)

        old_tc = globals()["toolchain"]
        globals()["toolchain"] = lambda: real_tc
        os.environ["VMMATE_PREGATE_FETCH"] = "0"
        try:
            assert check() == [], "no stamp yet"
            stamp()
            got = check()
            want = sorted(["clippy host", "clippy d3d", "clippy text+gdi32 " + A64, "fmt", "licence texts",
                           "switch plumbing (every engine-side switch forwarded, set, allowed or a known miss)",
                           "docs copy (tester docs quote copy.rs and the CLI help verbatim)"])
            assert got == want, got
            assert "engine entitlements" not in got and "engine patch series" not in got, "a Mac-only static gate (H1)"
            assert "source drop LGPL glue rule" not in got, "a Mac-only static gate (M1)"
            assert "a new static gate nobody classified" not in got, "an unclassified static gate was proven (M1)"
            assert "clippy text+gdi32 " + I686 not in got, "an i686 module clippy was proven (M2)"
            assert "clippy d3d i686" not in got and "gpu test guards" not in got, "a failed gate was proven"
            assert check("static") == sorted(["fmt", "licence texts",
                                              "switch plumbing (every engine-side switch forwarded, set, allowed or a known miss)"]), check("static")
            assert check("precheck") == sorted(g for g in want if not g.startswith("docs copy")), check("precheck")
            assert check("full") == [] and check("") == [], "the merge gate honoured a stamp"
            assert check(tc=["rustc 2.0.0 (t)"] + real_tc[1:]) == [], "a different toolchain was honoured"
            # another Python major.minor (M3): the Python gates run, the others are still proven
            got = check(py="3.15.1")
            assert got == sorted(["clippy host", "clippy d3d", "clippy text+gdi32 " + A64, "fmt"]), got
            assert python_gates(t) >= {"licence texts", "notices table",
                                       "switch plumbing (every engine-side switch forwarded, set, allowed or a known miss)",
                                       "docs copy (tester docs quote copy.rs and the CLI help verbatim)"} and "fmt" not in python_gates(t)
            assert "clippy a" not in python_gates(t), python_gates(t)
            # clippy host needs both its darwin clippy and the gdi oracle clippy
            stamp([p for p in passes if p != GDI_ORACLE_CLIPPY])
            assert "clippy host" not in check() and "clippy d3d" in check(), check()
            # missing gate: a stamp without clippy d3d's pass does not skip it
            stamp([p for p in passes if p != "clippy d3d"])
            assert "clippy d3d" not in check() and "clippy host" in check(), check()
            # hand-edited: one pass changed, the digest left as it was
            stamp(edit=lambda l: "pass clippy d3d i686" if l == "pass clippy d3d" else l)
            assert check() == [], "a hand-edited stamp was honoured"
            # a stamp that claims another Python, digest recomputed: Python gates run here
            stamp(edit=lambda l: "python 3.9.6" if l.startswith("python ") else l, redigest=True)
            assert "licence texts" not in check() and "fmt" in check(), check()
            # a gate this check.sh does not know: ignored with a line, the rest still proven
            stamp(edit=lambda l: "proves no such gate" if l == "proves fmt" else l, redigest=True)
            got = check()
            assert "no such gate" not in got and "fmt" not in got and "clippy host" in got, got
            # a claim for a gate it did not pass is not honoured either
            stamp(edit=lambda l: "proves clippy d3d i686" if l == "proves clippy d3d" else l, redigest=True)
            assert "clippy d3d i686" not in check() and "clippy d3d" not in check(), check()
            # a damaged stamp (no message body): one line, no traceback (L4)
            stamp(msg="garbage")
            assert check() == [], "a damaged stamp was honoured"
            stamp()
            assert check() == want, "a re-stamp of the same tree"
            assert len(git("rev-list", REF + tree, cwd=t).split()) == 9, "a re-stamp must be a child (fast-forward)"
            # fetched from origin when missing here: no FETCH_HEAD written (L1)
            o = t + "-origin.git"
            run("git", "clone", "-q", "--bare", t, o)
            run("git", "push", "-q", o, "%s%s:%s%s" % (REF, tree, REF, tree))
            run("git", "remote", "add", "origin", o)
            git("update-ref", "-d", REF + tree, cwd=t)
            os.environ["VMMATE_PREGATE_FETCH"] = "1"
            assert check() == want, "a stamp fetched from origin"
            assert not os.path.exists(os.path.join(t, ".git", "FETCH_HEAD")), "the stamp fetch wrote FETCH_HEAD"
            git("update-ref", "-d", REF + tree, cwd=o)
            git("update-ref", "-d", REF + tree, cwd=t)
            assert fetch(tree, t) == "not on origin either", fetch(tree, t)
            run("git", "remote", "set-url", "origin", t + "-nowhere.git")
            why = fetch(tree, t)
            assert why.startswith("fetch from origin failed (exit ") and len(why) > 40, why
            os.environ["VMMATE_PREGATE_FETCH"] = "0"
            # prune: a stamp older than N days goes, a newer one stays (L2)
            stamp()
            assert prune(30, cwd=t) == 0 and resolve(tree, t), "a fresh stamp was pruned"
            assert prune(30, cwd=t, now=time.time() + 31 * 86400) == 1 and not resolve(tree, t), "an old stamp stayed"
            stamp()
            # a dirty working tree (an untracked file too, even with status.showUntrackedFiles=no) or another tree
            with open(os.path.join(t, "scripts", "new-file"), "w") as f:
                f.write("x\n")
            assert check() == [], "an untracked file was not seen (L3)"
            os.remove(os.path.join(t, "scripts", "new-file"))
            assert check() == want
            with open(os.path.join(t, "scripts", "check.sh"), "a") as f:
                f.write("# edit\n")
            assert check() == [], "a dirty tree was honoured"
            run("git", "commit", "-q", "-am", "two")
            assert check() == [], "a stamp for another tree was honoured"
            # a stamp ref that points at a commit of another tree
            git("update-ref", REF + head_tree(t), git("rev-parse", REF + tree, cwd=t).strip(), cwd=t)
            assert check() == [], "a stamp of another tree under this tree's ref was honoured"
        finally:
            globals()["toolchain"] = old_tc
            os.environ.pop("VMMATE_PREGATE_FETCH", None)
        # every PROVES entry names a check.sh gate and linux-pregate.sh gates of this checkout
        with open(os.path.join(ROOT, "scripts", "check.sh")) as f:
            chk = f.read()
        with open(os.path.join(ROOT, "scripts", "linux-pregate.sh")) as f:
            pre = f.read()

        def named(text, name, var, words):
            for w in words:
                name = name.replace(w, "$" + var)
            return ('"%s"' % name) in text

        trip = (A64, EC, I686, X64)
        pkgs = ("vmmate-svchost", "vmmate-playinput", "vmmate-desktop", "vmmate-coremsg", "vmmate-uianimation",
                "vmmate-dcomp")
        has_private = any(ln.strip() == "# private" "-begin" for ln in chk.splitlines())
        for g, (phase, *needs) in PROVES.items():
            # Tolerate PROVES names missing from check.sh only when check.sh carries no private marker
            # (a stripped public copy where private gates such as docs copy were removed).
            if has_private:
                assert named(chk, g, "t", trip), "check.sh has no gate %r" % g
            for need in needs if has_private else ():
                assert named(pre, need, "t", trip) or named(pre, need, "pkg", pkgs), "linux-pregate.sh has no gate %r" % need
        assert not [g for g in PROVES if g.endswith(" " + I686) and g.startswith("clippy ") and g not in (
            "clippy " + I686, "clippy mci " + I686)], "an i686 module clippy is proven (M2)"
        # every static gate of this check.sh is in exactly one of STATIC_PROVES and STATIC_MAC (M1)
        sg = static_gates()
        both = STATIC_PROVES & set(STATIC_MAC)
        assert not both, "in both STATIC_PROVES and STATIC_MAC: %s" % sorted(both)
        left = [g for g in sg if g not in STATIC_PROVES and g not in STATIC_MAC]
        assert not left, "static gates in neither STATIC_PROVES nor STATIC_MAC: %s" % left
        # Only demand that every classified name exists in check.sh when check.sh carries private
        # markers (private tree); a stripped public check.sh omits the private gates.
        if has_private:
            gone = sorted((STATIC_PROVES | set(STATIC_MAC)) - set(sg))
            assert not gone, "STATIC_PROVES/STATIC_MAC name gates this check.sh does not have: %s" % gone
        assert len(sg) == len(re.findall(r'sgate "', chk)), "a static gate line static_gates() does not parse"
    finally:
        shutil.rmtree(t, ignore_errors=True)
        shutil.rmtree(t + "-origin.git", ignore_errors=True)
    print("pregate-stamp selftest: ok (written, honoured per mode, fetched without FETCH_HEAD, pruned; refused: "
          "dirty, untracked, other tree, wrong ref, hand edit, damaged, other toolchain; Python gates run for another "
          "Python; unknown, unclassified and unproven claims ignored; %d PROVES entries named, %d static gates "
          "classified)" % (len(PROVES), len(STATIC_PROVES) + len(STATIC_MAC)))
    return 0


def main(argv):
    if argv[:1] == ["--selftest"]:
        return selftest()
    if argv[:1] == ["check"] and len(argv) == 3 and argv[1] == "--mode":
        for g in cmd_check(argv[2]):
            print(g)
        return 0
    if argv[:1] == ["write"]:
        return cmd_write(argv[1:])
    if argv[:1] == ["prune"] and len(argv) == 3 and argv[1] == "--days" and argv[2].isdigit():
        print("INFO  pregate stamp: pruned %d local stamps older than %s days" % (prune(int(argv[2])), argv[2]))
        return 0
    if argv[:1] == ["show"]:
        rev = argv[1] if len(argv) > 1 else "HEAD"
        tree = git("rev-parse", rev + "^{tree}").strip()
        sha = resolve(tree)
        if not sha:
            print("no stamp for %s's tree %s" % (rev, tree))
            return 1
        print(git("cat-file", "commit", sha), end="")
        return 0
    print(__doc__, file=sys.stderr)
    return 64


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (RuntimeError, OSError, ValueError) as e:
        print("pregate-stamp: %s" % str(e).splitlines()[0] if str(e) else type(e).__name__, file=sys.stderr)
        sys.exit(1)
