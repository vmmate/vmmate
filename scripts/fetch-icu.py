#!/usr/bin/env python3 -I
"""vmmate's Windows ICU set (crates/vmmate/src/icu.rs): official ICU 78.3 Win64 binaries
pinned by sha256 plus VMMate's Windows-named forwarders (icuuc.dll, icuin.dll, icu.dll).
The controller copies them into every 64-bit environment's C:\\windows\\system32;
scripts/package.sh bundles the store as Contents/Resources/icu.

  scripts/fetch-icu.py [--store DIR]          fetch + build + verify (default <home>/icu/78.3)
  scripts/fetch-icu.py --check [--store DIR]  verify an installed store only (exit 1 on mismatch)

Licence and source pin are in licenses/icu4c-78.3/ and scripts/resource-parts.tsv."""
import hashlib
import importlib.util
import io
import os
import re
import shutil
import sys
import tempfile
import urllib.request
import zipfile

SCRIPT_DIR = os.path.dirname(os.path.realpath(__file__))
REPO_ROOT = os.path.dirname(SCRIPT_DIR)
sys.path.insert(0, SCRIPT_DIR)
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

VER = "78"
RELEASE = "78.3"
ZIP_NAME = "icu4c-78.3-Win64-MSVC2022.zip"
URL = f"https://github.com/unicode-org/icu/releases/download/release-{RELEASE}/{ZIP_NAME}"
ZIP_SHA = "446b671f9437227daa79e221d4521d75793f9ecd65ac44c06e34dd848f201ac2"
ZIP_SIZE = 29429476
CAP = 64 << 20

LIBS = {
    "icudt78.dll": ("bin64/icudt78.dll", "b937bcec6cbcab5891029d91e2e7a2f803cc2ce258a3546970d0284a528709d5"),
    "icuuc78.dll": ("bin64/icuuc78.dll", "2566e47efc4fe7edc5ea6a333051ae522cd1cbeaf353ece5f3ac97e056e39c9a"),
    "icuin78.dll": ("bin64/icuin78.dll", "4d5ac61334757813f8ddf5c1ab5e28302ae2392d266450a187968aa66e164e7c"),
}
LICENSE_MEMBER = "LICENSE"
LICENSE_SHA = "93679f4389d53b6835d89843f251844fb9bc455b35bab036d3c8e7abe497a47a"
FORWARDERS = (
    ("icuuc.dll", ("icuuc",)),
    ("icuin.dll", ("icuin",)),
    ("icu.dll", ("icuuc", "icuin")),
)
FILES = ("icudt78.dll", "icuuc78.dll", "icuin78.dll", "icuuc.dll", "icuin.dll", "icu.dll")

_SHIM_MOD = None


def load_shim():
    global _SHIM_MOD
    if _SHIM_MOD is None:
        path = os.path.join(SCRIPT_DIR, "build-icu-shim.py")
        spec = importlib.util.spec_from_file_location("_vmm_build_icu_shim", path)
        if spec is None or spec.loader is None:
            sys.exit(f"cannot load {path}")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        _SHIM_MOD = mod
    return _SHIM_MOD


def home():
    return os.environ.get("VMMATE_HOME") or os.path.join(os.path.expanduser("~"), ".vmmate")


def sha(b):
    return hashlib.sha256(b).hexdigest()


def find_cc():
    cc = shutil.which("x86_64-w64-mingw32-gcc")
    if cc:
        return cc
    brew_cc = "/opt/homebrew/bin/x86_64-w64-mingw32-gcc"
    if os.path.isfile(brew_cc) and os.access(brew_cc, os.X_OK):
        return brew_cc
    sys.exit("x86_64-w64-mingw32-gcc not found (install with: brew install mingw-w64)")


def load_zip():
    cached = os.path.join(home(), "cache", "addons", ZIP_NAME)
    if os.path.isfile(cached) and not os.path.islink(cached):
        if os.path.getsize(cached) == ZIP_SIZE:
            with open(cached, "rb") as fh:
                data = fh.read()
            if sha(data) == ZIP_SHA:
                return data
    with urllib.request.urlopen(URL, timeout=120) as r:
        data = r.read(CAP + 1)
    if len(data) > CAP:
        sys.exit(f"{URL}: larger than {CAP} bytes")
    if len(data) != ZIP_SIZE:
        sys.exit(f"{ZIP_NAME}: size {len(data)} != pinned {ZIP_SIZE}")
    if sha(data) != ZIP_SHA:
        sys.exit(f"{ZIP_NAME}: sha256 {sha(data)} != pinned {ZIP_SHA}")
    return data


def check_repo_license():
    repo_lic = os.path.join(REPO_ROOT, "licenses", f"icu4c-{RELEASE}", "LICENSE")
    if os.path.islink(repo_lic) or not os.path.isfile(repo_lic):
        sys.exit(f"missing {repo_lic}")
    with open(repo_lic, "rb") as fh:
        got = sha(fh.read())
    if got != LICENSE_SHA:
        sys.exit(f"{repo_lic}: sha256 {got} != pinned {LICENSE_SHA}")


def replace_dir(stage, dest):
    if os.path.islink(dest) or os.path.isfile(dest):
        os.unlink(dest)
    elif os.path.isdir(dest):
        shutil.rmtree(dest)
    os.rename(stage, dest)


def check(store):
    if os.path.islink(store) or not os.path.isdir(store):
        return [f"{store}: missing"]
    bad = []
    entries = set(os.listdir(store))
    extra = sorted(entries - set(FILES))
    if extra:
        bad.append(f"unexpected entries: {', '.join(extra)}")
    raw = {}
    for f in FILES:
        p = os.path.join(store, f)
        if os.path.islink(p) or not os.path.isfile(p):
            bad.append(f"{f}: missing")
            continue
        with open(p, "rb") as fh:
            raw[f] = fh.read()
    for f, (_, h) in LIBS.items():
        if f in raw and sha(raw[f]) != h:
            bad.append(f"{f}: sha256 mismatch")
    shim = load_shim()
    suffix = re.compile(rf"^(.*)_{VER}$")
    want_lib = {}
    for lib in ("icuuc", "icuin"):
        fname = f"{lib}{VER}.dll"
        if fname in raw and sha(raw[fname]) == LIBS[fname][1]:
            want_lib[lib] = {
                m.group(1): f"{lib}{VER}.{n}"
                for n in shim.pe_exports(raw[fname])
                if (m := suffix.match(n))
            }
    for target, libs in FORWARDERS:
        if target not in raw or not all(lib in want_lib for lib in libs):
            continue
        expected = {}
        for lib in libs:
            expected.update(want_lib[lib])
        try:
            got = shim.forwards(raw[target])
            all_names = set(shim.pe_exports(raw[target]))
        except Exception as e:
            bad.append(f"{target}: invalid PE ({e})")
            continue
        if got != expected or all_names != set(expected):
            missing = len(set(expected) - set(got))
            extra_exp = len(all_names - set(expected))
            wrong = sum(1 for k, v in got.items() if k in expected and expected[k] != v)
            bad.append(f"{target}: forward mismatch (missing={missing}, extra={extra_exp}, wrong={wrong})")
    return bad


def main():
    args = sys.argv[1:]
    default_store = os.path.join(home(), "icu", RELEASE)
    store = os.path.abspath(default_store)
    if "--store" in args:
        idx = args.index("--store")
        if idx + 1 >= len(args):
            sys.exit("--store requires a directory")
        store = os.path.abspath(args[idx + 1])
    if "--check" in args:
        bad = check(store)
        print("\n".join(bad) if bad else f"icu ok: {len(FILES)} files in {store}")
        sys.exit(1 if bad else 0)
    if not check(store):
        print(f"icu ok: {len(FILES)} files in {store} (nothing to fetch)")
        return
    local = os.path.abspath(default_store)
    if local != store and not check(local):
        # a verified home store (package.sh): copied, not downloaded again
        parent = os.path.dirname(store)
        os.makedirs(parent, exist_ok=True)
        stage = tempfile.mkdtemp(prefix=f".icu-{RELEASE}-", dir=parent)
        try:
            for f in FILES:
                dst = os.path.join(stage, f)
                shutil.copyfile(os.path.join(local, f), dst)
                os.chmod(dst, 0o644)
            os.chmod(stage, 0o755)
            replace_dir(stage, store)
            stage = None
        finally:
            if stage:
                shutil.rmtree(stage, ignore_errors=True)
        bad = check(store)
        if bad:
            sys.exit("\n".join(bad))
        print(f"icu installed: {len(FILES)} files in {store} (from {local})")
        return

    cc = find_cc()
    check_repo_license()
    data = load_zip()
    shim = load_shim()
    parent = os.path.dirname(store)
    os.makedirs(parent, exist_ok=True)
    stage = tempfile.mkdtemp(prefix=f".icu-{RELEASE}-", dir=parent)
    try:
        with zipfile.ZipFile(io.BytesIO(data)) as zf:
            try:
                lic_bytes = zf.read(LICENSE_MEMBER)
            except KeyError:
                sys.exit(f"{ZIP_NAME}: missing {LICENSE_MEMBER}")
            if sha(lic_bytes) != LICENSE_SHA:
                sys.exit(f"{ZIP_NAME}: {LICENSE_MEMBER} sha256 {sha(lic_bytes)} != pinned {LICENSE_SHA}")
            for fname, (member, h) in LIBS.items():
                try:
                    b = zf.read(member)
                except KeyError:
                    sys.exit(f"{ZIP_NAME}: missing {member}")
                if sha(b) != h:
                    sys.exit(f"{ZIP_NAME}: {member} sha256 {sha(b)} != pinned {h}")
            shim.build(stage, zf, "bin64", cc, VER, "DllMain")
        for f in FILES:
            os.chmod(os.path.join(stage, f), 0o644)
        bad = check(stage)
        if bad:
            sys.exit("\n".join(bad))
        os.chmod(stage, 0o755)  # mkdtemp's 0700 would hide the packed folder from other accounts
        replace_dir(stage, store)
        stage = None
    finally:
        if stage:
            shutil.rmtree(stage, ignore_errors=True)
    bad = check(store)
    if bad:
        sys.exit("\n".join(bad))
    print(f"icu installed: {len(FILES)} files in {store}")


if __name__ == "__main__":
    main()
