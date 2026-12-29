#!/usr/bin/env python3
"""Fetch the installer-intel corpus (crates/vmmate-compatdb/data/installer-corpus.json) for the
vmmate-compatdb corpus test: every file by its URL, checked against its sha256 pin, and the members
named in `from` (with the data files in `also` an installer needs beside it) extracted from their archive (zip in Python, 7z with 7z, Inno Setup with
innoextract) and checked too. Nothing is run. The files stay local (never committed: vendor
binaries are not ours to redistribute; docs/compat/licences.md).

  scripts/installer-corpus.py [--dir DIR] [--max-mb N] [names...]
  VMMATE_INSTALLER_CORPUS=DIR cargo test -p vmmate-compatdb installer_corpus -- --nocapture

Default DIR: ~/.cache/vmmate/installer-corpus. --max-mb skips downloads above N MB (their members
too). Exit 1 when a pin does not match (the file is kept as <name>.bad for a look).
"""
import argparse, hashlib, json, os, shutil, subprocess, sys, tempfile, urllib.request, zipfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MANIFEST = os.path.join(ROOT, "crates", "vmmate-compatdb", "data", "installer-corpus.json")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def fetch(url, dest):
    tmp = dest + ".part"
    req = urllib.request.Request(url, headers={"User-Agent": "vmmate-installer-corpus"})
    with urllib.request.urlopen(req, timeout=120) as r, open(tmp, "wb") as f:
        shutil.copyfileobj(r, f, 1 << 20)
    os.replace(tmp, dest)


def extract(tool, archive, member, dest, also=()):
    if tool == "zip":
        with zipfile.ZipFile(archive) as z, z.open(member) as src, open(dest, "wb") as out:
            shutil.copyfileobj(src, out, 1 << 20)
        return
    with tempfile.TemporaryDirectory(dir=os.path.dirname(dest)) as t:
        if tool == "7z":
            cmd = ["7z", "x", "-y", "-o" + t, archive, member, *also]
        elif tool == "innoextract":
            cmd = ["innoextract", "-e", "-q", "-d", t, "-I", member, archive]
        else:
            raise SystemExit(f"unknown tool {tool}")
        subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL, timeout=1800)
        shutil.move(os.path.join(t, member), dest)
        for x in also:
            shutil.move(os.path.join(t, x), os.path.join(os.path.dirname(dest), os.path.basename(x)))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", default=os.path.expanduser("~/.cache/vmmate/installer-corpus"))
    ap.add_argument("--max-mb", type=int, default=0)
    ap.add_argument("names", nargs="*")
    a = ap.parse_args()
    os.makedirs(a.dir, exist_ok=True)
    files = json.load(open(MANIFEST))["files"]
    by_name = {f["file"]: f for f in files}
    bad = 0
    skipped = set()
    for f in files:
        name = f["file"]
        if a.names and name not in a.names and f.get("from", {}).get("archive") not in a.names:
            continue
        dest = os.path.join(a.dir, name)
        if os.path.exists(dest) and sha256(dest) == f["sha256"]:
            print(f"ok    {name}")
            continue
        src = f.get("from")
        if src:
            arch = os.path.join(a.dir, src["archive"])
            if src["archive"] in skipped or not os.path.exists(arch):
                print(f"SKIP  {name} (needs {src['archive']})")
                skipped.add(name)
                continue
            extract(src["tool"], arch, src["member"], dest, src.get("also", ()))
        else:
            if a.max_mb and f.get("size", 0) > a.max_mb << 20:
                print(f"SKIP  {name} ({f['size'] >> 20} MB > --max-mb)")
                skipped.add(name)
                continue
            fetch(f["url"], dest)
        got = sha256(dest)
        if got != f["sha256"]:
            os.replace(dest, dest + ".bad")
            print(f"BAD   {name}: sha256 {got}, pinned {f['sha256']}")
            bad += 1
        else:
            print(f"fetch {name}")
    print(f"corpus in {a.dir}: {len(files) - len(skipped) - bad} ok, {len(skipped)} SKIP, {bad} bad")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
