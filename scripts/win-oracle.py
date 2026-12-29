#!/usr/bin/env python3 -I
"""Real-Windows oracle driver (experiment 1 and the specification probes marked NEEDS-SOURCE).

How it works: .github/workflows/win-oracle.yml runs only when dispatched by hand (workflow_dispatch; GitHub needs
the workflow file on the default branch for that). This script dispatches it with gh workflow run at an already
pushed ref (main, or a lane branch whose workflow file is the one to run), finds the run by event and commit,
waits, downloads its two artifacts (wo1-bin: the probes and Wine tests the workflow built; wo1-results: what
Windows answered), runs the very same binaries under Linux Wine 9.0
here (the Wine arm) and, for WIC, under our Rust module too (the ours arm, scripts/wic-difffuzz-linux.sh's
front DLL), and writes a three-way table with a label per disagreement.

  scripts/win-oracle.py run   [--sets all|e1|clean|probes] [--probes-ref REF] [--ref main] [--max-min 45] [--dir D]
                                            probes: the spec probes' raw records land in D/win/<runner>/<arch>/probes/
  scripts/win-oracle.py wine  --dir D           the Wine arm of D/bin (Ubuntu's wine 9.0)
  scripts/win-oracle.py ours  --dir D           the ours arm for WIC (vmmate-wic under Wine 9.0)
  scripts/win-oracle.py table --dir D           D/table.md, D/table.tsv, D/summary.json
  scripts/win-oracle.py all   [run options]     run, wine, ours, table
D defaults to ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/win-oracle/<stamp>; D/bin, D/win/<x64|arm64>/<arch>/, D/wine/<arch>/, D/ours/<arch>/.

Labels per diff-fuzz case (Windows W, Wine 9.0 V, ours O where run):
  agree             W == V
  rule-confirmed:R  W != V and scripts/diff-fuzz.py's known rule R explains the difference (R says ours follows
                    Windows there; Windows shows that very difference)
  rule-flipped:R    the case's regress note names R and gives the oracle's and ours' items, and W holds the
                    oracle's item, not ours': Windows sides with Wine against a rule we copied as "Windows"
  wine-wrong        W != V and no rule explains it (a Windows answer neither Wine nor our rules have)
  unstable          W differs between repeats (timing, randomness): left out of the rates
  env               the case cannot answer on this runner: it agrees up to its first call into a module Windows does
                    not ship (xinput1_3 on Windows Server; the probe reads fewer case bytes for a missing module, so
                    the records cannot be compared after it), or a GDI case differs only in its text calls and
                    final bitmap hashes (the installed fonts differ); both records crashing is env too
  crash-windows, crash-wine  the case crashed on one side only: counted as a disagreement
Wine conformance tests: per check (file:line), pass or fail on Windows and on Wine (todo counts as fail on Wine).
Rates: disagreeing cases / stable cases (diff-fuzz); disagreeing failing-check lines / checks Windows executed.
Thresholds: go at >= 2 % or >= 1 flipped rule; kill under 0.2 % with no flipped rule.
Cost: minutes per job from the run's timing, rounded up per job as GitHub bills, times the list price per minute.
"""
import argparse
import hashlib
import importlib.util
import json
import math
import os
import re
import shutil
import subprocess
import sys
import time
import zipfile
from datetime import datetime

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
def _detect_repo():
    env = os.environ.get("VMMATE_REPO", "").strip()
    if env:
        return env
    try:
        r = subprocess.run(
            ["git", "-C", ROOT, "remote", "get-url", "origin"],
            capture_output=True,
            text=True,
            check=False,
        )
        if r.returncode == 0:
            url = r.stdout.strip().rstrip("/")
            if url.endswith(".git"):
                url = url[:-4]
            m = re.match(r"^(?:https?|ssh)://[^/]+/([^/]+/[^/]+)$", url) or re.match(
                r"^[^/@:]+@[^/:]+:([^/]+/[^/]+)$", url
            )
            if m:
                return m.group(1)
    except OSError:
        pass
    return "vmmate/vmmate"


REPO = _detect_repo()
WORKFLOW = "win-oracle.yml"
PRICE = {"ubuntu": 0.006, "windows-2025": 0.010, "windows-11-arm": 0.010}  # USD per minute, list price Nov 2026
DFZ = ("bcrypt", "xinput", "wic", "gdi")
UNITS = ("bcrypt", "xinput1_3", "gdi32", "windowscodecs", "msvcrt")
ARCHES = ("x86_64", "i686")  # the Wine arm's; Windows on Arm adds aarch64 (Windows-only: compared across runners)
GDI_CASES = 400
CHECK = re.compile(r"^(\S+?\.c):(\d+): (Test failed|Test marked todo|Test succeeded inside todo block)")
SUMMARY = re.compile(r"^[0-9a-f]+:(\S+): (\d+) tests executed \((\d+) marked as todo, (?:\d+ as flaky, )?(\d+) failures?\), (\d+) skipped")
FENCE = "~~~"


def sh(argv, **kw):
    return subprocess.run(argv, check=True, text=True, capture_output=True, **kw).stdout


def gh_json(path):
    return json.loads(sh(["gh", "api", path]))


def load_df():
    spec = importlib.util.spec_from_file_location("diff_fuzz", os.path.join(HERE, "diff-fuzz.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


# ---- run: dispatch, wait, download -------------------------------------------------------------------------------
def cmd_run(o):
    sh(["git", "-C", ROOT, "fetch", "-q", "origin", o.ref])
    commit = sh(["git", "-C", ROOT, "rev-parse", "FETCH_HEAD"]).strip()
    os.makedirs(o.dir, exist_ok=True)
    t0 = time.time()
    meta = {"commit": commit, "ref": o.ref, "sets": o.sets, "dispatched": t0}
    meta["probes_ref"] = o.probes_ref
    if o.probes_ref and o.sets != "probes":
        print("win-oracle: --probes-ref goes with --sets probes only")
        return 64
    extra = ["-f", f"probes_ref={o.probes_ref}"] if o.probes_ref else []  # a ref older than the input rejects it
    sh(["gh", "workflow", "run", WORKFLOW, "--repo", REPO, "--ref", o.ref, "-f", f"sets={o.sets}"] + extra)
    print(f"dispatched {WORKFLOW} sets={o.sets} probes_ref={o.probes_ref or '-'} at {o.ref} ({commit[:10]})", flush=True)
    deadline = t0 + o.max_min * 60
    run = None
    try:
        while time.time() < deadline:
            runs = gh_json(f"repos/{REPO}/actions/workflows/{WORKFLOW}/runs?event=workflow_dispatch&head_sha={commit}"
                           "&per_page=10").get("workflow_runs", [])
            run = next((r for r in runs if datetime.fromisoformat(r["created_at"].replace("Z", "+00:00")).timestamp()
                        >= t0 - 60), None)
            if run and run["status"] == "completed":
                break
            time.sleep(20)
        meta["run"] = run and {k: run[k] for k in ("id", "status", "conclusion", "html_url", "run_started_at", "updated_at")}
        if not run or run["status"] != "completed":
            print(f"WIN-ORACLE RUN not finished within {o.max_min} min: {run and run['html_url']}")
            return 75
        meta["jobs"] = jobs = cost(run["id"])
        meta["cost_usd"] = round(sum(j["usd"] for j in jobs), 4)
        for art in gh_json(f"repos/{REPO}/actions/runs/{run['id']}/artifacts").get("artifacts", []):
            if art["name"] in ("wo1-bin", "wo1-results"):
                z = os.path.join(o.dir, art["name"] + ".zip")
                with open(z, "wb") as fh:
                    subprocess.run(["gh", "api", f"repos/{REPO}/actions/artifacts/{art['id']}/zip"], stdout=fh, check=True)
                dst = os.path.join(o.dir, "bin" if art["name"] == "wo1-bin" else "win")
                shutil.rmtree(dst, ignore_errors=True)
                zipfile.ZipFile(z).extractall(dst)
                os.remove(z)
    finally:
        json.dump(meta, open(os.path.join(o.dir, "run.json"), "w"), indent=1)
    print(f"WIN-ORACLE RUN {run['conclusion']} {run['html_url']} cost USD {meta['cost_usd']} -> {o.dir}")
    return 0 if run["conclusion"] == "success" else 1


def cost(run_id):
    def ts(s):
        return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()
    out = []
    for j in gh_json(f"repos/{REPO}/actions/runs/{run_id}/jobs?per_page=20").get("jobs", []):
        if not j.get("started_at") or not j.get("completed_at"):
            continue
        secs = max(0.0, ts(j["completed_at"]) - ts(j["started_at"]))
        label = next((lb for lb in j.get("labels", []) if lb in PRICE or lb.startswith("ubuntu")), "ubuntu")
        mins = math.ceil(secs / 60) if secs else 0
        out.append({"job": j["name"], "runner": label, "seconds": round(secs), "billed_min": mins,
                    "usd": round(mins * PRICE.get(label, PRICE["ubuntu"]), 4), "conclusion": j["conclusion"]})
    return out


# ---- the Wine and ours arms ----------------------------------------------------------------------------------
def wine_env(prefix, extra=None):
    e = {k: v for k, v in os.environ.items() if not re.search(r"TOKEN|KEY|SECRET|PASSWORD|DATABASE_URL", k)}
    e.update({"WINEPREFIX": prefix, "WINEDEBUG": "-all", "DISPLAY": "", "WAYLAND_DISPLAY": ""})
    e.update(extra or {})
    return e


def run_timed(argv, log, limit, env, cwd):
    t0 = time.time()
    with open(log, "w", errors="replace") as fh:
        try:
            code = subprocess.run(argv, stdout=fh, stderr=subprocess.STDOUT, env=env, cwd=cwd, timeout=limit).returncode
        except subprocess.TimeoutExpired:
            code = "timeout"
    with open(log, "a") as fh:
        fh.write(f"exit {code} {time.time() - t0:.1f}\n")
    print(f"{os.path.basename(log):48} exit {code} {time.time() - t0:.1f}s", flush=True)


def run_dfz(w, exe, cases, gcount, log, env, cwd):
    """A diff-fuzz probe run that survives a crashing case, as win-oracle-run.ps1's Run-Dfz: the case whose "B i"
    line has no "C i" line is recorded as "X i crash <exit>" and the probe starts again after it."""
    lines = [x.strip() for x in open(cases) if x.strip() and not x.startswith("#")] if cases else []
    pos = start = 0
    with open(log, "w") as fh:
        fh.write(f"probe {os.path.basename(exe)}\n")
    part, rest = log + ".part", log + ".rest"
    for _ in range(200):
        if cases:
            with open(rest, "w") as fh:
                fh.write("\n".join(lines[pos:]) + "\n")
            args = ["replay", rest, "v"]
        else:
            args = ["gen", "1", str(start), str(gcount - start), "v"]
        run_timed([w, exe] + args, part, 300, env, cwd)
        text = [x.rstrip("\r\n") for x in open(part, errors="replace")]
        with open(log, "a") as fh:
            fh.write("\n".join(text) + "\n")
        if "done" in text:
            break
        opened = None
        for x in text:
            if x.startswith("B "):
                opened = int(x[2:])
            elif x.startswith("C "):
                opened = None
        if opened is None:
            break
        with open(log, "a") as fh:
            fh.write(f"X {opened} crash {text[-1] if text else ''}\n")
        if cases:
            k = next((j for j in range(pos, len(lines)) if lines[j].startswith(f"{opened} ")), len(lines))
            pos = k + 1
            if pos >= len(lines):
                break
        else:
            start = opened + 1
            if start >= gcount:
                break
    for p in (part, rest):
        if os.path.exists(p):
            os.remove(p)


def wine_for(arch):
    return "wine64" if arch == "x86_64" else "wine"


def boot(prefix):
    if not os.path.isdir(os.path.join(prefix, "drive_c", "windows", "system32")):
        subprocess.run(["wine64", "wineboot", "-i"], env=wine_env(prefix), stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=600)
    subprocess.run(["wineserver", "-w"], env=wine_env(prefix), timeout=120)


def linux_only():
    if sys.platform == "darwin":
        print("win-oracle: the Wine and ours arms run on Linux only (on the Mac wine would start without nocrash.sh)")
        return True
    return False


def cmd_wine(o):
    if linux_only():
        return 64
    prefix = os.path.join(o.dir, "pfx-wine")
    boot(prefix)
    for arch in ARCHES:
        b, out = os.path.join(o.dir, "bin", arch), os.path.join(o.dir, "wine", arch)
        os.makedirs(out, exist_ok=True)
        env, w = wine_env(prefix), wine_for(arch)
        for t in ("bcrypt", "xinput", "wic"):
            c = os.path.join(o.dir, "bin", "cases", f"{t}.cases")
            if os.path.exists(c):
                run_dfz(w, os.path.join(b, f"dfz_{t}.exe"), c, 0, os.path.join(out, f"dfz_{t}.r1.txt"), env, b)
        run_dfz(w, os.path.join(b, "dfz_gdi.exe"), None, GDI_CASES, os.path.join(out, "dfz_gdi.r1.txt"), env, b)
        for m in UNITS:
            exe = os.path.join(b, f"{m}_test.exe")
            if not os.path.exists(exe):
                continue
            names = subprocess.run([w, exe, "--list"], capture_output=True, text=True, env=env, timeout=120).stdout.split()[3:]
            for n in names:
                run_timed([w, exe, n], os.path.join(out, f"wt_{m}_{n}.txt"), 300, env, b)
        for p, args in (("d3d9oracle", ["all"]), ("fontmetrics", [])):
            run_timed([w, os.path.join(b, f"{p}.exe")] + args, os.path.join(out, f"{p}.txt"), 300, env, b)
    subprocess.run(["wineserver", "-k"], env=wine_env(prefix), check=False)
    return 0


def cmd_ours(o):
    """vmmate-wic (x86_64 only: the cloud links no i686 Rust DLL, scripts/linux-pregate.sh) in
    wic-difffuzz-linux.sh's prefix: its front windowscodecs.dll serves our exports, VMMATE_WINDOWSCODECS_WINE=*
    sends them to Wine's copy; the probe is the artifact's own dfz_wic.exe."""
    if linux_only():
        return 64
    wd = os.path.join(o.dir, "wic-linux")
    r = subprocess.run([os.path.join(HERE, "wic-difffuzz-linux.sh"), os.path.join(o.dir, "bin", "cases", "wic.cases"), wd],
                       capture_output=True, text=True)
    print("\n".join((r.stdout + r.stderr).strip().splitlines()[-2:]), flush=True)
    prefix = os.path.join(wd, "pfx")
    if not os.path.isdir(prefix):
        print("ours: wic-difffuzz-linux.sh made no prefix")
        return 1
    out = os.path.join(o.dir, "ours", "x86_64")
    os.makedirs(out, exist_ok=True)
    b = os.path.join(o.dir, "bin", "x86_64")
    c = os.path.join(o.dir, "bin", "cases", "wic.cases")
    # the module serves a process only when VMMATE_WIC=1 reaches it: without it r1 would be Wine
    for arm, sw in (("r1", ""), ("wine-front", "*")):
        env = wine_env(prefix, {"VMMATE_WINDOWSCODECS_WINE": sw, "VMMATE_WIC": "1",
                                "WINEDLLOVERRIDES": "windowscodecs=n,b"})
        run_dfz("wine64", os.path.join(b, "dfz_wic.exe"), c, 0, os.path.join(out, f"dfz_wic.{arm}.txt"), env, b)
    return 0


# ---- table ---------------------------------------------------------------------------------------------------
def records(path):
    if not os.path.exists(path):
        return None
    d = {}
    for line in open(path, errors="replace"):
        line = line.rstrip("\r\n")
        if line.startswith("R "):
            p = line.split(" ", 2)
            d[int(p[1])] = p[2] if len(p) > 2 else ""
    return d


def notes(path):
    out, note = {}, ""
    if not os.path.exists(path):
        return out
    for line in open(path):
        if line.startswith("#"):
            note = line[2:].strip()
        elif line.strip():
            i, hx = line.split()[:2]
            out[int(i)] = (note, bytes.fromhex(hx))
            note = ""
    return out


PAIR = re.compile(r"oracle '([^']*)' ours '([^']*)'")


def before_module(rec, mod):
    """dfz_xinput's record up to the first operation on module mod ("m<N> ..." or "nomod <N>"). A missing module
    consumes fewer case bytes than a present one (its operation's arguments are never read), so the two records
    stop being comparable there: only what comes before can show a real difference."""
    out = []
    for i in (x for x in rec.split(";") if x):
        if re.match(rf"(?:m|nomod ){mod}\b", i):
            break
        out.append(i)
    return out


def without_fonts(rec):
    """dfz_gdi's record without what the installed fonts decide: the text calls and the final bitmap hashes"""
    return [i for i in rec.split(";") if i and not i.startswith(("text ", "bits"))]


def label_case(df, target, w, v, note, data):
    if w is None:
        return "env" if v is None else "crash-windows"
    if v is None:
        return "crash-wine"
    if (target == "xinput" and w != v and "nomod 1" in w.split(";") and "nomod 1" not in v.split(";")
            and before_module(w, 1) == before_module(v, 1)):
        return "env:xinput1_3-absent"
    if (target == "gdi" and w != v and any(i.startswith("text ") for i in w.split(";") + v.split(";"))
            and without_fonts(w) == without_fonts(v)):
        return "env:fonts"
    rule = re.search(r"known:(\S+)", note or "")
    if rule:
        items = set(i for i in w.split(";") if i)
        for a, b in PAIR.findall(note):
            if a in items and b not in items:
                return "rule-flipped:" + rule.group(1)
    if w == v:
        return "agree"
    try:
        cls, _ = df.classify(target, v, w, data)
    except Exception:  # a rule that cannot read a record made on another face
        cls = "mismatch"
    return "rule-confirmed:" + cls[6:] if cls.startswith("known:") else "wine-wrong"


def first_diff(a, b):
    x, y = [i for i in (a or "").split(";") if i], [i for i in (b or "").split(";") if i]
    for i, j in zip(x, y):
        if i != j:
            return f"W '{i[:90]}' V '{j[:90]}'"
    return f"W {len(x)} items, V {len(y)} items"


def unit_checks(path):
    """(executed, skipped, crashed, {key: failing lines}) of one test unit's log; a key is file.c:line"""
    ex = sk = 0
    bad, done = {}, False
    for line in open(path, errors="replace"):
        line = line.rstrip("\r\n")
        m = CHECK.match(line)
        if m and m.group(3) != "Test succeeded inside todo block":
            k = f"{m.group(1)}:{m.group(2)}"
            bad[k] = bad.get(k, 0) + 1
        s = SUMMARY.match(line)
        if s:
            ex += int(s.group(2))
            sk += int(s.group(5))
            done = True
    return ex, sk, not done, bad


def short(rec):
    return "-" if rec is None else hashlib.sha1(rec.encode()).hexdigest()[:8]


def cmd_table(o):
    df = load_df()
    rows, summary = [], {"dfz": {}, "units": {}}
    win_root = os.path.join(o.dir, "win")
    labels = sorted(d for d in os.listdir(win_root) if os.path.isdir(os.path.join(win_root, d))) if os.path.isdir(win_root) else []
    rp = os.path.join(o.dir, "run.json")
    run = json.load(open(rp)) if os.path.exists(rp) else {}
    md = ["# Real-Windows oracle: three-way table", "",
          f"Run {(run.get('run') or {}).get('html_url', '?')} at {run.get('commit', '?')[:10]}; cost USD {run.get('cost_usd', '?')}"]
    for lab in labels:
        ep = os.path.join(win_root, lab, "env.txt")
        md += ["", f"## {lab}", "", FENCE, (open(ep, errors="replace").read().strip() if os.path.exists(ep) else "")[:1500], FENCE]
        for arch in ARCHES + ("aarch64",):
            wd = os.path.join(win_root, lab, arch)
            if not os.path.isdir(wd):
                continue
            md += ["", f"### {lab} {arch}: diff-fuzz", "",
                   "| target | cases | stable | agree | rule-confirmed | rule-flipped | wine-wrong | crash one side | env | unstable | "
                   "ours=W | ours!=W |",
                   "|---|---|---|---|---|---|---|---|---|---|---|---|"]
            for t in DFZ:
                reps = [r for r in (records(os.path.join(wd, f"dfz_{t}.r{k}.txt")) for k in (1, 2, 3)) if r is not None]
                if not reps:
                    continue
                wine = records(os.path.join(o.dir, "wine", arch, f"dfz_{t}.r1.txt"))
                if wine is None:  # no Wine arm for this architecture: the cross-runner table covers it
                    continue
                ours = records(os.path.join(o.dir, "ours", arch, f"dfz_{t}.r1.txt"))
                nts = notes(os.path.join(o.dir, "bin", "cases", f"{t}.cases")) if t != "gdi" else {}
                idx = sorted(nts) if nts else sorted(set().union(*[set(r) for r in reps]) | set(wine))
                c = {"cases": len(idx), "stable": 0, "agree": 0, "rule-confirmed": 0, "rule-flipped": 0, "wine-wrong": 0,
                     "crash": 0, "env": 0, "unstable": 0, "disagree": 0, "ours_eq_w": 0, "ours_ne_w": 0, "flipped_rules": {}, "confirmed_rules": {}}
                for i in idx:
                    ws = [r.get(i) for r in reps]
                    w, v = ws[0], wine.get(i)
                    note, data = nts.get(i, ("", b""))
                    lab_i = "unstable" if len(set(ws)) > 1 else label_case(df, t, w, v, note, data)
                    o_i = None if ours is None else ours.get(i)
                    if ours is not None and w is not None and lab_i != "unstable":
                        c["ours_eq_w" if o_i == w else "ours_ne_w"] += 1
                    head = lab_i.split(":")[0]
                    if head in ("crash-windows", "crash-wine"):
                        c["stable"] += 1
                        c["disagree"] += 1
                        c["crash"] += 1
                    elif head == "env":
                        c["env"] += 1
                    elif head == "unstable":
                        c["unstable"] += 1
                    else:
                        c["stable"] += 1
                        c["disagree"] += w != v
                        c[head] += 1
                        if head in ("rule-flipped", "rule-confirmed"):
                            k = "flipped_rules" if head == "rule-flipped" else "confirmed_rules"
                            for rr in lab_i.split(":", 1)[1].split("+"):
                                c[k][rr] = c[k].get(rr, 0) + 1
                    rows.append([lab, arch, f"dfz:{t}", str(i), short(w), short(v),
                                 "n/a" if ours is None else ("-" if o_i is None else ("=W" if o_i == w else "!=W")), lab_i,
                                 "" if lab_i == "agree" or w is None or v is None else first_diff(w, v)])
                summary["dfz"][f"{lab}/{arch}/{t}"] = c
                na = ours is None
                md.append(f"| {t} | {c['cases']} | {c['stable']} | {c['agree']} | {c['rule-confirmed']} | {c['rule-flipped']} | "
                          f"{c['wine-wrong']} | {c['crash']} | {c['env']} | {c['unstable']} | {'n/a' if na else c['ours_eq_w']} | "
                          f"{'n/a' if na else c['ours_ne_w']} |")
            md += ["", f"### {lab} {arch}: Wine 9.0 conformance tests", "",
                   "| unit | W executed | W failing lines | V failing or todo lines | W fails, V passes | V fails, W passes | W crash or timeout |",
                   "|---|---|---|---|---|---|---|"]
            for m in UNITS:
                for f in sorted(x for x in os.listdir(wd) if x.startswith(f"wt_{m}_")):
                    unit = f[3:-4]
                    wex, wsk, wcr, wbad = unit_checks(os.path.join(wd, f))
                    vp = os.path.join(o.dir, "wine", arch, f)
                    if not os.path.exists(vp):
                        continue
                    vex, _, vcr, vbad = unit_checks(vp)
                    d1 = sum(n for k, n in wbad.items() if k not in vbad)
                    d2 = sum(n for k, n in vbad.items() if k not in wbad)
                    summary["units"][f"{lab}/{arch}/{unit}"] = {
                        "w_executed": wex, "w_skipped": wsk, "w_crash": wcr, "w_fail": sum(wbad.values()), "v_executed": vex,
                        "v_crash": vcr, "v_fail": sum(vbad.values()), "w_only": d1, "v_only": d2,
                        "w_only_keys": sorted(k for k in wbad if k not in vbad)[:40]}
                    md.append(f"| {unit} | {wex} | {sum(wbad.values())} | {sum(vbad.values())} | {d1} | {d2} | {'yes' if wcr else ''} |")
    # E1 step 5: the same case on both Windows runners (x64 native; Arm64 running x64 and x86 under emulation, and
    # aarch64 natively against x64's x86_64)
    md += ["", "## Windows x64 against Windows on Arm (diff-fuzz, first repeat)", "",
           "| target | x64 arch | arm64 arch | cases on both | differ |", "|---|---|---|---|---|"]
    cross = {}
    for t in DFZ:
        for a, b in (("x86_64", "x86_64"), ("i686", "i686"), ("x86_64", "aarch64")):
            x = records(os.path.join(win_root, "x64", a, f"dfz_{t}.r1.txt"))
            y = records(os.path.join(win_root, "arm64", b, f"dfz_{t}.r1.txt"))
            if x is None or y is None:
                continue
            both = sorted(set(x) & set(y))
            diff = [i for i in both if x[i] != y[i]]
            cross[f"{t}/{a}/{b}"] = {"both": len(both), "differ": len(diff), "cases": diff[:40]}
            md.append(f"| {t} | {a} | {b} | {len(both)} | {len(diff)} |")
    summary["cross"] = cross
    st = sum(c["stable"] for c in summary["dfz"].values())
    dis = sum(c["disagree"] for c in summary["dfz"].values())
    flips = sorted({r for c in summary["dfz"].values() for r in c["flipped_rules"]})
    uex = sum(u["w_executed"] for u in summary["units"].values() if not u["w_crash"])
    udis = sum(u["w_only"] + u["v_only"] for u in summary["units"].values() if not u["w_crash"])
    tot = {"dfz_stable": st, "dfz_disagree": dis, "dfz_rate": dis / st if st else None, "flipped_rules": flips,
           "units_executed": uex, "units_disagree_lines": udis, "units_rate": udis / uex if uex else None}
    rate = max(x for x in (tot["dfz_rate"], tot["units_rate"], 0) if x is not None)
    tot["verdict"] = "go" if rate >= 0.02 or flips else "kill" if rate < 0.002 else "between"
    summary["totals"] = tot
    md += ["", "## Against the thresholds (go: >= 2 % or >= 1 flipped rule; kill: < 0.2 % and none)", "",
           (f"- diff-fuzz: {dis} of {st} stable cases differ between Windows and Wine 9.0 ({100 * tot['dfz_rate']:.2f} %)"
            if st else "- diff-fuzz: no stable cases"),
           (f"- Wine conformance tests: {udis} disagreeing check lines of {uex} executed on Windows ({100 * tot['units_rate']:.3f} %)"
            if uex else "- Wine conformance tests: none ran"),
           f"- flipped rules: {', '.join(flips) or 'none'}", f"- verdict: {tot['verdict']}", "",
           "Per runner/arch pair (the same cases recur on each pair; GDI's are fresh random cases, the others stored "
           "regress cases):", ""]
    pairs = {}
    for k, c in summary["dfz"].items():
        lab, arch, t = k.split("/")
        p = pairs.setdefault(f"{lab}/{arch}", {"stable": 0, "disagree": 0, "gdi": (0, 0)})
        p["stable"] += c["stable"]
        p["disagree"] += c["disagree"]
        if t == "gdi":
            p["gdi"] = (c["disagree"], c["stable"])
    tot["pairs"] = pairs
    for k, p in sorted(pairs.items()):
        g = p["gdi"]
        md.append(f"- {k}: {p['disagree']} of {p['stable']} ({100 * p['disagree'] / p['stable']:.2f} %); "
                  f"GDI {g[0]} of {g[1]} ({100 * g[0] / g[1]:.2f} %)" if p["stable"] and g[1] else f"- {k}: no stable cases")
    with open(os.path.join(o.dir, "table.tsv"), "w") as fh:
        fh.write("runner\tarch\tset\tcase\tW\tV (wine 9.0)\tours\tlabel\tfirst difference\n")
        for r in rows:
            fh.write("\t".join(r) + "\n")
    with open(os.path.join(o.dir, "table.md"), "w") as fh:
        fh.write("\n".join(md) + "\n")
    with open(os.path.join(o.dir, "summary.json"), "w") as fh:
        json.dump(summary, fh, indent=1)
    print("\n".join(md[-6:]))
    print(f"WIN-ORACLE TABLE {o.dir}/table.md {o.dir}/table.tsv")
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("cmd", choices=["run", "wine", "ours", "table", "all"])
    ap.add_argument("--sets", default="all", choices=["all", "e1", "clean", "probes"])
    ap.add_argument("--probes-ref", default="")
    ap.add_argument("--ref", default="main")
    ap.add_argument("--max-min", type=int, default=45)
    ap.add_argument("--dir")
    o = ap.parse_args()
    _cache = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
    o.dir = o.dir or os.path.join(_cache, "win-oracle", datetime.now().strftime("%Y%m%d-%H%M%S"))
    if o.cmd == "all":
        rc = cmd_run(o)
        if rc not in (0, 1):
            return rc
        for f in (cmd_wine, cmd_ours, cmd_table):
            f(o)
        return rc
    return {"run": cmd_run, "wine": cmd_wine, "ours": cmd_ours, "table": cmd_table}[o.cmd](o)


if __name__ == "__main__":
    sys.exit(main())
