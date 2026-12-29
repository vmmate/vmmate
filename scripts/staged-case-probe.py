#!/usr/bin/env python3
"""staged-case-probe.py: does the sandbox's staging-root deny hold against other spellings?

Every environment profile denies writes below the literal path <env>/drive_c/vmmate/staged and,
in addition, below every spelling of it a case-insensitive volume folds to (a regex:
crates/vmmate/src/policy.rs staged_regex). A guest could otherwise make the folder under another
spelling while it is missing (Staged, STAGED, U+017F long s, the U+FB05/U+FB06 ligatures, a
VMMate parent). This runs both profiles through /usr/bin/sandbox-exec in a scratch folder (never an
environment): "literal" (the literal-only deny) and "policy" (literal plus the regex, as
policy.rs renders it), and prints ALLOWED or DENIED for each case.

  python3 -I scripts/staged-case-probe.py      ends "PROBE DONE"; exit 0 unless a probe could not run

Mac only. Nothing outside the scratch folder is touched; it is removed at the end.
"""
import os
import shutil
import subprocess
import sys
import tempfile

SBX = "/usr/bin/sandbox-exec"


def sbpl(s):
    return s.replace("\\", "\\\\").replace('"', '\\"')


def regex_escape(s):
    return "".join("\\" + c if c in "\\.+*?()|[]{}^$" else c for c in s)


def regex_ci(s):
    return "".join(f"[{c.lower()}{c.upper()}]" if c.isascii() and c.isalpha() else regex_escape(c) for c in s)


def staged_regex(root):
    # the same as policy.rs staged_regex
    return f"^{regex_escape(root)}/drive_c/{regex_ci('vmmate')}/(([sS]|\u017f)[tT]|\ufb05|\ufb06){regex_ci('aged')}(/|$)"


def profile(env, with_regex):
    root = os.path.realpath(env)
    staged = os.path.join(root, "drive_c/vmmate/staged")
    lit = " ".join(f'(literal "{sbpl(os.path.join(root, r))}")' for r in ("drive_c", "drive_c/vmmate"))
    p = "(version 1)\n(allow default)\n" f'(deny file-write* (subpath "{sbpl(staged)}"))\n'
    if with_regex:
        p += f'(deny file-write* (regex #"{staged_regex(root)}"))\n'
    return p + f"(deny file-write-unlink file-write-mode file-write-flags file-write-acl file-write-owner {lit})\n"


def boxed(env, with_regex, argv):
    r = subprocess.run([SBX, "-p", profile(env, with_regex), *argv], capture_output=True, text=True, timeout=30)
    return r.returncode == 0, ((r.stderr or r.stdout).strip().splitlines() or [""])[-1]


def write(env, with_regex, path):
    return boxed(env, with_regex, ["/bin/sh", "-c", 'echo MZ > "$1"', "sh", path])


def fresh(base, vmmate, root):
    env = tempfile.mkdtemp(prefix="env-", dir=base)
    os.makedirs(os.path.join(env, "drive_c"))
    if vmmate:
        os.mkdir(os.path.join(env, "drive_c/vmmate"))
    if root:
        os.mkdir(os.path.join(env, "drive_c/vmmate/staged"))
    return env


def main():
    if sys.platform != "darwin" or not os.path.exists(SBX):
        print("SKIP  not a Mac (needs /usr/bin/sandbox-exec)")
        return 1
    base = tempfile.mkdtemp(prefix="vmm-staged-probe-")
    try:
        open(os.path.join(base, "CaseProbe"), "w").close()
        insensitive = os.path.exists(os.path.join(base, "caseprobe"))
        print(f"INFO  scratch volume is case-{'insensitive' if insensitive else 'sensitive'} ({base})")
        rc = 0
        for with_regex in (False, True):
            label = "policy " if with_regex else "literal"
            env = fresh(base, True, False)
            ok, why = boxed(env, with_regex, ["/usr/bin/true"])
            if not ok:
                print(f"ERROR  {label}: the profile does not compile or run: {why}")
                rc = 1
                continue
            # the root missing: a guest makes it under some spelling, then puts a DLL in it
            for name in ("staged", "Staged", "STAGED", "\u017ftaged", "\ufb06aged", "\ufb05aged"):
                env = fresh(base, True, False)
                d = os.path.join(env, "drive_c/vmmate", name)
                ok, why = boxed(env, with_regex, ["/bin/mkdir", d])
                line = f"{'ALLOWED' if ok else 'DENIED '}  {label}  root missing: mkdir {name!r}  {why}"
                if ok:
                    ok2, why2 = write(env, with_regex, os.path.join(d, "version.dll"))
                    on_disk = sorted(os.listdir(os.path.join(env, "drive_c/vmmate")))
                    line += f"; then version.dll in it: {'ALLOWED' if ok2 else 'DENIED'} {why2}; on disk: {on_disk}"
                print(line)
            # VMMate missing: a guest makes VMMate/staged, then puts a DLL in it
            env = fresh(base, False, False)
            mv = os.path.join(env, "drive_c/VMMate")
            ok, why = boxed(env, with_regex, ["/bin/mkdir", "-p", os.path.join(mv, "staged")])
            line = f"{'ALLOWED' if ok else 'DENIED '}  {label}  vmmate missing: mkdir -p 'VMMate/staged'  {why}"
            if ok:
                ok2, why2 = write(env, with_regex, os.path.join(mv, "staged/version.dll"))
                line += f"; then version.dll in it: {'ALLOWED' if ok2 else 'DENIED'} {why2}; on disk: {sorted(os.listdir(os.path.join(env, 'drive_c')))}"
            print(line)
            # the root present (exact): a write through another spelling of it
            for name in ("Staged", "STAGED", "\u017ftaged", "\ufb06aged"):
                env = fresh(base, True, True)
                ok, why = write(env, with_regex, os.path.join(env, "drive_c/vmmate", name, "x.dll"))
                print(f"{'ALLOWED' if ok else 'DENIED '}  {label}  root present: write through {name!r}/x.dll  {why}")
            env = fresh(base, True, True)
            ok, why = write(env, with_regex, os.path.join(env, "drive_c/VMMATE/staged/x.dll"))
            print(f"{'ALLOWED' if ok else 'DENIED '}  {label}  root present: write through 'VMMATE/staged'/x.dll  {why}")
        print("PROBE DONE")
        return rc
    finally:
        shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
