#!/usr/bin/env python3 -I
"""GDI text A/B for vmmate's Windows font set: the same base without
the set (VMMATE_FONTS pointed at nothing, so winfonts.rs skips) and with it (the default store).

  scripts/gdi-text-ab.py [--base win64-ref1-full] [--runs 5]

Per side, in a fresh environment: tests/engine/gditext.c (face GDI picks per requested name, metrics,
text extent, 'head' checksum) and tests/engine/faces.c (every face GDI enumerates), then `--runs` runs
of gditext.exe with the fontidx trace for win32u's font init time. Pass: every gditext line of a face
the Mac has is identical, and every enumerated face without the set is still there with the set
(the set only adds). Prints the faces that changed (expected: Calibri, Cambria, Consolas, Segoe UI,
Liberation Sans, Selawik) and the font init medians."""
import os
import re
import statistics
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402

ROOT = os.path.dirname(HERE)
CC = "x86_64-w64-mingw32-gcc"
# faces whose answer may change: the Mac lacks them, Replacements or the set now answer
MAY_CHANGE = ("Segoe UI", "Calibri", "Cambria", "Consolas", "Liberation Sans", "Selawik", "NoSuchFace")


def build(out):
    for name in ("gditext", "faces"):
        subprocess.run([CC, "-O1", "-o", os.path.join(out, name + ".exe"), os.path.join(ROOT, "tests/engine", name + ".c"),
                        "-lgdi32"], check=True)


def side(label, store, bins, base, runs):
    # override VMMATE_FONTS so a caller's env cannot win the "no set" side
    if store:
        os.environ.pop("VMMATE_FONTS", None)
    else:
        os.environ["VMMATE_FONTS"] = "/nonexistent-vmmate-fonts"
    s = compat.Session("openwine", os.path.join(bins, f"controller-{label}.err"), timeout=900)
    eid = None
    try:
        ok, env, raw = s.call("env_create", base=base)
        if not ok:
            sys.exit(f"{label}: env_create failed: {raw}")
        eid, drive_c = env["env"], os.path.join(env["dir"], "drive_c")
        for name in ("gditext", "faces"):
            ok, _, raw = s.call("install", env=eid, path=os.path.join(bins, name + ".exe"), dest=f"C:\\compat\\{name}.exe")
            if not ok:
                sys.exit(f"{label}: install failed: {raw}")
        times = []
        for i in range(runs + 1):
            ok, r, _ = s.call("run", env=eid, exe="C:\\compat\\gditext.exe", args=[f"C:\\compat\\gditext{i}.txt"],
                              timeout_ms=120000, display="headless", trace="+fontidx")
            _, lg, _ = s.call("run_log", env=eid, lines=4000)
            m = re.findall(r"font init ([0-9.]+) ms", str(lg))
            if m and i:  # the first run of a session pays the boot; not counted
                times.append(float(m[-1]))
        s.call("run", env=eid, exe="C:\\compat\\faces.exe", args=["C:\\compat\\faces.txt"], timeout_ms=120000,
               display="headless")
        gdi = open(os.path.join(drive_c, "compat/gditext0.txt"), errors="replace").read().splitlines()
        faces = open(os.path.join(drive_c, "compat/faces.txt"), errors="replace").read().splitlines()
        return gdi, faces, times
    finally:
        if eid:
            s.cleanup_call("env_destroy", env=eid)
        s.close()


def main():
    args = sys.argv[1:]
    base = args[args.index("--base") + 1] if "--base" in args else "win64-ref1-full"
    runs = int(args[args.index("--runs") + 1]) if "--runs" in args else 5
    bins = tempfile.mkdtemp(prefix="gditext-bin-")
    build(bins)
    g0, f0, t0 = side("without", False, bins, base, runs)
    g1, f1, t1 = side("with", True, bins, base, runs)
    bad = 0
    for a, b in zip(g0, g1):
        if a != b:
            face = a.split(" -> ")[0].rsplit(" ", 1)[0]
            tag = "changed (expected)" if face in MAY_CHANGE else "CHANGED"
            bad += tag == "CHANGED"
            print(f"{tag}: {a}\n{' ' * len(tag)}  -> {b}")
    lost = sorted(set(f0) - set(f1))
    added = sorted(set(f1) - set(f0))
    for line in lost:
        print(f"LOST face: {line}")
    print(f"faces: {len(f0)} without, {len(f1)} with ({len(added)} added, {len(lost)} lost)")
    for line in added:
        print(f"  added: {line[:160]}")
    med = lambda t: f"{statistics.median(t):.2f} ms (n={len(t)})" if t else "n/a"
    print(f"font init per GUI process: without {med(t0)}, with {med(t1)}")
    ok = bad == 0 and not lost and len(g0) == len(g1)
    print("PASS" if ok else "FAIL")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
