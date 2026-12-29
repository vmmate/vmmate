#!/usr/bin/env python3 -I
"""Microsoft runtime consent records for the local compatibility harnesses.

The controller's `install_dependency` refuses with `needs_consent` unless `component-consent.json` in its
data folder records an agreement for the current Microsoft terms URL (crates/vmmate-store/src/consent.rs).
The compat harnesses call `ensure()` before starting a run: it writes the file ONLY in a private test home
(VMMATE_HOME), never in a person's own `~/.vmmate`.
"""
import json
import os
import pwd
import secrets
import stat
import sys
import time

FILE = "component-consent.json"
MAX_BYTES = 64 * 1024

_VISUAL_CPP = ("visual-cpp", "https://visualstudio.microsoft.com/license-terms/vs2022-cruntime/")
_WEBVIEW2 = ("webview2", "https://developer.microsoft.com/microsoft-edge/webview2/")

# dependency id -> (component id, terms URL); matches crates/vmmate-store/src/consent.rs
COMPONENTS = {
    "vcredist-x64": _VISUAL_CPP,
    "vcredist-x86": _VISUAL_CPP,
    "vcredist-arm64": _VISUAL_CPP,
    "webview2": _WEBVIEW2,
}

NAMES = {
    "visual-cpp": "Microsoft Visual C++ Runtime",
    "webview2": "Microsoft Edge WebView2 Runtime",
}

_BY_ID = dict(set(COMPONENTS.values()))


class ConsentRefused(RuntimeError):
    """A harness run uses a person's own data folder where Microsoft's terms are not yet agreed."""


def _resolve_link(p):
    return os.path.realpath(p) if (os.path.islink(p) and os.path.exists(p)) else p


def controller_home(environ=os.environ):
    """The runtime home as vmmate_brand::default_home resolves it: VMMATE_HOME when non-empty,
    else ~/.vmmate."""
    v = environ.get("VMMATE_HOME")
    if v:
        return _resolve_link(v)
    u = environ.get("HOME")
    if u is None:
        u = os.path.expanduser("~")
    return _resolve_link(os.path.join(u, ".vmmate"))


def _same_or_nested(a, b):
    af, bf = a.casefold(), b.casefold()
    if af == bf:
        return True
    if bf == os.sep or af.startswith(bf + os.sep):
        return True
    if af == os.sep or bf.startswith(af + os.sep):
        return True
    return False


def _ancestors(path):
    cur = path
    while True:
        yield cur
        parent = os.path.dirname(cur)
        if parent == cur:
            break
        cur = parent


def _samefile_or_nested(a, b):
    if os.path.exists(b):
        for cur in _ancestors(a):
            if os.path.exists(cur):
                try:
                    if os.path.samefile(cur, b):
                        return True
                except OSError:
                    pass
    if os.path.exists(a):
        for cur in _ancestors(b):
            if os.path.exists(cur):
                try:
                    if os.path.samefile(a, cur):
                        return True
                except OSError:
                    pass
    return False


def account_home():
    """The account's home from the user database, whatever $HOME says."""
    return pwd.getpwuid(os.getuid()).pw_dir


def is_personal(home, user_home=None):
    """True when realpath(home) is, is inside, or contains realpath of <user>/.vmmate.
    <user> is `user_home`, else both $HOME and the account's own home: lanes switch HOME for private runs.
    Compares case-insensitively (APFS) and with os.path.samefile when both exist."""
    users = [os.path.expanduser("~"), account_home()] if user_home is None else [os.fspath(user_home)]
    h = os.path.normpath(os.path.realpath(os.fspath(home)))
    for u in users:
        u_real = os.path.normpath(os.path.realpath(u))
        for name in (".vmmate",):
            p = os.path.join(u, name)
            for target in {os.path.normpath(os.path.realpath(p)), os.path.normpath(os.path.join(u_real, name))}:
                if _same_or_nested(h, target) or _samefile_or_nested(h, target):
                    return True
    return False


def _read_object(home):
    """Read component-consent.json from `home` without following symlinks, regular file only, 64 KB cap."""
    path = os.path.join(home, FILE)
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return None
        chunks, total = [], 0
        while total <= MAX_BYTES:
            chunk = os.read(fd, MAX_BYTES + 1 - total)
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
    except OSError:
        return None
    finally:
        os.close(fd)
    if total > MAX_BYTES:
        return None
    try:
        obj = json.loads(b"".join(chunks).decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return None
    return obj if isinstance(obj, dict) else None


def _parse_entry(obj, cid, terms_url):
    """Same rules as crates/vmmate-store/src/consent.rs parse_entry."""
    if not isinstance(obj, dict):
        return None
    entry = obj.get(cid)
    if not isinstance(entry, dict):
        return None
    if entry.get("terms") != terms_url:
        return None
    if "at_ms" in entry:
        at_ms = entry["at_ms"]
        if isinstance(at_ms, bool) or not isinstance(at_ms, int) or at_ms < 0 or at_ms >= (1 << 64):
            return None
    ans = entry.get("answer")
    return ans if ans in ("agreed", "not-now") else None


def ensure(home, deps, user_home=None):
    """Ensure `component-consent.json` in `home` records agreement for every Microsoft component in `deps`.
    Reads existing agreements in any home (O_NOFOLLOW, regular file, 64 KB cap). Refuses with ConsentRefused
    when anything is missing in a personal home; otherwise writes atomically (0600, O_EXCL|O_NOFOLLOW, fsync,
    os.replace) and returns the component ids written."""
    home = os.fspath(home)
    needed = {}
    for dep in deps:
        comp = COMPONENTS.get(dep)
        if comp is not None:
            needed[comp[0]] = comp[1]
    if not needed:
        return []
    existing = _read_object(home)
    missing = [(cid, url) for cid, url in sorted(needed.items()) if _parse_entry(existing, cid, url) != "agreed"]
    if not missing:
        return []
    if is_personal(home, user_home=user_home):
        names = ", ".join(NAMES.get(cid, cid) for cid, _ in missing)
        raise ConsentRefused(
            f"{home} is a person's own data folder and nobody has agreed there to Microsoft's terms for {names}. "
            "Set VMMATE_HOME to a private test home, or agree in the VMMate app. This script never answers there."
        )
    if not os.path.exists(home):
        os.makedirs(home, mode=0o700, exist_ok=True)
        os.chmod(home, 0o700)
    out = {}
    if existing:
        for cid, url in _BY_ID.items():
            if _parse_entry(existing, cid, url) is not None:
                out[cid] = existing[cid]
    now = int(time.time() * 1000)
    for cid, url in missing:
        out[cid] = {"answer": "agreed", "terms": url, "at_ms": now}
    payload = json.dumps(out, sort_keys=True).encode("utf-8")
    tmp = os.path.join(home, f".{FILE}.{os.getpid()}.{secrets.token_hex(8)}.tmp")
    dest = os.path.join(home, FILE)
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    try:
        try:
            os.fchmod(fd, 0o600)
            view = memoryview(payload)
            written = 0
            while written < len(view):
                written += os.write(fd, view[written:])
            os.fsync(fd)
        finally:
            os.close(fd)
        os.replace(tmp, dest)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    return [cid for cid, _ in missing]


def selftest():
    """Offline tests in temp dirs only (user_home passed in; real ~/.vmmate never touched)."""
    import tempfile

    with tempfile.TemporaryDirectory() as td:
        user = os.path.join(td, "user")
        os.makedirs(user)
        vmmate = os.path.join(user, ".vmmate")

        # controller_home resolution matches vmmate_brand::default_home
        assert controller_home({"HOME": user}) == vmmate
        os.makedirs(vmmate)
        assert controller_home({"HOME": user}) == vmmate
        priv_a = os.path.join(td, "priv-a")
        assert controller_home({"HOME": user, "VMMATE_HOME": priv_a}) == priv_a
        assert controller_home({"HOME": user, "VMMATE_HOME": ""}) == vmmate
        os.makedirs(priv_a)
        link_priv = os.path.join(td, "link-priv")
        os.symlink(priv_a, link_priv)
        assert controller_home({"HOME": user, "VMMATE_HOME": link_priv}) == os.path.realpath(priv_a)

        # no deps (or only non-consent deps): no directory or file created, even in personal home
        priv_none = os.path.join(td, "priv-none")
        assert ensure(priv_none, [], user_home=user) == []
        assert ensure(priv_none, ["dotnet48", "directx-jun2010"], user_home=user) == []
        assert not os.path.exists(priv_none)
        assert ensure(vmmate, [], user_home=user) == []
        assert ensure(vmmate, ["dotnet48"], user_home=user) == []
        assert not os.path.exists(os.path.join(vmmate, FILE))

        # write into a missing private home: 0700 dir, 0600 file, exact JSON fields
        priv = os.path.join(td, "priv")
        wrote = ensure(priv, ["vcredist-x64", "vcredist-x86", "vcredist-arm64"], user_home=user)
        assert wrote == ["visual-cpp"], wrote
        assert stat.S_IMODE(os.lstat(priv).st_mode) == 0o700
        cf = os.path.join(priv, FILE)
        assert stat.S_IMODE(os.lstat(cf).st_mode) == 0o600
        doc = json.load(open(cf))
        assert set(doc) == {"visual-cpp"}, doc
        assert doc["visual-cpp"]["answer"] == "agreed"
        assert doc["visual-cpp"]["terms"] == _VISUAL_CPP[1]
        assert isinstance(doc["visual-cpp"]["at_ms"], int) and doc["visual-cpp"]["at_ms"] > 0
        orig_at = doc["visual-cpp"]["at_ms"]
        orig_ino = os.lstat(cf).st_ino

        # idempotent: already agreed writes nothing
        assert ensure(priv, ["vcredist-x64"], user_home=user) == []
        assert os.lstat(cf).st_ino == orig_ino
        assert json.load(open(cf))["visual-cpp"]["at_ms"] == orig_at

        # keep valid other entry when adding another component
        wrote2 = ensure(priv, ["webview2"], user_home=user)
        assert wrote2 == ["webview2"], wrote2
        assert stat.S_IMODE(os.lstat(cf).st_mode) == 0o600
        doc2 = json.load(open(cf))
        assert doc2["visual-cpp"] == {"answer": "agreed", "terms": _VISUAL_CPP[1], "at_ms": orig_at}
        assert doc2["webview2"]["answer"] == "agreed" and doc2["webview2"]["terms"] == _WEBVIEW2[1]
        assert ensure(priv, ["vcredist-x64", "webview2"], user_home=user) == []

        # "not-now" in a private home is kept when ensuring another component, overwritten when ensured itself
        priv_nn = os.path.join(td, "priv-notnow")
        os.makedirs(priv_nn)
        nn_cf = os.path.join(priv_nn, FILE)
        with open(nn_cf, "w") as f:
            json.dump({"visual-cpp": {"answer": "not-now", "terms": _VISUAL_CPP[1], "at_ms": 5}}, f)
        assert ensure(priv_nn, ["webview2"], user_home=user) == ["webview2"]
        assert json.load(open(nn_cf))["visual-cpp"]["answer"] == "not-now"
        assert ensure(priv_nn, ["vcredist-x64"], user_home=user) == ["visual-cpp"]
        assert json.load(open(nn_cf))["visual-cpp"]["answer"] == "agreed"
        assert json.load(open(nn_cf))["webview2"]["answer"] == "agreed"

        # personal home refused with nothing written: direct, case-variant, symlink to it, subfolder, parent
        sub_personal = os.path.join(vmmate, "sub", "deep")
        link_personal = os.path.join(td, "link-to-vmmate")
        os.symlink(vmmate, link_personal)
        link_sub = os.path.join(link_personal, "child")
        case_personal = os.path.join(user, ".VMMate")
        for target in (vmmate, case_personal, link_personal, sub_personal, link_sub, user):
            assert is_personal(target, user_home=user), target
            try:
                ensure(target, ["webview2"], user_home=user)
                raise AssertionError(f"personal home {target} was not refused")
            except ConsentRefused as e:
                msg = str(e)
                assert msg == (
                    f"{target} is a person's own data folder and nobody has agreed there to Microsoft's terms for "
                    f"{NAMES['webview2']}. Set VMMATE_HOME to a private test home, or agree in the VMMate app. "
                    "This script never answers there."
                ), msg
        assert not os.path.exists(os.path.join(vmmate, FILE))
        assert not os.path.exists(sub_personal)
        assert not os.path.exists(os.path.join(user, FILE))
        assert not is_personal(os.path.join(user, ".vmmate-private"), user_home=user)

        # HOME switched to a private folder: the account's own data folders are still refused
        old_home = os.environ.get("HOME")
        os.environ["HOME"] = os.path.join(td, "elsewhere")
        try:
            for name in (".vmmate",):
                assert is_personal(os.path.join(account_home(), name)), name
                assert is_personal(os.path.join(td, "elsewhere", name)), name
            assert not is_personal(priv)
        finally:
            if old_home is None:
                del os.environ["HOME"]
            else:
                os.environ["HOME"] = old_home

        # personal home with "not-now" is refused like a missing one, file untouched
        vcf = os.path.join(vmmate, FILE)
        with open(vcf, "w") as f:
            json.dump({"webview2": {"answer": "not-now", "terms": _WEBVIEW2[1], "at_ms": 9}}, f)
        try:
            ensure(vmmate, ["webview2"], user_home=user)
            raise AssertionError("not-now in personal home was not refused")
        except ConsentRefused:
            pass
        assert json.load(open(vcf))["webview2"]["answer"] == "not-now"

        # personal home already agreed for current terms passes without writing
        with open(vcf, "w") as f:
            json.dump({"webview2": {"answer": "agreed", "terms": _WEBVIEW2[1], "at_ms": 42}}, f)
        ino_v = os.lstat(vcf).st_ino
        assert ensure(vmmate, ["webview2"], user_home=user) == []
        assert os.lstat(vcf).st_ino == ino_v

        # wrong terms URL or bad at_ms in personal home is refused
        for bad in (
            {"webview2": {"answer": "agreed", "terms": "https://example.invalid/old/", "at_ms": 1}},
            {"webview2": {"answer": "agreed", "terms": _WEBVIEW2[1], "at_ms": True}},
            {"webview2": {"answer": "agreed", "terms": _WEBVIEW2[1], "at_ms": -1}},
        ):
            with open(vcf, "w") as f:
                json.dump(bad, f)
            try:
                ensure(vmmate, ["webview2"], user_home=user)
                raise AssertionError(f"bad entry {bad} in personal home was accepted")
            except ConsentRefused:
                pass
        os.remove(vcf)

        # symlinked consent file is never followed (neither read as agreed nor written through)
        outside = os.path.join(td, "outside.json")
        with open(outside, "w") as f:
            json.dump({"webview2": {"answer": "agreed", "terms": _WEBVIEW2[1], "at_ms": 1}}, f)
        outside_before = open(outside, "rb").read()
        os.symlink(outside, vcf)
        try:
            ensure(vmmate, ["webview2"], user_home=user)
            raise AssertionError("symlinked consent file in personal home was followed")
        except ConsentRefused:
            pass
        assert os.path.islink(vcf) and open(outside, "rb").read() == outside_before
        os.remove(vcf)

        priv_sym = os.path.join(td, "priv-sym")
        os.makedirs(priv_sym)
        ps_cf = os.path.join(priv_sym, FILE)
        os.symlink(outside, ps_cf)
        assert ensure(priv_sym, ["webview2"], user_home=user) == ["webview2"]
        assert not os.path.islink(ps_cf) and open(outside, "rb").read() == outside_before

        # oversize (> 64 KB) consent file is not trusted
        big = '{"webview2":{"answer":"agreed","terms":"' + _WEBVIEW2[1] + '","at_ms":1},"p":"' + ("a" * (MAX_BYTES + 10)) + '"}'
        with open(vcf, "w") as f:
            f.write(big)
        try:
            ensure(vmmate, ["webview2"], user_home=user)
            raise AssertionError("oversize consent file in personal home was accepted")
        except ConsentRefused:
            pass
        os.remove(vcf)

    # COMPONENTS' ids, URLs and names match crates/vmmate-store/src/consent.rs
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    consent_rs = open(os.path.join(root, "crates", "vmmate-store", "src", "consent.rs")).read()
    assert f'"{FILE}"' in consent_rs
    for dep, (cid, url) in COMPONENTS.items():
        assert f'"{dep}"' in consent_rs, dep
        assert f'"{cid}"' in consent_rs, cid
        assert f'"{url}"' in consent_rs, url
        assert f'"{NAMES[cid]}"' in consent_rs, cid

    print("testconsent selftest: ok")


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] in ("selftest", "--selftest"):
        selftest()
    else:
        print("usage: testconsent.py selftest", file=sys.stderr)
        sys.exit(2)
