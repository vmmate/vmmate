#!/usr/bin/env python3
"""Secret environment variables never reach a job (2026-11-10).

One denylist, crates/vmmate-envscrub/denylist.txt (format in its header), read here for queue-runner.py, by
scripts/envscrub-lib.sh for detach.sh and with-lock.sh, and by the vmmate-envscrub crate for the controller.

  scrubbed(env)    a copy of env without the listed variables (VMMATE_ENV_ALLOW=NAME[,NAME] keeps exact names);
                   raises ScrubError when the list cannot be read or holds no entry: the caller must not start
                   the job then (fail-safe)
  envscrub.py names              the names (never values) the current environment would lose
  envscrub.py exec -- cmd args   exec cmd with the scrubbed environment (exit 78 when the scrub fails)
  envscrub.py --selftest

Importers load it by path (queue-runner.py runs with -I, so the scripts directory is not on sys.path).
"""
import fnmatch
import os
import re
import sys

LIST = os.path.join(os.path.dirname(os.path.realpath(__file__)), os.pardir, "crates", "vmmate-envscrub",
                    "denylist.txt")
ALLOW_VAR = "VMMATE_ENV_ALLOW"
EX_CONFIG = 78


class ScrubError(Exception):
    pass


def load(path=LIST):
    """(patterns, keep): upper-cased; ScrubError when unreadable, empty or holding a bad entry."""
    try:
        with open(path) as f:
            lines = f.read().splitlines()
    except OSError as e:
        raise ScrubError(f"cannot read the denylist {path}: {e.strerror}") from None
    pats, keep = [], set()
    for line in lines:
        e = line.split("#", 1)[0].strip()
        if not e:
            continue
        name = e[1:].strip() if e.startswith("!") else e
        if not re.fullmatch(r"[A-Za-z0-9_*]+", name):
            raise ScrubError(f"bad denylist entry {e!r} in {path}")
        (keep.add if e.startswith("!") else pats.append)(name.upper())
    if not pats:
        raise ScrubError(f"the denylist {path} holds no entry")
    return pats, keep


def allow_names(env):
    return {n for n in re.split(r"[\s,]+", env.get(ALLOW_VAR, "")) if n}


def is_secret(name, pats, keep):
    u = name.upper()
    return u not in keep and any(fnmatch.fnmatchcase(u, p) for p in pats)


def secret_names(env, path=LIST):
    pats, keep = load(path)
    allow = allow_names(env)
    return sorted(k for k in env if k not in allow and is_secret(k, pats, keep))


def scrubbed(env, path=LIST):
    gone = set(secret_names(env, path))
    return {k: v for k, v in env.items() if k not in gone}


def selftest():
    import subprocess
    import tempfile
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "FAKE_API_KEY": "planted", "CAPY_API_KEY": "planted",
           "GBRAIN_DATABASE_URL": "planted", "GBRAIN_DIRECT_DATABASE_URL": "planted",
           "SUPABASE_ACCESS_TOKEN": "planted", "VOYAGE_API_KEY": "planted", "GH_TOKEN": "planted",
           "GITHUB_TOKEN": "planted", "AWS_SECRET_ACCESS_KEY": "planted", "npm_token": "planted", "LK_TOKEN": "t",
           "R2_SECRET_ACCESS_KEY": "planted", "DB_PASSWORD": "planted", "SENTRY_DSN": "planted",
           "GITHUB_TOKEN_RO": "planted", "SSH_AUTH_SOCK": "planted", "AWS_PROFILE": "r2",
           "WINEPREFIX": "/p", "TOKENIZERS_PARALLELISM": "1"}
    s = scrubbed(env)
    assert set(s) == {"PATH", "LK_TOKEN", "WINEPREFIX", "TOKENIZERS_PARALLELISM", "AWS_PROFILE"}, sorted(s)
    s = scrubbed(dict(env, VMMATE_ENV_ALLOW="SENTRY_DSN, GH_TOKEN"))
    assert "SENTRY_DSN" in s and "GH_TOKEN" in s and "FAKE_API_KEY" not in s, sorted(s)
    with tempfile.TemporaryDirectory() as d:
        for body, why in (("", "no entry"), ("# only a comment\n", "no entry"), ("BAD-NAME\n", "bad denylist entry")):
            p = os.path.join(d, "l.txt")
            with open(p, "w") as f:
                f.write(body)
            try:
                scrubbed(env, p)
                raise AssertionError(f"{body!r} accepted")
            except ScrubError as e:
                assert why in str(e), e
        try:
            scrubbed(env, os.path.join(d, "missing.txt"))
            raise AssertionError("missing list accepted")
        except ScrubError:
            pass
    out = subprocess.run([sys.executable, "-I", os.path.realpath(__file__), "exec", "--", "sh", "-c",
                          'echo "fake=${FAKE_API_KEY-unset} path=${PATH:+set}"'], env=env, capture_output=True,
                         text=True, timeout=30)
    assert out.returncode == 0 and out.stdout.strip() == "fake=unset path=set", (out.returncode, out.stdout, out.stderr)
    names = subprocess.run([sys.executable, "-I", os.path.realpath(__file__), "names"], env=env, capture_output=True,
                           text=True, timeout=30)
    assert "FAKE_API_KEY" in names.stdout and "planted" not in names.stdout, names.stdout
    print("envscrub selftest: ok")


def main(argv):
    if argv[:1] == ["--selftest"]:
        selftest()
        return 0
    if argv[:1] == ["names"]:
        try:
            print("\n".join(secret_names(dict(os.environ))))
        except ScrubError as e:
            print(f"envscrub: {e}", file=sys.stderr)
            return EX_CONFIG
        return 0
    if argv[:2] == ["exec", "--"] and len(argv) > 2:
        try:
            env = scrubbed(dict(os.environ))
        except ScrubError as e:
            print(f"envscrub: {e}: not started: {argv[2]}", file=sys.stderr)
            return EX_CONFIG
        try:
            os.execvpe(argv[2], argv[2:], env)
        except OSError as e:
            print(f"envscrub: cannot exec {argv[2]}: {e.strerror}", file=sys.stderr)
            return 127
    print(__doc__.strip(), file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
