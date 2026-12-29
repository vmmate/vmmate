"""Operator scripts drive vmmate over MCP, where an agent may read a Mac path only inside a source
the user shared (docs/designs/mac-file-grants.md, stage 1). These scripts are the person's own
tools: before an `install` or `recipe_run` they share exactly what that call reads, through the
person's CLI (`vmmate share source add`): the installed file or folder, or the folder of a
recipe's file (with --outputs: the verified copy is written next to it). The call then names the
real path (an agent's path is matched by its spelling before anything is opened, so a path
through a link is refused). Every source added here is revoked when the script exits, so nothing
stays shared. A path the CLI refuses (keys, the home folder, vmmate's data folder) stops the script
with the CLI's reason. The scripts' own downloads live in script_cache(), outside the data folder."""
import atexit
import hashlib
import json
import os
import shutil
import stat
import signal
import subprocess
import sys
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

# The scripts' downloads and extractions live outside vmmate's data folder: a source inside it is
# refused for everyone (other environments, keys, the grant stores live there). VMMATE_SCRIPT_CACHE
# overrides the place.
SCRIPT_CACHE = os.path.abspath(os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/Library/Caches/vmmate-scripts"))
# what earlier scripts kept under <data folder>/cache, moved once (a rename on the same volume, never a
# copy) and left as a link there, so a script of an older checkout still finds its files
_LEGACY = ("dl", "x", "census-tree-2000.zip", "primbench.exe")


def script_cache(*parts, data_home=None):
    """A path in the scripts' cache, after moving what an earlier script left in the data folder."""
    home = data_home or os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate")
    os.makedirs(SCRIPT_CACHE, exist_ok=True)
    if parts and parts[0] in _LEGACY:
        old = os.path.join(home, "cache", parts[0])
        new = os.path.join(SCRIPT_CACHE, parts[0])
        if os.path.lexists(old) and not os.path.islink(old) and not os.path.lexists(new):
            # (two scripts starting together, an older checkout recreating the folder, another
            # volume: whoever loses uses the new place as it is)
            try:
                # still the real thing (a concurrent first run may have moved it and left a link: renaming
                # that link would turn the new path into a link to itself)
                if os.path.islink(old):
                    raise FileExistsError(old)
                os.rename(old, new)
                os.symlink(new, old)
            except OSError as e:
                print(f"vmshare: cache migration of {old}: {e}", file=sys.stderr)
    return os.path.join(SCRIPT_CACHE, *parts)


_done = set()
_added = []  # (vmm, env, source id) this process added, revoked at exit
_widened = []  # (vmm, env, source id) the person's sources this process gave outputs, narrowed at exit
_copies = []  # private copies of hard-linked files this process installed, removed at exit


def _revoke_all():
    for vmm, env, sid in _added:
        subprocess.run([vmm, "share", "revoke", sid], capture_output=True, text=True, env=env)
    for vmm, env, sid in _widened:
        subprocess.run([vmm, "share", "source", "narrow", sid], capture_output=True, text=True, env=env)
    for d in _copies:
        shutil.rmtree(d, ignore_errors=True)
    _added.clear()
    _widened.clear()
    _copies.clear()


atexit.register(_revoke_all)
# a SIGTERM (session restart) ends through sys.exit, so the atexit hook still runs; a runner that
# installs its own handler later replaces this one (and must exit through sys.exit too)
if signal.getsignal(signal.SIGTERM) in (signal.SIG_DFL, None):
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))


def _source_ids(vmm, env):
    """{source id: outputs} of the sources shared now."""
    r = subprocess.run([vmm, "share", "list"], capture_output=True, text=True, env=env)
    try:
        return {s["id"]: s.get("outputs", False) for s in json.loads(r.stdout)["sources"]}
    except (ValueError, KeyError, TypeError):
        return {}


def share_for(vmm, tool, args, env=None):
    if tool == "install" and args.get("path"):
        args["path"] = os.path.realpath(args["path"])
        # an agent never reads a file with other hard links (cargo links its outputs from deps/): install a
        # private copy of such a file instead
        try:
            st = os.lstat(args["path"])
        except OSError:
            st = None
        if st is not None and stat.S_ISREG(st.st_mode) and st.st_nlink > 1:
            d = script_cache("copies", f"{os.getpid()}-{hashlib.sha256(args['path'].encode()).hexdigest()[:16]}")
            os.makedirs(d, exist_ok=True)
            dst = os.path.join(d, os.path.basename(args["path"]))
            # an APFS clone (instant, its own inode, one link) under a private name, then renamed in place
            tmp = dst + f".tmp-{os.getpid()}"
            if subprocess.run(["/bin/cp", "-c", args["path"], tmp], capture_output=True).returncode != 0:
                shutil.copy2(args["path"], tmp)
            os.replace(tmp, dst)
            _copies.append(d)
            args["path"] = dst
        path, outputs = args["path"], False
    elif tool == "recipe_run" and args.get("file"):
        args["file"] = os.path.realpath(args["file"])
        path, outputs = os.path.dirname(args["file"]), True
    else:
        return
    key = (vmm, path, outputs)
    if key in _done:
        return
    before = _source_ids(vmm, env)
    cmd = [vmm, "share", "source", "add", path] + (["--outputs"] if outputs else [])
    r = subprocess.run(cmd, capture_output=True, text=True, env=env)
    if r.returncode != 0:
        # loud: the MCP call would only report needs_grant or a policy violation
        raise RuntimeError(f"vmshare: {' '.join(cmd)} failed: {r.stderr.strip()}")
    _done.add(key)
    try:
        sid = json.loads(r.stdout)["id"]
    except (ValueError, KeyError, TypeError):
        return
    # A source the person had already shared stays theirs: only what this run added is revoked, and
    # outputs this run gave one of theirs are taken back. (Two scripts sharing the same folder at once:
    # the first to exit revokes it under the other, whose next call reports needs_grant.)
    if sid not in before:
        _added.append((vmm, env, sid))
    elif outputs and not before[sid]:
        _widened.append((vmm, env, sid))
