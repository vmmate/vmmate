#!/usr/bin/env python3 -I
"""Module harness test (docs/designs/wine-exit.md §9): a module built by
scripts/build-module.py, A/B against Wine's own copy on every face, in one fresh environment.

  scripts/module-harness.py test version [--faces aarch64,arm64ec,i386] [--base B] [--no-build] [--keep]
        [--probe tests/engine/X.c --libs a,b] [--modes rust,kill,verify] [--save DIR]
        [--files DIR] (DIR's files copied to C:\\probefiles) [--crate CRATE] [--env K=V,K=V] (for the set's runs)
        [--host 'PROGRAM ARG {prefix} ...'] [--bench 'ARGS'] (run the probe with ARGS before and after the
        install and print both outputs side by side, no checks: a probe's timing mode) [--bench-rows] (with
        --bench: each row of the probe's bench in its own process per arm, Wine's arm under the kill switch,
        with each arm's served/declined counters; the probe takes the row name after ARGS: bcryptprobe.c)
  (gdi32: --probe tests/engine/textprobe.c --libs usp10,gdi32)
  (xinput1_4: --crate vmmate-xinput --probe tests/engine/xinputprobe.c --libs '' --env VMMATE_INPUT=1
              --host 'target/release/vmmate-pads --prefix {prefix} --fake 0 --max-secs 900')

--env sets variables for the runs with the set installed, never the reference runs (an opt-in switch such as
VMMATE_INPUT=1; a part without "=" continues the value before it: VMMATE_BCRYPT_SERVE=aes,hash; --env may be
given more than once); --host starts a
host program (split on spaces, {prefix} replaced, relative to the repo) after the set is installed and
stops it at the end (a host service the module reads, e.g. the pads table).

The probe (tests/engine/modharness.c, built for aarch64, x86-64 and i386) prints the module's
answers for a set of files. Runs, per face, with the engine's own `wine`:
  wine     before the set is installed (Wine's version.dll): the reference text
  rust     the set installed (DllOverrides <module>=native,builtin), VMMATE_MODSTATS on:
           the same text, the face's Rust build loaded, served calls counted
  kill     VMMATE_<M>_WINE=*: the same text, every call counted as fallback, none served
  verify   VMMATE_<M>_VERIFY=1: the same text, Rust and Wine both run, 0 differences
Prints PASS/FAIL per face and mode, the counters, and MODULE-HARNESS DONE (exit 1 on a failure).
The reference runs (and every bench's Wine arm) carry VMMATE_<M>_WINE=* and never --env; when the reference does not
name Wine's build (or names ours with calls served by ours), or a run with the set does not name the face's Rust
build, the harness prints MODULE-HARNESS VOID and exits 4 (BC3: BC2r2's throughput rows had ours in both arms).
Counters: each probe run gets its own folder (C:\\modstats\\<n>); the probe prints "pid=N" to stderr first (and so
does a child it starts), the harness waits for the prefix to settle (wineserver -w; VOID after 120 s) and reads only
the module's files of those pids (Wine's explorer loads gdi32 and writes its own file: ignored, and named). A run
whose probe names ours but left no counter file of ours, or printed no pid, is VOID.
"""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402
import unitrun  # noqa: E402

ROOT = os.path.dirname(HERE)
PROBE = os.path.join(ROOT, "tests", "engine", "modharness.c")
CC = {"aarch64": ("aarch64-w64-mingw32-clang", "modharness_a64.exe", "arm64"),
      "arm64ec": ("x86_64-w64-mingw32-clang", "modharness_x64.exe", "ec"),
      "i386": ("i686-w64-mingw32-clang", "modharness_x86.exe", "x86")}
TIMEOUT = 180
SETTLE = 120


def load_builder():
    spec = importlib.util.spec_from_file_location("build_module", os.path.join(HERE, "build-module.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def read_stats(d, module, pids):
    """({(face, export): [rust, fallback, vdiff]}, files read, files ignored): the module's counters from the
    probe's own processes, <module>-<face>-<pid>.modstats in d for each pid in pids. Other modules' sets in the
    environment (the C runtime's: _wcsicmp, _wcsnicmp) write their own files there, and so do Wine's background
    processes that load the set (explorer loads gdi32) under their own pids: neither is the probe's (BC3)."""
    tot, mine, ignored = {}, [], []
    for f in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        p = f[:-len(".modstats")].rsplit("-", 2) if f.endswith(".modstats") else []
        if len(p) != 3 or p[0].lower() != module.lower():
            continue
        if not p[2].isdigit() or int(p[2]) not in pids:
            ignored.append(f)
            continue
        mine.append(f)
        face = None
        for line in open(os.path.join(d, f), errors="replace"):
            p = line.split()
            if line.startswith("#"):
                face = p[p.index("face") + 1] if "face" in p else None
            elif len(p) == 4:
                c = tot.setdefault((face, p[0]), [0, 0, 0])
                for i in range(3):
                    c[i] += int(p[i + 1])
    return tot, mine, ignored


def unbench(text, tag):
    """A probe's answers without its timing lines ("bench ..."), which are printed instead: timings
    differ run to run and are not answers (wicprobe's WICPROBE_BENCH, xinputprobe's XPROBE_BENCH)."""
    keep = []
    for line in text.splitlines():
        if line.startswith("bench "):
            print(f"  [{tag}] {line}", flush=True)
        else:
            keep.append(line)
    return "\n".join(keep)


def main():
    a = sys.argv[1:]
    if len(a) < 2 or a[0] != "test":
        sys.exit(__doc__)
    module = a[1]
    opt = lambda n, d=None: a[a.index(n) + 1] if n in a else d  # noqa: E731
    faces = opt("--faces", "aarch64,arm64ec,i386").split(",")
    bm = load_builder()
    app = os.environ.get("VMMATE_WINE_APP") or bm.default_engine()
    os.environ["VMMATE_WINE_APP"] = app
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    unitrun.no_lan(wine)
    manifest = json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
    out = os.path.join(bm.TGT, "modules", module)
    if "--no-build" not in a:
        bm.build(module, opt("--crate", bm.CRATES.get(module, f"vmmate-{module}")), faces, out, app)
    mingw = bm.mingw_bin()
    work = tempfile.mkdtemp(prefix="module-harness-")
    probe = os.path.abspath(opt("--probe", PROBE))
    libs = ["-l" + x for x in opt("--libs", "version").split(",") if x]
    for face in faces:
        cc, exe, _ = CC[face]
        subprocess.run([os.path.join(mingw, cc), "-O1", "-o", os.path.join(work, exe), probe, *libs], check=True)
    s = compat.Session("openwine", os.path.join(work, "mcp.err"))
    ok, env, _ = s.call("env_create", base=opt("--base", "win64-ref1"))
    if not ok:
        sys.exit(f"env_create failed: {env}")
    prefix = os.path.realpath(env["dir"])
    drive_c = os.path.join(prefix, "drive_c")
    stats_host = os.path.join(drive_c, "modstats")
    run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_X86_TC": "0",
               "VMMATE_DISPLAY": "null", "PATH": "/usr/bin:/bin",
               "HOME": os.environ["HOME"], **manifest.get("env", {})}
    # --env is for the module's runs only (run_extra): BC2r2's reference arm got VMMATE_BCRYPT_SERVE too
    failures = 0
    void = []
    host = None

    wineserver = os.path.join(os.path.dirname(wine), "wineserver")
    ran_pids = []
    runs = [0]

    def wine_run(args, extra=None, timeout=TIMEOUT):
        log, err = os.path.join(work, "run.out"), os.path.join(work, "run.err")
        with open(log, "w") as fh, open(err, "w") as eh:
            try:
                subprocess.run([wine, *args], env={**run_env, **(extra or {})}, cwd=drive_c, stdout=fh,
                               stderr=eh, stdin=subprocess.DEVNULL, timeout=timeout)
            except subprocess.TimeoutExpired:
                print(f"MODULE-HARNESS VOID: {' '.join(args)} timed out after {timeout} s", flush=True)
                sys.exit(4)
        # the probe and its own children print "pid=N" to stderr first thing (their stdout stays the answers)
        ran_pids[:] = [int(x[4:]) for x in open(err, errors="replace").read().split() if x[:4] == "pid=" and
                       x[4:].isdigit()]
        return open(log, errors="replace").read()

    def settle():
        # every process of the prefix gone (Wine's background ones write their counters at exit), so no late file
        # lands in a folder that is read or reused; a prefix that does not settle proves nothing
        try:
            subprocess.run([wineserver, "-w"], env=run_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                           timeout=SETTLE)
        except subprocess.TimeoutExpired:
            print(f"MODULE-HARNESS VOID: the prefix did not settle within {SETTLE} s (wineserver -w)", flush=True)
            sys.exit(4)

    def counted(face, args, extra, timeout=TIMEOUT):
        """One probe run with its own counter folder: (output, the probe's counters, its impl line)."""
        runs[0] += 1
        host_dir = os.path.join(stats_host, str(runs[0]))
        os.makedirs(host_dir)
        got = wine_run(["C:\\" + CC[face][1], *args], {**extra, "VMMATE_MODSTATS": f"C:\\modstats\\{runs[0]}"},
                       timeout)
        settle()
        last = got.rstrip().rpartition("\n")[2]
        if not ran_pids:
            print(f"MODULE-HARNESS VOID: {face} {' '.join(args)}: the probe printed no pid", flush=True)
            sys.exit(4)
        st, mine, ignored = read_stats(host_dir, module, set(ran_pids))
        if ignored:
            print(f"  [counters {face} run {runs[0]}] probe pids {ran_pids}; ignored (other processes): "
                  f"{', '.join(ignored)}", flush=True)
        if last == f"impl={CC[face][2]}" and not mine:
            void.append(f"{face} {' '.join(args) or 'probe'}: names ours ({last}) but wrote no counters of ours")
        return got, st, last

    def check(name, cond, detail=""):
        nonlocal failures
        failures += not cond
        print(f"{'PASS' if cond else 'FAIL'}  {name}{(': ' + detail) if detail and not cond else ''}", flush=True)

    try:
        for face in faces:
            shutil.copy(os.path.join(work, CC[face][1]), drive_c)
        if opt("--files"):
            pf = os.path.join(drive_c, "probefiles")
            os.makedirs(pf, exist_ok=True)
            for f in sorted(os.listdir(os.path.expanduser(opt("--files")))):
                src = os.path.join(os.path.expanduser(opt("--files")), f)
                if os.path.isfile(src):
                    shutil.copy(src, pf)
        # NAME=VALUE pairs split on commas; a part without "=" continues the value before it, so
        # VMMATE_BCRYPT_SERVE=aes,hash stays whole (BC2r2 split it and dropped "hash": its hash rows were Wine's)
        # every --env is honoured (joined), never only the first
        envs = [a[i + 1] for i, x in enumerate(a[:-1]) if x == "--env"]
        run_extra = {}
        for kv in ",".join(envs).split(","):
            if "=" in kv:
                name, val = kv.split("=", 1)
                run_extra[name] = val
            elif kv and run_extra:
                run_extra[name] += "," + kv
        # crash details to the log, never a dialog (CLAUDE.md)
        wine_run(["reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                  "/d", "0", "/f"])
        # The reference arm is Wine's module: under the module's kill switch, so a set the controller placed
        # in the environment (BC2r2: the reference printed impl=arm64) serves nothing. It is valid when the
        # probe names Wine's build, or names ours with every counted call sent to Wine; otherwise the run is
        # VOID (exit 4), never a table of rows.
        kill = {f"VMMATE_{module.upper()}_WINE": "*"}
        shutil.rmtree(stats_host, ignore_errors=True)
        os.makedirs(stats_host)
        ref = {}
        for f in faces:
            ref[f], st, last = counted(f, [], kill)
            served, to_wine = sum(c[0] for c in st.values()), sum(c[1] for c in st.values())
            # ours loaded under the kill switch counts as Wine only when its counters show the calls went to Wine
            # (a module without vmmate-modrt's kill switch writes no counters: VOID, not a silent pass)
            ok = served == 0 and (last == "impl=wine" or (last == f"impl={CC[f][2]}" and to_wine > 0))
            check(f"{module} {f:7} wine: reference ran ({last}, ours served {served}, sent to Wine {to_wine})", ok,
                  ref[f][-300:])
            if not ok:
                by = ", ".join(f"{e} {c[0]}" for (_, e), c in sorted(st.items()) if c[0])
                void.append(f"{f} reference: {last}, ours served {served}{(' (' + by + ')') if by else ''}, "
                            f"sent to Wine {to_wine}")
        bench = opt("--bench", "").split()
        bench_ref, bench_st = {}, {}
        for f in faces if bench else []:
            bench_ref[f], bench_st[f], _ = counted(f, bench, kill, timeout=1800)
        if void:
            print(f"MODULE-HARNESS VOID: {'; '.join(void)}", flush=True)
            sys.exit(4)
        bm.install(out, prefix)
        if opt("--host"):
            argv = [x.replace("{prefix}", prefix) for x in opt("--host").split()]
            host = subprocess.Popen(argv, cwd=ROOT, stdout=open(os.path.join(work, "host.out"), "w"),
                                    stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
            print(f"host program pid {host.pid}: {' '.join(argv)}", flush=True)
            time.sleep(1)
        wine_run(["reg", "add", "HKCU\\Software\\Wine\\DllOverrides", "/v", module, "/d", "native,builtin", "/f"])
        # a fresh server for the runs with the set: the running one (reference runs) keeps state
        # that made the first runs after the install load Wine's module (2026-10-30, gdi32)
        subprocess.run([os.path.join(os.path.dirname(wine), "wineserver"), "-k"], env=run_env,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=60)
        if bench:
            # the module's arm must be ours: the plain probe names the face's Rust build (what it serves is in
            # the counters below)
            for f in faces:
                last = wine_run(["C:\\" + CC[f][1]], run_extra).rstrip().rpartition("\n")[2]
                if last != f"impl={CC[f][2]}":
                    void.append(f"{f} module arm: {last}")
            if void:
                print(f"MODULE-HARNESS VOID: {'; '.join(void)}", flush=True)
                sys.exit(4)
        if bench and "--bench-rows" in a:
            # --bench-rows (BC3): one process per bench row and arm, so each row carries its own counters. The
            # Wine arm runs with the module's kill switch (VMMATE_<M>_WINE=*): an environment the controller
            # made may already hold the set (BC2r2's reference loaded vmmate_bcrypt_arm64.dll), and the kill
            # switch sends every call to Wine's copy whatever is installed.
            # A row's counters are its timed loop's own: vmmate-modrt writes counters only at process exit and
            # has no export to read them mid-run, so each arm also runs the probe's setup alone (a row name no
            # row has: the same providers and keys, no loop) and that run's counts are subtracted. A row is
            # proven when ours served its loop with no declines and Wine's arm sent its loop to Wine through
            # counted exports; an export the set forwards straight to Wine (BCryptGenRandom) counts nothing, so
            # such a row stays NOT-PROVEN in both arms. A missing bench line is VOID.
            def row_run(args, extra):
                got, st, _ = counted(f, args, extra, timeout=1800)
                return got, (sum(c[0] for c in st.values()), sum(c[1] for c in st.values()))

            for f in faces:
                rows = [ln[6:34].strip() for ln in bench_ref[f].splitlines() if ln.startswith("bench ")]
                # the hop probe only for a probe that has a hop mode: another probe would run its whole default
                # test here under the kill switch
                hop = "hop: not measured (the probe has no hop mode)"
                if '"hop"' in open(probe, errors="replace").read():
                    hop = next((x.strip() for x in wine_run(["C:\\" + CC[f][1], "hop", "1"], kill).splitlines()
                                if x.startswith("hop ")), hop)
                # two baselines: the symmetric setup alone, and (for the rsa/p256/p384 rows, whose runs also do
                # bcryptprobe's asymmetric setup: 3 opens, 4 key pairs, 4 signatures, the destroys) both setups
                asym = ("rsa", "p256", "p384")
                arms = (("wine", kill), ("rust", run_extra))
                bases = {k: {arm: row_run([*bench, name], extra)[1] for arm, extra in arms}
                         for k, name in (("sym", "setup-only"), ("asym", "rsa-setup-only"))}
                setups = "; ".join(f"{k} setup wine {b['wine'][0]}/{b['wine'][1]}, rust {b['rust'][0]}/{b['rust'][1]}"
                                   for k, b in bases.items())
                print(f"== bench-rows {module} {f}: wine (kill switch) | rust | served/declined per arm, the row's "
                      f"loop only ({setups}: subtracted)\n   Wine arm's {hop}")
                for row in rows:
                    line, ctr = {}, {}
                    rb = bases["asym" if any(x in row for x in asym) else "sym"]
                    for arm, extra in (("wine", kill), ("rust", run_extra)):
                        got, c = row_run([*bench, row], extra)
                        line[arm] = next((x.strip() for x in got.splitlines() if x.startswith("bench ")), None)
                        if line[arm] is None:
                            void.append(f"{f} {arm} arm printed no bench line for {row}")
                            line[arm] = "none"
                        ctr[arm] = (c[0] - rb[arm][0], c[1] - rb[arm][1])
                    ok = ctr["rust"][0] > 0 and ctr["rust"][1] == 0 and ctr["wine"][0] == 0 and ctr["wine"][1] > 0
                    print(f"  {line['wine']:60} | {line['rust']:60} | wine {ctr['wine'][0]}/{ctr['wine'][1]} "
                          f"rust {ctr['rust'][0]}/{ctr['rust'][1]}{'' if ok else ' NOT-PROVEN'}", flush=True)
            modes_wanted = []
        elif bench:
            # --bench: the probe's own timing mode, Wine's module then the set, side by side, with each arm's
            # counters for the whole run (--bench-rows gives them per row)
            for f in faces:
                got, rst, _ = counted(f, bench, run_extra, timeout=1800)
                st = {"wine": bench_st[f], "rust": rst}
                print(f"== bench {module} {f}: wine | rust")
                for x, y in zip(bench_ref[f].splitlines(), got.splitlines()):
                    print(f"  {x.strip():60} | {y.strip()}")
                for arm in ("wine", "rust"):
                    s = st[arm]
                    declined = ", ".join(f"{e} {c[1]}" for (_, e), c in sorted(s.items()) if c[1])
                    print(f"  {arm} arm: served {sum(c[0] for c in s.values())}, declined to Wine "
                          f"{sum(c[1] for c in s.values())}{(' (' + declined + ')') if declined else ''}")
            modes_wanted = []
        else:
            modes_wanted = None
        up = module.upper()
        modes = [("rust", {}), ("kill", {f"VMMATE_{up}_WINE": "*"}), ("verify", {f"VMMATE_{up}_VERIFY": "1"})]
        want_modes = opt("--modes", "rust,kill,verify").split(",")
        modes = [m for m in modes if m[0] in want_modes]
        if modes_wanted is not None:
            modes = []
        results = {}
        for face in faces:
            body_ref = unbench(ref[face].rstrip().rsplit("\n", 1)[0], f"{face} wine")
            for mode, extra in modes:
                got, st, last = counted(face, [], {**run_extra, **extra})
                body = unbench(got.rstrip().rpartition("\n")[0], f"{face} {mode}")
                results[(face, mode)] = st
                tag = f"{module} {face:7} {mode:6}"
                check(f"{tag}: Rust build loaded ({last})", last == f"impl={CC[face][2]}", got[-300:])
                if last != f"impl={CC[face][2]}":
                    void.append(f"{face} {mode}: {last}")
                same = body == body_ref
                if opt("--save"):
                    os.makedirs(opt("--save"), exist_ok=True)
                    open(os.path.join(opt("--save"), f"{face}-wine.txt"), "w").write(ref[face])
                    open(os.path.join(opt("--save"), f"{face}-{mode}.txt"), "w").write(got)
                if not same:
                    nd = sum(1 for x, y in zip(body_ref.splitlines(), body.splitlines()) if x != y)
                    print(f"      {nd} differing lines (of {len(body_ref.splitlines())})")
                if not same:
                    for i, (x, y) in enumerate(zip(body_ref.splitlines(), body.splitlines())):
                        if x != y:
                            print(f"      first difference at line {i + 1}:\n        wine: {x}\n        here: {y}")
                            break
                check(f"{tag}: answers identical to Wine's ({len(body_ref.splitlines())} lines)", same)
                served = sum(c[0] for c in st.values())
                fallback = sum(c[1] for c in st.values())
                vdiff = sum(c[2] for c in st.values())
                if mode == "rust":
                    # version's probe exercises declines on purpose; other probes need only served calls
                    check(f"{tag}: served in Rust {served}, declined to Wine {fallback}",
                          served > 0 and (fallback > 0 or module != "version"))
                elif mode == "kill":
                    check(f"{tag}: kill switch: served {served}, to Wine {fallback}", served == 0 and fallback > 0)
                else:
                    check(f"{tag}: verify: {served} served, {vdiff} differences", served > 0 and vdiff == 0)
        print("counters (rust fallback vdiff) per face/mode:")
        for (face, mode), st in results.items():
            print(f"  {face:7} {mode:6} " + ", ".join(f"{e} {c[0]}/{c[1]}/{c[2]}" for (_, e), c in sorted(st.items())))
    finally:
        if host is not None:
            host.terminate()  # our own child (its recorded pid)
            try:
                host.wait(timeout=10)
            except subprocess.TimeoutExpired:
                host.kill()
        if "--keep" in a:
            print(f"kept environment {env['env']} ({prefix})")
        else:
            s.cleanup_call("env_destroy", env=env["env"])
        s.close()
        shutil.rmtree(work, ignore_errors=True)
    if void:
        # a run whose arms are not what they claim proves nothing either way
        print(f"MODULE-HARNESS VOID: {'; '.join(void)}")
        sys.exit(4)
    print(f"MODULE-HARNESS DONE: {failures} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
