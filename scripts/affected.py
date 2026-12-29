#!/usr/bin/env python3
"""Workspace crates affected by a branch's changes (check.sh --fast, scripts/precheck.sh; speed-infra 2026-11-03).

  affected.py [--base main] [--files]      crates owning a changed file + their reverse dependencies
  affected.py --selftest

Changed files: `git diff --name-only <merge-base(base, HEAD)>` (committed and uncommitted tracked changes) plus
untracked files that are not ignored. Each file belongs to the workspace member with the longest manifest-dir
prefix; the affected set is those members plus every member that depends on one of them (normal, dev and build
dependencies, transitively), from `cargo metadata --no-deps` (path dependencies between members).
A change to the root Cargo.toml, Cargo.lock, .cargo/, rust-toolchain*, clippy.toml or rustfmt.toml affects
every member: the output is then the single word ALL.
Output: one line of crate names (space-separated; empty when no crate changed). --files prints the changed
files instead (one per line), for check.sh's path triggers of script gates.
The train gate (full check.sh) never uses this: a miss here (a build script reading another crate's files,
feature unification) is caught there.
"""
import json
import os
import subprocess
import sys
import tempfile

GLOBAL = ("Cargo.toml", "Cargo.lock", "clippy.toml", "rustfmt.toml", ".rustfmt.toml", "rust-toolchain",
          "rust-toolchain.toml")
GLOBAL_DIRS = (".cargo/",)


def git(*a, cwd=None):
    return subprocess.run(["git", *a], capture_output=True, text=True, check=True, cwd=cwd).stdout


def changed_files(base, cwd=None):
    mb = git("merge-base", base, "HEAD", cwd=cwd).strip()
    files = set(git("diff", "--name-only", mb, cwd=cwd).split("\n"))
    files |= set(git("ls-files", "--others", "--exclude-standard", cwd=cwd).split("\n"))
    return sorted(f for f in files if f)


def members(root, meta=None):
    """{name: (relative manifest dir, {workspace deps})}"""
    if meta is None:
        meta = json.loads(subprocess.run(["cargo", "metadata", "--format-version", "1", "--no-deps"],
                                         capture_output=True, text=True, check=True, cwd=root).stdout)
    ws = set(meta.get("workspace_members", []))
    pk = [p for p in meta["packages"] if p["id"] in ws] if ws else meta["packages"]
    names = {p["name"] for p in pk}
    out = {}
    for p in pk:
        d = os.path.relpath(os.path.dirname(p["manifest_path"]), root)
        deps = {x["name"] for x in p.get("dependencies", []) if x.get("path") and x["name"] in names}
        out[p["name"]] = (d, deps)
    return out


def affected(files, mem):
    if any(f in GLOBAL or f.startswith(GLOBAL_DIRS) for f in files):
        return None  # ALL
    dirs = sorted(((d, n) for n, (d, _) in mem.items() if d != "."), key=lambda x: -len(x[0]))
    hit = set()
    for f in files:
        for d, n in dirs:
            if f.startswith(d + "/"):
                hit.add(n)
                break
    rdeps = {n: set() for n in mem}
    for n, (_, deps) in mem.items():
        for x in deps:
            rdeps[x].add(n)
    todo, seen = list(hit), set(hit)
    while todo:
        for r in rdeps[todo.pop()]:
            if r not in seen:
                seen.add(r)
                todo.append(r)
    return sorted(seen)


def selftest():
    mem = {"a": ("crates/a", set()), "b": ("crates/b", {"a"}), "c": ("crates/c", {"b"}), "ab": ("crates/a/b", set()),
           "z": ("crates/z", set())}
    assert affected(["crates/a/src/lib.rs"], mem) == ["a", "b", "c"]
    assert affected(["crates/a/b/x.rs"], mem) == ["ab"]  # nested member: the longest prefix
    assert affected(["scripts/x.py", "docs/y.md"], mem) == []
    assert affected(["Cargo.lock"], mem) is None and affected([".cargo/config.toml"], mem) is None
    assert affected(["crates/c/Cargo.toml"], mem) == ["c"]
    with tempfile.TemporaryDirectory() as d:
        run = lambda *a: subprocess.run(a, cwd=d, check=True, capture_output=True)  # noqa: E731
        run("git", "init", "-q", "-b", "main")
        run("git", "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "0")
        run("git", "checkout", "-q", "-b", "lane")
        os.makedirs(os.path.join(d, "crates/a"))
        open(os.path.join(d, "crates/a/new.rs"), "w").close()
        assert changed_files("main", cwd=d) == ["crates/a/new.rs"]  # untracked files count
    meta = {"workspace_members": ["a 1", "b 1"], "packages": [
        {"id": "a 1", "name": "a", "manifest_path": "/r/crates/a/Cargo.toml", "dependencies": []},
        {"id": "b 1", "name": "b", "manifest_path": "/r/crates/b/Cargo.toml",
         "dependencies": [{"name": "a", "path": "/r/crates/a"}, {"name": "serde"}]}]}
    assert members("/r", meta) == {"a": ("crates/a", set()), "b": ("crates/b", {"a"})}
    print("affected selftest: ok")
    return 0


def main(argv):
    base, files_only = "main", False
    i = 0
    while i < len(argv):
        if argv[i] == "--selftest":
            return selftest()
        if argv[i] == "--base" and i + 1 < len(argv):
            base = argv[i + 1]
            i += 1
        elif argv[i] == "--files":
            files_only = True
        else:
            print(__doc__, file=sys.stderr)
            return 64
        i += 1
    root = git("rev-parse", "--show-toplevel").strip()
    files = changed_files(base, cwd=root)
    if files_only:
        print("\n".join(files))
        return 0
    a = affected(files, members(root))
    print("ALL" if a is None else " ".join(a))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
