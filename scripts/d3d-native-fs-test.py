#!/usr/bin/env python3 -I
"""Gate test for DXGI fullscreen on the real native i386 route (libvmmate_d3d_ndll.dylib +
i686 vmmate_d3d.dll) compared against x86_64 in a fresh environment of the reference engine.

Usage: python3 -I scripts/d3d-native-fs-test.py [--engine NAME] [--base BASE] [--timeout S]
       python3 -I scripts/d3d-native-fs-test.py --selftest

Builds nothing (all binaries and DLLs must be built beforehand, e.g. by check.sh's pre-GPU
gates). Runs `vmmate-fixture.exe --dxgi-fs` for i386 (with VMMATE_X86_NDLL_D3D_LIB pointing
at the built libvmmate_d3d_ndll.dylib) and for x86_64, requires native mode on i386 (no silent
fallback to the i686 COM path and no provider load/ABI error), prints one line per check and a
final summary, and exits non-zero on any failure, mismatch, missing summary or timeout.
"""
import argparse
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import jobs  # noqa: E402
import winetest  # noqa: E402

REQUIRED_CHECKS = (
    "get_adapter",
    "enum_outputs_and_modes",
    "set_fullscreen_true",
    "get_fullscreen_state",
    "present",
    "focus_loss",
    "resize_target",
    "resize_buffers_zero",
    "leave_fullscreen",
    "release_while_fullscreen",
    "create_windowed_false",
    "create_device_and_swap_chain_windowed_false",
    "window_destroyed_first",
    "create_errors",
    "create_flags",
    "class_linkage",
)

NULL_ADAPTER_CHECKS = (
    "null_adapter_create_windowed_false",
)

RWSUB_CHECKS = (
    "rw_write_box_read_box",
    "rw_read_full",
    "rw_staging_mip0",
    "rw_mip1_write_read",
    "rw_staging_mip1",
    "plain_write_box_read_box",
    "plain_read_full",
    "plain_staging_mip0",
    "plain_mip1_write_read",
    "plain_staging_mip1",
)

NATIVE_REQUIRED_LINE = "wow64face: native mode"
NATIVE_FORBIDDEN_LINES = (
    "vmmate-d3d: swap chain hwnd",
    "no D3D provider",
    "speaks ABI",
)


def target_dir():
    """Cargo target directory (honours CARGO_TARGET_DIR, relative to ROOT when not absolute)."""
    t = os.environ.get("CARGO_TARGET_DIR")
    if not t:
        return os.path.join(ROOT, "target")
    return t if os.path.isabs(t) else os.path.join(ROOT, t)


def logdir():
    return os.path.join(target_dir(), "d3d-native-fs-test")


def artifacts():
    """Paths of every pre-built artifact this gate runs (never builds inside the GPU section)."""
    td = target_dir()
    i686 = os.path.join(td, "i686-pc-windows-gnu", "release")
    x64 = os.path.join(td, "x86_64-pc-windows-gnu", "release")
    return {
        "ndll": os.path.join(td, "aarch64-apple-darwin", "release", "libvmmate_d3d_ndll.dylib"),
        "i686_exe": os.path.join(i686, "vmmate-fixture.exe"),
        "i686_dlls": [os.path.join(i686, f) for f in ("vmmate_d3d.dll", "d3d11.dll", "dxgi.dll")],
        "x64_exe": os.path.join(x64, "vmmate-fixture.exe"),
        "x64_dlls": [os.path.join(x64, f) for f in ("vmmate_d3d.dll", "d3d11.dll", "dxgi.dll")],
    }


def parse_report(text):
    """Parse `--dxgi-fs` report text into (checks: dict[str, (bool, str)], summary: (int, int) | None)."""
    checks = {}
    summary = None
    for raw in text.splitlines():
        ln = raw.strip()
        if ln.startswith("CHECK "):
            parts = ln.split(" ", 3)
            if len(parts) >= 3 and parts[2] in ("PASS", "FAIL"):
                name = parts[1]
                ok = parts[2] == "PASS"
                detail = parts[3] if len(parts) > 3 else ""
                checks[name] = (ok, detail)
        elif ln.startswith("SUMMARY "):
            kv = {}
            for tok in ln.split()[1:]:
                if "=" in tok:
                    k, v = tok.split("=", 1)
                    try:
                        kv[k] = int(v)
                    except ValueError:
                        pass
            if "pass" in kv and "fail" in kv:
                summary = (kv["pass"], kv["fail"])
    return checks, summary


def check_native_logs(combined_log):
    """Verify the i386 run stayed on the native provider route (never fell back to i686 COM)."""
    errors = []
    if NATIVE_REQUIRED_LINE not in combined_log:
        errors.append(f"missing required log line {NATIVE_REQUIRED_LINE!r}")
    for bad in NATIVE_FORBIDDEN_LINES:
        if bad in combined_log:
            errors.append(f"forbidden fallback/provider log line present: {bad!r}")
    return errors


def evaluate_side(
    arch,
    rc,
    timed_out,
    report_text,
    combined_log,
    required_checks=REQUIRED_CHECKS,
    check_native=None,
):
    """Evaluate one arch run. Returns (checks, errors)."""
    if check_native is None:
        check_native = arch == "i386"
    errors = []
    if timed_out:
        errors.append(f"{arch}: timed out")
    if rc != 0:
        errors.append(f"{arch}: exit code {rc}")
    checks, summary = parse_report(report_text)
    if summary is None:
        errors.append(f"{arch}: missing SUMMARY line")
    else:
        p, f = summary
        if f != 0:
            errors.append(f"{arch}: SUMMARY reports {f} failed checks")
        if p + f != len(checks):
            errors.append(f"{arch}: SUMMARY counts ({p}+{f}) disagree with {len(checks)} parsed checks")
    for req in required_checks:
        if req not in checks:
            errors.append(f"{arch}: missing required check {req!r}")
    for name, (ok, detail) in checks.items():
        if not ok:
            errors.append(f"{arch}: check {name} FAIL ({detail})")
    if check_native:
        for err in check_native_logs(combined_log):
            errors.append(f"{arch}: {err}")
    return checks, errors


def old_route_errors(label, log):
    """A creation the provider refused: the objects under test would be on the i686 route."""
    return [f"{label}: {ln.strip()}" for ln in log.splitlines() if "stays i686" in ln]


def extract_hashes(detail):
    """Extract `hash=<hex>` / `*_hash=<hex>` tokens from a check detail string."""
    hashes = {}
    for tok in detail.split():
        if "=" in tok:
            k, v = tok.split("=", 1)
            if k == "hash" or k.endswith("_hash"):
                hashes[k] = v
    return hashes


def evaluate_pair(i386_res, x64_res, compare_hashes=False):
    """Compare i386 and x86_64 check sets and outcomes. Returns list of error strings."""
    i_checks, i_errs = i386_res
    x_checks, x_errs = x64_res
    errors = list(i_errs) + list(x_errs)
    if set(i_checks) != set(x_checks):
        errors.append(
            f"check set mismatch: i386-only={sorted(set(i_checks) - set(x_checks))} "
            f"x86_64-only={sorted(set(x_checks) - set(i_checks))}"
        )
    for name in sorted(set(i_checks) & set(x_checks)):
        if i_checks[name][0] != x_checks[name][0]:
            errors.append(
                f"check {name} disagrees: i386={'PASS' if i_checks[name][0] else 'FAIL'} "
                f"x86_64={'PASS' if x_checks[name][0] else 'FAIL'}"
            )
        if compare_hashes:
            ih = extract_hashes(i_checks[name][1])
            xh = extract_hashes(x_checks[name][1])
            if not ih or not xh:
                errors.append(f"check {name} missing hash: i386={ih} x86_64={xh}")
            elif ih != xh:
                errors.append(f"check {name} hash mismatch: i386={ih} x86_64={xh}")
    return errors


def selftest():
    good_report = "\n".join(
        [f"CHECK {c} PASS ok" for c in REQUIRED_CHECKS]
        + [f"SUMMARY pass={len(REQUIRED_CHECKS)} fail=0"]
    )
    good_log = "vmmate-d3d: wow64face: native mode (VMMATE_D3D_WOW64_NATIVE=0 turns it off)\n"

    # 1. Both passing with native mode log
    r_i = evaluate_side("i386", 0, False, good_report, good_log)
    r_x = evaluate_side("x86_64", 0, False, good_report, "")
    assert evaluate_pair(r_i, r_x) == [], (r_i, r_x)

    # 2. Silent fallback: missing native mode line
    _, errs = evaluate_side("i386", 0, False, good_report, "some unrelated log\n")
    assert any("missing required log line" in e for e in errs), errs

    # 3. Forbidden fallback/provider lines fail even if native line also present
    for bad in NATIVE_FORBIDDEN_LINES:
        _, errs = evaluate_side("i386", 0, False, good_report, good_log + f"line: {bad} here\n")
        assert any(bad in e for e in errs), (bad, errs)

    # 4. Missing summary fails
    no_summary = "\n".join(f"CHECK {c} PASS ok" for c in REQUIRED_CHECKS)
    _, errs = evaluate_side("x86_64", 0, False, no_summary, "")
    assert any("missing SUMMARY" in e for e in errs), errs

    # 5. Failing check fails
    bad_report = good_report.replace("CHECK present PASS ok", "CHECK present FAIL hr=0x887a0005")
    bad_report = bad_report.replace(
        f"SUMMARY pass={len(REQUIRED_CHECKS)} fail=0",
        f"SUMMARY pass={len(REQUIRED_CHECKS) - 1} fail=1",
    )
    _, errs = evaluate_side("i386", 0, False, bad_report, good_log)
    assert any("present FAIL" in e for e in errs), errs

    # 6. Missing required check fails
    short_report = "\n".join(
        [f"CHECK {c} PASS ok" for c in REQUIRED_CHECKS[:-1]]
        + [f"SUMMARY pass={len(REQUIRED_CHECKS) - 1} fail=0"]
    )
    _, errs = evaluate_side("x86_64", 0, False, short_report, "")
    assert any("missing required check" in e for e in errs), errs

    # 7. Timeout fails
    _, errs = evaluate_side("i386", 124, True, good_report, good_log)
    assert any("timed out" in e for e in errs), errs

    # 8. Arch disagreement fails
    r_bad_i = evaluate_side("i386", 0, False, bad_report, good_log)
    errs = evaluate_pair(r_bad_i, r_x)
    assert any("disagrees" in e for e in errs), errs

    # 9. Null-adapter mode: single check passes on both, and i386 allows the i686 COM route log
    null_good = "CHECK null_adapter_create_windowed_false PASS ok\nSUMMARY pass=1 fail=0\n"
    null_i686_log = "vmmate-d3d: swap chain hwnd 0x10040 640x480\n"
    rn_i = evaluate_side(
        "i386-null-adapter", 0, False, null_good, null_i686_log,
        required_checks=NULL_ADAPTER_CHECKS, check_native=False,
    )
    rn_x = evaluate_side(
        "x86_64-null-adapter", 0, False, null_good, "",
        required_checks=NULL_ADAPTER_CHECKS, check_native=False,
    )
    assert evaluate_pair(rn_i, rn_x) == [], (rn_i, rn_x)

    # 10. Null-adapter mode fails when its single check fails or is missing
    null_bad = "CHECK null_adapter_create_windowed_false FAIL entered=false\nSUMMARY pass=0 fail=1\n"
    rn_bad_i = evaluate_side(
        "i386-null-adapter", 1, False, null_bad, null_i686_log,
        required_checks=NULL_ADAPTER_CHECKS, check_native=False,
    )
    assert any("null_adapter_create_windowed_false FAIL" in e for e in rn_bad_i[1]), rn_bad_i
    errs = evaluate_pair(rn_bad_i, rn_x)
    assert any("disagrees" in e for e in errs), errs
    _, errs = evaluate_side(
        "x86_64-null-adapter", 0, False, "SUMMARY pass=0 fail=0\n", "",
        required_checks=NULL_ADAPTER_CHECKS, check_native=False,
    )
    assert any("missing required check 'null_adapter_create_windowed_false'" in e for e in errs), errs

    # 11. CARGO_TARGET_DIR resolution
    saved = os.environ.get("CARGO_TARGET_DIR")
    try:
        with tempfile.TemporaryDirectory() as td:
            os.environ["CARGO_TARGET_DIR"] = td
            a = artifacts()
            assert a["ndll"] == os.path.join(td, "aarch64-apple-darwin", "release", "libvmmate_d3d_ndll.dylib")
            assert a["i686_exe"] == os.path.join(td, "i686-pc-windows-gnu", "release", "vmmate-fixture.exe")
            assert logdir() == os.path.join(td, "d3d-native-fs-test")
    finally:
        if saved is None:
            os.environ.pop("CARGO_TARGET_DIR", None)
        else:
            os.environ["CARGO_TARGET_DIR"] = saved

    # 12. --d3d11-rwsub mode: passing with identical hashes (including *_hash) and native log
    rw_good = "\n".join(
        [
            f"CHECK {c} PASS box_hash=1111111111111111 full_hash=2222222222222222 match=true"
            if c.endswith("_mip1_write_read")
            else f"CHECK {c} PASS hash=0123456789abcdef match=true"
            for c in RWSUB_CHECKS
        ]
        + [f"SUMMARY pass={len(RWSUB_CHECKS)} fail=0"]
    )
    rrw_i = evaluate_side(
        "i386-rwsub", 0, False, rw_good, good_log,
        required_checks=RWSUB_CHECKS, check_native=True,
    )
    rrw_x = evaluate_side(
        "x86_64-rwsub", 0, False, rw_good, "",
        required_checks=RWSUB_CHECKS, check_native=False,
    )
    assert evaluate_pair(rrw_i, rrw_x, compare_hashes=True) == [], (rrw_i, rrw_x)

    # 13. --d3d11-rwsub fails on silent i386 fallback (missing native log)
    _, errs = evaluate_side(
        "i386-rwsub", 0, False, rw_good, "unrelated log\n",
        required_checks=RWSUB_CHECKS, check_native=True,
    )
    assert any("missing required log line" in e for e in errs), errs

    refused = "vmmate-d3d: wow64face: the provider refused native mode (reason 4); kind 2 stays i686"
    assert old_route_errors("i386-rwsub", good_log + "\n" + refused) == [f"i386-rwsub: {refused}"]
    assert old_route_errors("i386-rwsub", good_log) == []

    # 14. --d3d11-rwsub fails when any hash differs between i386 and x86_64
    rw_diff_hash = rw_good.replace(
        "CHECK rw_staging_mip0 PASS hash=0123456789abcdef",
        "CHECK rw_staging_mip0 PASS hash=fedcba9876543210",
    )
    rrw_bad_hash = evaluate_side(
        "i386-rwsub", 0, False, rw_diff_hash, good_log,
        required_checks=RWSUB_CHECKS, check_native=True,
    )
    errs = evaluate_pair(rrw_bad_hash, rrw_x, compare_hashes=True)
    assert any("rw_staging_mip0 hash mismatch" in e for e in errs), errs

    # 15. --d3d11-rwsub fails when a check omits its hash token
    rw_no_hash = rw_good.replace(
        "CHECK rw_read_full PASS hash=0123456789abcdef match=true",
        "CHECK rw_read_full PASS match=true",
    )
    rrw_no_hash = evaluate_side(
        "x86_64-rwsub", 0, False, rw_no_hash, "",
        required_checks=RWSUB_CHECKS, check_native=False,
    )
    errs = evaluate_pair(rrw_i, rrw_no_hash, compare_hashes=True)
    assert any("rw_read_full missing hash" in e for e in errs), errs

    print("d3d-native-fs-test selftest: ok")


def register_hung_env(e, server):
    """Register a timed-out GPU env's wineserver as a hung-gpu job (never SIGKILLed mid-GPU)."""
    st = os.stat(e.prefix)
    sdir = os.path.realpath(f"/tmp/.wine-{os.getuid()}/server-{st.st_dev:x}-{st.st_ino:x}")
    exe = os.path.realpath(server)
    env_id = e.env["env"]
    r = subprocess.run(["lsof", "-t", "-a", "-d", "cwd", sdir], capture_output=True, text=True)
    for p in r.stdout.split():
        comm = subprocess.run(["ps", "-o", "comm=", "-p", p], capture_output=True, text=True).stdout.strip()
        if not comm or os.path.realpath(comm) != exe:
            continue
        before = jobs.pid_start(int(p))
        owner = os.environ.get("VMMATE_LANE") or "-"
        reg = subprocess.run(
            [sys.executable, "-I", os.path.join(ROOT, "scripts", "jobs.py"), "register",
             "--owner", owner, "--purpose", f"hung GPU env {env_id}", "--pid", p,
             "--deadline", "+2h", "--kind", "hung-gpu",
             "--cmd", f"{server} (WINEPREFIX={e.prefix})"],
            capture_output=True, text=True,
        )
        path = reg.stdout.strip()
        if reg.returncode != 0 or not before or jobs.pid_start(int(p)) != before:
            if path and os.path.exists(path):
                os.remove(path)
            return
        print(f"d3d-native-fs-test: registered wineserver {p} of hung env {env_id} (kind hung-gpu)", flush=True)
        return


def run_arch(
    eng,
    e,
    label,
    exe_dst,
    report_win,
    report_host,
    d3d_log_win,
    d3d_log_host,
    extra_env,
    timeout,
    out,
    extra_args=(),
    mode="--dxgi-fs",
):
    if os.path.exists(report_host):
        os.remove(report_host)
    if os.path.exists(d3d_log_host):
        os.remove(d3d_log_host)
    env = {
        **e.run_env,
        "WINEDLLOVERRIDES": "d3d11=n;dxgi=n",
        "VMMATE_D3D_LOG": d3d_log_win,
        **extra_env,
    }
    outlog = os.path.join(out, f"output-{label}-{os.getpid()}.log")
    timed_out = False
    with open(outlog, "wb") as w:
        p = subprocess.Popen(
            [eng.wine, exe_dst, mode, report_win, *extra_args],
            env=env,
            cwd=e.drive_c,
            start_new_session=True,
            stdout=w,
            stderr=subprocess.STDOUT,
        )
    try:
        rc = p.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        rc, timed_out = 124, True
        register_hung_env(e, eng.server)
    proc_log = open(outlog, errors="replace").read() if os.path.exists(outlog) else ""
    d3d_log = open(d3d_log_host, errors="replace").read() if os.path.exists(d3d_log_host) else ""
    if d3d_log:
        shutil.copy(d3d_log_host, os.path.join(out, f"d3d-{label}.log"))
    report_text = open(report_host, errors="replace").read() if os.path.exists(report_host) else ""
    return rc, timed_out, report_text, proc_log + "\n" + d3d_log, outlog


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine", default=os.environ.get("VMMATE_GATE_ENGINE") or "wine-arm64x-wow-ref1")
    ap.add_argument("--base", default=os.environ.get("VMMATE_GATE_BASE_FULL") or "win64-ref1-full")
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        selftest()
        return

    arts = artifacts()
    missing = [
        p for p in [arts["ndll"], arts["i686_exe"], arts["x64_exe"], *arts["i686_dlls"], *arts["x64_dlls"]]
        if not os.path.isfile(p)
    ]
    if missing:
        print("d3d-native-fs-test: FAIL: missing pre-built artifacts (must be built before the GPU section):",
              flush=True)
        for p in missing:
            print(f"  {p}", flush=True)
        sys.exit(2)

    out = logdir()
    os.makedirs(out, exist_ok=True)
    eng = winetest.Engine(a.engine, a.base, out)
    try:
        e = eng.env_for(True)
        # Ensure the freshly built i686 vmmate_d3d.dll and its d3d11/dxgi forwarders are in syswow64
        # (env_for stopped wineserver in strip_emulate_modeset, so no stale handles are open).
        wow64 = os.path.join(e.drive_c, "windows", "syswow64")
        os.makedirs(wow64, exist_ok=True)
        for src in arts["i686_dlls"]:
            shutil.copy2(src, os.path.join(wow64, os.path.basename(src)))

        shutil.copy2(arts["i686_exe"], os.path.join(e.drive_c, "vmmate_dxgi_fs_i386.exe"))
        shutil.copy2(arts["x64_exe"], os.path.join(e.drive_c, "vmmate_dxgi_fs_x86_64.exe"))

        i386_env = {
            "VMMATE_X86_NDLL_D3D_LIB": arts["ndll"],
            "VMMATE_D3D_WOW64_NATIVE": "1",
        }

        i_rc, i_to, i_rep, i_log, i_outlog = run_arch(
            eng, e, "i386",
            "C:\\vmmate_dxgi_fs_i386.exe",
            "C:\\dxgi-fs-i386.txt", os.path.join(e.drive_c, "dxgi-fs-i386.txt"),
            "C:\\d3d-fs-i386.log", os.path.join(e.drive_c, "d3d-fs-i386.log"),
            i386_env,
            a.timeout, out,
        )
        i_res = evaluate_side("i386", i_rc, i_to, i_rep, i_log)
        for name, (ok, detail) in i_res[0].items():
            print(f"[i386] CHECK {name} {'PASS' if ok else 'FAIL'} {detail}", flush=True)

        if i_to:
            print("d3d-native-fs-test: SUMMARY i386 timed out; skipping remaining runs", flush=True)
            sys.exit(124)

        x_rc, x_to, x_rep, x_log, x_outlog = run_arch(
            eng, e, "x86_64",
            "C:\\vmmate_dxgi_fs_x86_64.exe",
            "C:\\dxgi-fs-x86_64.txt", os.path.join(e.drive_c, "dxgi-fs-x86_64.txt"),
            "C:\\d3d-fs-x86_64.log", os.path.join(e.drive_c, "d3d-fs-x86_64.log"),
            {},
            a.timeout, out,
        )
        x_res = evaluate_side("x86_64", x_rc, x_to, x_rep, x_log)
        for name, (ok, detail) in x_res[0].items():
            print(f"[x86_64] CHECK {name} {'PASS' if ok else 'FAIL'} {detail}", flush=True)

        if x_to:
            print("d3d-native-fs-test: SUMMARY x86_64 timed out; skipping null-adapter runs", flush=True)
            sys.exit(124)

        in_rc, in_to, in_rep, in_log, in_outlog = run_arch(
            eng, e, "i386-null-adapter",
            "C:\\vmmate_dxgi_fs_i386.exe",
            "C:\\dxgi-fs-null-i386.txt", os.path.join(e.drive_c, "dxgi-fs-null-i386.txt"),
            "C:\\d3d-fs-null-i386.log", os.path.join(e.drive_c, "d3d-fs-null-i386.log"),
            i386_env,
            a.timeout, out,
            extra_args=("null-adapter",),
        )
        in_res = evaluate_side(
            "i386-null-adapter", in_rc, in_to, in_rep, in_log,
            required_checks=NULL_ADAPTER_CHECKS, check_native=False,
        )
        for name, (ok, detail) in in_res[0].items():
            print(f"[i386-null-adapter] CHECK {name} {'PASS' if ok else 'FAIL'} {detail}", flush=True)

        if in_to:
            print("d3d-native-fs-test: SUMMARY i386-null-adapter timed out; skipping x86_64-null-adapter", flush=True)
            sys.exit(124)

        xn_rc, xn_to, xn_rep, xn_log, xn_outlog = run_arch(
            eng, e, "x86_64-null-adapter",
            "C:\\vmmate_dxgi_fs_x86_64.exe",
            "C:\\dxgi-fs-null-x86_64.txt", os.path.join(e.drive_c, "dxgi-fs-null-x86_64.txt"),
            "C:\\d3d-fs-null-x86_64.log", os.path.join(e.drive_c, "d3d-fs-null-x86_64.log"),
            {},
            a.timeout, out,
            extra_args=("null-adapter",),
        )
        xn_res = evaluate_side(
            "x86_64-null-adapter", xn_rc, xn_to, xn_rep, xn_log,
            required_checks=NULL_ADAPTER_CHECKS, check_native=False,
        )
        for name, (ok, detail) in xn_res[0].items():
            print(f"[x86_64-null-adapter] CHECK {name} {'PASS' if ok else 'FAIL'} {detail}", flush=True)

        if xn_to:
            print("d3d-native-fs-test: SUMMARY x86_64-null-adapter timed out; skipping rwsub runs", flush=True)
            sys.exit(124)

        irw_rc, irw_to, irw_rep, irw_log, irw_outlog = run_arch(
            eng, e, "i386-rwsub",
            "C:\\vmmate_dxgi_fs_i386.exe",
            "C:\\d3d11-rwsub-i386.txt", os.path.join(e.drive_c, "d3d11-rwsub-i386.txt"),
            "C:\\d3d-rwsub-i386.log", os.path.join(e.drive_c, "d3d-rwsub-i386.log"),
            i386_env,
            a.timeout, out,
            mode="--d3d11-rwsub",
        )
        irw_res = evaluate_side(
            "i386-rwsub", irw_rc, irw_to, irw_rep, irw_log,
            required_checks=RWSUB_CHECKS, check_native=True,
        )
        irw_res[1].extend(old_route_errors("i386-rwsub", irw_log))
        for name, (ok, detail) in irw_res[0].items():
            print(f"[i386-rwsub] CHECK {name} {'PASS' if ok else 'FAIL'} {detail}", flush=True)

        if irw_to:
            print("d3d-native-fs-test: SUMMARY i386-rwsub timed out; skipping x86_64-rwsub", flush=True)
            sys.exit(124)

        xrw_rc, xrw_to, xrw_rep, xrw_log, xrw_outlog = run_arch(
            eng, e, "x86_64-rwsub",
            "C:\\vmmate_dxgi_fs_x86_64.exe",
            "C:\\d3d11-rwsub-x86_64.txt", os.path.join(e.drive_c, "d3d11-rwsub-x86_64.txt"),
            "C:\\d3d-rwsub-x86_64.log", os.path.join(e.drive_c, "d3d-rwsub-x86_64.log"),
            {},
            a.timeout, out,
            mode="--d3d11-rwsub",
        )
        xrw_res = evaluate_side(
            "x86_64-rwsub", xrw_rc, xrw_to, xrw_rep, xrw_log,
            required_checks=RWSUB_CHECKS, check_native=False,
        )
        for name, (ok, detail) in xrw_res[0].items():
            print(f"[x86_64-rwsub] CHECK {name} {'PASS' if ok else 'FAIL'} {detail}", flush=True)

        errors = (
            evaluate_pair(i_res, x_res)
            + evaluate_pair(in_res, xn_res)
            + evaluate_pair(irw_res, xrw_res, compare_hashes=True)
        )
        if errors:
            for err in errors:
                print(f"d3d-native-fs-test: FAIL: {err}", flush=True)
            print(
                f"d3d-native-fs-test: SUMMARY FAIL i386={len(i_res[0])} checks, "
                f"x86_64={len(x_res[0])} checks, null_i386={len(in_res[0])}, "
                f"null_x86_64={len(xn_res[0])}, rwsub_i386={len(irw_res[0])}, "
                f"rwsub_x86_64={len(xrw_res[0])}, {len(errors)} errors",
                flush=True,
            )
            sys.exit(124 if xrw_to else 1)

        for p in (i_outlog, x_outlog, in_outlog, xn_outlog, irw_outlog, xrw_outlog):
            if os.path.exists(p):
                os.remove(p)
        print(
            f"d3d-native-fs-test: SUMMARY PASS i386={len(i_res[0])}/{len(REQUIRED_CHECKS)} "
            f"x86_64={len(x_res[0])}/{len(REQUIRED_CHECKS)} "
            f"null_i386={len(in_res[0])}/{len(NULL_ADAPTER_CHECKS)} "
            f"null_x86_64={len(xn_res[0])}/{len(NULL_ADAPTER_CHECKS)} "
            f"rwsub_i386={len(irw_res[0])}/{len(RWSUB_CHECKS)} "
            f"rwsub_x86_64={len(xrw_res[0])}/{len(RWSUB_CHECKS)} (native mode verified)",
            flush=True,
        )
    finally:
        eng.close()


if __name__ == "__main__":
    main()
