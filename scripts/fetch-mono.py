#!/usr/bin/env python3 -I
"""Wine Mono's official, unchanged installer (crates/vmmate/src/monort.rs), pinned by sha256: what
the app's Windows setup installs so that programs find a .NET Framework.
scripts/package.sh bundles the folder as Contents/Resources/mono.

  scripts/fetch-mono.py --store DIR           fetch (or copy from <home>/cache/addons) + verify
  scripts/fetch-mono.py --check --store DIR   verify a folder only (exit 1 on a mismatch)

Licence texts are in licenses/wine-mono-10.4.1/, the source pin in scripts/resource-parts.tsv."""
import hashlib
import os
import shutil
import sys
import tempfile
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

NAME = "wine-mono-10.4.1-x86.msi"
URL = f"https://dl.winehq.org/wine/wine-mono/10.4.1/{NAME}"
SHA = "071f4b2887e1c97a11d791ff3d65be9429eed6dec4c2708888bfd546ba358e23"
SIZE = 85504000


def problem(path):
    if os.path.islink(path) or not os.path.isfile(path):
        return f"{path}: missing"
    if os.path.getsize(path) != SIZE:
        return f"{path}: size {os.path.getsize(path)} != pinned {SIZE}"
    with open(path, "rb") as fh:
        got = hashlib.file_digest(fh, "sha256").hexdigest()
    return None if got == SHA else f"{path}: sha256 {got} != pinned {SHA}"


def check(store):
    if os.path.islink(store) or not os.path.isdir(store):
        return f"{store}: missing"
    extra = sorted(set(os.listdir(store)) - {NAME})
    if extra:
        return f"{store}: unexpected entries: {', '.join(extra)}"
    return problem(os.path.join(store, NAME))


def main():
    args = sys.argv[1:]
    if "--store" not in args or args.index("--store") + 1 >= len(args):
        sys.exit("usage: fetch-mono.py [--check] --store DIR")
    store = os.path.abspath(args[args.index("--store") + 1])
    bad = check(store)
    if "--check" in args or bad is None:
        print(bad or f"wine-mono ok: {store}")
        sys.exit(1 if bad else 0)
    os.makedirs(store, exist_ok=True)
    home = os.environ.get("VMMATE_HOME") or os.path.join(os.path.expanduser("~"), ".vmmate")
    cached = os.path.join(home, "cache", "addons", NAME)
    fd, part = tempfile.mkstemp(prefix=".mono-", dir=os.path.dirname(store))
    try:
        with os.fdopen(fd, "wb") as out:
            if problem(cached) is None:
                with open(cached, "rb") as src:
                    shutil.copyfileobj(src, out)
            else:
                with urllib.request.urlopen(URL, timeout=120) as src:
                    left = SIZE + 1
                    while left > 0 and (b := src.read(min(left, 1 << 20))):
                        out.write(b)
                        left -= len(b)
        bad = problem(part)
        if bad:
            sys.exit(bad)
        os.chmod(part, 0o644)
        os.replace(part, os.path.join(store, NAME))
    finally:
        if os.path.exists(part):
            os.unlink(part)
    bad = check(store)
    if bad:
        sys.exit(bad)
    print(f"wine-mono installed: {store}")


if __name__ == "__main__":
    main()
