#!/usr/bin/env python3 -I
"""excel-gate: Windows Excel x64 (Microsoft 365 Apps, Click-to-Run) under vmmate, scripted checks.
docs/compat/excel-recipe.md explains the recipe, the licence situation and the results.

Usage:
  excel-gate.py base [--from wv2-pro-ref1] [--name excel-m365-ref1] [--keep]
        A fresh environment of the source base (.NET Framework 4.8 for Power Query / Power Pivot), the
        Office Deployment Tool (Microsoft Download Center, sha256-pinned) extracted to C:\\odt, then
        `setup.exe /configure tests/compat/excel/config.xml` (Excel only, from Microsoft's CDN), then a
        base snapshot. The Office files are downloaded once (`setup.exe /download`, ~3 GB) into
        <script cache>/excel-c2r-src and installed from there afterwards. --keep leaves a failed
        environment for inspection. Long: start it with scripts/detach.sh --max 3h.
  excel-gate.py gate [--base excel-m365-ref1] [--display headless] [--internet] [--allow-desktop]
        (--display other than headless opens real Mac windows: it needs --allow-desktop)
  excel-gate.py selftest       the desktop refusal
        (offline by default; --internet lets Excel reach Microsoft's licensing and sign-in services)
        A clone of that base, the test registry (tests/compat/excel/gate.reg) and fixtures, Excel
        launched on data.csv, then the checks, each pass | fail <cause> | blocked <reason>:
          open         main window XLMAIN, no crash
          licence      licensed | unlicensed (Reduced Functionality Mode, title or edit refused)
          com          cscript gate.vbs reaches Excel over COM (ROT GetObject, else CreateObject)
          edit         a new workbook, a value and a formula
          vba          a VBA module added from source and run (Application.Run)
          power_query  an M query on C:\\compat\\excel\\data.csv loaded to a table, refreshed, 5 rows
          data_model   the query added to the Data Model (Connections.Add2 CreateModelConnection)
          win_keys     ctrl+home, ctrl+down through the controller: active cell $A$6
          alt_keys     alt (a lone tap), h, a, c (Home > Align > Center KeyTips): active cell centred
        The GUI part holds one slot of the "apps" lock (headless display, Office GPU acceleration off).
        Results: docs/compat/excel/<date>-<engine>.json; screenshots and logs under
        <home>/excel-gate/<run id>/.
Crash backtraces come from the engine log (WineDbg ShowCrashDialog=0 in the clone, so no dialog).
"""
import datetime
import json
import os
import re
import shutil
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402
import unitrun  # noqa: E402

ROOT = os.path.dirname(HERE)
FIX = os.path.join(ROOT, "tests/compat/excel")
OUT = os.path.join(ROOT, "docs/compat/excel")
HOME = os.path.expanduser(os.environ.get("VMMATE_HOME") or "~/.vmmate")
# the controller: this checkout's build, else the main checkout's (a lane worktree has no target/)
VMM = os.environ.get("VMMATE_BIN") or next(
    (p for p in (compat.VMM, os.path.expanduser("~/Projects/vmmate/target/release/vmmate")) if os.path.exists(p)),
    compat.VMM)
ODT = {
    "url": "https://download.microsoft.com/download/6c1eeb25-cf8b-41d9-8d0d-cc1dbc032140/officedeploymenttool_20430-20146.exe",
    "sha256": "af1594121ab610cd8abc3dd6ff0a504e0cbc6ce54372e5c3813926352d1179c6",
    "file": "officedeploymenttool_20430-20146.exe",
}
EXCEL = "C:\\Program Files\\Microsoft Office\\root\\Office16\\EXCEL.EXE"
CHECKS = ("open", "licence", "com", "edit", "vba", "power_query", "data_model", "win_keys", "alt_keys")
RFM_RE = re.compile(r"unlicensed|product (notice|deactivated)|reduced functionality|activation", re.I)


def engine_name():
    """The engine the controller runs: VMMATE_WINE_APP's (a lane engine), else the reference engine."""
    app = os.environ.get("VMMATE_WINE_APP")
    if app:
        return os.path.basename(os.path.dirname(os.path.realpath(app.rstrip("/"))))
    return os.path.basename(os.path.realpath(os.path.join(HOME, "engines", "wine-arm64x-wow-ref1")))


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


def arg(argv, name, default=None):
    return argv[argv.index(name) + 1] if name in argv else default


def guest_to_host(drive_c, p):
    return os.path.join(drive_c, *p[3:].split("\\"))


def fetch_odt():
    """The ODT self-extractor in the host download cache, sha256-checked (a mismatch is fatal)."""
    d = os.path.join(compat.CACHE, "excel-odt")  # outside the data folder: shareable
    os.makedirs(d, exist_ok=True)
    p = os.path.join(d, ODT["file"])
    if not os.path.exists(p) or compat.sha256_file(p) != ODT["sha256"]:
        import urllib.request
        tmp = p + ".part"
        with urllib.request.urlopen(ODT["url"], timeout=300) as r, open(tmp, "wb") as f:
            while chunk := r.read(1 << 20):
                f.write(chunk)
        os.replace(tmp, p)
    got = compat.sha256_file(p)
    if got != ODT["sha256"]:
        raise SystemExit(f"ODT sha256 mismatch: {got} (pinned {ODT['sha256']})")
    return d


def session(err, internet=False):
    # Automated Excel base/gate runs need internet from an MCP session without a person at VMMate's menu bar.
    extra = {"VMMATE_AGENT_INTERNET_TEST": "1"} if internet else None
    return compat.Session("openwine", err, timeout=900, argv=[VMM, "mcp"], extra_env=extra)


def call(s, rec, step, tool, **a):
    t = time.monotonic()
    ok, out, _ = s.call(tool, **a)
    rec.setdefault("steps", []).append({"step": step, "ok": ok, "s": round(time.monotonic() - t, 1),
                                        "out": json.dumps(out)[:600]})
    log(f"   {step}: {'ok' if ok else 'FAILED'} ({rec['steps'][-1]['s']} s) {'' if ok else json.dumps(out)[:300]}")
    return ok, out


def run_log(s, eid, lines=80):
    try:
        ok, lg, _ = s.call("run_log", env=eid, lines=lines)
    except compat.SessionError:
        return None
    if not ok:
        return None
    parts = [("\n".join(map(str, v)) if isinstance(v, list) else str(v))
             for k in ("log_tail", "output", "stderr") if (v := lg.get(k))]
    return "\n".join(parts)[-4000:] or None


def save_trace(s, eid, work, tag):
    """The whole run log of a traced run (EXCEL_GATE_TRACE) into the work directory."""
    if not os.environ.get("EXCEL_GATE_TRACE"):
        return
    try:
        ok, lg, _ = s.call("run_log", env=eid, lines=2000000)
    except compat.SessionError:
        return
    with open(os.path.join(work, f"run-log-{tag}.json"), "w") as f:
        json.dump(lg if ok else {"error": lg}, f)


def backtrace(text):
    """The winedbg crash report lines of a log tail (Unhandled exception ... Backtrace: ... frames)."""
    if not text:
        return None
    i = text.find("Unhandled exception")
    if i < 0:
        i = text.find("Backtrace:")
    return text[i:i + 2500] if i >= 0 else None


def write(rec, kind):
    os.makedirs(OUT, exist_ok=True)
    p = os.path.join(OUT, f"{datetime.date.today().isoformat()}-{kind}-{rec.get('engine', 'ref1')}.json")
    # committed results: no home path, no C2R machine/session ids
    txt = json.dumps(rec, indent=1).replace(os.path.expanduser("~"), "~")
    txt = re.sub(r'\\"(MachineId|SqmMachineID|SessionID)\\": \\"[^"\\]*\\"', r'\\"\1\\": \\"-\\"', txt)
    with open(p, "w") as f:
        f.write(txt + "\n")
    log("results:", os.path.relpath(p, ROOT))
    return p


def cmd_base(argv):
    src, name = arg(argv, "--from", "wv2-pro-ref1"), arg(argv, "--name", "excel-m365-ref1")
    rid = time.strftime("%Y%m%d-%H%M%S")
    work = os.path.join(HOME, "excel-gate", "base-" + rid)
    os.makedirs(work, exist_ok=True)
    rec = {"kind": "base", "from": src, "name": name, "engine": engine_name(), "odt": ODT, "run": rid}
    odt_dir = fetch_odt()
    # EXCEL_GATE_TRACE (e.g. "+pid,+seh,+loaddll"): the configure runs are traced and their whole run
    # log saved in the work directory (debugging the install, gap excel-2)
    trace_kw = {"trace": os.environ["EXCEL_GATE_TRACE"]} if os.environ.get("EXCEL_GATE_TRACE") else {}
    rec["trace"] = trace_kw.get("trace")
    s = session(os.path.join(work, "controller.err"), internet=True)
    eid = None
    try:
        # an agent's environment is offline by default: this one downloads Office from Microsoft's CDN
        ok, env = call(s, rec, "env_create", "env_create", base=src, network="internet")
        if not ok:
            return write(rec, "base")
        eid, drive_c = env["env"], os.path.join(env["dir"], "drive_c")
        rec["env"] = eid
        ok, _ = call(s, rec, "install odt", "install", env=eid, path=odt_dir, dest="C:\\odt")
        ok, _ = call(s, rec, "install config", "install", env=eid, path=FIX, dest="C:\\compat\\excel")
        ok, out = call(s, rec, "odt extract", "run", env=eid, exe="C:\\odt\\" + ODT["file"],
                       args=["/extract:C:\\odt", "/quiet"], timeout_ms=300000, display="headless")
        eula = [f for f in os.listdir(guest_to_host(drive_c, "C:\\odt")) if re.search(r"eula|licen", f, re.I)]
        rec["odt_files"] = sorted(os.listdir(guest_to_host(drive_c, "C:\\odt")))[:40]
        rec["eula_files"] = {f: compat.sha256_file(os.path.join(guest_to_host(drive_c, "C:\\odt"), f)) for f in eula}
        if not os.path.exists(guest_to_host(drive_c, "C:\\odt\\setup.exe")):
            rec["verdict"] = "fails"
            rec["stage"] = "odt extract"
            rec["log_tail"] = run_log(s, eid)
            return write(rec, "base")
        # the Office files once from Microsoft's CDN into a host cache (setup.exe /download), then
        # installed from there: a rebuild does not download ~3 GB again, and a network failure is told
        # apart from an install failure
        srcc = os.path.join(compat.CACHE, "excel-c2r-src")
        if not os.path.isdir(os.path.join(srcc, "Office", "Data")):
            t0 = time.monotonic()
            ok, out = call(s, rec, "odt download", "run", env=eid, exe="C:\\odt\\setup.exe",
                           args=["/download", "C:\\compat\\excel\\config.xml"], timeout_ms=5400 * 1000,
                           display="headless")
            rec["download_s"] = round(time.monotonic() - t0)
            got = guest_to_host(drive_c, "C:\\odtsrc")
            if not os.path.isdir(os.path.join(got, "Office", "Data")):
                collect_c2r_logs(drive_c, rec, work)
                rec.update(verdict="fails", stage="c2r download", log_tail=run_log(s, eid))
                keep = "--keep" in argv
                if keep:
                    eid = None  # left for inspection
                return write(rec, "base")
            shutil.rmtree(srcc + ".part", ignore_errors=True)
            shutil.copytree(got, srcc + ".part")
            os.replace(srcc + ".part", srcc)
        else:
            call(s, rec, "install c2r source", "install", env=eid, path=srcc, dest="C:\\odtsrc")
        rec["c2r_source_bytes"] = compat.tree_bytes(srcc)
        t0 = time.monotonic()
        # C2R leaves its service (OfficeClickToRun.exe) running, so the run is bounded and the result
        # is judged by the files, not by the exit code alone (17004: "installation failed")
        ok, out = call(s, rec, "odt configure", "run", env=eid, exe="C:\\odt\\setup.exe",
                       args=["/configure", "C:\\compat\\excel\\config.xml"], timeout_ms=5400 * 1000,
                       display="headless", **trace_kw)
        rec["install_s"] = round(time.monotonic() - t0)
        save_trace(s, eid, work, "configure")
        rec["configure_exit"] = out.get("exit_code")
        rec["log_tail"] = run_log(s, eid)
        collect_c2r_logs(drive_c, rec, work)
        # gap excel-1 (docs/compat/excel-recipe.md section 5): the engine has no offreg.dll, so C2R's
        # StageRegistry task fails ("Failed to load OffReg.dll", 0x7e: it loads it from System32 only).
        # Recipe glue until the engine has one: C2R's own copy (Microsoft's, from this install) into
        # System32 of this environment, then the same configure once more.
        own = guest_to_host(drive_c, "C:\\Program Files\\Common Files\\Microsoft Shared\\ClickToRun\\offreg.dll")
        sysreg = guest_to_host(drive_c, "C:\\windows\\system32\\offreg.dll")
        if (not os.path.exists(guest_to_host(drive_c, EXCEL)) and any("OffReg.dll" in e for e in rec["c2r_log_errors"])
                and os.path.isfile(own) and not os.path.islink(own) and not os.path.lexists(sysreg)):
            shutil.copyfile(own, sysreg)
            rec["glue"] = ["offreg.dll from ClickToRun into System32 (gap excel-1)"]
            t0 = time.monotonic()
            ok, out = call(s, rec, "odt configure (2)", "run", env=eid, exe="C:\\odt\\setup.exe",
                           args=["/configure", "C:\\compat\\excel\\config.xml"], timeout_ms=5400 * 1000,
                           display="headless", **trace_kw)
            rec["install2_s"] = round(time.monotonic() - t0)
            save_trace(s, eid, work, "configure2")
            rec["configure2_exit"] = out.get("exit_code")
            collect_c2r_logs(drive_c, rec, work)
        exe = guest_to_host(drive_c, EXCEL)
        rec["excel_present"] = os.path.exists(exe)
        if not rec["excel_present"]:
            rec.update(verdict="fails", stage="c2r install")
            if "--keep" in argv:
                eid = None  # left for inspection (env_destroy it by hand)
            return write(rec, "base")
        rec["excel_bytes"] = os.path.getsize(exe)
        call(s, rec, "stop", "stop", env=eid)
        ok, _ = call(s, rec, "base_snapshot", "base_snapshot", env=eid, name=name)
        rec["verdict"] = "works" if ok else "fails"
        return write(rec, "base")
    finally:
        if eid:
            try:
                s.cleanup_call("env_destroy", timeout=300, env=eid)
            except compat.SessionError:
                pass
        s.close()


def collect_c2r_logs(drive_c, rec, work):
    """C2R's logs (<COMPUTER>-<date>.log in C:\\odt\\logs per the config, or the user's %TEMP%):
    copied to the run's work directory, their Unexpected / ErrorCode lines into the record."""
    errs, names = [], []
    dirs = [guest_to_host(drive_c, "C:\\odt\\logs"), guest_to_host(drive_c, "C:\\windows\\temp")]
    users = os.path.join(drive_c, "users")
    dirs += [os.path.join(users, u, "AppData", "Local", "Temp") for u in sorted(os.listdir(users))]
    dest = os.path.join(work, "c2r-logs")
    os.makedirs(dest, exist_ok=True)
    for d in dirs:
        if not os.path.isdir(d) or os.path.islink(d):
            continue
        for fn in sorted(f for f in os.listdir(d) if f.endswith(".log")):
            p = os.path.join(d, fn)
            if os.path.islink(p) or not os.path.isfile(p):
                continue  # guest-made links never lead the copy outside the environment
            names.append(fn)
            try:
                with open(p, "rb") as f:
                    raw = f.read(64 << 20)
            except OSError:
                continue
            with open(os.path.join(dest, fn), "wb") as f:
                f.write(raw)
            # C2R's own logs are UTF-16LE (with or without a BOM); the others are ANSI
            txt = (raw.decode("utf-16", "replace") if raw[:2] == b"\xff\xfe" else
                   raw.decode("utf-16-le", "replace") if raw[1:2] == b"\0" else raw.decode("latin-1"))
            errs += [ln.strip()[:400] for ln in txt.splitlines()
                     if re.search(r"\tUnexpected\t|ErrorCode\": [1-9]", ln)][-15:]
    rec["c2r_logs"], rec["c2r_log_errors"] = names[-16:], errs[-40:]


def results_file(drive_c, mode, wait_s):
    p = guest_to_host(drive_c, f"C:\\compat\\excel\\result-{mode}.txt")
    t = time.monotonic()
    txt = ""
    while time.monotonic() - t < wait_s:
        try:
            with open(p, errors="replace") as f:
                txt = f.read()
            if "done=1" in txt:
                break
        except OSError:
            txt = ""
        time.sleep(1)
    kv = {}
    for ln in txt.splitlines():
        k, _, v = ln.partition("=")
        kv[k.strip()] = v.strip()
    return kv


def grade(v):
    """A gate.vbs value -> (status, detail)."""
    if v is None:
        return "not_run", None
    if v.startswith("pass"):
        return "pass", v[4:].strip() or None
    return "fail", v


def excel_window(s, eid):
    ok, w, _ = s.call("windows", env=eid)
    ws = w.get("windows", []) if ok else []
    return next((x for x in ws if (x.get("class") or "") == "XLMAIN"), None), ws


def cmd_gate(argv):
    base, display = arg(argv, "--base", "excel-m365-ref1"), arg(argv, "--display", "headless")
    why = compat.display_refusal(display, "--allow-desktop" in argv, "excel-gate.py gate")
    if why:
        print(why, file=sys.stderr)
        sys.exit(2)
    rid = time.strftime("%Y%m%d-%H%M%S")
    work = os.path.join(HOME, "excel-gate", "gate-" + rid)
    os.makedirs(work, exist_ok=True)
    rec = {"kind": "gate", "base": base, "display": display, "run": rid, "engine": engine_name(), "checks": {}}
    chk = rec["checks"]

    def put(name, status, detail=None):
        chk[name] = {"status": status, **({"detail": detail} if detail else {})}
        log(f"   {name}: {status}{' ' + str(detail)[:200] if detail else ''}")

    s = session(os.path.join(work, "controller.err"), internet="--internet" in argv)
    eid = None
    try:
        ok, env = call(s, rec, "env_create", "env_create", base=base,
                       network="internet" if "--internet" in argv else "off")
        if not ok:
            rec["verdict"] = "not_run"
            return write(rec, "gate")
        eid, drive_c = env["env"], os.path.join(env["dir"], "drive_c")
        call(s, rec, "install fixtures", "install", env=eid, path=FIX, dest="C:\\compat\\excel")
        call(s, rec, "registry", "run", env=eid, exe="C:\\windows\\regedit.exe",
             args=["/S", "C:\\compat\\excel\\gate.reg"], timeout_ms=120000, display="headless")
        with unitrun.SlotLock("apps", cmd="excel-gate.py gate"):
            # Office's App-V subsystem (AppVIsvSubsystems64, loaded by EXCEL.EXE) talks to ClickToRunSvc
            # over RPC in its DllMain: make sure the service runs (1056 = already running) before the
            # launch, so a failure there is the App-V gap (excel-2), not a stopped service
            ok, out = call(s, rec, "start ClickToRunSvc", "run", env=eid, exe="C:\\windows\\system32\\sc.exe",
                           args=["start", "ClickToRunSvc"], timeout_ms=120000, display="headless")
            rec["c2r_service_start"] = {"exit": out.get("exit_code"), "output": (out.get("output") or "")[:400]}
            time.sleep(8)
            t0 = time.monotonic()
            ok, out = call(s, rec, "launch", "launch", env=eid, exe=EXCEL, args=["C:\\compat\\excel\\data.csv"],
                           ready_ms=60000, display=display)
            win = None
            while ok and time.monotonic() - t0 < 180 and not win:
                win, ws = excel_window(s, eid)
                if not win:
                    time.sleep(2)
            rec["window_s"] = round(time.monotonic() - t0, 1) if win else None
            _, ws = excel_window(s, eid)
            rec["windows"] = [{"class": x.get("class"), "title": x.get("title")} for x in ws][:12]
            if not win:
                lt = run_log(s, eid)
                rec["log_tail"] = lt
                put("open", "fail", backtrace(lt) or f"no XLMAIN window in 180 s (saw {rec['windows'][:4]})")
                for c in CHECKS[1:]:
                    put(c, "blocked", "open failed")
            else:
                put("open", "pass", f"{rec['window_s']} s, title {win.get('title')!r}")
                time.sleep(10)  # let first-run, sign-in and licence dialogs appear
                _, ws = excel_window(s, eid)
                titles = " | ".join(x.get("title") or "" for x in ws)
                rec["windows"] = [{"class": x.get("class"), "title": x.get("title")} for x in ws][:12]
                sh = os.path.join(work, "open.png")
                compat_shot(s, eid, win["hwnd"], sh)
                # dismiss sign-in / first-run dialogs (Escape on every non-Excel top window)
                for x in ws:
                    if x is not win and x.get("hwnd") and (x.get("class") or "") not in ("XLMAIN",):
                        s.call("key", env=eid, hwnd=x["hwnd"], key="escape")
                # keys first (they need the GUI instance's CSV sheet), then the COM checks
                s.call("key", env=eid, hwnd=win["hwnd"], key="ctrl+home", sync=True)
                s.call("key", env=eid, hwnd=win["hwnd"], key="ctrl+down", sync=True)
                ok1, _, _ = s.call("run", env=eid, exe="C:\\windows\\system32\\cscript.exe",
                                   args=["//nologo", "C:\\compat\\excel\\gate.vbs", "keys"], timeout_ms=120000,
                                   display=display)
                k1 = results_file(drive_c, "keys", 10)
                # a lone Alt tap opens the KeyTips (helper key name "alt", I9), then Home > Align > Center
                for k in ("alt", "h", "a", "c"):
                    s.call("key", env=eid, hwnd=win["hwnd"], key=k, sync=True)
                    time.sleep(0.7)
                compat_shot(s, eid, win["hwnd"], os.path.join(work, "keytips.png"))
                s.call("key", env=eid, hwnd=win["hwnd"], key="escape")
                s.call("run", env=eid, exe="C:\\windows\\system32\\cscript.exe",
                       args=["//nologo", "C:\\compat\\excel\\gate.vbs", "keys"], timeout_ms=120000, display=display)
                k2 = results_file(drive_c, "keys", 10)
                rec["keys"] = {"before_alt": k1, "after_alt": k2}
                if k1.get("com") != "pass":
                    put("win_keys", "blocked", "COM unavailable: " + str(k1.get("com") or k1)[:200])
                    put("alt_keys", "blocked", "COM unavailable")
                else:
                    a1 = k1.get("active_cell")
                    put("win_keys", "pass" if a1 == "$A$6" else "fail", f"active cell {a1} after ctrl+home, ctrl+down")
                    al = k2.get("active_align")
                    put("alt_keys", "pass" if al == "-4108" else "fail",
                        f"HorizontalAlignment {al} after alt, h, a, c (xlCenter = -4108)")
                s.call("run", env=eid, exe="C:\\windows\\system32\\cscript.exe",
                       args=["//nologo", "C:\\compat\\excel\\gate.vbs", "full"], timeout_ms=600000, display=display)
                kv = results_file(drive_c, "full", 30)
                rec["vbs"] = kv
                rec["version"] = kv.get("version")
                st, d = grade(kv.get("com"))
                put("com", st, d or kv.get("rot"))
                for c in ("edit", "vba", "power_query", "data_model"):
                    st, d = grade(kv.get(c))
                    if st == "not_run" and chk["com"]["status"] != "pass":
                        st, d = "blocked", "COM unavailable"
                    put(c, st, d)
                unl = bool(RFM_RE.search(titles)) or chk["edit"]["status"] == "fail"
                put("licence", "unlicensed" if unl else "licensed", titles[:300])
                if unl:  # an unlicensed Excel refuses these by design: not an engine failure
                    for c in ("edit", "vba", "power_query", "data_model"):
                        if chk[c]["status"] == "fail":
                            chk[c] = {"status": "blocked", "detail": "unlicensed (RFM): " + str(chk[c].get("detail"))[:300]}
                lt = run_log(s, eid)
                bt = backtrace(lt)
                if bt:
                    rec["backtrace"] = bt
                if not compat.is_alive(s, eid):
                    rec["exited"] = True
                    rec["log_tail"] = lt
            call(s, rec, "stop", "stop", env=eid)
        fails = [c for c in CHECKS if chk.get(c, {}).get("status") == "fail"]
        rec["verdict"] = "fails" if chk.get("open", {}).get("status") != "pass" else (
            "works_with_gaps" if fails or any(v["status"] == "blocked" for v in chk.values()) else "works")
        rec["gaps"] = fails
        return write(rec, "gate")
    finally:
        if eid:
            try:
                s.cleanup_call("env_destroy", timeout=300, env=eid)
            except compat.SessionError:
                pass
        s.close()


def compat_shot(s, eid, hwnd, path):
    import base64
    try:
        ok, _, raw = s.call("screenshot", env=eid, hwnd=hwnd, full=True)
        if ok:
            with open(path, "wb") as f:
                f.write(base64.b64decode(raw["content"][1]["data"]))
    except (KeyError, IndexError, ValueError, OSError, compat.SessionError):
        pass


def selftest():
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    try:
        with contextlib.redirect_stderr(io.StringIO()) as err:
            cmd_gate(["--display", "desktop"])
        raise AssertionError("excel-gate gate --display desktop was not refused")
    except SystemExit as x:
        assert x.code == 2 and "refusing" in err.getvalue(), (x.code, err.getvalue())
    print("excel-gate selftest ok")
    return 0


def main(argv):
    if argv[:1] == ["selftest"]:
        return selftest()
    if not argv or argv[0] not in ("base", "gate"):
        print(__doc__)
        return 2
    {"base": cmd_base, "gate": cmd_gate}[argv[0]](argv[1:])
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
