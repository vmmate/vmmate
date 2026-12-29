"""vmmate-d3d's Windows-only unit tests (src/com/*_tests.rs: reference counting under
concurrency, the multithread lock, DXGI fullscreen) under Wine, in a fresh environment of
a native engine (the reference engine by default).

Usage: python3 -I scripts/d3d-wine-tests.py [--engine NAME] [--base BASE] [--timeout S]
       [--env K=V ...] [--release] [--arch x86_64|i686] [test filter...]
       python3 -I scripts/d3d-wine-tests.py --selftest
A test that skips for lack of a GPU executor (com::executor_or_skip) fails a passing run: on the
engine every test must run (only linux-pregate.sh's plain Wine skips them).
Builds the test harness (x86_64, or i686 with --arch i686: the 32-bit Direct3D 8/9 paths, with Wine's 32-bit
dxgi.dll from lib/wine/i386-windows as syswow64/dxgi_wine.dll, removed again after the run), runs it (one test at a time: the tests make their own
threads), prints its output (and keeps the d3d log in <target dir>/d3d-wine-tests) and exits
with its status (124: a test hung; 1 also when it exited 0 without libtest's "test result:" line). A device opens the GPU executor: run it under the
gpu-tests lock (check.sh's gpu_gate, or scripts/with-lock.sh gpu-tests).
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import jobs  # noqa: E402
import winetest  # noqa: E402


# what com::executor_or_skip prints for a test it skips (crates/vmmate-d3d/src/com.rs): plain Wine has no
# winemagic, so linux-pregate.sh expects these lines; here, on the engine, any one fails the run (an engine
# that lost its GPU executor would otherwise pass with the executor tests skipped)
NO_EXECUTOR = ": skipped: no GPU executor"


def executor_skips(lines):
    """The lines saying a test was skipped for lack of a GPU executor."""
    return [ln for ln in lines if NO_EXECUTOR in ln]


def verdict(rc, skips):
    """The run's exit status: a passing run with any executor skip fails (1)."""
    return 1 if rc == 0 and skips else rc


def selftest():
    out = ["test com::fullscreen_tests::fullscreen_styles_and_back ... ok",
           "fullscreen_styles_and_back: skipped: no GPU executor (winemagic.drv's magic_gpu_attach is absent)",
           "tessellated_pipelines_draw_patches: skipped: the engine's GPU executor is older than protocol 1.20",
           "test result: ok. 269 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out"]
    skips = executor_skips(out)
    assert skips == [out[1]], skips
    assert verdict(0, skips) == 1
    assert verdict(101, skips) == 101 and verdict(124, skips) == 124
    assert executor_skips([out[0], out[2], out[3]]) == [] and verdict(0, []) == 0
    # the release controller (compat.VMM) and the log dir follow CARGO_TARGET_DIR, as check.sh's builds do
    saved = os.environ.get("CARGO_TARGET_DIR")
    try:
        for t in ("/nonexistent/d3d-wine-tests-selftest", "target-d3d-wine-tests-selftest"):
            env = {k: v for k, v in os.environ.items() if k != "COMPAT_VMM"}
            env["CARGO_TARGET_DIR"] = t
            vmm = subprocess.run([sys.executable, "-I", "-c", "import sys; sys.path.insert(0, sys.argv[1]); import compat; "
                                  "print(compat.VMM)", os.path.join(ROOT, "scripts")],
                                 env=env, check=True, capture_output=True, text=True).stdout.strip()
            assert vmm == os.path.join(ROOT, t, "release", "vmmate"), (t, vmm)
            os.environ["CARGO_TARGET_DIR"] = t
            assert logdir() == os.path.join(ROOT, t, "d3d-wine-tests"), (t, logdir())
    finally:
        if saved is None:
            os.environ.pop("CARGO_TARGET_DIR", None)
        else:
            os.environ["CARGO_TARGET_DIR"] = saved
    print("d3d-wine-tests selftest: ok")


def logdir():
    """The run's log dir, in cargo's target dir (CARGO_TARGET_DIR when set, a relative one from ROOT)."""
    return os.path.join(ROOT, os.environ.get("CARGO_TARGET_DIR") or "target", "d3d-wine-tests")


def i686_target():
    """The i686 harness's triple and build environment. KILL86: Homebrew mingw-w64's i686
    libgcc_eh has only SJLJ unwinding, so an i686-pc-windows-gnu test harness (panic=unwind, DWARF) does not link
    on macOS (_Unwind_Resume undefined). There the harness builds for i686-pc-windows-gnullvm with llvm-mingw
    (libunwind, linked statically by .cargo/config.toml's +crt-static). Linux keeps i686-pc-windows-gnu."""
    if sys.platform != "darwin":
        return "i686-pc-windows-gnu", None
    r = subprocess.run([os.path.join(ROOT, "engine", "install-llvm-mingw.sh"), "--verify"],
                       stdout=subprocess.PIPE, text=True)
    if r.returncode != 0 or not r.stdout.strip():
        sys.exit("no verified llvm-mingw for the i686 harness (run engine/install-llvm-mingw.sh)")
    return "i686-pc-windows-gnullvm", dict(os.environ, PATH=r.stdout.strip() + os.pathsep + os.environ.get("PATH", ""))


def build(release=False, triple="x86_64-pc-windows-gnu", env=None):
    out = subprocess.run(
        ["cargo", "test", "-p", "vmmate-d3d", "--lib", "--target", triple,
         "--no-run", "--message-format=json", *(["--release"] if release else [])],
        cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True, env=env).stdout
    exe = None
    for ln in out.splitlines():
        try:
            m = json.loads(ln)
        except ValueError:
            continue
        if m.get("reason") == "compiler-artifact" and m.get("profile", {}).get("test") and m.get("executable"):
            exe = m["executable"]
    if not exe:
        sys.exit("no test executable built")
    return exe


def lane():
    """The calling lane: VMMATE_LANE, else the owner of the nearest ancestor registered in
    ~/.vmmate/jobs whose record's start time is that process's (a reused pid is not the job),
    as with-lock.sh's wl_lane, else "-"."""
    if os.environ.get("VMMATE_LANE"):
        return os.environ["VMMATE_LANE"]
    pid = os.getpid()
    for _ in range(40):
        suffix = f"-{pid}.json"
        names = os.listdir(jobs.jobs_dir()) if os.path.isdir(jobs.jobs_dir()) else []
        for f in names:
            if not f.endswith(suffix):
                continue
            try:
                with open(os.path.join(jobs.jobs_dir(), f)) as fh:
                    start = json.load(fh).get("start")
            except (OSError, ValueError):
                continue
            if start and start == jobs.pid_start(pid):
                return f[: -len(suffix)]
        r = subprocess.run(["ps", "-o", "ppid=", "-p", str(pid)], capture_output=True, text=True)
        try:
            pid = int(r.stdout.strip())
        except ValueError:
            break
        if pid <= 1:
            break
    return "-"


def register_hung_env(e, server):
    """A timed-out run leaves its environment (the rule above), so its wineserver is
    registered as a list-only job of the calling lane (kind hung-gpu, 2 h deadline): `jobs.py
    list` shows it as HUNG-GPU and reap never signals it (a TERM mid-GPU-work wedges the GPU);
    the owner destroys the env once gpu_unit_free or block_verdict says the GPU is free
    (spinning servers leaked 12 h of CPU). The server is the process whose working
    directory is the prefix's server directory and whose executable is this engine's
    wineserver, with the same start time before and after the registration."""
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
        owner = lane()
        reg = subprocess.run([sys.executable, "-I", os.path.join(ROOT, "scripts", "jobs.py"), "register",
                              "--owner", owner, "--purpose", f"hung GPU env {env_id}", "--pid", p,
                              "--deadline", "+2h", "--kind", "hung-gpu",
                              "--cmd", f"{server} (WINEPREFIX={e.prefix})"], capture_output=True, text=True)
        path = reg.stdout.strip()
        if reg.returncode != 0 or not before or jobs.pid_start(int(p)) != before:
            # gone or replaced meanwhile: the record would name another process
            if path and os.path.exists(path):
                os.remove(path)
            print(f"d3d-wine-tests: wineserver {p} of the hung env {env_id} changed while registering: "
                  f"not registered", flush=True)
            return
        print(f"d3d-wine-tests: registered wineserver {p} of hung env {env_id} (owner {owner}, kind "
              f"hung-gpu: listed, never reaped; destroy the env once the GPU is free): scripts/jobs.py list",
              flush=True)
        return
    print(f"d3d-wine-tests: no wineserver of this engine found for the hung env ({sdir})", flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine", default=os.environ.get("VMMATE_GATE_ENGINE") or "wine-arm64x-wow-ref1")
    ap.add_argument("--base", default=os.environ.get("VMMATE_GATE_BASE_FULL") or "win64-ref1-full")
    ap.add_argument("--timeout", type=int, default=600)
    ap.add_argument("--env", action="append", default=[], help="K=V for the test process")
    ap.add_argument("--release", action="store_true", help="optimized harness (benchmarks)")
    ap.add_argument("--arch", choices=("x86_64", "i686"), default="x86_64",
                    help="the harness's target: i686 runs the 32-bit Direct3D 8/9 paths (Wine's 32-bit dxgi.dll in syswow64)")
    ap.add_argument("--selftest", action="store_true", help="check the executor-skip rule, run nothing")
    ap.add_argument("filters", nargs="*")
    a = ap.parse_args()
    if a.selftest:
        selftest()
        return
    triple, benv = i686_target() if a.arch == "i686" else ("x86_64-pc-windows-gnu", None)
    exe = build(a.release, triple, benv)
    out = logdir()
    os.makedirs(out, exist_ok=True)
    eng = winetest.Engine(a.engine, a.base, out)
    # The tests open the GPU executor: they run in the run's GPU environment (winetest.Env), which is
    # never stopped or destroyed in this boot (reclaimed after a reboot). check.sh's gpu_gate already
    # holds the host gpu-tests lock and checked gpu-health before running this script.
    try:
        e = eng.env_for(True)
        dst = os.path.join(e.drive_c, "vmmate_d3d_tests.exe")
        shutil.copy(exe, dst)
        # Wine's own DXGI as dxgi_wine.dll, as the controller installs it beside VMMate's
        # (com::wine_route_tests): the engine's 64-bit PE dxgi.dll (aarch64-windows is ARM64X)
        libwine = os.path.join(os.path.dirname(os.path.dirname(eng.wine)), "lib", "wine")
        dirs = (("i386-windows", "syswow64"),) if a.arch == "i686" else (("aarch64-windows", "system32"), ("x86_64-windows", "system32"))
        placed = None
        for arch, sysdir in dirs:
            src = os.path.join(libwine, arch, "dxgi.dll")
            if os.path.isfile(src):
                placed = os.path.join(e.drive_c, "windows", sysdir, "dxgi_wine.dll")
                shutil.copy(src, placed)
                break
        if not placed:
            print(f"d3d-wine-tests: no Wine dxgi.dll for {a.arch} under {libwine} ({', '.join(d for d, _ in dirs)}): "
                  f"the Wine-route tests run without dxgi_wine.dll", flush=True)
        env = {**e.run_env, "WINEDLLOVERRIDES": "d3d11=n;dxgi=n", "VMMATE_D3D_LOG": "C:\\d3d.log",
               **dict(x.split("=", 1) for x in a.env)}
        # Popen + wait: subprocess.run(timeout=) would SIGKILL the test on a timeout. The output goes to
        # a file of this run's own (target/d3d-wine-tests/output-<pid>.log; a hung test left running
        # keeps writing there, never into a closed pipe nor into a later run's file) and is passed
        # through as it comes, each panic kept to be repeated at the end: with --nocapture the panic
        # message is printed where it happens, and check.sh keeps only a failing step's last 20 lines
        # (the 2026-10-18 and 2026-10-26 one-off failures lost theirs).
        outlog = os.path.join(out, f"output-{os.getpid()}.log")
        with open(outlog, "wb") as w:
            p = subprocess.Popen([eng.wine, "C:\\vmmate_d3d_tests.exe", "--test-threads=1", "--nocapture",
                                  *a.filters], env=env, cwd=e.drive_c, start_new_session=True,
                                 stdout=w, stderr=subprocess.STDOUT)
        panics = []
        skips = []
        results = []  # libtest's "test result: ..." line: a run without one did not finish
        # stops the relay (a hung test, or a leftover process still writing): the script never exits
        # while the relay thread writes to stdout
        stop = threading.Event()

        def lines():
            with open(outlog, "rb") as r:
                buf, ended = b"", False
                while not stop.is_set():
                    chunk = r.read(65536)
                    if chunk:
                        buf += chunk
                        *done, buf = buf.split(b"\n")
                        for raw in done:
                            yield raw + b"\n"
                    elif ended:
                        # nothing more after the exit was seen: everything was read
                        if buf:
                            yield buf
                        return
                    elif p.poll() is not None:
                        ended = True
                    else:
                        time.sleep(0.05)

        def relay():
            follow = 0
            for raw in lines():
                sys.stdout.buffer.write(raw)
                sys.stdout.flush()
                ln = raw.decode("utf-8", "replace").rstrip()
                skips.extend(executor_skips([ln]))
                if ln.startswith("test result: "):
                    results.append(ln)
                if " panicked at " in ln:
                    panics.append(ln)
                    follow = 6
                elif follow:
                    follow -= 1
                    if not ln.startswith(("test ", "winemagic ", "vmmate-d3d: ")):
                        panics.append("  " + ln)

        reader = threading.Thread(target=relay, daemon=True)
        reader.start()
        timed_out = False
        try:
            rc = p.wait(timeout=a.timeout)
            # the relay reads the file to its end after the exit (a large output must keep its result line);
            # bounded only against a leftover process that keeps writing
            reader.join(timeout=300)
            if reader.is_alive():
                print("d3d-wine-tests: output still growing 300 s after the exit; relay stopped", flush=True)
        except subprocess.TimeoutExpired:
            rc, timed_out = 124, True
        stop.set()
        reader.join(timeout=5)
        if timed_out:
            # a GPU test that does not finish is left as it is (never -k'd in this boot)
            print(f"d3d-wine-tests: timed out after {a.timeout} s (a test hangs); its environment is left "
                  f"until a reboot", flush=True)
            register_hung_env(e, eng.server)
        if rc == 0 and not timed_out and not results:
            # exit 0 without libtest's result line: the harness did not end through libtest (a crash
            # without a summary must never count as a pass)
            print("d3d-wine-tests: FAIL: exit 0 but no \"test result:\" line (the test process did not finish)",
                  flush=True)
            rc = 1
        if panics:
            print("d3d-wine-tests: panics (repeated from above):", flush=True)
            for ln in list(panics)[-12:]:
                print(ln[:400], flush=True)
        if skips and not timed_out:
            print(f"d3d-wine-tests: {len(skips)} tests skipped for lack of a GPU executor (the engine's "
                  f"winemagic.drv has no magic_gpu_attach): they must run here", flush=True)
            for ln in skips[:12]:
                print("  " + ln[:400], flush=True)
            rc = verdict(rc, skips)
        log = os.path.join(e.drive_c, "d3d.log")
        if os.path.exists(log):
            shutil.copy(log, os.path.join(out, "d3d.log"))
        if rc == 0 and not timed_out:
            # a passing run's output was relayed in full; a failing or hung one's file stays
            os.remove(outlog)
        if a.arch == "i686" and placed and not timed_out:
            # the GPU environment persists for the boot: the x86_64 runs must not find the 32-bit route's file
            os.remove(placed)
    finally:
        eng.close()
    print(f"d3d-wine-tests: done, exit {rc}", flush=True)
    sys.exit(rc)


if __name__ == "__main__":
    main()
