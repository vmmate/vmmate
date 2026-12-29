"""Cases of the override-order probe (LIC4-SPEC). argv[1]: the probe directory run.sh made.
Each line: channel, DLL, the order or override value (Python repr), then ordload.exe's answer."""
import os
import subprocess
import sys

W = sys.argv[1]
APP = os.path.join(W, "app")
KEY = "HKCU\\Software\\Wine\\DllOverrides"
ORDERS = [
    "", "n", "b", "n,b", "b,n", "native", "builtin", "native,builtin", "builtin,native", "N", "B", "nb",
    "bn", "x", "x n", "x b", "b x", "b n", "n b", "b\tn", " n", "n ", ",n", "b,,n", "d", "disabled", "b;n",
    "b\rn", "b\nn", "b\x0bn", "b\x0cn",
]
VALUES = [
    "foo=b;{d}=n", "foo=b; {d}=n", "foo=b,{d}=n", "foo,{d}=n", "{d} =n", "{d}= n", "{D}=n", "{d}.dll=n",
    "*=n", "{d}=n;{d}=b", "{d}=b;{d}=n", "{d}=b;", ";{d}=n", "{d}",
]


def load(dll, env):
    e = dict(os.environ)
    e.pop("WINEDLLOVERRIDES", None)
    e.update(env)
    try:
        r = subprocess.run(["wine", "ordload.exe", dll + ".dll"], cwd=APP, env=e, capture_output=True,
                           timeout=120)
        out = r.stdout.decode("utf-8", "replace").strip().splitlines()
        return (out[-1] if out else "no output") + " exit %d" % r.returncode
    except subprocess.TimeoutExpired:
        return "timeout"


def reg(args):
    return subprocess.run(["wine", "reg"] + args, env=dict(os.environ), capture_output=True, timeout=120)


for dll in ("vmmprobe", "version"):
    print("none", dll, "-", load(dll, {}), flush=True)
    for o in ORDERS:
        print("env", dll, repr(o), load(dll, {"WINEDLLOVERRIDES": dll + "=" + o}), flush=True)
    for v in VALUES:
        v = v.format(d=dll, D=dll.upper())
        print("envvalue", dll, repr(v), load(dll, {"WINEDLLOVERRIDES": v}), flush=True)
    for o in ORDERS:
        if any(c in o for c in "\r\n\x0b\x0c"):
            continue
        r = reg(["add", KEY, "/v", dll, "/t", "REG_SZ", "/d", o, "/f"])
        q = reg(["query", KEY, "/v", dll]).stdout.decode("utf-8", "replace")
        stored = "stored" if r.returncode == 0 and dll in q else "not-stored"
        print("reg", dll, repr(o), stored, load(dll, {}), flush=True)
        reg(["delete", KEY, "/v", dll, "/f"])
