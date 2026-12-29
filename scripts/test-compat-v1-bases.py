#!/usr/bin/env python3
"""test-compat-v1-bases.py: compat-v1's suite-base locks, completion markers and pruning (review app-v7 L4/L5),
in a throwaway VMMATE_HOME. Usage: python3 -I scripts/test-compat-v1-bases.py"""
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import time

repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
tmp = tempfile.mkdtemp(prefix="cv1bases-")
os.environ["VMMATE_HOME"] = tmp
sys.path.insert(0, os.path.join(repo, "scripts"))
spec = importlib.util.spec_from_file_location("cv1", os.path.join(repo, "scripts/compat-v1.py"))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
try:
    assert m.HOME == tmp, (m.HOME, tmp)
    B = os.path.join(tmp, "bases")
    for n in ("cv1base-e-aaaa", "cv1base-e-bbbb", "cv1base-e-cccc", "other"):
        os.makedirs(os.path.join(B, n, "drive_c"))
    assert not m.base_ready("cv1base-e-aaaa")  # no marker: unfinished
    m.base_done("cv1base-e-aaaa")
    assert m.base_ready("cv1base-e-aaaa")
    m.base_done("cv1base-e-bbbb")
    old = time.time() - 2 * m.PRUNE_AFTER_S
    os.utime(m.base_marker("cv1base-e-bbbb"), (old, old))
    os.utime(os.path.join(B, "cv1base-e-cccc"), (old, old))
    # a stale base another run holds is kept; an unheld stale one goes; a recent one stays
    with m.base_lock("cv1base-e-cccc"):
        m.prune_bases("cv1base-e-", "cv1base-e-dddd")
        assert os.path.isdir(os.path.join(B, "cv1base-e-cccc"))
    assert not os.path.exists(os.path.join(B, "cv1base-e-bbbb"))
    assert not os.path.exists(m.base_marker("cv1base-e-bbbb"))
    # lock files are never unlinked (a holder would keep a stale inode)
    assert os.path.exists(os.path.join(m.BASES_META, "cv1base-e-bbbb.lock"))
    assert os.path.isdir(os.path.join(B, "cv1base-e-aaaa"))
    m.prune_bases("cv1base-e-", "cv1base-e-dddd")
    assert not os.path.exists(os.path.join(B, "cv1base-e-cccc"))
    assert os.path.isdir(os.path.join(B, "other"))
    # an unfinished leftover is removed before the base is made again
    os.makedirs(os.path.join(B, "cv1base-e-dddd", "drive_c"))
    with m.base_lock("cv1base-e-dddd"):
        m.base_begin("cv1base-e-dddd")
    assert not os.path.exists(os.path.join(B, "cv1base-e-dddd"))
    # the lock excludes another process
    with m.base_lock("x"):
        probe = (
            "import fcntl, sys\n"
            f"f = open({os.path.join(m.BASES_META, 'x.lock')!r}, 'a')\n"
            "try:\n"
            "    fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB); print('free')\n"
            "except BlockingIOError:\n"
            "    print('held')\n"
        )
        r = subprocess.run([sys.executable, "-I", "-c", probe], capture_output=True, text=True)
        assert r.stdout.strip() == "held", r.stdout + r.stderr
    # a program installed for the user "vmmate" only is found; C:\\vmmate and C:\\windows are not searched
    dc = os.path.join(tmp, "fe", "drive_c")
    for d in ("vmmate", "windows", "users/vmmate/AppData/Local/App"):
        os.makedirs(os.path.join(dc, d))
    for d in ("vmmate", "windows"):
        open(os.path.join(dc, d, "app.exe"), "w").close()
    assert m.compat.find_exe(dc, "app.exe") is None
    open(os.path.join(dc, "users/vmmate/AppData/Local/App/App.exe"), "w").close()
    assert m.compat.find_exe(dc, "app.exe") == "C:\\users\\vmmate\\AppData\\Local\\App\\App.exe"
finally:
    shutil.rmtree(tmp, ignore_errors=True)
print("PASS")
