#!/usr/bin/env python3 -I
"""Third-party Rust crates shipped in vmmate.app's own binaries and engine, with their licence texts.

Usage: scripts/rust-notices.py [--check-compiler] <out> [<list.tsv>]
  default list: scripts/shipped-crates.tsv
  --check-compiler: verify that x86_64-w64-mingw32-gcc on PATH is Homebrew's mingw-w64 GCC and
                    matches the runtime texts in licenses/ (packaging; fails if absent or clang)

For each target in the list, `cargo metadata --filter-platform` runs once with the union of
`--features <crate>/<feat>,...` for every row of that target that names features, and collects the
normal (non-dev, non-build) dependency closure of the listed workspace crates. Note the union:
features enabled for one crate on a target may add dependencies to another crate's closure under
Cargo's workspace feature unification; that over-lists and is acceptable for NOTICES. Workspace crates
are VMMate's own and are left out. Each third-party crate is listed with version, licence
expression and repository, followed by the licence and notice files from its source directory
(LICENSE*, LICENCE*, COPYING*, NOTICE*), each distinct text once. Fails if a crate has no licence
expression or no licence text. A crate whose package has no licence file (the objc2 family) takes
its texts from licenses/rust/<name>-<version>/ (pinned upstream copies + sha256 in
licenses/rust/SOURCES.tsv). Used by scripts/package.sh (docs/designs/packaging.md).
"""
import glob
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_LIST = os.path.join(ROOT, "scripts", "shipped-crates.tsv")
TOOLCHAIN_TOML = os.path.join(ROOT, "rust-toolchain.toml")
LLVM_MINGW_SCRIPT = os.path.join(ROOT, "engine", "install-llvm-mingw.sh")
MINGW_W64_DIR = "mingw-w64-14.0.0"
GCC_DIR = "gcc-16.2.0"

_TARGET_RE = re.compile(r"^[A-Za-z0-9_]+(?:-[A-Za-z0-9_.]+)+$")
_CRATE_RE = re.compile(r"^[A-Za-z0-9_-]+$")
_FEAT_RE = re.compile(r"^[A-Za-z0-9_.-]+$")


def read_runtime_versions(root=ROOT):
    """Return (rust_channel, llvm_mingw_ver) from rust-toolchain.toml and engine/install-llvm-mingw.sh."""
    tc_path = os.path.join(root, "rust-toolchain.toml")
    with open(tc_path, "rb") as f:
        channel = tomllib.load(f).get("toolchain", {}).get("channel")
    if not isinstance(channel, str) or not channel.strip():
        raise ValueError(f"no toolchain.channel in {tc_path}")
    lm_path = os.path.join(root, "engine", "install-llvm-mingw.sh")
    m = re.search(r"^VER=([A-Za-z0-9._-]+)\s*$", open(lm_path, encoding="utf-8").read(), re.M)
    if not m:
        raise ValueError(f"no VER=... line in {lm_path}")
    return channel.strip(), m.group(1)


def check_runtime_notice_dirs(root=ROOT):
    """Verify licenses/rust-std-<channel>, licenses/llvm-mingw-<VER>, licenses/<MINGW_W64_DIR>
    and licenses/<GCC_DIR> each exist with SOURCES.tsv; return (rust_channel, llvm_mingw_ver).
    Raises ValueError with update instructions if missing."""
    channel, lm_ver = read_runtime_versions(root)
    rust_dir = os.path.join(root, "licenses", f"rust-std-{channel}")
    if not (os.path.isdir(rust_dir) and os.path.isfile(os.path.join(rust_dir, "SOURCES.tsv"))):
        raise ValueError(
            f"missing licenses/rust-std-{channel}/ (rust-toolchain.toml pins Rust {channel}): "
            f"after a Rust toolchain update, run scripts/rust-std-notices.py to regenerate "
            f"licenses/rust-std-{channel}/ (and remove the old licenses/rust-std-* directory)"
        )
    lm_dir = os.path.join(root, "licenses", f"llvm-mingw-{lm_ver}")
    if not (os.path.isdir(lm_dir) and os.path.isfile(os.path.join(lm_dir, "SOURCES.tsv"))):
        raise ValueError(
            f"missing licenses/llvm-mingw-{lm_ver}/ (engine/install-llvm-mingw.sh pins VER={lm_ver}): "
            f"after an llvm-mingw update, copy LICENSE.TXT and aarch64-w64-mingw32/share/mingw32/"
            f"COPYING.winstorecompat.txt from ~/.vmmate/toolchains/llvm-mingw-{lm_ver}/ into "
            f"licenses/llvm-mingw-{lm_ver}/ with a sha256-pinned SOURCES.tsv (and check whether "
            f"its other COPYING files still match licenses/{MINGW_W64_DIR}/)"
        )
    mingw_dir = os.path.join(root, "licenses", MINGW_W64_DIR)
    if not (os.path.isdir(mingw_dir) and os.path.isfile(os.path.join(mingw_dir, "SOURCES.tsv"))):
        raise ValueError(
            f"missing licenses/{MINGW_W64_DIR}/ (with SOURCES.tsv): "
            f"vendor mingw-w64 runtime licence files into licenses/{MINGW_W64_DIR}/ with a "
            f"sha256-pinned SOURCES.tsv and update MINGW_W64_DIR in scripts/rust-notices.py"
        )
    gcc_dir = os.path.join(root, "licenses", GCC_DIR)
    if not (os.path.isdir(gcc_dir) and os.path.isfile(os.path.join(gcc_dir, "SOURCES.tsv"))):
        raise ValueError(
            f"missing licenses/{GCC_DIR}/ (with SOURCES.tsv): "
            f"vendor GCC libgcc licence files (COPYING3, COPYING.RUNTIME) into licenses/{GCC_DIR}/ "
            f"with a sha256-pinned SOURCES.tsv and update GCC_DIR in scripts/rust-notices.py"
        )
    return channel, lm_ver


def check_mingw_gcc_versions(compiler=None, gcc_dir=GCC_DIR, mingw_dir=MINGW_W64_DIR):
    """Verify that x86_64-w64-mingw32-gcc is installed, is GCC (not clang's llvm-mingw wrapper),
    and that its GCC version matches gcc_dir and its __MINGW64_VERSION_{MAJOR,MINOR,BUGFIX}
    matches mingw_dir in a single preprocessor invocation. Raises ValueError if the compiler is
    absent, is clang/llvm-mingw, or mismatches."""
    gcc = compiler if compiler is not None else shutil.which("x86_64-w64-mingw32-gcc")
    if not gcc:
        raise ValueError(
            "x86_64-w64-mingw32-gcc not found on PATH: install Homebrew's mingw-w64 "
            "(brew install mingw-w64) and ensure /opt/homebrew/bin is on PATH"
        )
    res = subprocess.run(
        [gcc, "-dM", "-E", "-x", "c", "-"],
        input="#include <_mingw.h>\n",
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        detail = (res.stderr or res.stdout or "").strip()
        raise ValueError(f"{gcc} -dM -E failed: {detail}")
    macros = {}
    for line in res.stdout.splitlines():
        m = re.match(r"^#define\s+([A-Za-z0-9_]+)\s+(.+?)\s*$", line)
        if m:
            macros[m.group(1)] = m.group(2)
    if "__clang__" in macros:
        raise ValueError(
            f"{gcc} is clang (llvm-mingw wrapper), not Homebrew's mingw-w64 GCC: "
            "put /opt/homebrew/bin before llvm-mingw on PATH (and install Homebrew's mingw-w64 if missing)"
        )
    if all(k in macros for k in ("__GNUC__", "__GNUC_MINOR__", "__GNUC_PATCHLEVEL__")):
        gcc_ver = f"{macros['__GNUC__']}.{macros['__GNUC_MINOR__']}.{macros['__GNUC_PATCHLEVEL__']}"
    else:
        r2 = subprocess.run([gcc, "-dumpfullversion"], capture_output=True, text=True)
        if r2.returncode != 0 or not r2.stdout.strip():
            r2 = subprocess.run([gcc, "-dumpversion"], capture_output=True, text=True)
        if r2.returncode != 0 or not r2.stdout.strip():
            raise ValueError(f"could not determine GCC version from {gcc}")
        gcc_ver = r2.stdout.strip()
    want_gcc = f"gcc-{gcc_ver}"
    if want_gcc != gcc_dir:
        raise ValueError(
            f"installed {gcc} is GCC {gcc_ver} (expected {gcc_dir}): "
            f"update licenses/{want_gcc}/ (COPYING3, COPYING.RUNTIME, SOURCES.tsv), "
            f"GCC_DIR in scripts/rust-notices.py, and NOTICE"
        )
    if all(k in macros for k in ("__MINGW64_VERSION_MAJOR", "__MINGW64_VERSION_MINOR", "__MINGW64_VERSION_BUGFIX")):
        mingw_ver = (
            f"{macros['__MINGW64_VERSION_MAJOR']}."
            f"{macros['__MINGW64_VERSION_MINOR']}."
            f"{macros['__MINGW64_VERSION_BUGFIX']}"
        )
    else:
        raise ValueError(f"could not read __MINGW64_VERSION_{{MAJOR,MINOR,BUGFIX}} from {gcc}")
    want_mingw = f"mingw-w64-{mingw_ver}"
    if want_mingw != mingw_dir:
        raise ValueError(
            f"installed {gcc} ships mingw-w64 {mingw_ver} (expected {mingw_dir}): "
            f"update licenses/{want_mingw}/ (with SOURCES.tsv), "
            f"MINGW_W64_DIR in scripts/rust-notices.py, and NOTICE"
        )
    return gcc_ver, mingw_ver


def read_shipped(path=DEFAULT_LIST):
    """Read a shipped-crates TSV (target, crate, features, where) -> list of
    (target, crate, features_tuple, where). Raises ValueError on malformed or duplicate rows."""
    rows = []
    seen = set()
    with open(path, encoding="utf-8") as f:
        for lineno, raw in enumerate(f, 1):
            line = raw.rstrip("\r\n")
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            parts = line.split("\t")
            if len(parts) != 4:
                raise ValueError(f"{path}:{lineno}: expected 4 tab-separated columns, got {len(parts)}")
            target, crate, feats_raw, where = parts
            if not _TARGET_RE.match(target):
                raise ValueError(f"{path}:{lineno}: malformed target triple {target!r}")
            if not _CRATE_RE.match(crate):
                raise ValueError(f"{path}:{lineno}: malformed crate name {crate!r}")
            if not where.strip():
                raise ValueError(f"{path}:{lineno}: empty 'where' column for ({target}, {crate})")
            if feats_raw == "-":
                features = ()
            else:
                items = feats_raw.split(",")
                if not items or any(not _FEAT_RE.match(ft) for ft in items):
                    raise ValueError(f"{path}:{lineno}: malformed features {feats_raw!r} for ({target}, {crate})")
                if len(set(items)) != len(items):
                    raise ValueError(f"{path}:{lineno}: duplicate feature in {feats_raw!r} for ({target}, {crate})")
                features = tuple(items)
            key = (target, crate)
            if key in seen:
                raise ValueError(f"{path}:{lineno}: duplicate row for ({target}, {crate})")
            seen.add(key)
            rows.append((target, crate, features, where.strip()))
    if not rows:
        raise ValueError(f"{path}: no shipped crate rows")
    return rows


def closure(meta, roots):
    pkgs = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    by_name = {p["name"]: p["id"] for p in meta["packages"] if p["id"] in meta["workspace_members"]}
    unknown = sorted({r for r in roots if r not in by_name})
    if unknown:
        raise ValueError("unknown workspace crate(s): " + ", ".join(unknown))
    todo = [by_name[r] for r in roots]
    seen = set()
    while todo:
        i = todo.pop()
        if i in seen:
            continue
        seen.add(i)
        for d in nodes[i]["deps"]:
            if any(k["kind"] is None for k in d["dep_kinds"]):
                todo.append(d["pkg"])
    return [pkgs[i] for i in seen if i not in meta["workspace_members"]]


def main():
    args = sys.argv[1:]
    check_compiler = args[:1] == ["--check-compiler"]
    if check_compiler:
        args = args[1:]
    if len(args) not in (1, 2):
        sys.exit(__doc__)
    out = args[0]
    list_path = args[1] if len(args) == 2 else DEFAULT_LIST
    try:
        rust_ver, llvm_mingw_ver = check_runtime_notice_dirs(ROOT)
        if check_compiler:
            check_mingw_gcc_versions()
        rows = read_shipped(list_path)
    except (OSError, ValueError) as e:
        sys.exit(f"rust-notices: {e}")
    by_target = {}
    for target, crate, features, _ in rows:
        by_target.setdefault(target, []).append((crate, features))
    crates = {}
    for target, items in by_target.items():
        cmd = ["cargo", "metadata", "--offline", "--locked", "--format-version", "1", "--filter-platform", target]
        feats = [f"{crate}/{feat}" for crate, fs in items for feat in fs]
        if feats:
            cmd += ["--features", ",".join(feats)]
        try:
            res = subprocess.run(cmd, cwd=ROOT, check=True, capture_output=True, text=True)
        except subprocess.CalledProcessError as e:
            detail = (e.stderr or e.stdout or "").strip()
            sys.exit(f"rust-notices: cargo metadata failed for {target}: {detail}")
        meta = json.loads(res.stdout)
        try:
            pkgs = closure(meta, [crate for crate, _ in items])
        except ValueError as e:
            sys.exit(f"rust-notices: {target}: {e}")
        for p in pkgs:
            crates[(p["name"], p["version"])] = p
    texts = {}
    lines = []
    bad = []
    missing = []
    for (name, ver), p in sorted(crates.items()):
        d = os.path.dirname(p["manifest_path"])
        files = sorted(f for pat in ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*", "license*")
                       for f in glob.glob(os.path.join(d, pat)) if os.path.isfile(f))
        if not p.get("license"):
            bad.append(f"{name} {ver}: no licence expression")
            continue
        if not files:
            vendored = os.path.join(ROOT, "licenses", "rust", f"{name}-{ver}")
            files = sorted(glob.glob(os.path.join(vendored, "*")))
            if not files:
                missing.append(f"{name} {ver}")
                continue
        refs = []
        for f in files:
            body = open(f, encoding="utf-8", errors="replace").read().strip()
            if body.startswith(("../", "./", "/")) and "\n" not in body:
                # a crate packaged without resolving its symlinks ships the link target as text
                bad.append(f"{name} {ver}: {os.path.basename(f)} is a symlink target ({body}), not a licence text")
                continue
            h = hashlib.sha256(body.encode()).hexdigest()[:12]
            texts.setdefault(h, (f"{name} {ver}/{os.path.basename(f)}", body))
            refs.append(f"{os.path.basename(f)} [{h}]")
        lines.append(f"{name} {ver}\n  licence: {p['license']}\n  source:  {p.get('repository') or 'https://crates.io/crates/' + name}\n"
                     f"  texts:   {', '.join(refs)}\n")
    bad += [f"{m}: no licence file in the package or in licenses/rust/" for m in missing]
    if bad:
        sys.exit("crates without a licence expression or licence text:\n  " + "\n  ".join(bad))
    with open(out, "w") as f:
        f.write("Third-party Rust crates in VMMate's own programs\n" + "=" * 72 + "\n\n")
        f.write("Runtime libraries\n" + "-" * 72 + "\n")
        mingw_ver = MINGW_W64_DIR.removeprefix("mingw-w64-")
        gcc_ver = GCC_DIR.removeprefix("gcc-")
        f.write(
            f"- Rust standard library {rust_ver} (Apache-2.0 OR MIT, with Unicode-3.0, LLVM-exception\n"
            f"  and out-of-tree std crates): Resources/licenses/rust-std-{rust_ver}\n"
            f"- mingw-w64 {mingw_ver} CRT and winpthreads: Resources/licenses/{MINGW_W64_DIR}\n"
            f"- llvm-mingw {llvm_mingw_ver} (LLVM compiler-rt, libunwind, libc++, winstorecompat):\n"
            f"  Resources/licenses/llvm-mingw-{llvm_mingw_ver}\n"
            f"- GCC {gcc_ver} libgcc (GPL-3.0-or-later WITH GCC-exception-3.1, linked into i686 and\n"
            f"  x86_64 -gnu Windows modules): Resources/licenses/{GCC_DIR}\n\n"
        )
        f.write(f"{len(lines)} crates. Each licence text below is referenced by its [id].\n\n")
        f.write("\n".join(lines))
        f.write("\n\nLicence texts\n" + "-" * 72 + "\n")
        for h, (origin, body) in sorted(texts.items(), key=lambda t: t[1][0]):
            f.write(f"\n[{h}] (from {origin})\n\n{body}\n")
    print(f"wrote {out}: {len(lines)} crates, {len(texts)} distinct licence texts")


if __name__ == "__main__":
    main()
