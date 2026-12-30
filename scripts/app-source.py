#!/usr/bin/env python3 -I
"""Build, fetch inputs for, and verify the complete VMMate corresponding-source archive.

Produces the reproducible source tarball that accompanies each public build of VMMate
(GPL-3.0 sections 1 and 6), built strictly from a single git commit:

  - Every carried source file from the commit (never untracked or modified working-tree files),
    plus docs/licensing/, docs/designs/branding-v1/src/, and any docs/ file included at compile time
    by carried Rust code.
  - All Rust registry dependencies vendored offline (vendor/ + .cargo/config.toml).
  - All pinned upstream C/Wine/FFmpeg/MoltenVK source tarballs, Homebrew bottle build recipes, and
    sources of packed resource parts (engine/deps-sources.tsv cross-checked against
    engine/arm64/deps.py, engine/moltenvk-sources.tsv cross-checked against engine/notices.tsv and
    ExternalRevisions/, scripts/resource-parts.tsv, plus Wine and FFmpeg).
  - Generated SOURCE, BUILDING.md, sources/SOURCES.tsv, and SHA256SUMS.

Commands:
  app-source.py fetch <cache> [--from <dir>]...
  app-source.py make <out.tar.gz> --cache <cache> [--commit <rev>] [--exclude <file>] [--work <dir>] [--version <X.Y.Z>]
  app-source.py scan
  app-source.py verify <archive> <empty-scratch-dir> [--build] [--deny <dir>]... [--target-dir <dir>]
  app-source.py --self-test
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import fnmatch
import gzip
import hashlib
import os
from pathlib import Path
import posixpath
import re
import runpy
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import unicodedata
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

REPO_ROOT = Path(__file__).resolve().parents[1]
NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
CHUNK_SIZE = 1 << 20
TEXT_LIMIT = 16 << 20
MAX_ARCHIVE_MEMBERS = 100_000
MAX_ARCHIVE_TOTAL_BYTES = 4 << 30
MAX_ARCHIVE_MEMBER_BYTES = 1 << 30
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
SHA_LINE_RE = re.compile(r"^([0-9a-f]{64})  (.+)$")
PATCH_LINE_RE = re.compile(r"^\s*patch(?:\b|$)")
PROFILE_PKG_RE = re.compile(
    r'^\s*\[profile\.[^.\]\s]+\.package\.(?:"([^"]+)"|\'([^\']+)\'|([A-Za-z0-9_-]+))\]\s*(?:#.*)?$'
)
SAFE_FNAME_RE = re.compile(r"^[A-Za-z0-9._+-]+$")
POSITIVE_INT_RE = re.compile(r"^[1-9][0-9]*$")
VERSION_RE = re.compile(r"^(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\Z")
ARCHIVE_NAME_VERSION_RE = re.compile(
    r"^vmmate-((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))-source\.tar\.gz\Z"
)
SOURCE_REQUIRED_KEYS = frozenset({"product", "version", "commit", "tree", "commit date"})
SOURCE_ALLOWED_KEYS = SOURCE_REQUIRED_KEYS | frozenset({"crate version"})
GLOB_CHARS = set("*?[]")

CARRIED = frozenset(
    {
        ".cargo",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "LICENSE",
        "LICENSING.md",
        "NOTICE",
        "README.md",
        "CONTRIBUTING.md",
        "TRADEMARK.md",
        "BUILDING.md",
        "CHANGELOG.md",
        "CODE_OF_CONDUCT.md",
        "PROVENANCE.md",
        "SECURITY.md",
        ".gitignore",
        "apps",
        "assets",
        "crates",
        "engine",
        "fuzz",
        "licenses",
        "packaging",
        "profiles",
        "recipes",
        "scripts",
        "tests",
        "third_party",
    }
)

NOT_CARRIED = frozenset(
    {
        ".github",
        "AGENTS.md",
        "CLAUDE.md",
        "skills",
        "KNOWLEDGE.md",
        "PLAN.md",
        "TODOS.md",
        "docs",
        "reports",
        "grants",
        "agent-runtime-v1.1",
        "public",
    }
)

# Tracked files and folders inside CARRIED directories that are internal notes or tooling
# (including the public-export scripts and word lists from another branch, not in this tree yet)
# and must not enter the source archive.
NOT_CARRIED_FILES = frozenset(
    {
        "packaging/agents/PLAN.md",
        "scripts/public-export.py",
        "scripts/test-public-export.py",
    }
)
NOT_CARRIED_PREFIXES = ("scripts/public-export/",)

ARCHIVE_TOP_GENERATED = frozenset({"SOURCE", "BUILDING.md", "SHA256SUMS", "sources", "vendor"})

CARRIED_DOCS_PREFIXES = (
    "docs/licensing/",
    "docs/designs/branding-v1/src/",
)

PRIVATE_SCAN_SKIP_PREFIXES = (
    "vendor/",
    "sources/",
    "licenses/",
    "third_party/",
)

# Neutral placeholder user names allowed after /Users/ (matched case-insensitively).
# The rule is this allow list: any other name stops the archive.
NEUTRAL_HOME_NAMES = frozenset(
    {
        "..",
        "...",
        "a",
        "abs",
        "alex",
        "anna",
        "build",
        "crossover",
        "dev",
        "example",
        "me",
        "nobody",
        "o",
        "other",
        "p",
        "public",
        "shared",
        "someone",
        "steam.exe",
        "t",
        "temp",
        "u",
        "user",
        "vmmate",
        "x",
        "x.ttf",
        "you",
        "ö",
    }
)

# Neutral placeholder owners allowed in macOS-style personal machine names (matched case-insensitively).
NEUTRAL_MACHINE_OWNERS = frozenset(
    {
        "anna",
        "apple",
    }
)

# Carried files that must contain the checked legal terms because they implement the check.
LEGAL_WORD_ALLOWLIST = frozenset(
    {
        "scripts/release/package_policy.py",
        "scripts/release/test_package_policy.py",
        "scripts/check-licences.py",
        "scripts/app-source.py",
    }
)

# Carried files permitted to contain a private-key PEM header, mapped to the reason.
# Currently empty: test fixtures in this repository only contain public keys / certificates.
PRIVATE_KEY_ALLOWLIST: dict[str, str] = {}

# Owner's first name (split so the scanner's own source never holds the plain word).
OWNER_NAME_TOKEN = "ol" + "eg"
OWNER_NAME_BYTES_TOKEN = b"ol" + b"eg"
OWNER_NAME_RE = re.compile(OWNER_NAME_TOKEN, re.IGNORECASE)
OWNER_NAME_BYTES_RE = re.compile(OWNER_NAME_BYTES_TOKEN, re.IGNORECASE)

# Owner-name exception (a): the owner's full copyright name (any case, one ASCII space, one line).
OWNER_FULL_NAME_RE = re.compile(
    rf"(?<!\w){OWNER_NAME_TOKEN} kozynenko(?!\w)",
    re.IGNORECASE,
)
OWNER_FULL_NAME_BYTES_RE = re.compile(
    rb"(?<![A-Za-z0-9_])" + OWNER_NAME_BYTES_TOKEN + rb" kozynenko(?![A-Za-z0-9_])",
    re.IGNORECASE,
)
_EMBEDDED_OWNER_FULL_NAME_RE = re.compile(
    rf"(?<![A-Za-z0-9_]){OWNER_NAME_TOKEN} kozynenko(?![A-Za-z0-9_])",
    re.IGNORECASE,
)

# Owner-name exception (b): identifiers starting com.<owner>.vmmate,
# with literal or backslash-escaped dots.
_OWNER_BUNDLE_TAIL = r"vmmate"
OWNER_BUNDLE_ID_RE = re.compile(
    rf"(?<!\w)com(?:\.|\\\.){OWNER_NAME_TOKEN}(?:\.|\\\.){_OWNER_BUNDLE_TAIL}",
    re.IGNORECASE,
)
_OWNER_BUNDLE_TAIL_BYTES = rb"vmmate"
OWNER_BUNDLE_ID_BYTES_RE = re.compile(
    rb"(?<![A-Za-z0-9_])com(?:\.|\\\.)" + OWNER_NAME_BYTES_TOKEN + rb"(?:\.|\\\.)" + _OWNER_BUNDLE_TAIL_BYTES,
    re.IGNORECASE,
)
_EMBEDDED_OWNER_BUNDLE_ID_RE = re.compile(
    rf"(?<![A-Za-z0-9_])com(?:\.|\\\.){OWNER_NAME_TOKEN}(?:\.|\\\.){_OWNER_BUNDLE_TAIL}",
    re.IGNORECASE,
)

# Owner-name exception (c): explicit per-file allowances where a test asserts the owner's first
# name does not appear in user-facing output. Maps relpath -> (exact stripped line, max count).
OWNER_NAME_FILE_ALLOWANCES: dict[str, tuple[str, int]] = {
    "crates/vmmate/src/main.rs": (f'"{OWNER_NAME_TOKEN}",', 1),
    "crates/vmmate/src/mcp.rs": (f'"{OWNER_NAME_TOKEN}",', 1),
    # the public statement of who makes VMMate and how
    "CONTRIBUTING.md": (
        f"{OWNER_NAME_TOKEN.capitalize()} sets the goals and makes the product decisions. Automated tests and a separate AI review",
        1,
    ),
}

HOME_PATH_RE = re.compile(r"(?:\\/|\\+|/)users(?:\\/|\\+|/)([\w.-]+)", re.IGNORECASE)
HOME_PATH_BYTES_RE = re.compile(rb"(?:\\/|\\+|/)users(?:\\/|\\+|/)([A-Za-z0-9._-]+)", re.IGNORECASE)
_EMBEDDED_HOME_PATH_RE = re.compile(
    r"(?:\\/|\\+|/)users(?:\\/|\\+|/)([A-Za-z0-9._\u00c0-\u00ff-]+)",
    re.IGNORECASE,
)
_MAC_MODEL_SEP = r"(?:MacBook(?:[-_](?:Air|Pro))?|iMac|Mac[-_](?:mini|Studio|Pro)|MBP|MBA)"
_MAC_MODEL_SPACE = r"(?:MacBook(?:[ \t-]+(?:Air|Pro))?|iMac|Mac[ \t-]+(?:mini|Studio|Pro)|MBP|MBA)"
MACHINE_NAME_RE = re.compile(
    rf"(?<![^\W_])(?:"
    rf"([^\W\d_][^\W_]*)(?:(?:\\?['\u2019])?s[-_]{_MAC_MODEL_SEP}|\\?['\u2019]s[ \t]+{_MAC_MODEL_SPACE})"
    rf"|{_MAC_MODEL_SEP}[-_](?:von|de|di|van)[-_]([^\W\d_][^\W_]*)"
    rf")(?![^\W_])",
    re.IGNORECASE,
)
_MAC_MODEL_SEP_BYTES = rb"(?:MacBook(?:[-_](?:Air|Pro))?|iMac|Mac[-_](?:mini|Studio|Pro)|MBP|MBA)"
_MAC_MODEL_SPACE_BYTES = rb"(?:MacBook(?:[ \t-]+(?:Air|Pro))?|iMac|Mac[ \t-]+(?:mini|Studio|Pro)|MBP|MBA)"
MACHINE_NAME_BYTES_RE = re.compile(
    rb"(?<![A-Za-z0-9])(?:"
    rb"([A-Za-z][A-Za-z0-9]*)(?:(?:\\?(?:'|\xe2\x80\x99))?s[-_]"
    + _MAC_MODEL_SEP_BYTES
    + rb"|\\?(?:'|\xe2\x80\x99)s[ \t]+"
    + _MAC_MODEL_SPACE_BYTES
    + rb")|"
    + _MAC_MODEL_SEP_BYTES
    + rb"[-_](?:von|de|di|van)[-_]([A-Za-z][A-Za-z0-9]*)"
    + rb")(?![A-Za-z0-9])",
    re.IGNORECASE,
)
_EMBEDDED_MACHINE_NAME_RE = re.compile(
    rf"(?<![A-Za-z0-9])(?:"
    rf"([A-Za-z\u00c0-\u00ff][A-Za-z0-9\u00c0-\u00ff]*)"
    rf"(?:(?:\\?['\u2019])?s[-_]{_MAC_MODEL_SEP}|\\?['\u2019]s[ \t]+{_MAC_MODEL_SPACE})"
    rf"|{_MAC_MODEL_SEP}[-_](?:von|de|di|van)[-_]([A-Za-z\u00c0-\u00ff][A-Za-z0-9\u00c0-\u00ff]*)"
    rf")(?![A-Za-z0-9])",
    re.IGNORECASE,
)
_MAC_SUBSTRINGS = ("macbook", "imac", "mac-", "mac_", "mac ", "mac\t", "mbp", "mba")
_MAC_SUBSTRINGS_BYTES = tuple(s.encode("ascii") for s in _MAC_SUBSTRINGS)
URL_PATH_RE = re.compile(r"https?:(?://|\\/\\/)(?:\\/|[^\s\"'<>)\]`?#\\])*", re.IGNORECASE)
URL_PATH_BYTES_RE = re.compile(rb"https?:(?://|\\/\\/)(?:\\/|[^\s\"'<>)\]`?#\\\x00-\x1f])*", re.IGNORECASE)
_EMBEDDED_URL_PATH_RE = re.compile(
    r"https?:(?://|\\/\\/)(?:\\/|[^\s\"'<>)\]`?#\\\x00-\x1f\u007f-\uffff])*",
    re.IGNORECASE,
)
LEGAL_WORD_RE = re.compile(r"\b(?:counsels?|lawyers?|attorneys?)\b", re.IGNORECASE)
PRIVATE_KEY_BLOCK_RE = re.compile("-----BEGIN " + r"(?:[A-Z0-9 ]+ )?PRIVATE KEY(?: BLOCK)?-----")
PRIVATE_KEY_BLOCK_BYTES_RE = re.compile(b"-----BEGIN " + rb"(?:[A-Z0-9 ]+ )?PRIVATE KEY(?: BLOCK)?-----")
# Characters that never appear in a plain UTF-16 text file: NUL, C0 controls other than
# tab/LF/VT/FF/CR, DEL and C1 controls, Private Use Area, and Unicode noncharacters FFFE/FFFF.
_UTF16_NON_TEXT_RE = re.compile(r"[\x00-\x08\x0e-\x1f\x7f-\x9f\ue000-\uf8ff\ufffe\uffff]")
_UTF16_NEEDLES: dict[str, dict[str, tuple[bytes, ...]]] = {
    enc: {
        "home": ("users/".encode(enc), "users\\".encode(enc)),
        "owner": (OWNER_NAME_TOKEN.encode(enc),),
        "mach": tuple(
            s.encode(enc)
            for s in ("macbook", "imac", "mac-", "mac_", "mac ", "mac\t", "mbp", "mba")
        ),
        "key": ("PRIVATE KEY".encode(enc),),
    }
    for enc in ("utf-16-le", "utf-16-be")
}
MVK_DYLIB_SHA_RE = re.compile(r"^#\s*dylib-sha256:\s*(.*?)\s*$")
COMMIT_IN_URL_RE = re.compile(r"(?<![0-9a-f])[0-9a-f]{40}(?![0-9a-f])")

VENDOR_CONFIG_SNIPPET = (
    '\n[source.crates-io]\nreplace-with = "vendored-sources"\n\n'
    '[source.vendored-sources]\ndirectory = "vendor"\n'
)


class AppSourceError(RuntimeError):
    """Raised on any validation, security, pin, or build error."""


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise AppSourceError(msg)


def is_carried_doc(relpath: str) -> bool:
    return any(relpath.startswith(pfx) for pfx in CARRIED_DOCS_PREFIXES)


def is_not_carried_path(relpath: str) -> bool:
    return relpath in NOT_CARRIED_FILES or any(relpath.startswith(pfx) for pfx in NOT_CARRIED_PREFIXES)


def is_carried(relpath: str) -> bool:
    if is_not_carried_path(relpath):
        return False
    top = relpath.split("/", 1)[0]
    return top in CARRIED or is_carried_doc(relpath)


@dataclass(frozen=True)
class SourcePin:
    name: str
    version: str
    sha256: str
    filename: str
    url: str
    mirror: str | None
    recipe: str
    bottle_sha256: str | None = None
    bottle_url: str | None = None
    bottle_auth: str | None = None
    subdir: str = ""

    @property
    def sources_rel(self) -> str:
        return f"{self.subdir}/{self.filename}" if self.subdir else self.filename

    @property
    def archive_rel(self) -> str:
        return f"sources/{self.sources_rel}"


@dataclass(frozen=True)
class PinSet:
    deps: tuple[SourcePin, ...]
    moltenvk: tuple[SourcePin, ...]
    wine: SourcePin
    ffmpeg: SourcePin
    ffmpeg_asc_name: str
    ffmpeg_asc_url: str
    ffmpeg_key_fpr: str
    parts: tuple[SourcePin, ...] = ()

    def all_tarballs(self) -> tuple[SourcePin, ...]:
        return (*self.deps, *self.moltenvk, self.wine, self.ffmpeg, *self.parts)

    def moltenvk_main(self) -> SourcePin:
        for pin in self.moltenvk:
            if pin.name == "moltenvk":
                return pin
        raise AppSourceError("PinSet missing moltenvk main pin")


# --- Safe filesystem & process helpers -----------------------------------------------------------


def open_reg_ro(path: Path) -> int:
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | NOFOLLOW)
    try:
        st = os.fstat(fd)
        check(stat.S_ISREG(st.st_mode), f"not a regular file: {path}")
        return fd
    except BaseException:
        os.close(fd)
        raise


def read_reg(path: Path, limit: int = TEXT_LIMIT) -> bytes:
    with os.fdopen(open_reg_ro(path), "rb") as fh:
        data = fh.read(limit + 1)
    check(len(data) <= limit, f"file exceeds {limit} bytes: {path}")
    return data


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with os.fdopen(open_reg_ro(path), "rb") as fh:
        while chunk := fh.read(CHUNK_SIZE):
            h.update(chunk)
    return h.hexdigest()


def write_reg_atomic(path: Path, data: bytes, mode: int = 0o644) -> None:
    check(not path.is_symlink(), f"refusing to overwrite symlink: {path}")
    fd, tmp = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".part", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            os.fchmod(fh.fileno(), mode)
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def copy_reg_atomic(src: Path, dest: Path, expected_sha256: str | None = None) -> str:
    check(not dest.is_symlink(), f"refusing to overwrite symlink: {dest}")
    fd, tmp = tempfile.mkstemp(prefix=f".{dest.name}.", suffix=".part", dir=dest.parent)
    h = hashlib.sha256()
    try:
        with os.fdopen(open_reg_ro(src), "rb") as rfh, os.fdopen(fd, "wb") as wfh:
            while chunk := rfh.read(CHUNK_SIZE):
                h.update(chunk)
                wfh.write(chunk)
            os.fchmod(wfh.fileno(), 0o644)
        digest = h.hexdigest()
        if expected_sha256 is not None:
            check(digest == expected_sha256, f"{src}: SHA-256 mismatch ({digest} != {expected_sha256})")
        os.replace(tmp, dest)
        return digest
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def run_cmd(
    argv: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    text: bool = True,
) -> subprocess.CompletedProcess:
    p = subprocess.run(argv, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=text)
    if p.returncode != 0:
        err = (p.stderr or p.stdout) if text else (p.stderr or p.stdout).decode("utf-8", "replace")
        raise AppSourceError(f"{argv[0]} exited {p.returncode}: {err.strip()}")
    return p


def find_cargo() -> str:
    home_cargo = Path.home() / ".cargo/bin/cargo"
    if home_cargo.is_file():
        return str(home_cargo)
    found = shutil.which("cargo")
    check(found is not None, "cargo not found (~/.cargo/bin/cargo or PATH)")
    return found


def find_gpg() -> str | None:
    found = shutil.which("gpg")
    if found:
        return found
    hb = Path("/opt/homebrew/bin/gpg")
    return str(hb) if hb.is_file() else None


def safe_filename(name: str, label: str) -> str:
    check(
        bool(name) and name not in (".", "..") and SAFE_FNAME_RE.fullmatch(name) is not None,
        f"{label}: unsafe file name {name!r}",
    )
    return name


def validate_release_version(version: str, label: str = "--version") -> str:
    check(
        isinstance(version, str) and VERSION_RE.fullmatch(version) is not None,
        f"{label}: invalid version {version!r} (expected X.Y.Z without leading zeros)",
    )
    return version


def safe_tar_relpath(raw: str, is_dir: bool, label: str) -> str:
    check("\x00" not in raw and "\\" not in raw, f"{label}: unsafe control/backslash in {raw!r}")
    check(not raw.startswith("/"), f"{label}: absolute path in archive: {raw!r}")
    if is_dir and raw.endswith("/"):
        norm = raw[:-1]
    else:
        check(not raw.endswith("/"), f"{label}: non-directory ending with '/': {raw!r}")
        norm = raw
    check(bool(norm), f"{label}: empty path in archive: {raw!r}")
    parts = norm.split("/")
    check(all(p not in ("", ".", "..") for p in parts), f"{label}: unsafe path component in {raw!r}")
    return norm


# --- Pins & recipe checks ------------------------------------------------------------------------


def check_bottle_recipe(name: str, expected_sha256: str, recipe_text: str) -> None:
    check(
        expected_sha256 in recipe_text,
        f"recipe {name}.rb does not contain pinned upstream sha256 {expected_sha256}",
    )
    for lineno, line in enumerate(recipe_text.splitlines(), 1):
        if PATCH_LINE_RE.match(line):
            raise AppSourceError(
                f"recipe {name}.rb line {lineno} has a 'patch' stanza ({line.strip()!r}); "
                "archive the patch file alongside the upstream source and update app-source.py"
            )


def _shell_var(text: str, var: str, path: Path) -> str:
    m = re.search(rf"^{re.escape(var)}=([^\s#]+)\s*$", text, re.M)
    check(m is not None, f"{path}: missing {var}=...")
    return m.group(1).strip("'\"")


def _notices_version_for_glob(notices_path: Path, glob_key: str) -> str:
    for lineno, raw in enumerate(read_reg(notices_path).decode("utf-8").splitlines(), 1):
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        cols = raw.split("\t")
        check(len(cols) >= 5, f"{notices_path}:{lineno}: expected >=5 tab-separated columns, got {len(cols)}")
        if cols[0] == glob_key:
            return cols[2].strip()
    raise AppSourceError(f"{notices_path}: missing row for {glob_key!r}")


def check_moltenvk_revisions(tarball_path: Path, moltenvk_pins: tuple[SourcePin, ...]) -> None:
    """Verify ExternalRevisions/*_repo_revision inside the MoltenVK tarball against moltenvk pins."""
    pin_revs: dict[str, str] = {}
    for pin in moltenvk_pins:
        if pin.name != "moltenvk":
            pin_revs[pin.name] = pin.version

    tar_revs: dict[str, str] = {}
    with tarfile.open(tarball_path, mode="r:gz") as tf:
        for m in tf.getmembers():
            if m.isdir() and m.name in (".", "./"):
                continue
            raw_name = m.name[2:] if m.name.startswith("./") else m.name
            norm = safe_tar_relpath(raw_name, m.isdir(), f"moltenvk {tarball_path.name}")
            parts = norm.split("/")
            if len(parts) == 3 and parts[1] == "ExternalRevisions" and parts[2].endswith("_repo_revision"):
                check(m.isreg() and 0 < m.size <= 4096, f"{tarball_path.name}: bad revision member {norm}")
                fh = tf.extractfile(m)
                data = fh.read() if fh else None
                check(data is not None and len(data) == m.size, f"{tarball_path.name}: truncated member {norm}")
                rev = data.decode("utf-8").strip()
                check(HEX40_RE.fullmatch(rev) is not None, f"{tarball_path.name}: bad commit in {norm}: {rev!r}")
                key = parts[2][: -len("_repo_revision")].lower()
                check(key not in tar_revs, f"{tarball_path.name}: duplicate revision entry for {key!r}")
                tar_revs[key] = rev

    check(bool(tar_revs), f"{tarball_path.name}: no ExternalRevisions/*_repo_revision files found")
    unpinned = sorted(set(tar_revs) - set(pin_revs))
    extra = sorted(set(pin_revs) - set(tar_revs))
    if unpinned or extra:
        raise AppSourceError(
            f"moltenvk-sources.tsv mismatch vs {tarball_path.name} ExternalRevisions: "
            f"unpinned={unpinned}, extra={extra}"
        )
    for name in sorted(pin_revs):
        check(
            pin_revs[name] == tar_revs[name],
            f"moltenvk {name}: pinned commit {pin_revs[name]} != ExternalRevisions {tar_revs[name]}",
        )


def _safe_rel_posix(raw: str, label: str) -> str:
    check(bool(raw) and "\x00" not in raw and "\\" not in raw, f"{label}: unsafe relative path {raw!r}")
    check(not raw.startswith("/") and not raw.endswith("/"), f"{label}: unsafe relative path {raw!r}")
    check(all(p not in ("", ".", "..") for p in raw.split("/")), f"{label}: unsafe relative path {raw!r}")
    return raw


def pins(root: Path) -> PinSet:
    """Load and cross-check deps.py, deps-sources.tsv, moltenvk-sources.tsv, notices.tsv, resource-parts.tsv, Wine, and FFmpeg pins."""
    deps_py = root / "engine/arm64/deps.py"
    tsv_path = root / "engine/deps-sources.tsv"
    mvk_tsv_path = root / "engine/moltenvk-sources.tsv"
    deps_sha_path = root / "engine/deps.sha256"
    notices_path = root / "engine/notices.tsv"
    wine_sh = root / "engine/build-v2.sh"
    ffmpeg_sh = root / "engine/media/ffmpeg/build.sh"
    parts_tsv_path = root / "scripts/resource-parts.tsv"
    for p in (deps_py, tsv_path, mvk_tsv_path, deps_sha_path, notices_path, wine_sh, ffmpeg_sh, parts_tsv_path):
        check(p.is_file() and not p.is_symlink(), f"missing pinned source file: {p}")

    ns = runpy.run_path(str(deps_py), run_name="vmm_deps_pins")
    bottles = ns.get("BOTTLES")
    ft_name, ft_ver, ft_sha, ft_url = ns.get("FT_NAME"), ns.get("FT_VER"), ns.get("FT_SHA"), ns.get("FT_URL")
    ghcr, auth = ns.get("GHCR"), ns.get("AUTH")
    check(isinstance(bottles, tuple) and len(bottles) > 0, f"{deps_py}: missing BOTTLES")
    check(
        all(isinstance(x, str) and x for x in (ft_name, ft_ver, ft_sha, ft_url, ghcr, auth)),
        f"{deps_py}: missing FT_*/GHCR/AUTH constants",
    )

    bottle_map: dict[str, tuple[str, str]] = {}
    for entry in bottles:
        check(isinstance(entry, tuple) and len(entry) >= 3, f"{deps_py}: bad BOTTLES entry: {entry!r}")
        bname, bver, bsha = entry[0], entry[1], entry[2]
        check(bname not in bottle_map and HEX64_RE.fullmatch(bsha) is not None, f"{deps_py}: bad bottle {bname!r}")
        bottle_map[bname] = (bver, bsha)
    check(ft_name not in bottle_map, f"{deps_py}: {ft_name} appears in BOTTLES")

    rows: dict[str, SourcePin] = {}
    seen_files: set[str] = set()
    for lineno, raw in enumerate(read_reg(tsv_path).decode("utf-8").splitlines(), 1):
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        cols = raw.split("\t")
        check(len(cols) == 7, f"{tsv_path}:{lineno}: expected 7 tab-separated columns, got {len(cols)}")
        name, ver, sha, fname, url, mirror, recipe = cols
        check(name not in rows, f"{tsv_path}:{lineno}: duplicate library {name!r}")
        check(bool(ver) and not any(c.isspace() for c in ver), f"{tsv_path}:{lineno}: bad version {ver!r}")
        check(HEX64_RE.fullmatch(sha) is not None, f"{tsv_path}:{lineno}: bad sha256 {sha!r}")
        safe_filename(fname, f"{tsv_path}:{lineno}")
        check(fname not in seen_files, f"{tsv_path}:{lineno}: duplicate file name {fname!r}")
        seen_files.add(fname)
        check(url.startswith("https://"), f"{tsv_path}:{lineno}: url must be https: {url!r}")
        check(mirror == "-" or mirror.startswith("https://"), f"{tsv_path}:{lineno}: bad mirror {mirror!r}")
        check(recipe in ("bottle", "-"), f"{tsv_path}:{lineno}: recipe must be 'bottle' or '-', got {recipe!r}")

        b_sha = b_url = b_auth = None
        if name in bottle_map:
            b_ver, b_sha = bottle_map[name]
            check(ver == b_ver, f"{name}: deps-sources.tsv version {ver!r} != deps.py BOTTLES {b_ver!r}")
            check(recipe == "bottle", f"{name}: bottle library must have recipe 'bottle'")
            b_url = f"{ghcr}/{name}/blobs/sha256:{b_sha}"
            b_auth = auth
        elif name == ft_name:
            check(ver == ft_ver, f"{name}: deps-sources.tsv version {ver!r} != deps.py FT_VER {ft_ver!r}")
            check(sha == ft_sha, f"{name}: deps-sources.tsv sha256 != deps.py FT_SHA")
            check(url == ft_url, f"{name}: deps-sources.tsv url != deps.py FT_URL")
            check(recipe == "-", f"{name}: freetype must have recipe '-'")

        rows[name] = SourcePin(
            name=name,
            version=ver,
            sha256=sha,
            filename=fname,
            url=url,
            mirror=None if mirror == "-" else mirror,
            recipe=recipe,
            bottle_sha256=b_sha,
            bottle_url=b_url,
            bottle_auth=b_auth,
        )

    expected_names = set(bottle_map) | {ft_name}
    if set(rows) != expected_names:
        missing = sorted(expected_names - set(rows))
        extra = sorted(set(rows) - expected_names)
        raise AppSourceError(f"deps-sources.tsv mismatch vs deps.py: missing={missing}, extra={extra}")

    mvk_pins_list: list[SourcePin] = []
    mvk_seen_names: set[str] = set()
    mvk_main: SourcePin | None = None
    mvk_dylib_sha: str | None = None
    for lineno, raw in enumerate(read_reg(mvk_tsv_path).decode("utf-8").splitlines(), 1):
        stripped = raw.strip()
        if not stripped:
            continue
        if stripped.startswith("#"):
            m_dsha = MVK_DYLIB_SHA_RE.match(stripped)
            if m_dsha:
                check(mvk_dylib_sha is None, f"{mvk_tsv_path}:{lineno}: duplicate dylib-sha256 line")
                val = m_dsha.group(1)
                check(HEX64_RE.fullmatch(val) is not None, f"{mvk_tsv_path}:{lineno}: bad dylib-sha256 {val!r}")
                mvk_dylib_sha = val
            continue
        cols = raw.split("\t")
        check(len(cols) == 5, f"{mvk_tsv_path}:{lineno}: expected 5 tab-separated columns, got {len(cols)}")
        name, ver, sha, fname, url = cols
        check(name not in mvk_seen_names, f"{mvk_tsv_path}:{lineno}: duplicate entry {name!r}")
        mvk_seen_names.add(name)
        if name == "moltenvk":
            check(bool(ver) and not any(c.isspace() for c in ver), f"{mvk_tsv_path}:{lineno}: bad version {ver!r}")
            check(
                COMMIT_IN_URL_RE.search(url) is not None,
                f"{mvk_tsv_path}:{lineno}: moltenvk url must contain its 40-hex tag commit: {url!r}",
            )
        else:
            check(HEX40_RE.fullmatch(ver) is not None, f"{mvk_tsv_path}:{lineno}: bad commit {ver!r}")
            check(
                re.search(rf"(?<![0-9a-f]){ver}(?![0-9a-f])", url) is not None,
                f"{mvk_tsv_path}:{lineno}: url for {name!r} must contain its commit {ver}: {url!r}",
            )
        check(HEX64_RE.fullmatch(sha) is not None, f"{mvk_tsv_path}:{lineno}: bad sha256 {sha!r}")
        safe_filename(fname, f"{mvk_tsv_path}:{lineno}")
        check(fname not in seen_files, f"{mvk_tsv_path}:{lineno}: duplicate file name {fname!r}")
        seen_files.add(fname)
        check(url.startswith("https://"), f"{mvk_tsv_path}:{lineno}: url must be https: {url!r}")
        pin = SourcePin(
            name=name,
            version=ver,
            sha256=sha,
            filename=fname,
            url=url,
            mirror=None,
            recipe="-",
            subdir="moltenvk",
        )
        if name == "moltenvk":
            mvk_main = pin
        mvk_pins_list.append(pin)

    check(mvk_main is not None, f"{mvk_tsv_path}: missing 'moltenvk' row")
    check(mvk_dylib_sha is not None, f"{mvk_tsv_path}: missing '# dylib-sha256: <sha256>' header line")
    deps_mvk_sha: str | None = None
    for lineno, raw in enumerate(read_reg(deps_sha_path).decode("utf-8").splitlines(), 1):
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        m_sha = SHA_LINE_RE.fullmatch(raw)
        check(m_sha is not None, f"{deps_sha_path}:{lineno}: malformed sha256 line: {raw!r}")
        if m_sha.group(2) == "libMoltenVK.dylib":
            check(deps_mvk_sha is None, f"{deps_sha_path}:{lineno}: duplicate libMoltenVK.dylib entry")
            deps_mvk_sha = m_sha.group(1)
    check(deps_mvk_sha is not None, f"{deps_sha_path}: missing libMoltenVK.dylib entry")
    check(
        deps_mvk_sha == mvk_dylib_sha,
        f"moltenvk: engine/deps.sha256 pins libMoltenVK.dylib to {deps_mvk_sha}, "
        f"!= moltenvk-sources.tsv dylib-sha256 {mvk_dylib_sha} (update moltenvk-sources.tsv and its tarballs)",
    )
    notices_mvk_ver = _notices_version_for_glob(notices_path, "lib/wine/aarch64-unix/libMoltenVK.dylib")
    check(
        mvk_main.version == notices_mvk_ver,
        f"moltenvk: moltenvk-sources.tsv version {mvk_main.version!r} != notices.tsv {notices_mvk_ver!r}",
    )

    wine_text = read_reg(wine_sh).decode("utf-8")
    src_sha = _shell_var(wine_text, "SRC_SHA", wine_sh)
    src_url = _shell_var(wine_text, "SRC_URL", wine_sh)
    check(HEX64_RE.fullmatch(src_sha) is not None and src_url.startswith("https://"), f"{wine_sh}: bad SRC_SHA/SRC_URL")
    wine_file = safe_filename(src_url.rsplit("/", 1)[-1], str(wine_sh))
    check(wine_file not in seen_files, f"{wine_sh}: duplicate file name {wine_file!r}")
    seen_files.add(wine_file)
    m_ver = re.search(r"crossover-sources-([0-9][0-9A-Za-z._-]*)\.tar\.", wine_file)
    wine_ver = m_ver.group(1) if m_ver else "unknown"
    wine_pin = SourcePin("wine", wine_ver, src_sha, wine_file, src_url, None, "-")

    ff_text = read_reg(ffmpeg_sh).decode("utf-8")
    ff_ver = _shell_var(ff_text, "VERSION", ffmpeg_sh)
    ff_sha = _shell_var(ff_text, "SHA256", ffmpeg_sh)
    ff_fpr = _shell_var(ff_text, "KEY_FPR", ffmpeg_sh)
    check(HEX64_RE.fullmatch(ff_sha) is not None, f"{ffmpeg_sh}: bad SHA256")
    ff_file = safe_filename(f"ffmpeg-{ff_ver}.tar.xz", str(ffmpeg_sh))
    check(ff_file not in seen_files, f"{ffmpeg_sh}: duplicate file name {ff_file!r}")
    seen_files.add(ff_file)
    ff_url = f"https://ffmpeg.org/releases/{ff_file}"
    ff_pin = SourcePin("ffmpeg", ff_ver, ff_sha, ff_file, ff_url, None, "-")

    parts_pins_list: list[SourcePin] = []
    seen_part_folders: set[str] = set()
    part_rows = 0
    for lineno, raw in enumerate(read_reg(parts_tsv_path).decode("utf-8").splitlines(), 1):
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        part_rows += 1
        cols = raw.split("\t")
        check(
            len(cols) == 8 and all(c and c == c.strip() for c in cols),
            f"{parts_tsv_path}:{lineno}: expected 8 non-empty tab-separated columns",
        )
        folder, lic_dir, _notice, src_name, ver, sha, size_str, url = cols
        _safe_rel_posix(folder, f"{parts_tsv_path}:{lineno} folder")
        check(folder not in seen_part_folders, f"{parts_tsv_path}:{lineno}: duplicate folder {folder!r}")
        seen_part_folders.add(folder)
        _safe_rel_posix(lic_dir, f"{parts_tsv_path}:{lineno} licence folder")
        if src_name.startswith("none:"):
            check(
                src_name.startswith("none: ") and bool(src_name[6:].strip()),
                f"{parts_tsv_path}:{lineno}: 'none:' source requires a non-empty reason",
            )
            check(
                (ver, sha, size_str, url) == ("-", "-", "-", "-"),
                f"{parts_tsv_path}:{lineno}: 'none:' source requires '-' in version, sha256, size and url",
            )
            continue
        check(
            src_name not in ("-", "none") and not any(c.isspace() for c in src_name),
            f"{parts_tsv_path}:{lineno}: bad source name {src_name!r}",
        )
        check(ver != "-" and not any(c.isspace() for c in ver), f"{parts_tsv_path}:{lineno}: bad version {ver!r}")
        check(HEX64_RE.fullmatch(sha) is not None, f"{parts_tsv_path}:{lineno}: bad sha256 {sha!r}")
        check(POSITIVE_INT_RE.fullmatch(size_str) is not None, f"{parts_tsv_path}:{lineno}: bad size {size_str!r}")
        check(
            url.startswith("https://") and not any(c.isspace() for c in url),
            f"{parts_tsv_path}:{lineno}: url must be https: {url!r}",
        )
        url_parts = url.split("/")
        check(len(url_parts) >= 4 and bool(url_parts[2]), f"{parts_tsv_path}:{lineno}: bad url {url!r}")
        fname = safe_filename(url_parts[-1], f"{parts_tsv_path}:{lineno}")
        check(fname not in seen_files, f"{parts_tsv_path}:{lineno}: duplicate file name {fname!r}")
        seen_files.add(fname)
        parts_pins_list.append(SourcePin(src_name, ver, sha, fname, url, None, "-"))
    check(part_rows > 0, f"{parts_tsv_path}: contains no resource part rows")

    ordered_deps = tuple(rows[b[0]] for b in bottles) + (rows[ft_name],)
    return PinSet(
        deps=ordered_deps,
        moltenvk=tuple(mvk_pins_list),
        wine=wine_pin,
        ffmpeg=ff_pin,
        ffmpeg_asc_name=f"{ff_file}.asc",
        ffmpeg_asc_url=f"{ff_url}.asc",
        ffmpeg_key_fpr=ff_fpr,
        parts=tuple(parts_pins_list),
    )


def verify_ffmpeg_sig(tarball: Path, asc: Path, key_file: Path, expected_fpr: str) -> None:
    data = read_reg(asc, 64 << 10)
    check(b"BEGIN PGP SIGNATURE" in data, f"{asc}: does not look like an armored PGP signature")
    gpg = find_gpg()
    if not gpg:
        return
    with tempfile.TemporaryDirectory(prefix="app-src-gpg.") as tmp:
        gnupg = Path(tmp) / "gnupg"
        gnupg.mkdir(mode=0o700)
        env = {"PATH": "/opt/homebrew/bin:/usr/bin:/bin", "GNUPGHOME": str(gnupg), "LC_ALL": "C"}
        run_cmd([gpg, "-q", "--import", str(key_file)], env=env)
        out = run_cmd([gpg, "--status-fd", "1", "--verify", str(asc), str(tarball)], env=env).stdout
        want = f"[GNUPG:] VALIDSIG {expected_fpr} "
        check(
            any(line.startswith(want) for line in out.splitlines()),
            f"{asc}: signature did not validate against pinned key {expected_fpr}",
        )


# --- fetch command -------------------------------------------------------------------------------


def _curl_download(url: str, dest_tmp: Path, headers: tuple[str, ...] = (), max_time: int = 600) -> None:
    check(url.startswith("https://"), f"refusing non-https URL: {url}")
    cmd = [
        "/usr/bin/curl",
        "-q",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "30",
        "--max-time",
        str(max_time),
        *headers,
        "-o",
        str(dest_tmp),
        "--",
        url,
    ]
    run_cmd(cmd)


def _candidate_names(pin: SourcePin) -> list[str]:
    names = [pin.filename]
    for ext in (".tar.xz", ".tar.gz", ".tar.bz2"):
        if pin.filename.endswith(ext):
            alt = f"{pin.name}{ext}"
            if alt not in names:
                names.append(alt)
    return names


def _find_in_from_dirs(from_dirs: list[Path], pin: SourcePin) -> Path | None:
    cand_rel = []
    for nm in _candidate_names(pin):
        cand_rel.append(nm)
        if pin.subdir:
            cand_rel.append(f"{pin.subdir}/{nm}")
        cand_rel.append(f"{pin.name}-{pin.version}/{nm}")
    for d in from_dirs:
        if not d.is_dir():
            continue
        for rel in cand_rel:
            p = d / rel
            try:
                if p.exists() and not p.is_symlink() and p.is_file() and sha256_file(p) == pin.sha256:
                    return p
            except (AppSourceError, OSError):
                continue
    return None


def _fetch_pinned_file(pin: SourcePin, cache: Path, from_dirs: list[Path]) -> None:
    dest = cache / pin.filename
    check(not dest.is_symlink(), f"symlink cache entry: {dest}")
    if dest.exists() and sha256_file(dest) == pin.sha256:
        print(f"cached  {pin.filename} ({pin.version})")
        return

    local = _find_in_from_dirs(from_dirs, pin)
    if local is not None:
        copy_reg_atomic(local, dest, expected_sha256=pin.sha256)
        print(f"copied  {pin.filename} ({pin.version}) <- {local}")
        return

    urls = [pin.url] + ([pin.mirror] if pin.mirror else [])
    errors: list[str] = []
    for url in urls:
        fd, tmp_s = tempfile.mkstemp(prefix=f".{pin.filename}.", suffix=".part", dir=cache)
        os.close(fd)
        tmp = Path(tmp_s)
        try:
            _curl_download(url, tmp)
            digest = sha256_file(tmp)
            if digest != pin.sha256:
                raise AppSourceError(f"SHA-256 mismatch ({digest} != {pin.sha256})")
            os.chmod(tmp, 0o644)
            os.replace(tmp, dest)
            print(f"fetched {pin.filename} ({pin.version})")
            return
        except BaseException as exc:
            tmp.unlink(missing_ok=True)
            errors.append(f"{url}: {exc}")
    raise AppSourceError(f"failed to fetch {pin.filename}: " + "; ".join(errors))


def _extract_recipe_from_bottle(bottle_path: Path, pin: SourcePin) -> str:
    want_member = f"{pin.name}/{pin.version}/.brew/{pin.name}.rb"
    with tarfile.open(bottle_path, mode="r:gz") as tf:
        for m in tf.getmembers():
            if m.isdir() and m.name in (".", "./"):
                continue
            raw_name = m.name[2:] if m.name.startswith("./") else m.name
            n = safe_tar_relpath(raw_name, m.isdir(), f"bottle {pin.name}")
            if n == want_member:
                check(m.isreg() and 0 < m.size <= (1 << 20), f"bottle {pin.name}: bad recipe member {n}")
                fh = tf.extractfile(m)
                data = fh.read() if fh else None
                check(data is not None and len(data) == m.size, f"bottle {pin.name}: truncated recipe {n}")
                text = data.decode("utf-8")
                check_bottle_recipe(pin.name, pin.sha256, text)
                return text
    raise AppSourceError(f"bottle {pin.name}: missing recipe member {want_member}")


def _fetch_bottle_recipe(pin: SourcePin, cache: Path, from_dirs: list[Path]) -> None:
    dest = cache / f"{pin.name}.rb"
    check(not dest.is_symlink(), f"symlink cache entry: {dest}")
    if dest.exists():
        try:
            text = read_reg(dest, 1 << 20).decode("utf-8")
            check_bottle_recipe(pin.name, pin.sha256, text)
            print(f"cached  {dest.name} ({pin.version})")
            return
        except (AppSourceError, UnicodeDecodeError):
            pass

    assert pin.bottle_sha256 and pin.bottle_url and pin.bottle_auth
    bottle_name = f"{pin.name}.tar.gz"
    bottle_path: Path | None = None
    for d in [cache, *from_dirs]:
        cand = d / bottle_name
        try:
            if cand.exists() and not cand.is_symlink() and cand.is_file() and sha256_file(cand) == pin.bottle_sha256:
                bottle_path = cand
                break
        except (AppSourceError, OSError):
            continue

    tmp_bottle: Path | None = None
    try:
        if bottle_path is None:
            fd, tmp_s = tempfile.mkstemp(prefix=f".{bottle_name}.", suffix=".part", dir=cache)
            os.close(fd)
            tmp_bottle = Path(tmp_s)
            _curl_download(pin.bottle_url, tmp_bottle, headers=("-H", pin.bottle_auth), max_time=180)
            digest = sha256_file(tmp_bottle)
            check(
                digest == pin.bottle_sha256,
                f"bottle {bottle_name}: downloaded SHA-256 mismatch ({digest} != {pin.bottle_sha256})",
            )
            bottle_path = tmp_bottle
            src_note = "downloaded bottle"
        else:
            src_note = str(bottle_path)

        recipe_text = _extract_recipe_from_bottle(bottle_path, pin)
        write_reg_atomic(dest, recipe_text.encode("utf-8"))
        print(f"recipe  {dest.name} ({pin.version}) <- {src_note}")
    finally:
        if tmp_bottle is not None:
            tmp_bottle.unlink(missing_ok=True)


def _fetch_ffmpeg_asc(pinset: PinSet, root: Path, cache: Path, from_dirs: list[Path]) -> None:
    tarball = cache / pinset.ffmpeg.filename
    dest = cache / pinset.ffmpeg_asc_name
    key_file = root / "engine/media/ffmpeg/ffmpeg-release-key.asc"
    check(not dest.is_symlink(), f"symlink cache entry: {dest}")
    if dest.exists():
        try:
            verify_ffmpeg_sig(tarball, dest, key_file, pinset.ffmpeg_key_fpr)
            print(f"cached  {dest.name} ({pinset.ffmpeg.version})")
            return
        except AppSourceError:
            pass

    cand_rel = [pinset.ffmpeg_asc_name, f"ffmpeg-{pinset.ffmpeg.version}/{pinset.ffmpeg_asc_name}"]
    for d in from_dirs:
        if not d.is_dir():
            continue
        for rel in cand_rel:
            p = d / rel
            try:
                if p.exists() and not p.is_symlink() and p.is_file():
                    verify_ffmpeg_sig(tarball, p, key_file, pinset.ffmpeg_key_fpr)
                    copy_reg_atomic(p, dest)
                    print(f"copied  {dest.name} ({pinset.ffmpeg.version}) <- {p}")
                    return
            except (AppSourceError, OSError):
                continue

    fd, tmp_s = tempfile.mkstemp(prefix=f".{dest.name}.", suffix=".part", dir=cache)
    os.close(fd)
    tmp = Path(tmp_s)
    try:
        _curl_download(pinset.ffmpeg_asc_url, tmp, max_time=120)
        verify_ffmpeg_sig(tarball, tmp, key_file, pinset.ffmpeg_key_fpr)
        os.chmod(tmp, 0o644)
        os.replace(tmp, dest)
        print(f"fetched {dest.name} ({pinset.ffmpeg.version})")
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def cmd_fetch(cache_arg: str, from_args: list[str], root: Path = REPO_ROOT) -> int:
    cache = Path(os.path.abspath(os.path.expanduser(cache_arg)))
    check(not cache.is_symlink() and (not cache.exists() or cache.is_dir()), f"cache must be a directory: {cache}")
    cache.mkdir(parents=True, mode=0o755, exist_ok=True)
    from_dirs = [Path(os.path.abspath(os.path.expanduser(a))) for a in from_args]

    pinset = pins(root)
    for pin in pinset.deps:
        _fetch_pinned_file(pin, cache, from_dirs)
        if pin.recipe == "bottle":
            _fetch_bottle_recipe(pin, cache, from_dirs)
    for pin in pinset.moltenvk:
        _fetch_pinned_file(pin, cache, from_dirs)
    check_moltenvk_revisions(cache / pinset.moltenvk_main().filename, pinset.moltenvk)
    _fetch_pinned_file(pinset.wine, cache, from_dirs)
    _fetch_pinned_file(pinset.ffmpeg, cache, from_dirs)
    _fetch_ffmpeg_asc(pinset, root, cache, from_dirs)
    for pin in pinset.parts:
        _fetch_pinned_file(pin, cache, from_dirs)
    return 0


# --- Classification, Rust include scanning & exclusion editing -----------------------------------


def is_not_carried_top(name: str) -> bool:
    return (
        name in NOT_CARRIED
        or fnmatch.fnmatchcase(name, "STATE*.md")
        or fnmatch.fnmatchcase(name, "TRAIN*.md")
    )


def classify_top_level(entries: list[str] | set[str]) -> tuple[set[str], set[str]]:
    carried: set[str] = set()
    not_carried: set[str] = set()
    unknown: list[str] = []
    for name in sorted(entries):
        if name in CARRIED:
            carried.add(name)
        elif is_not_carried_top(name):
            not_carried.add(name)
        else:
            unknown.append(name)
    check(
        not unknown,
        "unclassified top-level entries (add to CARRIED or NOT_CARRIED in scripts/app-source.py): "
        + ", ".join(unknown),
    )
    return carried, not_carried


def parse_exclude_file(path: Path, tracked_files: set[str]) -> list[str]:
    text = read_reg(path).decode("utf-8")
    tracked_dirs: set[str] = set()
    for f in tracked_files:
        parts = f.split("/")
        for i in range(1, len(parts)):
            tracked_dirs.add("/".join(parts[:i]))

    seen: set[str] = set()
    result: list[str] = []
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        item = line.split("#", 1)[0].strip()
        if not item:
            continue
        check(not any(c in GLOB_CHARS for c in item), f"{path}:{lineno}: globs are not allowed: {item!r}")
        check("\x00" not in item and "\\" not in item, f"{path}:{lineno}: invalid path: {item!r}")
        check(not item.startswith("/"), f"{path}:{lineno}: absolute path not allowed: {item!r}")
        norm = item.rstrip("/")
        parts = norm.split("/")
        check(
            bool(norm) and all(p not in ("", ".", "..") for p in parts),
            f"{path}:{lineno}: unsafe path component: {item!r}",
        )
        check(
            norm in tracked_files or norm in tracked_dirs,
            f"{path}:{lineno}: excluded path does not exist in commit: {norm}",
        )
        if norm not in seen:
            seen.add(norm)
            result.append(norm)
    return result


def is_excluded(relpath: str, exclude_paths: list[str]) -> bool:
    for ex in exclude_paths:
        if relpath == ex or relpath.startswith(ex + "/"):
            return True
    return False


def validate_excluded_members(ws_members: list[str], exclude_paths: list[str]) -> set[str]:
    """Return workspace members excluded as a whole; refuse excluding only <member>/Cargo.toml."""
    removed: set[str] = set()
    for member in ws_members:
        if is_excluded(member, exclude_paths):
            removed.add(member)
        elif is_excluded(f"{member}/Cargo.toml", exclude_paths):
            raise AppSourceError(
                f"--exclude cannot exclude {member}/Cargo.toml without excluding the whole {member} directory"
            )
    return removed


def _unescape_rust_str(body: str) -> str:
    out: list[str] = []
    i, n = 0, len(body)
    while i < n:
        ch = body[i]
        if ch != "\\" or i + 1 >= n:
            out.append(ch)
            i += 1
            continue
        nxt = body[i + 1]
        if nxt in ('"', "'", "\\"):
            out.append(nxt)
            i += 2
        elif nxt == "n":
            out.append("\n")
            i += 2
        elif nxt == "r":
            out.append("\r")
            i += 2
        elif nxt == "t":
            out.append("\t")
            i += 2
        elif nxt == "\n":
            i += 2
            while i < n and body[i] in (" ", "\t", "\r", "\n"):
                i += 1
        else:
            out.append(nxt)
            i += 2
    return "".join(out)


def _tokenize_rust(text: str) -> list[tuple[str, str]]:
    """Minimal Rust tokenizer skipping comments and distinguishing identifiers, strings, and punct."""
    toks: list[tuple[str, str]] = []
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if c in " \t\r\n":
            i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            j = text.find("\n", i + 2)
            i = n if j < 0 else j + 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "*":
            depth, i = 1, i + 2
            while i < n and depth > 0:
                if text[i : i + 2] == "/*":
                    depth += 1
                    i += 2
                elif text[i : i + 2] == "*/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # Raw strings: r"...", r#"..."#, br"...", cr"..."
        if c in ("r", "b", "c"):
            j = i
            if c in ("b", "c") and j + 1 < n and text[j + 1] == "r":
                j += 1
            if text[j] == "r":
                k = j + 1
                while k < n and text[k] == "#":
                    k += 1
                if k < n and text[k] == '"':
                    hashes = k - (j + 1)
                    end_pat = '"' + ("#" * hashes)
                    end = text.find(end_pat, k + 1)
                    if end < 0:
                        break
                    toks.append(("STR", text[k + 1 : end]))
                    i = end + len(end_pat)
                    continue
        if c in ("b", "c") and i + 1 < n and text[i + 1] == '"':
            i += 1
            c = '"'
        if c == '"':
            j = i + 1
            while j < n:
                if text[j] == "\\":
                    j += 2
                elif text[j] == '"':
                    break
                else:
                    j += 1
            toks.append(("STR", _unescape_rust_str(text[i + 1 : j])))
            i = j + 1
            continue
        if c == "'":
            if i + 2 < n and text[i + 1] == "\\":
                j = text.find("'", i + 3)
                if j >= 0 and j - i <= 12:
                    i = j + 1
                    continue
            elif i + 2 < n and text[i + 2] == "'":
                i += 3
                continue
            # Lifetime token
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            toks.append(("LIFE", text[i:j]))
            i = j
            continue
        if c.isalpha() or c == "_":
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            toks.append(("IDENT", text[i:j]))
            i = j
            continue
        toks.append(("PUNCT", c))
        i += 1
    return toks


def _extract_balanced(toks: list[tuple[str, str]], open_idx: int) -> tuple[list[tuple[str, str]], int]:
    pairs = {"(": ")", "[": "]", "{": "}"}
    open_ch = toks[open_idx][1]
    close_ch = pairs[open_ch]
    depth = 1
    i = open_idx + 1
    while i < len(toks) and depth > 0:
        if toks[i][0] == "PUNCT":
            if toks[i][1] == open_ch:
                depth += 1
            elif toks[i][1] == close_ch:
                depth -= 1
                if depth == 0:
                    return toks[open_idx + 1 : i], i + 1
        i += 1
    return toks[open_idx + 1 :], len(toks)


def _split_top_args(inner: list[tuple[str, str]]) -> list[list[tuple[str, str]]]:
    args: list[list[tuple[str, str]]] = []
    cur: list[tuple[str, str]] = []
    depth = 0
    for kind, val in inner:
        if kind == "PUNCT" and val in "([{":
            depth += 1
            cur.append((kind, val))
        elif kind == "PUNCT" and val in ")]}":
            depth -= 1
            cur.append((kind, val))
        elif kind == "PUNCT" and val == "," and depth == 0:
            if cur:
                args.append(cur)
                cur = []
        else:
            cur.append((kind, val))
    if cur:
        args.append(cur)
    return args


def _crate_dir_for_rs(rs_path: str, cargo_tomls: set[str]) -> str | None:
    cur = posixpath.dirname(rs_path)
    while cur:
        if f"{cur}/Cargo.toml" in cargo_tomls:
            return cur
        parent = posixpath.dirname(cur)
        if parent == cur:
            break
        cur = parent
    return "" if "Cargo.toml" in cargo_tomls else None


def find_rs_includes(rs_path: str, text: str, cargo_tomls: set[str]) -> tuple[list[str], list[str]]:
    """Return (resolved_file_paths, resolved_prefix_dirs) referenced by include_str!/include_bytes!."""
    if "include_str!" not in text and "include_bytes!" not in text:
        return [], []
    toks = _tokenize_rust(text)
    files: list[str] = []
    prefixes: list[str] = []
    rs_dir = posixpath.dirname(rs_path)
    i, n = 0, len(toks)
    while i + 2 < n:
        if (
            toks[i][0] == "IDENT"
            and toks[i][1] in ("include_str", "include_bytes")
            and toks[i + 1] == ("PUNCT", "!")
            and toks[i + 2][0] == "PUNCT"
            and toks[i + 2][1] in "([{"
        ):
            inner, nxt = _extract_balanced(toks, i + 2)
            i = nxt
            if len(inner) == 1 and inner[0][0] == "STR":
                rel = inner[0][1]
                files.append(posixpath.normpath(posixpath.join(rs_dir, rel)))
            elif (
                len(inner) >= 3
                and inner[0] == ("IDENT", "concat")
                and inner[1] == ("PUNCT", "!")
                and inner[2][0] == "PUNCT"
                and inner[2][1] in "([{"
            ):
                c_inner, _ = _extract_balanced(inner, 2)
                args = _split_top_args(c_inner)
                if not args:
                    continue
                base_dir = rs_dir
                start_idx = 0
                # Check env!("CARGO_MANIFEST_DIR") or env!("OUT_DIR")
                a0 = args[0]
                if (
                    len(a0) >= 5
                    and a0[0] == ("IDENT", "env")
                    and a0[1] == ("PUNCT", "!")
                    and a0[2][0] == "PUNCT"
                    and a0[2][1] in "([{"
                    and a0[3][0] == "STR"
                ):
                    env_name = a0[3][1]
                    if env_name == "OUT_DIR":
                        continue
                    if env_name == "CARGO_MANIFEST_DIR":
                        cdir = _crate_dir_for_rs(rs_path, cargo_tomls)
                        check(cdir is not None, f"{rs_path}: CARGO_MANIFEST_DIR used outside a crate")
                        base_dir = cdir
                        start_idx = 1
                rest = args[start_idx:]
                if rest and all(len(a) == 1 and a[0][0] == "STR" for a in rest):
                    joined = "".join(a[0][1] for a in rest)
                    if start_idx == 1:
                        joined = joined.lstrip("/")
                    files.append(posixpath.normpath(posixpath.join(base_dir, joined)))
                elif rest and len(rest[0]) == 1 and rest[0][0][0] == "STR":
                    # Macro pattern like concat!("../../../../vmmate-dxil/tests/so/so-", $n, ".cso")
                    prefix_lit = rest[0][0][1]
                    if start_idx == 1:
                        prefix_lit = prefix_lit.lstrip("/")
                    prefix_dir = posixpath.dirname(posixpath.normpath(posixpath.join(base_dir, prefix_lit)))
                    if prefix_dir:
                        prefixes.append(prefix_dir)
            continue
        i += 1
    return files, prefixes


def resolve_includes(
    rs_contents: dict[str, str],
    tracked_files: set[str],
    carried_files: set[str],
    exclude_paths: list[str],
) -> set[str]:
    """Scan carried .rs files, verify all includes, and return extra docs/ files to carry."""
    cargo_tomls = {f for f in tracked_files if f == "Cargo.toml" or f.endswith("/Cargo.toml")}
    extra_docs: set[str] = set()
    for rs_path in sorted(rs_contents):
        targets, prefixes = find_rs_includes(rs_path, rs_contents[rs_path], cargo_tomls)
        for target in targets:
            check(
                target != ".." and not target.startswith("../"),
                f"{rs_path}: include escapes repository root: {target}",
            )
            if is_excluded(target, exclude_paths):
                raise AppSourceError(f"{rs_path}: includes path excluded by --exclude: {target}")
            if is_not_carried_path(target):
                raise AppSourceError(f"{rs_path}: includes non-carried path: {target}")
            if target in tracked_files:
                if target.startswith("docs/"):
                    extra_docs.add(target)
                elif target not in carried_files:
                    raise AppSourceError(f"{rs_path}: includes tracked file not carried: {target}")
        for pdir in prefixes:
            check(
                pdir != ".." and not pdir.startswith("../"),
                f"{rs_path}: macro include prefix escapes repository root: {pdir}",
            )
            if is_excluded(pdir, exclude_paths):
                raise AppSourceError(f"{rs_path}: macro include prefix excluded by --exclude: {pdir}")
            if any((pdir + "/").startswith(pfx) for pfx in NOT_CARRIED_PREFIXES):
                raise AppSourceError(f"{rs_path}: macro include prefix enters NOT_CARRIED_PREFIXES: {pdir}")
            top = pdir.split("/", 1)[0]
            if top not in CARRIED:
                raise AppSourceError(f"{rs_path}: macro include prefix enters non-carried dir: {pdir}")
    return extra_docs


def edit_cargo_toml_for_exclusions(
    text: str,
    removed_members: set[str],
    removed_crates: set[str],
) -> str:
    """Drop removed workspace members and their [profile.*.package.<crate>] tables precisely."""
    if not removed_members and not removed_crates:
        return text

    orig_data = tomllib.loads(text)
    orig_members = list(orig_data.get("workspace", {}).get("members", []))
    expected_members = [m for m in orig_members if m.rstrip("/") not in removed_members]

    # 1. Edit [workspace] members = [...]
    ws_match = re.search(r"(?m)^\s*\[workspace\]\s*(?:#.*)?$", text)
    check(ws_match is not None, "Cargo.toml: missing [workspace] table")
    next_sec = re.search(r"(?m)^\s*\[", text[ws_match.end() :])
    ws_end = ws_match.end() + next_sec.start() if next_sec else len(text)
    ws_block = text[ws_match.start() : ws_end]

    mem_match = re.search(r"(?m)^(\s*members\s*=\s*)\[", ws_block)
    check(mem_match is not None, "Cargo.toml: missing members = [...] in [workspace]")
    arr_open = ws_match.start() + mem_match.end() - 1

    # Find matching ']' skipping strings and comments
    i, n = arr_open + 1, len(text)
    arr_close = -1
    while i < n:
        c = text[i]
        if c == "#":
            nl = text.find("\n", i)
            i = n if nl < 0 else nl + 1
        elif c == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    i += 1
        elif c == "'":
            j = text.find("'", i + 1)
            i = n if j < 0 else j + 1
        elif c == "]":
            arr_close = i
            break
        else:
            i += 1
    check(arr_close > arr_open, "Cargo.toml: unclosed members array")

    arr_body = text[arr_open + 1 : arr_close]
    if "\n" not in arr_body:
        new_arr = "[" + ", ".join(f'"{m}"' for m in expected_members) + "]"
    else:
        kept_lines: list[str] = []
        for raw_line in arr_body.splitlines():
            m_item = re.match(r'^(\s*)["\']([^"\']+)["\']\s*,?\s*(#.*)?$', raw_line)
            if m_item and m_item.group(2).rstrip("/") in removed_members:
                continue
            kept_lines.append(raw_line)
        new_arr = "[" + "\n".join(kept_lines) + "]"

    edited = text[:arr_open] + new_arr + text[arr_close + 1 :]

    # 2. Drop [profile.<prof>.package.<crate>] tables for removed crates
    if removed_crates:
        out_lines: list[str] = []
        dropping = False
        for line in edited.splitlines(keepends=True):
            if re.match(r"^\s*\[", line):
                pm = PROFILE_PKG_RE.match(line)
                if pm:
                    cname = pm.group(1) or pm.group(2) or pm.group(3)
                    dropping = cname in removed_crates
                else:
                    dropping = False
            if not dropping:
                out_lines.append(line)
        edited = re.sub(r"\n{3,}", "\n\n", "".join(out_lines))

    # Validate result
    new_data = tomllib.loads(edited)
    check(
        list(new_data.get("workspace", {}).get("members", [])) == expected_members,
        "Cargo.toml edit verification failed: workspace members mismatch",
    )
    for prof_name, prof in new_data.get("profile", {}).items():
        if isinstance(prof, dict) and isinstance(prof.get("package"), dict):
            leftover = removed_crates & set(prof["package"])
            check(not leftover, f"Cargo.toml edit failed: leftover profile.{prof_name}.package: {sorted(leftover)}")
    return edited


def find_dangling_excluded_deps(
    stage_dir: Path,
    remaining_members: list[str],
    removed_members: set[str],
    removed_crates: set[str],
) -> list[str]:
    """Find remaining workspace crates that still depend on a removed crate or path."""
    problems: list[str] = []

    def scan_dep_table(member: str, crate_name: str, section: str, deps: object) -> None:
        if not isinstance(deps, dict):
            return
        for dep_key, spec in deps.items():
            pkg_name = dep_key
            dep_path = None
            if isinstance(spec, dict):
                if isinstance(spec.get("package"), str):
                    pkg_name = spec["package"]
                if isinstance(spec.get("path"), str):
                    dep_path = posixpath.normpath(posixpath.join(member, spec["path"]))
            if pkg_name in removed_crates or (dep_path is not None and dep_path in removed_members):
                problems.append(
                    f"remaining crate '{crate_name}' ({member}/Cargo.toml [{section}]) "
                    f"still depends on removed crate '{pkg_name}'"
                )

    for member in remaining_members:
        ct = stage_dir / member / "Cargo.toml"
        if not ct.is_file():
            continue
        data = tomllib.loads(read_reg(ct).decode("utf-8"))
        crate_name = data.get("package", {}).get("name", member)
        for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
            scan_dep_table(member, crate_name, sec, data.get(sec))
        for tkey, tval in data.get("target", {}).items():
            if isinstance(tval, dict):
                for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
                    scan_dep_table(member, crate_name, f"target.{tkey}.{sec}", tval.get(sec))
    return problems


# --- Reproducible tar.gz writer ------------------------------------------------------------------


def write_reproducible_targz(
    out_path: Path,
    top_dir: str,
    file_entries: dict[str, tuple[Path | bytes, bool]],
    mtime: int,
) -> None:
    """Write a deterministic .tar.gz with sorted entries, uid/gid 0, fixed mtime, gzip mtime 0."""
    check(not out_path.is_symlink(), f"refusing to write symlink: {out_path}")
    out_path.parent.mkdir(parents=True, exist_ok=True)

    dirs: set[str] = {top_dir}
    items: list[tuple[str, str, Path | bytes | None, bool]] = []
    for relpath, (src, is_exec) in file_entries.items():
        full = f"{top_dir}/{relpath}"
        parent = posixpath.dirname(full)
        while parent and parent not in dirs:
            dirs.add(parent)
            parent = posixpath.dirname(parent)
        items.append((full, "file", src, is_exec))
    for d in dirs:
        items.append((d, "dir", None, False))
    items.sort(key=lambda x: x[0])

    fd, tmp_s = tempfile.mkstemp(prefix=f".{out_path.name}.", suffix=".part", dir=out_path.parent)
    tmp = Path(tmp_s)
    try:
        with os.fdopen(fd, "wb") as raw_fh:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw_fh, compresslevel=6, mtime=0) as gz_fh:
                with tarfile.open(fileobj=gz_fh, mode="w|", format=tarfile.PAX_FORMAT) as tf:
                    for arcname, kind, src, is_exec in items:
                        ti = tarfile.TarInfo(name=arcname)
                        ti.mtime = mtime
                        ti.uid = 0
                        ti.gid = 0
                        ti.uname = "root"
                        ti.gname = "wheel"
                        if kind == "dir":
                            ti.type = tarfile.DIRTYPE
                            ti.mode = 0o755
                            ti.size = 0
                            tf.addfile(ti)
                        else:
                            ti.type = tarfile.REGTYPE
                            ti.mode = 0o755 if is_exec else 0o644
                            if isinstance(src, bytes):
                                ti.size = len(src)
                                tf.addfile(ti, fileobj=_BytesReader(src))
                            else:
                                assert isinstance(src, Path)
                                with os.fdopen(open_reg_ro(src), "rb") as sfh:
                                    ti.size = os.fstat(sfh.fileno()).st_size
                                    tf.addfile(ti, fileobj=sfh)
            os.chmod(tmp, 0o644)
        os.replace(tmp, out_path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


class _BytesReader:
    def __init__(self, data: bytes) -> None:
        self._mv = memoryview(data)
        self._pos = 0

    def read(self, size: int = -1) -> bytes:
        if size is None or size < 0:
            chunk = self._mv[self._pos :].tobytes()
            self._pos = len(self._mv)
            return chunk
        end = min(self._pos + size, len(self._mv))
        chunk = self._mv[self._pos : end].tobytes()
        self._pos = end
        return chunk


# --- Private-text scan ---------------------------------------------------------------------------


def _detect_utf16_text(data: bytes) -> tuple[str, str] | None:
    """If data is a whole UTF-16LE or UTF-16BE text file (with or without BOM), return (enc, text)."""
    n = len(data)
    if n < 2 or (n & 1):
        return None
    if data.startswith(b"\xff\xfe"):
        cands = [("utf-16-le", data[2:], True)]
    elif data.startswith(b"\xfe\xff"):
        cands = [("utf-16-be", data[2:], True)]
    else:
        half = n // 2
        le_hi = data[1::2].count(0)
        be_hi = data[0::2].count(0)
        cands = []
        if le_hi * 2 >= half and be_hi * 8 < half:
            cands.append(("utf-16-le", data, False))
        elif be_hi * 2 >= half and le_hi * 8 < half:
            cands.append(("utf-16-be", data, False))
    for enc, body, has_bom in cands:
        if not body:
            return enc, ""
        if has_bom:
            hi = body[1::2] if enc == "utf-16-le" else body[0::2]
            lo = body[0::2] if enc == "utf-16-le" else body[1::2]
            half_body = len(body) // 2
            if b"\x00" in lo and hi.count(0) <= lo.count(0):
                continue
            # Reject 8-bit ASCII/binary payloads preceded by an accidental BOM (e.g. b"\xff\xfe\n..."):
            # real UTF-16 text either has NUL high bytes or genuinely non-ASCII code units rather than
            # mostly pairs of ASCII bytes.
            if hi.count(0) * 2 < half_body:
                ascii_pairs = sum(
                    1
                    for i in range(0, len(body), 2)
                    if (body[i] in (9, 10, 13) or 32 <= body[i] <= 126)
                    and (body[i + 1] in (9, 10, 13) or 32 <= body[i + 1] <= 126)
                )
                if ascii_pairs * 2 >= half_body:
                    continue
        try:
            text = body.decode(enc)
        except UnicodeDecodeError:
            continue
        if _UTF16_NON_TEXT_RE.search(text) is not None:
            continue
        return enc, text
    return None


def _scan_text_lines(
    rel: str,
    text: str,
    *,
    check_legal: bool,
    owner_allowance_used: list[int],
    hits: list[str],
) -> None:
    text_low = text.lower()
    want_home = "users/" in text_low or "users\\" in text_low
    want_owner = OWNER_NAME_TOKEN in text_low
    want_mach = any(s in text_low for s in _MAC_SUBSTRINGS)
    want_legal = check_legal and (
        "counsel" in text_low or "lawyer" in text_low or "attorney" in text_low
    )
    want_key = rel not in PRIVATE_KEY_ALLOWLIST and "PRIVATE KEY" in text
    if not (want_home or want_owner or want_mach or want_legal or want_key):
        return
    allowance = OWNER_NAME_FILE_ALLOWANCES.get(rel)
    for lineno, line in enumerate(text.splitlines(), 1):
        low = line.lower()
        if want_home and ("users/" in low or "users\\" in low):
            url_spans = (
                [(u.start(), u.end()) for u in URL_PATH_RE.finditer(line)] if "http" in low else ()
            )
            for m in HOME_PATH_RE.finditer(line):
                if url_spans and any(s <= m.start() and m.end() <= e for s, e in url_spans):
                    continue
                if m.group(1).lower() not in NEUTRAL_HOME_NAMES:
                    hits.append(f"{rel}:{lineno}: home path ({m.group(0)})")
        if want_owner and OWNER_NAME_TOKEN in low:
            allowed_spans = [(u.start(), u.end()) for u in OWNER_FULL_NAME_RE.finditer(line)]
            if "com" in low:
                allowed_spans.extend(
                    (u.start(), u.end()) for u in OWNER_BUNDLE_ID_RE.finditer(line)
                )
            for m_own in OWNER_NAME_RE.finditer(line):
                if allowed_spans and any(
                    s <= m_own.start() and m_own.end() <= e for s, e in allowed_spans
                ):
                    continue
                if allowance is not None and line.strip() == allowance[0]:
                    owner_allowance_used[0] += 1
                    if owner_allowance_used[0] <= allowance[1]:
                        continue
                hits.append(f"{rel}:{lineno}: owner name ({m_own.group(0)})")
        if want_mach and any(s in low for s in _MAC_SUBSTRINGS):
            for m_mach in MACHINE_NAME_RE.finditer(line):
                owner = m_mach.group(1) or m_mach.group(2)
                if owner.lower() not in NEUTRAL_MACHINE_OWNERS:
                    hits.append(f"{rel}:{lineno}: machine name ({m_mach.group(0)})")
        if want_legal and ("counsel" in low or "lawyer" in low or "attorney" in low):
            for m_leg in LEGAL_WORD_RE.finditer(line):
                hits.append(f"{rel}:{lineno}: disallowed word ({m_leg.group(0)})")
        if want_key and "PRIVATE KEY" in line:
            m_key = PRIVATE_KEY_BLOCK_RE.search(line)
            if m_key:
                hits.append(f"{rel}:{lineno}: private key block ({m_key.group(0)})")


def _find_substr_positions(haystack: str | bytes, needles: tuple[str, ...] | tuple[bytes, ...]) -> list[tuple[int, int]]:
    out: list[tuple[int, int]] = []
    for needle in needles:
        pos = haystack.find(needle)
        if pos == -1:
            continue
        nlen = len(needle)
        while pos != -1:
            out.append((pos, pos + nlen))
            pos = haystack.find(needle, pos + 1)
    if len(out) > 1:
        out.sort()
    return out


def _merged_anchor_windows(
    seq_len: int,
    anchors: list[tuple[int, int]],
    expand_left,
    expand_right,
    pad: int = 128,
) -> list[tuple[int, int]]:
    windows: list[tuple[int, int]] = []
    for a_start, a_end in anchors:
        w_start = max(0, a_start - pad)
        while w_start > 0 and expand_left(w_start - 1):
            w_start -= 1
        w_end = min(seq_len, a_end + pad)
        while w_end < seq_len and expand_right(w_end):
            w_end += 1
        if windows and w_start <= windows[-1][1]:
            windows[-1] = (windows[-1][0], max(windows[-1][1], w_end))
        else:
            windows.append((w_start, w_end))
    return windows


def _scan_bytes_ascii(rel: str, data: bytes, data_low: bytes, hits: list[str]) -> None:
    if b"users/" in data_low or b"users\\" in data_low:
        url_spans: list[tuple[int, int]] | None = None
        for m in HOME_PATH_BYTES_RE.finditer(data):
            if url_spans is None:
                url_spans = (
                    [(u.start(), u.end()) for u in URL_PATH_BYTES_RE.finditer(data)]
                    if b"http" in data_low
                    else []
                )
            if url_spans and any(s <= m.start() and m.end() <= e for s, e in url_spans):
                continue
            name = m.group(1).decode("ascii", "replace")
            if name.lower() not in NEUTRAL_HOME_NAMES:
                lineno = data.count(b"\n", 0, m.start()) + 1
                hits.append(f"{rel}:{lineno}: home path ({m.group(0).decode('ascii', 'replace')})")
    if OWNER_NAME_BYTES_TOKEN in data_low:
        allowed_spans = [(u.start(), u.end()) for u in OWNER_FULL_NAME_BYTES_RE.finditer(data)]
        if b"com" in data_low:
            allowed_spans.extend(
                (u.start(), u.end()) for u in OWNER_BUNDLE_ID_BYTES_RE.finditer(data)
            )
        for m_own in OWNER_NAME_BYTES_RE.finditer(data):
            if allowed_spans and any(
                s <= m_own.start() and m_own.end() <= e for s, e in allowed_spans
            ):
                continue
            lineno = data.count(b"\n", 0, m_own.start()) + 1
            hits.append(f"{rel}:{lineno}: owner name ({m_own.group(0).decode('ascii', 'replace')})")
    anchors = _find_substr_positions(data_low, _MAC_SUBSTRINGS_BYTES)
    if anchors:
        n = len(data)
        is_word_byte = lambda i: (
            65 <= data[i] <= 90 or 97 <= data[i] <= 122 or 48 <= data[i] <= 57
        )
        for w_start, w_end in _merged_anchor_windows(n, anchors, is_word_byte, is_word_byte):
            for m_mach in MACHINE_NAME_BYTES_RE.finditer(data, w_start, w_end):
                owner = (m_mach.group(1) or m_mach.group(2)).decode("ascii", "replace")
                if owner.lower() not in NEUTRAL_MACHINE_OWNERS:
                    lineno = data.count(b"\n", 0, m_mach.start()) + 1
                    hits.append(
                        f"{rel}:{lineno}: machine name ({m_mach.group(0).decode('utf-8', 'replace')})"
                    )
    if rel not in PRIVATE_KEY_ALLOWLIST and b"PRIVATE KEY" in data:
        for m_key in PRIVATE_KEY_BLOCK_BYTES_RE.finditer(data):
            lineno = data.count(b"\n", 0, m_key.start()) + 1
            hits.append(
                f"{rel}:{lineno}: private key block ({m_key.group(0).decode('ascii', 'replace')})"
            )


def _scan_embedded_utf16(rel: str, data: bytes, data_low: bytes, hits: list[str]) -> None:
    """Scan NUL-containing non-UTF-16-text files for embedded UTF-16LE/BE secrets at any byte offset."""
    want_home = any(n in data_low for enc in _UTF16_NEEDLES for n in _UTF16_NEEDLES[enc]["home"])
    want_owner = any(n in data_low for enc in _UTF16_NEEDLES for n in _UTF16_NEEDLES[enc]["owner"])
    want_mach = any(n in data_low for enc in _UTF16_NEEDLES for n in _UTF16_NEEDLES[enc]["mach"])
    want_key = rel not in PRIVATE_KEY_ALLOWLIST and any(
        n in data for enc in _UTF16_NEEDLES for n in _UTF16_NEEDLES[enc]["key"]
    )
    if not (want_home or want_owner or want_mach or want_key):
        return

    allowed_by_rule: dict[str, list[tuple[int, int]]] = {
        "home": [],
        "owner": [],
        "mach": [],
        "key": [],
    }
    candidates_by_rule: dict[str, list[tuple[int, int, str]]] = {
        "home": [],
        "owner": [],
        "mach": [],
        "key": [],
    }
    n = len(data)
    for enc in ("utf-16-le", "utf-16-be"):
        for parity in (0, 1):
            avail = n - parity
            even_len = avail - (avail & 1)
            if even_len < 2:
                continue
            raw_slice = data[parity : parity + even_len]
            decoded = raw_slice.decode(enc, "replace")
            fixed_two = len(decoded) == (even_len // 2)

            def to_byte(cpos: int) -> int:
                if fixed_two:
                    return parity + 2 * cpos
                return parity + len(decoded[:cpos].encode("utf-16-le"))

            dec_low = decoded.lower()
            if want_home and ("users/" in dec_low or "users\\" in dec_low):
                url_spans: list[tuple[int, int]] | None = None
                for m in _EMBEDDED_HOME_PATH_RE.finditer(decoded):
                    if url_spans is None:
                        url_spans = (
                            [(u.start(), u.end()) for u in _EMBEDDED_URL_PATH_RE.finditer(decoded)]
                            if "http" in dec_low
                            else []
                        )
                        for us, ue in url_spans:
                            allowed_by_rule["home"].append((to_byte(us), to_byte(ue)))
                    if url_spans and any(s <= m.start() and m.end() <= e for s, e in url_spans):
                        continue
                    bs, be = to_byte(m.start()), to_byte(m.end())
                    if m.group(1).lower() in NEUTRAL_HOME_NAMES:
                        allowed_by_rule["home"].append((bs, be))
                    else:
                        candidates_by_rule["home"].append((bs, be, f"home path ({m.group(0)})"))
            if want_owner and OWNER_NAME_TOKEN in dec_low:
                allowed_local: list[tuple[int, int]] = []
                for u in _EMBEDDED_OWNER_FULL_NAME_RE.finditer(decoded):
                    allowed_local.append((u.start(), u.end()))
                    allowed_by_rule["owner"].append((to_byte(u.start()), to_byte(u.end())))
                if "com" in dec_low:
                    for u in _EMBEDDED_OWNER_BUNDLE_ID_RE.finditer(decoded):
                        allowed_local.append((u.start(), u.end()))
                        allowed_by_rule["owner"].append((to_byte(u.start()), to_byte(u.end())))
                for m_own in OWNER_NAME_RE.finditer(decoded):
                    if allowed_local and any(
                        s <= m_own.start() and m_own.end() <= e for s, e in allowed_local
                    ):
                        continue
                    bs, be = to_byte(m_own.start()), to_byte(m_own.end())
                    candidates_by_rule["owner"].append((bs, be, f"owner name ({m_own.group(0)})"))
            if want_mach:
                anchors = _find_substr_positions(dec_low, _MAC_SUBSTRINGS)
                if anchors:
                    dlen = len(decoded)
                    is_lat = lambda i: (
                        "A" <= decoded[i] <= "Z"
                        or "a" <= decoded[i] <= "z"
                        or "0" <= decoded[i] <= "9"
                        or "\u00c0" <= decoded[i] <= "\u00ff"
                    )
                    for w_start, w_end in _merged_anchor_windows(dlen, anchors, is_lat, is_lat):
                        for m_mach in _EMBEDDED_MACHINE_NAME_RE.finditer(decoded, w_start, w_end):
                            owner = m_mach.group(1) or m_mach.group(2)
                            bs, be = to_byte(m_mach.start()), to_byte(m_mach.end())
                            if owner.lower() in NEUTRAL_MACHINE_OWNERS:
                                allowed_by_rule["mach"].append((bs, be))
                            else:
                                candidates_by_rule["mach"].append(
                                    (bs, be, f"machine name ({m_mach.group(0)})")
                                )
            if want_key and "PRIVATE KEY" in decoded:
                for m_key in PRIVATE_KEY_BLOCK_RE.finditer(decoded):
                    bs, be = to_byte(m_key.start()), to_byte(m_key.end())
                    candidates_by_rule["key"].append((bs, be, f"private key block ({m_key.group(0)})"))

    for rule in ("home", "owner", "mach", "key"):
        cands = candidates_by_rule[rule]
        if not cands:
            continue
        allowed = allowed_by_rule[rule]
        # Longest byte span first so an exact LE/BE match suppresses its 1-byte-shifted twin.
        cands.sort(key=lambda item: (-(item[1] - item[0]), item[0]))
        accepted: list[tuple[int, int, str]] = []
        for bs, be, desc in cands:
            if any(s <= bs and be <= e for s, e in allowed):
                continue
            if any(not (be <= as_ or bs >= ae) for as_, ae, _ in accepted):
                continue
            accepted.append((bs, be, desc))
        accepted.sort(key=lambda item: item[0])
        for bs, _be, desc in accepted:
            lineno = data.count(b"\n", 0, bs) + 1
            hits.append(f"{rel}:{lineno}: {desc}")


def scan_private_text(tree_root: Path, relpaths: list[str] | set[str]) -> int:
    """Scan carried files (UTF-8, binary, and UTF-16) for owner name, home paths, machine names, legal terms, and private keys."""
    hits: list[str] = []
    scanned = 0
    for rel in sorted(relpaths):
        if rel.startswith(PRIVATE_SCAN_SKIP_PREFIXES):
            continue
        scanned += 1
        fp = tree_root / rel
        data = read_reg(fp, MAX_ARCHIVE_MEMBER_BYTES)
        has_nul = b"\x00" in data
        owner_allowance_used = [0]
        if has_nul:
            utf16_text = _detect_utf16_text(data)
            if utf16_text is not None:
                _enc, text = utf16_text
                _scan_text_lines(
                    rel,
                    text,
                    check_legal=(rel not in LEGAL_WORD_ALLOWLIST),
                    owner_allowance_used=owner_allowance_used,
                    hits=hits,
                )
                continue
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            data_low = data.lower()
            _scan_bytes_ascii(rel, data, data_low, hits)
            if has_nul:
                _scan_embedded_utf16(rel, data, data_low, hits)
            continue
        _scan_text_lines(
            rel,
            text,
            check_legal=(rel not in LEGAL_WORD_ALLOWLIST),
            owner_allowance_used=owner_allowance_used,
            hits=hits,
        )
        if has_nul:
            _scan_embedded_utf16(rel, data, data.lower(), hits)
    if hits:
        raise AppSourceError(
            f"private-text scan found {len(hits)} hit(s):\n" + "\n".join(f"  {h}" for h in hits)
        )
    return scanned


@dataclass(frozen=True)
class SourceMetadata:
    product: str
    version: str
    crate_version: str | None
    commit: str
    tree: str
    commit_date: str
    left_out: list[str]


def parse_source_file(source_text: str) -> SourceMetadata:
    """Parse and validate SOURCE header lines and the 'paths left out: <N>' section."""
    check("\r" not in source_text, "SOURCE: CR characters are not allowed")
    lines = source_text.splitlines()
    idx: int | None = None
    for i, line in enumerate(lines):
        if line.startswith("paths left out:"):
            check(idx is None, "SOURCE: duplicate 'paths left out:' line")
            idx = i
    check(idx is not None, "SOURCE: missing 'paths left out:' line")
    check(
        lines[idx].startswith("paths left out: "),
        f"SOURCE:{idx + 1}: malformed 'paths left out' line: {lines[idx]!r}",
    )
    count_s = lines[idx][len("paths left out: ") :]
    check(re.fullmatch(r"0|[1-9][0-9]*", count_s) is not None, f"SOURCE: bad 'paths left out' count: {count_s!r}")
    expected_count = int(count_s)

    fields: dict[str, str] = {}
    for lineno, line in enumerate(lines[:idx], 1):
        key, sep, val = line.partition(": ")
        check(sep == ": " and bool(key), f"SOURCE:{lineno}: malformed header line: {line!r}")
        check(key in SOURCE_ALLOWED_KEYS, f"SOURCE:{lineno}: unexpected header key {key!r}")
        check(key not in fields, f"SOURCE:{lineno}: duplicate {key!r} line")
        check(bool(val) and val == val.strip(), f"SOURCE:{lineno}: malformed value for {key!r}: {val!r}")
        fields[key] = val

    missing = sorted(SOURCE_REQUIRED_KEYS - set(fields))
    check(not missing, f"SOURCE: missing required header line(s): {', '.join(missing)}")
    check(fields["product"] == "VMMate", f"SOURCE: unexpected product {fields['product']!r}")
    safe_filename(fields["version"], "SOURCE version")
    crate_ver = fields.get("crate version")
    if crate_ver is not None:
        safe_filename(crate_ver, "SOURCE crate version")
        validate_release_version(fields["version"], "SOURCE version")
    check(HEX40_RE.fullmatch(fields["commit"]) is not None, f"SOURCE: malformed commit {fields['commit']!r}")
    check(HEX40_RE.fullmatch(fields["tree"]) is not None, f"SOURCE: malformed tree {fields['tree']!r}")

    listed = lines[idx + 1 :]
    check(
        len(listed) == expected_count,
        f"SOURCE: 'paths left out: {expected_count}' disagrees with {len(listed)} listed path(s)",
    )
    left_out = [safe_tar_relpath(item, False, "SOURCE left-out path") for item in listed]
    return SourceMetadata(
        product=fields["product"],
        version=fields["version"],
        crate_version=crate_ver,
        commit=fields["commit"],
        tree=fields["tree"],
        commit_date=fields["commit date"],
        left_out=left_out,
    )


def parse_source_left_out(source_text: str) -> list[str]:
    """Parse the 'paths left out: <N>' section of SOURCE; fail if malformed or count disagrees."""
    return parse_source_file(source_text).left_out


# --- Generated documents -------------------------------------------------------------------------


def render_sources_tsv(pinset: PinSet) -> str:
    lines = [
        "# Upstream source tarballs bundled in sources/.",
        "# name\tversion\tsha256\tfile\turl",
    ]
    for pin in pinset.all_tarballs():
        lines.append(f"{pin.name}\t{pin.version}\t{pin.sha256}\t{pin.sources_rel}\t{pin.url}")
    return "\n".join(lines) + "\n"


def render_source_file(
    version: str,
    commit: str,
    tree: str,
    commit_date: str,
    exclude_paths: list[str],
    crate_version: str | None = None,
) -> str:
    lines = [
        "product: VMMate",
        f"version: {version}",
    ]
    if crate_version is not None:
        lines.append(f"crate version: {crate_version}")
    lines.extend(
        [
            f"commit: {commit}",
            f"tree: {tree}",
            f"commit date: {commit_date}",
            f"paths left out: {len(exclude_paths)}",
            *exclude_paths,
        ]
    )
    return "\n".join(lines) + "\n"


def render_building_md(
    version: str,
    rust_channel: str,
    llvm_mingw_ver: str,
    pinset: PinSet,
    exclude_paths: list[str] | tuple[str, ...] = (),
) -> str:
    mvk_by_name = {p.name: p for p in pinset.moltenvk}
    mvk_main = pinset.moltenvk_main()
    mvk_ver = mvk_main.version
    mvk_dep_count = len(pinset.moltenvk) - 1
    bottle_count = sum(1 for p in pinset.deps if p.recipe == "bottle")
    total_tarballs = len(pinset.all_tarballs())
    parts_names = ", ".join(f"`{p.filename}`" for p in pinset.parts)
    parts_clause = f" ({parts_names})" if parts_names else ""

    if exclude_paths:
        excl_bullets = "\n".join(f"- `{p}`" for p in exclude_paths)
        intro = (
            f"This archive contains the source of VMMate {version} with {len(exclude_paths)} "
            f"path(s) left out by `--exclude` (also listed in `SOURCE`):\n\n"
            f"{excl_bullets}\n\n"
            f"Included in this archive:"
        )
    else:
        intro = f"This archive contains the complete corresponding source of VMMate {version}:"

    return f"""# Building VMMate {version} from this source archive

## What is here

{intro}

- The Rust workspace (`Cargo.toml`, `Cargo.lock`, `crates/`, `third_party/`, `.cargo/config.toml`)
  with all crates.io dependencies vendored in `vendor/` for offline builds.
- The Wine/WoW64 engine patches, headers, build scripts, and standalone dependency scripts (`engine/`).
- Packaging, build, and helper scripts (`scripts/`, `packaging/`, `apps/`, `assets/`, `profiles/`,
  `recipes/`, `tests/`, `fuzz/`).
- Licence texts (`LICENSE`, `LICENSING.md`, `NOTICE`, `licenses/`, `docs/licensing/`), the icon
  source drawings (`docs/designs/branding-v1/src/`), and the handful of `docs/` files read at
  compile time by Rust `include_str!`/`include_bytes!`.
- `sources/`: all {total_tarballs} pinned upstream source tarballs (`{pinset.wine.filename}`,
  `{pinset.ffmpeg.filename}` with `{pinset.ffmpeg_asc_name}`, FreeType, the {bottle_count} Homebrew
  bottle upstream tarballs, `sources/moltenvk/` holding MoltenVK {mvk_ver} plus its
  {mvk_dep_count} external dependency revisions, and the sources of the parts packed in
  `Contents/Resources` from `scripts/resource-parts.tsv`{parts_clause}),
  `sources/recipes/` (each bottle's `.rb` build recipe), and `sources/SOURCES.tsv`.
- `SOURCE` (commit identity) and `SHA256SUMS` (SHA-256 digest of every file in this archive).

## Toolchains required (Apple Silicon macOS)

1. **Rust {rust_channel}** (pinned in `rust-toolchain.toml`, with `clippy` and `rustfmt`) and the
   following targets installed via `rustup target add`:
   - `aarch64-apple-darwin`
   - `x86_64-pc-windows-gnu`
   - `i686-pc-windows-gnu`
   - `aarch64-pc-windows-gnullvm`
   - `arm64ec-pc-windows-msvc`
2. **Xcode Command Line Tools** (Apple `clang`, `codesign`, `otool`, `install_name_tool`).
3. **Homebrew packages**: `mingw-w64`, `llvm`, and `bison` (`brew install mingw-w64 llvm bison`).
4. **Pinned llvm-mingw ({llvm_mingw_ver})**: installed by `engine/install-llvm-mingw.sh` into
   `~/.vmmate/toolchains/llvm-mingw-{llvm_mingw_ver}` (provides `aarch64-w64-mingw32-clang` and
   `lld-link` for the Windows ARM64 and ARM64EC targets).

## Building a single crate offline

`.cargo/config.toml` already points crates.io at `vendor/`. With the toolchain above on `PATH`,
any workspace crate builds completely offline with an empty `CARGO_HOME`. Keep llvm-mingw last: it
also has an `x86_64-w64-mingw32-gcc`, which cannot link the two `-gnu` targets.

```sh
export PATH="/opt/homebrew/bin:$PATH:$HOME/.vmmate/toolchains/llvm-mingw-{llvm_mingw_ver}/bin"
cargo build --release --offline --locked --target aarch64-apple-darwin -p vmmate
```

For Windows PE targets, pass the appropriate `--target` (for example `aarch64-pc-windows-gnullvm`,
`arm64ec-pc-windows-msvc`, `x86_64-pc-windows-gnu`, or `i686-pc-windows-gnu`).

## Building the app and the engine

- **App bundle**: `scripts/package.sh` builds the shipped Rust crates and packages the macOS app.
- **Native ARM64 engine**: `engine/build-arm64.sh` builds the Wine/WoW64 engine.
- **Engine inputs**: put `sources/{pinset.wine.filename}` in the engine's work directory and pass
  `sources/{pinset.ffmpeg.filename}` to `engine/media/ffmpeg/build.sh`. For `engine/arm64/deps.py`, copy
  the FreeType tarball into its cache as `freetype.tar.xz`. Its `fetch` step downloads the {bottle_count} prebuilt
  Homebrew libraries, so that step needs the network. To build them yourself, use the tarballs in
  `sources/` with the recipes in `sources/recipes/`.
- **Packed resource parts (ICU)**: `scripts/fetch-icu.py` takes ICU's official Windows build from
  the network, or from `~/.vmmate/cache/addons` when the pinned zip is there; its source is in
  `sources/`. `scripts/fetch-mono.py` does the same for Wine Mono's official installer.
- **Generated files**: the icons (`assets/brand/`) are included as the app uses them, together with
  the vector drawings they are generated from (`docs/designs/branding-v1/src/`, rendered by
  `scripts/build-icons.sh`). The compatibility database (`crates/vmmate-compatdb/data/compatdb.json`)
  is included as the app uses it; the test reports it was generated from (`docs/compat/`) are not in
  this archive.

Note: building the full Wine engine from this unpacked archive has not been run as part of archive
verification; only the archive integrity and offline Rust crate builds are verified automatically.

The {bottle_count} Homebrew libraries in the engine (GnuTLS, Nettle, GMP, libidn2, libunistring, libtasn1,
gettext, libpng, p11-kit) come as Homebrew's own arm64 builds: `engine/arm64/deps.py` downloads and
checks them. Each was built from the unmodified tarball in `sources/` with the recipe in
`sources/recipes/`. The recipes apply no patches.

MoltenVK (Apache-2.0) is shipped as KhronosGroup's own v{mvk_ver} release build (`libMoltenVK.dylib`),
which we did not rebuild (only its install name and code signature differ from KhronosGroup's
`MoltenVK-macos.tar` release). Its exact upstream source is in `sources/moltenvk/` (`{mvk_main.filename}`
plus the {mvk_dep_count} dependency revisions pinned in its `ExternalRevisions/`). To rebuild it offline:

1. Unpack `sources/moltenvk/{mvk_main.filename}` and change into the unpacked directory.
2. Unpack each dependency tarball from `sources/moltenvk/` into `External/` under the directory name
   expected by `fetchDependencies`:
   - `External/cereal` (`{mvk_by_name['cereal'].filename}`)
   - `External/Vulkan-Headers` (`{mvk_by_name['vulkan-headers'].filename}`)
   - `External/SPIRV-Cross` (`{mvk_by_name['spirv-cross'].filename}`)
   - `External/SPIRV-Tools` (`{mvk_by_name['spirv-tools'].filename}`)
   - `External/SPIRV-Tools/external/spirv-headers` (`{mvk_by_name['spirv-headers'].filename}`)
   - `External/Vulkan-Tools` (`{mvk_by_name['vulkan-tools'].filename}`)
   - `External/Volk` (`{mvk_by_name['volk'].filename}`)
3. Unpack MoltenVK's pre-generated SPIRV-Tools headers (`unzip -o -q -d External/SPIRV-Tools Templates/spirv-tools/build.zip`),
   build `ExternalDependencies.xcodeproj` (scheme `ExternalDependencies-macOS`, then run
   `./Scripts/create_ext_lib_xcframeworks.sh` and `./Scripts/package_ext_libs_finish.sh`), and run
   `make macos`.

## Code signing and entitlements

The Wine loader needs one restricted Apple entitlement, `com.apple.developer.cross-architecture-support`.
To sign a loader you built yourself, you need your own Apple developer account and a provisioning
profile that grants it. VMMate's own profile, certificates and keys are secrets and are not part of
this source archive.

The entitlement property lists themselves are included in full:

- `engine/arm64/loader-entitlements.plist`
- `crates/vmmate/release-entitlements.plist`

## Scripts that expect a git checkout

This archive is an unpacked source tree without a `.git` directory. Any helper script that invokes
`git` expects a repository root; if you run such a script, initialize a local repository first:

```sh
git init && git add -A && git commit -m "unpacked source"
```
"""


# --- make command --------------------------------------------------------------------------------


def _git_ls_tree(root: Path, commit: str) -> dict[str, tuple[str, str]]:
    """Return {relpath: (mode, obj_type)} for every entry in commit; refuse symlinks & submodules."""
    raw = run_cmd(["git", "-C", str(root), "ls-tree", "-r", "-z", commit], text=False).stdout
    entries: dict[str, tuple[str, str]] = {}
    for rec in raw.split(b"\x00"):
        if not rec:
            continue
        meta, path_b = rec.split(b"\t", 1)
        mode_b, typ_b, _oid_b = meta.split(b" ", 2)
        mode, typ = mode_b.decode("ascii"), typ_b.decode("ascii")
        path = path_b.decode("utf-8")
        check(mode != "120000", f"tracked symlink refused in commit {commit}: {path}")
        check(mode != "160000" and typ != "commit", f"tracked submodule refused in commit {commit}: {path}")
        check(typ == "blob" and mode in ("100644", "100755"), f"unexpected git entry {mode} {typ}: {path}")
        entries[path] = (mode, typ)
    return entries


def _git_show_bytes(root: Path, commit: str, relpath: str) -> bytes:
    return run_cmd(["git", "-C", str(root), "show", f"{commit}:{relpath}"], text=False).stdout


def _extract_git_archive(
    root: Path,
    commit: str,
    dest_dir: Path,
    wanted: set[str],
    paths_filter: list[str] | None = None,
) -> set[str]:
    """Stream `git archive` of commit into dest_dir, writing only regular files in `wanted`."""
    cmd = ["git", "-C", str(root), "archive", "--format=tar", commit]
    if paths_filter:
        cmd.append("--")
        cmd.extend(paths_filter)
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None and proc.stderr is not None
    written: set[str] = set()
    try:
        with tarfile.open(fileobj=proc.stdout, mode="r|") as tf:
            for m in tf:
                if m.isdir():
                    continue
                check(m.isreg(), f"non-regular entry in git archive: {m.name!r}")
                rel = safe_tar_relpath(m.name, False, "git archive")
                if rel not in wanted:
                    continue
                check(rel not in written, f"duplicate entry in git archive: {rel}")
                out = dest_dir / rel
                out.parent.mkdir(parents=True, exist_ok=True)
                fh = tf.extractfile(m)
                check(fh is not None, f"unreadable git archive member: {rel}")
                mode = 0o755 if (m.mode & 0o111) else 0o644
                fd = os.open(out, os.O_WRONLY | os.O_CREAT | os.O_EXCL | NOFOLLOW, mode)
                total = 0
                with os.fdopen(fd, "wb") as wfh:
                    while chunk := fh.read(CHUNK_SIZE):
                        wfh.write(chunk)
                        total += len(chunk)
                    os.fchmod(wfh.fileno(), mode)
                check(total == m.size, f"truncated git archive member: {rel}")
                written.add(rel)
    finally:
        stderr_out = proc.stderr.read().decode("utf-8", "replace")
        proc.stdout.close()
        proc.stderr.close()
        rc = proc.wait()
    check(rc == 0, f"git archive exited {rc}: {stderr_out.strip()}")
    return written


def _clean_cargo_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith("GIT_") and k not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")
    }
    if extra:
        env.update(extra)
    return env


def cmd_make(
    out_arg: str,
    cache_arg: str,
    commit_arg: str = "HEAD",
    exclude_arg: str | None = None,
    work_arg: str | None = None,
    version_arg: str | None = None,
    root: Path = REPO_ROOT,
) -> int:
    out_path = Path(os.path.abspath(os.path.expanduser(out_arg)))
    check(out_path.name.endswith(".tar.gz"), f"output must end in .tar.gz: {out_path}")
    cache = Path(os.path.abspath(os.path.expanduser(cache_arg)))
    check(cache.is_dir() and not cache.is_symlink(), f"cache must be an existing directory: {cache}")
    if version_arg is not None:
        validate_release_version(version_arg)

    commit = run_cmd(["git", "-C", str(root), "rev-parse", "--verify", f"{commit_arg}^{{commit}}"]).stdout.strip()
    check(HEX40_RE.fullmatch(commit) is not None, f"could not resolve commit {commit_arg!r}")
    meta = run_cmd(["git", "-C", str(root), "show", "-s", "--format=%T%n%ct%n%cI", commit]).stdout.splitlines()
    check(len(meta) == 3, f"unexpected git show output for {commit}")
    tree_oid, commit_ts_s, commit_date = meta[0], meta[1], meta[2]
    commit_ts = int(commit_ts_s)

    ls_entries = _git_ls_tree(root, commit)
    tracked_files = set(ls_entries)
    top_entries = {p.split("/", 1)[0] for p in tracked_files}
    classify_top_level(top_entries)

    exclude_paths: list[str] = []
    if exclude_arg is not None:
        exclude_paths = parse_exclude_file(Path(os.path.abspath(os.path.expanduser(exclude_arg))), tracked_files)
        for ex in exclude_paths:
            print(f"excluded {ex}")

    base_carried: set[str] = set()
    for p in tracked_files:
        if is_excluded(p, exclude_paths):
            continue
        if is_carried(p):
            base_carried.add(p)

    work_parent: Path | None = None
    if work_arg is not None:
        work_parent = Path(os.path.abspath(os.path.expanduser(work_arg)))
        check(not work_parent.is_symlink(), f"--work must not be a symlink: {work_parent}")
        work_parent.mkdir(parents=True, mode=0o755, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix=".app-source-stage.", dir=work_parent) as tmp_s:
        tmp = Path(tmp_s)
        stage = tmp / "tree"
        stage.mkdir(mode=0o755)

        written = _extract_git_archive(root, commit, stage, base_carried)
        check(written == base_carried, f"git archive missed {len(base_carried - written)} carried files")

        # Scan carried .rs files for compile-time includes and pull required docs/ files from the commit.
        rs_contents = {
            p: read_reg(stage / p).decode("utf-8", "replace") for p in base_carried if p.endswith(".rs")
        }
        extra_docs = resolve_includes(rs_contents, tracked_files, base_carried, exclude_paths)
        needed_docs = extra_docs - base_carried
        if needed_docs:
            got_docs = _extract_git_archive(root, commit, stage, needed_docs, sorted(needed_docs))
            check(got_docs == needed_docs, f"missing docs from git archive: {sorted(needed_docs - got_docs)}")
        carried_files = base_carried | needed_docs

        # Cross-check pins from the commit's staged tree.
        pinset = pins(stage)

        # Handle excluded workspace members in Cargo.toml.
        cargo_toml_path = stage / "Cargo.toml"
        cargo_text = read_reg(cargo_toml_path).decode("utf-8")
        ws_members = [m.rstrip("/") for m in tomllib.loads(cargo_text).get("workspace", {}).get("members", [])]
        removed_members = validate_excluded_members(ws_members, exclude_paths)
        removed_crates: set[str] = set()
        for member in removed_members:
            m_toml = tomllib.loads(_git_show_bytes(root, commit, f"{member}/Cargo.toml").decode("utf-8"))
            cname = m_toml.get("package", {}).get("name")
            if isinstance(cname, str) and cname:
                removed_crates.add(cname)

        remaining_members = [m for m in ws_members if m not in removed_members]
        if removed_members:
            edited_toml = edit_cargo_toml_for_exclusions(cargo_text, removed_members, removed_crates)
            write_reg_atomic(cargo_toml_path, edited_toml.encode("utf-8"))

        # Scan staged carried files for private text before vendoring or packing.
        scan_private_text(stage, carried_files)

        # Vendor Rust crates into stage/vendor.
        cargo_bin = find_cargo()
        vendor_cmd = [cargo_bin, "vendor"]
        if not removed_members:
            vendor_cmd.append("--locked")
        vendor_cmd.extend(["--versioned-dirs", "vendor"])
        try:
            run_cmd(vendor_cmd, cwd=stage, env=_clean_cargo_env())
        except AppSourceError as exc:
            if removed_members:
                for line in find_dangling_excluded_deps(stage, remaining_members, removed_members, removed_crates):
                    sys.stderr.write(f"app-source.py: {line}\n")
            raise AppSourceError(f"cargo vendor failed: {exc}") from exc

        # Append vendored-sources config to .cargo/config.toml after existing [target.*] sections.
        cargo_cfg_path = stage / ".cargo/config.toml"
        cargo_cfg_path.parent.mkdir(parents=True, exist_ok=True)
        existing_cfg = read_reg(cargo_cfg_path).decode("utf-8") if cargo_cfg_path.exists() else ""
        check("[source.crates-io]" not in existing_cfg, ".cargo/config.toml already defines [source.crates-io]")
        new_cfg = existing_cfg.rstrip() + "\n" + VENDOR_CONFIG_SNIPPET
        tomllib.loads(new_cfg)
        write_reg_atomic(cargo_cfg_path, new_cfg.encode("utf-8"))

        # Verify offline metadata with an empty temporary CARGO_HOME.
        empty_home = tmp / "cargo-home"
        empty_home.mkdir(mode=0o700)
        try:
            run_cmd(
                [cargo_bin, "metadata", "--offline", "--locked", "--format-version", "1"],
                cwd=stage,
                env=_clean_cargo_env({"CARGO_HOME": str(empty_home)}),
            )
        except AppSourceError as exc:
            if removed_members:
                for line in find_dangling_excluded_deps(stage, remaining_members, removed_members, removed_crates):
                    sys.stderr.write(f"app-source.py: {line}\n")
            raise AppSourceError(f"offline cargo metadata failed: {exc}") from exc

        # Gather version & toolchain info from the commit.
        app_toml_bytes = (
            read_reg(stage / "crates/vmmate/Cargo.toml")
            if (stage / "crates/vmmate/Cargo.toml").is_file()
            else _git_show_bytes(root, commit, "crates/vmmate/Cargo.toml")
        )
        app_toml = tomllib.loads(app_toml_bytes.decode("utf-8"))
        crate_version = app_toml["package"]["version"]
        check(isinstance(crate_version, str) and bool(crate_version), "crates/vmmate/Cargo.toml: missing version")
        if version_arg is not None:
            version = version_arg
            source_crate_version: str | None = crate_version
        else:
            version = crate_version
            source_crate_version = None
        name_match = ARCHIVE_NAME_VERSION_RE.fullmatch(out_path.name)
        if name_match is not None:
            name_ver = name_match.group(1)
            check(
                name_ver == version,
                f"output name {out_path.name!r} says {name_ver} but the archive is version {version} "
                f"(pass --version {name_ver} or rename the output)",
            )
        tc_toml = tomllib.loads(read_reg(stage / "rust-toolchain.toml").decode("utf-8"))
        rust_channel = tc_toml.get("toolchain", {}).get("channel", "unknown")
        mingw_sh = read_reg(stage / "engine/install-llvm-mingw.sh").decode("utf-8")
        llvm_mingw_ver = _shell_var(mingw_sh, "VER", stage / "engine/install-llvm-mingw.sh")

        # Validate all cached upstream sources and recipes before packing.
        archive_files: dict[str, tuple[Path | bytes, bool]] = {}
        for rel in sorted(carried_files):
            archive_files[rel] = (stage / rel, ls_entries[rel][0] == "100755")
        # Include updated Cargo.lock and .cargo/config.toml (already in carried_files if tracked)
        archive_files[".cargo/config.toml"] = (cargo_cfg_path, False)

        # Collect vendored files.
        vendor_root = stage / "vendor"
        check(vendor_root.is_dir() and not vendor_root.is_symlink(), "cargo vendor did not create vendor/")
        for dirpath, dirnames, filenames in os.walk(vendor_root, followlinks=False):
            dirnames.sort()
            filenames.sort()
            dp = Path(dirpath)
            for dn in dirnames:
                check(not (dp / dn).is_symlink(), f"symlink directory in vendor/: {dp / dn}")
            for fn in filenames:
                fp = dp / fn
                check(not fp.is_symlink() and fp.is_file(), f"non-regular file in vendor/: {fp}")
                rel = fp.relative_to(stage).as_posix()
                archive_files[rel] = (fp, False)

        # Validate & add bundled upstream sources from --cache.
        for pin in pinset.all_tarballs():
            src_f = cache / pin.filename
            check(
                src_f.is_file() and not src_f.is_symlink(),
                f"missing cached source {src_f} (run 'scripts/app-source.py fetch {cache}')",
            )
            digest = sha256_file(src_f)
            check(
                digest == pin.sha256,
                f"cached {src_f} SHA-256 mismatch ({digest} != {pin.sha256}); "
                f"re-run 'scripts/app-source.py fetch {cache}'",
            )
            archive_files[pin.archive_rel] = (src_f, False)

        check_moltenvk_revisions(cache / pinset.moltenvk_main().filename, pinset.moltenvk)

        asc_f = cache / pinset.ffmpeg_asc_name
        check(
            asc_f.is_file() and not asc_f.is_symlink(),
            f"missing cached signature {asc_f} (run 'scripts/app-source.py fetch {cache}')",
        )
        verify_ffmpeg_sig(
            cache / pinset.ffmpeg.filename,
            asc_f,
            stage / "engine/media/ffmpeg/ffmpeg-release-key.asc",
            pinset.ffmpeg_key_fpr,
        )
        archive_files[f"sources/{pinset.ffmpeg_asc_name}"] = (asc_f, False)

        for pin in pinset.deps:
            if pin.recipe == "bottle":
                rb_f = cache / f"{pin.name}.rb"
                check(
                    rb_f.is_file() and not rb_f.is_symlink(),
                    f"missing cached recipe {rb_f} (run 'scripts/app-source.py fetch {cache}')",
                )
                check_bottle_recipe(pin.name, pin.sha256, read_reg(rb_f, 1 << 20).decode("utf-8"))
                archive_files[f"sources/recipes/{pin.name}.rb"] = (rb_f, False)

        archive_files["sources/SOURCES.tsv"] = (render_sources_tsv(pinset).encode("utf-8"), False)
        archive_files["SOURCE"] = (
            render_source_file(
                version, commit, tree_oid, commit_date, exclude_paths, crate_version=source_crate_version
            ).encode("utf-8"),
            False,
        )
        archive_files["BUILDING.md"] = (
            render_building_md(version, rust_channel, llvm_mingw_ver, pinset, exclude_paths).encode("utf-8"),
            False,
        )

        # Compute SHA256SUMS over every file in the archive.
        sha_lines: list[str] = []
        for rel in sorted(archive_files):
            src, _is_exec = archive_files[rel]
            digest = hashlib.sha256(src).hexdigest() if isinstance(src, bytes) else sha256_file(src)
            sha_lines.append(f"{digest}  {rel}\n")
        archive_files["SHA256SUMS"] = ("".join(sha_lines).encode("utf-8"), False)

        top_dir = f"vmmate-{version}-source"
        write_reproducible_targz(out_path, top_dir, archive_files, commit_ts)
        print(f"wrote {out_path} ({len(archive_files)} files, top={top_dir}, commit={commit[:12]})")
    return 0


# --- scan command --------------------------------------------------------------------------------


def _check_working_tree_file(root: Path, rel: str, verified_dirs: set[str]) -> bool:
    """Return True if root/rel is a regular file, False if absent; raise on symlinks or non-regular files."""
    parts = rel.split("/")
    cur_rel = ""
    for part in parts[:-1]:
        cur_rel = f"{cur_rel}/{part}" if cur_rel else part
        if cur_rel in verified_dirs:
            continue
        try:
            dst = os.lstat(root / cur_rel)
        except FileNotFoundError:
            return False
        check(not stat.S_ISLNK(dst.st_mode), f"symlink directory refused in working tree: {cur_rel}")
        if not stat.S_ISDIR(dst.st_mode):
            return False
        verified_dirs.add(cur_rel)
    try:
        st = os.lstat(root / rel)
    except FileNotFoundError:
        return False
    check(not stat.S_ISLNK(st.st_mode), f"symlink refused in working tree: {rel}")
    check(stat.S_ISREG(st.st_mode), f"non-regular file refused in working tree: {rel}")
    return True


def cmd_scan(root: Path = REPO_ROOT) -> int:
    """Scan carried working-tree files (tracked in the index plus included docs/) for private text."""
    raw = run_cmd(["git", "-C", str(root), "ls-files", "-z"], text=False).stdout
    tracked_files = {rec.decode("utf-8") for rec in raw.split(b"\x00") if rec}

    base_carried_indexed = {p for p in tracked_files if is_carried(p)}
    verified_dirs: set[str] = set()
    base_carried = {
        p for p in sorted(base_carried_indexed) if _check_working_tree_file(root, p, verified_dirs)
    }

    rs_contents = {
        p: read_reg(root / p).decode("utf-8", "replace")
        for p in sorted(base_carried)
        if p.endswith(".rs")
    }
    extra_docs = resolve_includes(rs_contents, tracked_files, base_carried_indexed, [])
    needed_docs = {
        p
        for p in sorted(extra_docs - base_carried)
        if _check_working_tree_file(root, p, verified_dirs)
    }
    carried_files = base_carried | needed_docs

    scanned = scan_private_text(root, carried_files)
    print(f"ok   private-text scan clean ({scanned} files)")
    return 0


# --- verify command ------------------------------------------------------------------------------


def _fold_archive_path(norm: str) -> str:
    """Canonical key for macOS case- and Unicode-normalization-insensitive collision checks."""
    return unicodedata.normalize("NFC", unicodedata.normalize("NFD", norm).casefold())


def _safe_unpack_stream(raw_fh, archive_label: str, scratch: Path) -> Path:
    """Validate an untrusted .tar.gz stream completely before unpacking into empty scratch."""
    # Pass 1: validate every member before writing anything to scratch.
    top_dir: str | None = None
    seen_folded: dict[str, str] = {}
    folded_files: dict[str, str] = {}
    validated: list[tuple[str, str, bytes, int]] = []
    total_bytes = 0
    with tarfile.open(fileobj=raw_fh, mode="r|gz") as tf:
        for m in tf:
            check(
                len(validated) < MAX_ARCHIVE_MEMBERS,
                f"archive exceeds maximum member count ({MAX_ARCHIVE_MEMBERS}): {archive_label}",
            )
            check(
                m.isreg() or m.isdir(),
                f"link or special entry refused in archive: {m.name!r} (type={m.type!r})",
            )
            norm = safe_tar_relpath(m.name, m.isdir(), archive_label)
            folded = _fold_archive_path(norm)
            prev = seen_folded.get(folded)
            if prev is not None:
                if prev == norm:
                    raise AppSourceError(f"duplicate archive entry: {norm}")
                raise AppSourceError(
                    f"archive entries collide under case/Unicode folding: {prev!r} and {norm!r}"
                )
            seen_folded[folded] = norm
            parts = norm.split("/")
            if top_dir is None:
                top_dir = parts[0]
            else:
                check(parts[0] == top_dir, f"more than one top directory in archive: {top_dir!r} and {parts[0]!r}")
            if len(parts) == 1:
                check(m.isdir(), f"top-level entry must be a directory: {norm}")
            if m.isdir():
                check(m.size >= 0, f"negative size in archive: {norm}")
            else:
                check(m.size >= 0, f"negative size in archive: {norm}")
                check(
                    m.size <= MAX_ARCHIVE_MEMBER_BYTES,
                    f"archive member exceeds {MAX_ARCHIVE_MEMBER_BYTES} bytes: {norm} ({m.size})",
                )
                total_bytes += m.size
                check(
                    total_bytes <= MAX_ARCHIVE_TOTAL_BYTES,
                    f"archive total unpacked size exceeds {MAX_ARCHIVE_TOTAL_BYTES} bytes: {archive_label}",
                )
                folded_files[folded] = norm
            validated.append((m.name, norm, m.type, m.size))
    check(bool(validated) and top_dir is not None, f"empty archive: {archive_label}")

    checked_parents: set[str] = set()
    for folded_entry, orig_entry in seen_folded.items():
        parent = posixpath.dirname(folded_entry)
        while parent and parent not in checked_parents:
            if parent in folded_files:
                raise AppSourceError(
                    f"path conflict between file and directory: {folded_files[parent]!r} is a parent of {orig_entry!r}"
                )
            checked_parents.add(parent)
            parent = posixpath.dirname(parent)

    # Pass 2: rewind the same file object and unpack only the exact members validated in pass 1.
    raw_fh.seek(0)
    scratch.mkdir(parents=True, mode=0o755, exist_ok=True)
    scratch_real = scratch.resolve()
    seen_count = 0
    with tarfile.open(fileobj=raw_fh, mode="r|gz") as tf:
        for m in tf:
            check(
                seen_count < len(validated),
                f"archive changed between passes: unexpected extra member {m.name!r}",
            )
            exp_raw, norm, exp_type, exp_size = validated[seen_count]
            seen_count += 1
            check(
                (m.name, m.type, m.size) == (exp_raw, exp_type, exp_size),
                f"archive changed between passes at member {seen_count}: "
                f"expected {(exp_raw, exp_type, exp_size)!r}, got {(m.name, m.type, m.size)!r}",
            )
            dest = scratch / norm
            if m.isdir():
                dest.mkdir(parents=True, mode=0o755, exist_ok=True)
            else:
                dest.parent.mkdir(parents=True, mode=0o755, exist_ok=True)
                check(dest.parent.resolve().is_relative_to(scratch_real), f"escaped scratch dir: {norm}")
                fh = tf.extractfile(m)
                check(fh is not None, f"cannot read archive member: {norm}")
                mode = 0o755 if (m.mode & 0o111) else 0o644
                fd = os.open(dest, os.O_WRONLY | os.O_CREAT | os.O_EXCL | NOFOLLOW, mode)
                total = 0
                with os.fdopen(fd, "wb") as wfh:
                    while chunk := fh.read(CHUNK_SIZE):
                        total += len(chunk)
                        check(total <= exp_size, f"archive member exceeded declared size: {norm}")
                        wfh.write(chunk)
                    os.fchmod(wfh.fileno(), mode)
                check(total == exp_size, f"truncated archive member: {norm}")
    check(
        seen_count == len(validated),
        f"archive changed between passes: expected {len(validated)} members, got {seen_count}",
    )
    return scratch / top_dir


def safe_unpack_archive(archive: Path, scratch: Path) -> Path:
    """Validate an untrusted .tar.gz completely before unpacking plain files/dirs into empty scratch."""
    check(not scratch.is_symlink(), f"scratch dir must not be a symlink: {scratch}")
    if scratch.exists():
        check(scratch.is_dir(), f"scratch path is not a directory: {scratch}")
        check(not any(scratch.iterdir()), f"scratch dir must be empty: {scratch}")
    try:
        fd = open_reg_ro(archive)
    except OSError as exc:
        raise AppSourceError(f"cannot open archive {archive}: {exc}") from exc
    with os.fdopen(fd, "rb") as raw_fh:
        return _safe_unpack_stream(raw_fh, str(archive), scratch)


def verify_cargo_and_toolchain(root_dir: Path, checkout_root: Path) -> None:
    """Verify archive .cargo/config.toml [target.*] and rust-toolchain.toml match checkout."""
    commit_note = "the archive must be verified from a checkout of its own commit"
    arc_cfg_p = root_dir / ".cargo/config.toml"
    check(arc_cfg_p.is_file() and not arc_cfg_p.is_symlink(), "missing required file: .cargo/config.toml")
    cfg_data = tomllib.loads(read_reg(arc_cfg_p).decode("utf-8"))
    check(
        set(cfg_data) <= {"target", "source"},
        f".cargo/config.toml has unexpected top-level sections: {sorted(set(cfg_data) - {'target', 'source'})}",
    )
    for tname, tcfg in cfg_data.get("target", {}).items():
        bad = sorted(tcfg) if isinstance(tcfg, dict) else tcfg
        check(
            isinstance(tcfg, dict) and set(tcfg) <= {"linker", "rustflags"},
            f".cargo/config.toml [target.{tname}] has disallowed keys: {bad}",
        )
    check(
        cfg_data.get("source", {}).get("crates-io", {}).get("replace-with") == "vendored-sources"
        and cfg_data.get("source", {}).get("vendored-sources", {}).get("directory") == "vendor",
        ".cargo/config.toml missing vendored-sources config",
    )
    checkout_cfg_data = tomllib.loads(read_reg(checkout_root / ".cargo/config.toml").decode("utf-8"))
    check(
        cfg_data.get("target", {}) == checkout_cfg_data.get("target", {}),
        f".cargo/config.toml [target.*] differs from this checkout's .cargo/config.toml ({commit_note})",
    )

    for entry in sorted(root_dir.iterdir(), key=lambda p: p.name):
        if entry.name != "rust-toolchain.toml" and entry.name.casefold().startswith("rust-toolchain"):
            raise AppSourceError(
                f"unexpected toolchain file at archive top: {entry.name!r} ({commit_note})"
            )
    arc_tc_p = root_dir / "rust-toolchain.toml"
    check(
        arc_tc_p.is_file() and not arc_tc_p.is_symlink(),
        f"missing rust-toolchain.toml ({commit_note})",
    )
    check(
        read_reg(arc_tc_p) == read_reg(checkout_root / "rust-toolchain.toml"),
        f"rust-toolchain.toml differs from this checkout's rust-toolchain.toml ({commit_note})",
    )


def parse_shipped_crates(path: Path) -> list[tuple[str, list[str], list[str]]]:
    """Parse scripts/shipped-crates.tsv into [(target, [crates], [crate/feat...])] grouped by target."""
    text = read_reg(path).decode("utf-8")
    targets_order: list[str] = []
    by_target: dict[str, tuple[list[str], list[str]]] = {}
    for lineno, raw in enumerate(text.splitlines(), 1):
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        cols = raw.rstrip("\r\n").split("\t")
        check(len(cols) == 4, f"{path}:{lineno}: expected 4 tab-separated columns, got {len(cols)}")
        target, crate, feats_s, _note = (c.strip() for c in cols)
        check(bool(target) and bool(crate) and bool(feats_s), f"{path}:{lineno}: empty required field")
        if target not in by_target:
            targets_order.append(target)
            by_target[target] = ([], [])
        crates, feats = by_target[target]
        if crate not in crates:
            crates.append(crate)
        if feats_s != "-":
            for feat in re.split(r"[,\s]+", feats_s):
                if not feat:
                    continue
                spec = feat if "/" in feat else f"{crate}/{feat}"
                if spec not in feats:
                    feats.append(spec)
    check(bool(targets_order), f"{path}: no shipped crate rows found")
    return [(t, by_target[t][0], by_target[t][1]) for t in targets_order]


def build_sandbox_profile(deny_paths: list[Path]) -> str:
    """Create a macOS sandbox-exec profile denying network and all listed subpaths."""
    unique: list[str] = []
    seen: set[str] = set()
    for p in deny_paths:
        for cand in (os.path.abspath(str(p)), str(p.resolve())):
            norm = cand.rstrip("/")
            check(bool(norm), f"refusing to deny filesystem root: {p}")
            if norm not in seen:
                seen.add(norm)
                unique.append(norm)
    subpaths = "".join(
        f'    (subpath "{s.replace(chr(92), chr(92) * 2).replace(chr(34), chr(92) + chr(34))}")\n'
        for s in unique
    )
    return f"(version 1)\n(allow default)\n(deny network*)\n(deny file-read* file-write*\n{subpaths})\n"


def _verify_sandbox_denies_checkout(profile_path: Path, checkout_root: Path) -> None:
    target = checkout_root / "Cargo.toml"
    check(target.is_file(), f"sandbox proof requires {target} to exist")
    p = subprocess.run(
        ["/usr/bin/sandbox-exec", "-f", str(profile_path), "/bin/cat", str(target)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    check(
        p.returncode != 0,
        f"sandbox self-check FAILED: sandboxed process could read {target}",
    )


def _run_verified_build(
    root_dir: Path,
    scratch: Path,
    deny_args: list[str],
    target_dir_arg: str | None,
    checkout_root: Path,
) -> None:
    tsv = root_dir / "scripts/shipped-crates.tsv"
    check(tsv.is_file() and not tsv.is_symlink(), f"archive missing {tsv.relative_to(root_dir)}")
    groups = parse_shipped_crates(tsv)

    mingw_bin = run_cmd([str(checkout_root / "engine/install-llvm-mingw.sh"), "--verify"]).stdout.strip()
    check(Path(mingw_bin).is_dir(), f"llvm-mingw bin dir missing: {mingw_bin}")

    git_common = run_cmd(["git", "-C", str(checkout_root), "rev-parse", "--git-common-dir"]).stdout.strip()
    git_common_parent = (checkout_root / git_common).resolve().parent

    deny_paths = [
        checkout_root,
        git_common_parent,
        Path.home() / ".cargo/registry",
        Path.home() / ".cargo/git",
        *(Path(os.path.abspath(os.path.expanduser(d))) for d in deny_args),
    ]
    profile_path = scratch / ".sandbox.sb"
    write_reg_atomic(profile_path, build_sandbox_profile(deny_paths).encode("utf-8"))
    _verify_sandbox_denies_checkout(profile_path, checkout_root)
    print("ok   sandbox proof: reading checkout Cargo.toml denied")

    cargo_bin = find_cargo()
    cargo_home = scratch / ".cargo-home"
    cargo_home.mkdir(mode=0o700, exist_ok=True)
    tmp_dir = scratch / ".tmp"
    tmp_dir.mkdir(mode=0o700, exist_ok=True)
    target_dir = (
        Path(os.path.abspath(os.path.expanduser(target_dir_arg)))
        if target_dir_arg
        else (scratch / "target")
    )
    target_dir.mkdir(parents=True, mode=0o755, exist_ok=True)

    # llvm-mingw last: its x86_64-w64-mingw32-gcc has no libgcc and would shadow Homebrew's in the -gnu links.
    path_parts = [str(Path(cargo_bin).parent), "/opt/homebrew/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin", mingw_bin]
    env = _clean_cargo_env(
        {
            "CARGO_HOME": str(cargo_home),
            "CARGO_TARGET_DIR": str(target_dir),
            "TMPDIR": str(tmp_dir),
            "PATH": ":".join(dict.fromkeys(path_parts)),
            "LC_ALL": "C",
        }
    )

    for target, crates, feats in groups:
        cmd = [
            "/usr/bin/sandbox-exec",
            "-f",
            str(profile_path),
            cargo_bin,
            "build",
            "--profile",
            "gate",
            "--offline",
            "--locked",
            "--target",
            target,
        ]
        for c in crates:
            cmd.extend(["-p", c])
        for f in feats:
            cmd.extend(["--features", f])

        log_path = scratch / f"build-{target}.log"
        t0 = time.monotonic()
        with open(log_path, "wb") as log_fh:
            proc = subprocess.run(cmd, cwd=root_dir, env=env, stdout=log_fh, stderr=subprocess.STDOUT)
        secs = time.monotonic() - t0
        if proc.returncode != 0:
            tail = log_path.read_text(encoding="utf-8", errors="replace").splitlines()[-30:]
            sys.stderr.write(f"FAIL {target}: {len(crates)} crates failed in {secs:.1f}s ({log_path})\n")
            for line in tail:
                sys.stderr.write(f"  {line}\n")
            raise AppSourceError(f"build failed for target {target} (exit {proc.returncode})")
        print(f"ok   {target}: {len(crates)} crates in {secs:.1f}s ({log_path})")


def _read_archive_crate_version(root_dir: Path) -> str | None:
    app_toml_path = root_dir / "crates/vmmate/Cargo.toml"
    if not app_toml_path.is_file():
        return None
    app_toml = tomllib.loads(read_reg(app_toml_path).decode("utf-8"))
    pkg_ver = app_toml.get("package", {}).get("version")
    if isinstance(pkg_ver, dict) and pkg_ver.get("workspace") is True:
        ws_toml = tomllib.loads(read_reg(root_dir / "Cargo.toml").decode("utf-8"))
        pkg_ver = ws_toml.get("workspace", {}).get("package", {}).get("version")
    check(isinstance(pkg_ver, str) and bool(pkg_ver), "crates/vmmate/Cargo.toml: missing version")
    return pkg_ver


def cmd_verify(
    archive_arg: str,
    scratch_arg: str,
    *,
    do_build: bool = False,
    deny_args: list[str] | None = None,
    target_dir_arg: str | None = None,
    root: Path = REPO_ROOT,
) -> int:
    archive = Path(os.path.abspath(os.path.expanduser(archive_arg)))
    scratch = Path(os.path.abspath(os.path.expanduser(scratch_arg)))
    root_dir = safe_unpack_archive(archive, scratch)

    # 1. Verify SHA256SUMS covers every file present and every digest matches.
    sums_path = root_dir / "SHA256SUMS"
    check(sums_path.is_file() and not sums_path.is_symlink(), "archive missing SHA256SUMS")
    expected_sums: dict[str, str] = {}
    for lineno, line in enumerate(read_reg(sums_path).decode("utf-8").splitlines(), 1):
        m = SHA_LINE_RE.fullmatch(line)
        check(m is not None, f"SHA256SUMS:{lineno}: malformed line: {line!r}")
        digest, rel = m.group(1), safe_tar_relpath(m.group(2), False, f"SHA256SUMS:{lineno}")
        check(rel != "SHA256SUMS" and rel not in expected_sums, f"SHA256SUMS:{lineno}: bad/duplicate {rel!r}")
        expected_sums[rel] = digest

    actual_files: set[str] = set()
    for dirpath, dirnames, filenames in os.walk(root_dir, followlinks=False):
        dp = Path(dirpath)
        for dn in dirnames:
            check(not (dp / dn).is_symlink(), f"symlink directory found: {dp / dn}")
        for fn in filenames:
            fp = dp / fn
            check(not fp.is_symlink() and fp.is_file(), f"non-regular file found: {fp}")
            actual_files.add(fp.relative_to(root_dir).as_posix())
    actual_non_sums = actual_files - {"SHA256SUMS"}
    if actual_non_sums != set(expected_sums):
        missing = sorted(set(expected_sums) - actual_non_sums)
        extra = sorted(actual_non_sums - set(expected_sums))
        raise AppSourceError(f"SHA256SUMS file-set mismatch: missing={missing[:5]}, extra={extra[:5]}")
    for rel, want in expected_sums.items():
        got = sha256_file(root_dir / rel)
        check(got == want, f"SHA256SUMS mismatch for {rel}: {got} != {want}")
    print(f"ok   SHA256SUMS verified ({len(expected_sums)} files)")

    # 2. Check no NOT_CARRIED entries (and only allowed docs/ files) are present.
    top_present = {p.name for p in root_dir.iterdir()}
    for name in sorted(top_present):
        if name == "docs":
            continue
        check(not is_not_carried_top(name), f"NOT_CARRIED entry present in archive: {name}")
        check(name in CARRIED or name in ARCHIVE_TOP_GENERATED, f"unexpected top-level entry in archive: {name}")

    for rel in sorted(NOT_CARRIED_FILES):
        if rel in actual_non_sums or (root_dir / rel).exists():
            raise AppSourceError(f"NOT_CARRIED_FILES entry present in archive: {rel}")
    for pfx in NOT_CARRIED_PREFIXES:
        bad_prefixed = [rel for rel in sorted(actual_non_sums) if rel.startswith(pfx)]
        if bad_prefixed:
            raise AppSourceError(f"NOT_CARRIED_PREFIXES entry present in archive: {bad_prefixed[0]}")
        if (root_dir / pfx.rstrip("/")).exists():
            raise AppSourceError(f"NOT_CARRIED_PREFIXES directory present in archive: {pfx}")

    rs_contents = {
        rel: read_reg(root_dir / rel).decode("utf-8", "replace")
        for rel in actual_non_sums
        if rel.endswith(".rs") and not rel.startswith("vendor/")
    }
    needed_docs = resolve_includes(rs_contents, actual_non_sums, actual_non_sums, [])
    for rel in sorted(actual_non_sums):
        if rel.startswith("docs/") and not is_carried_doc(rel) and rel not in needed_docs:
            raise AppSourceError(f"non-carried docs file present in archive: {rel}")
    print("ok   no NOT_CARRIED files present")

    # 2b. Scan unpacked carried files for private text.
    scan_private_text(root_dir, actual_non_sums)
    print("ok   private-text scan clean")

    # 3. Verify sources/ against this checkout's pins (never running archive code).
    pinset = pins(root)
    expected_sources: set[str] = {"sources/SOURCES.tsv", f"sources/{pinset.ffmpeg_asc_name}"}
    for pin in pinset.all_tarballs():
        rel = pin.archive_rel
        expected_sources.add(rel)
        fp = root_dir / rel
        check(fp.is_file(), f"missing bundled source: {rel}")
        check(sha256_file(fp) == pin.sha256, f"bundled source SHA-256 mismatch: {rel}")
    check_moltenvk_revisions(root_dir / pinset.moltenvk_main().archive_rel, pinset.moltenvk)
    verify_ffmpeg_sig(
        root_dir / f"sources/{pinset.ffmpeg.filename}",
        root_dir / f"sources/{pinset.ffmpeg_asc_name}",
        root / "engine/media/ffmpeg/ffmpeg-release-key.asc",
        pinset.ffmpeg_key_fpr,
    )
    for pin in pinset.deps:
        if pin.recipe == "bottle":
            rel = f"sources/recipes/{pin.name}.rb"
            expected_sources.add(rel)
            fp = root_dir / rel
            check(fp.is_file(), f"missing bottle recipe: {rel}")
            check_bottle_recipe(pin.name, pin.sha256, read_reg(fp, 1 << 20).decode("utf-8"))
    actual_sources = {rel for rel in actual_non_sums if rel.startswith("sources/")}
    check(
        actual_sources == expected_sources,
        f"sources/ file-set mismatch: extra={sorted(actual_sources - expected_sources)}, "
        f"missing={sorted(expected_sources - actual_sources)}",
    )
    check(
        read_reg(root_dir / "sources/SOURCES.tsv").decode("utf-8") == render_sources_tsv(pinset),
        "sources/SOURCES.tsv does not match this checkout's pins",
    )
    print(f"ok   sources/ verified against checkout pins ({len(pinset.all_tarballs())} tarballs + recipes)")

    # 4. Structural checks: SOURCE metadata & left-out list, version/top-folder match,
    #    legal/design files, entitlements, scripts, engine patches, workspace members, LICENSE files.
    source_path = root_dir / "SOURCE"
    check(source_path.is_file(), "missing required file: SOURCE")
    source_meta = parse_source_file(read_reg(source_path).decode("utf-8"))
    left_out = source_meta.left_out
    if left_out:
        print("note left out: " + ", ".join(left_out))

    expected_top = f"vmmate-{source_meta.version}-source"
    check(
        root_dir.name == expected_top,
        f"archive top directory {root_dir.name!r} does not match SOURCE version {source_meta.version!r} "
        f"(expected {expected_top!r})",
    )
    archive_crate_version = _read_archive_crate_version(root_dir)
    if source_meta.crate_version is not None:
        if archive_crate_version is not None:
            check(
                source_meta.crate_version == archive_crate_version,
                f"SOURCE crate version {source_meta.crate_version!r} does not match "
                f"crates/vmmate/Cargo.toml version {archive_crate_version!r}",
            )
        elif not is_excluded("crates/vmmate/Cargo.toml", left_out):
            raise AppSourceError("SOURCE has 'crate version:' but archive is missing crates/vmmate/Cargo.toml")
    elif archive_crate_version is not None:
        check(
            source_meta.version == archive_crate_version,
            f"SOURCE version {source_meta.version!r} does not match "
            f"crates/vmmate/Cargo.toml version {archive_crate_version!r}",
        )
    elif not is_excluded("crates/vmmate/Cargo.toml", left_out):
        raise AppSourceError("missing required file: crates/vmmate/Cargo.toml (not listed in SOURCE as left out)")

    required_files = [
        "SOURCE",
        "BUILDING.md",
        "LICENSE",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        "engine/arm64/loader-entitlements.plist",
        "crates/vmmate/release-entitlements.plist",
        "scripts/package.sh",
        "engine/build-arm64.sh",
    ]
    for rf in required_files:
        check((root_dir / rf).is_file(), f"missing required file: {rf}")
    for rf in ("NOTICE", "LICENSING.md"):
        if not is_excluded(rf, left_out):
            check((root_dir / rf).is_file(), f"missing required file: {rf} (not listed in SOURCE as left out)")
    for rdir in ("docs/licensing", "licenses", "docs/designs/branding-v1/src"):
        if not is_excluded(rdir, left_out):
            check(
                (root_dir / rdir).is_dir() and any(rel.startswith(rdir + "/") for rel in actual_non_sums),
                f"missing required directory: {rdir}/ (not listed in SOURCE as left out)",
            )
    patches_dir = root_dir / "engine/patches"
    check(patches_dir.is_dir() and any(patches_dir.glob("*.patch")), "missing engine/patches/*.patch")
    check((root_dir / "vendor").is_dir(), "missing vendor/ directory")
    verify_cargo_and_toolchain(root_dir, root)

    ws_data = tomllib.loads(read_reg(root_dir / "Cargo.toml").decode("utf-8"))
    ws_lic_file = ws_data.get("workspace", {}).get("package", {}).get("license-file")
    if isinstance(ws_lic_file, str):
        check((root_dir / ws_lic_file).is_file(), f"missing workspace license-file: {ws_lic_file}")
    members = ws_data.get("workspace", {}).get("members", [])
    check(isinstance(members, list) and len(members) > 0, "Cargo.toml has no workspace members")
    for member in members:
        m_toml_path = root_dir / member / "Cargo.toml"
        check(m_toml_path.is_file(), f"missing workspace member Cargo.toml: {member}/Cargo.toml")
        m_data = tomllib.loads(read_reg(m_toml_path).decode("utf-8"))
        pkg = m_data.get("package", {})
        lf = pkg.get("license-file")
        if isinstance(lf, str):
            check((root_dir / member / lf).is_file(), f"missing license-file for {member}: {lf}")
        lic = pkg.get("license")
        if isinstance(lic, str) and "LGPL" in lic:
            check((root_dir / member / "LICENSE").is_file(), f"missing LICENSE for LGPL crate {member}")
    print(f"ok   structure & {len(members)} workspace members verified")

    if do_build:
        _run_verified_build(root_dir, scratch, deny_args or [], target_dir_arg, root)
    else:
        print("note nothing built (pass --build only for an archive you made)")
    return 0


# --- Self-test (fast, no network, no cargo) ------------------------------------------------------


def _make_raw_targz(path: Path, entries: list[tuple[str, bytes, bytes]]) -> None:
    """Create a raw .tar.gz with arbitrary (possibly hostile) entries: (name, type, data_or_link)."""
    with gzip.GzipFile(path, mode="wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w|") as tf:
            for name, typ, payload in entries:
                ti = tarfile.TarInfo(name=name)
                ti.type = typ
                ti.mode = 0o755 if typ == tarfile.DIRTYPE else 0o644
                if typ in (tarfile.SYMTYPE, tarfile.LNKTYPE):
                    ti.linkname = payload.decode("utf-8")
                    ti.size = 0
                    tf.addfile(ti)
                elif typ == tarfile.REGTYPE:
                    ti.size = len(payload)
                    tf.addfile(ti, fileobj=_BytesReader(payload))
                else:
                    ti.size = 0
                    tf.addfile(ti)


def _expect_fail(fn, substr: str, label: str) -> None:
    try:
        fn()
    except AppSourceError as exc:
        if substr not in str(exc):
            raise AssertionError(f"{label}: expected {substr!r} in error {str(exc)!r}") from exc
        return
    raise AssertionError(f"{label}: expected AppSourceError containing {substr!r}, but succeeded")


def self_test(root: Path = REPO_ROOT) -> int:
    t0 = time.monotonic()

    # 1. Real checkout pins() consistency + recipe checker.
    real_pins = pins(root)
    assert len(real_pins.deps) == 10, f"expected 10 dep pins, got {len(real_pins.deps)}"
    assert len(real_pins.moltenvk) == 8, f"expected 8 moltenvk pins, got {len(real_pins.moltenvk)}"
    assert len(real_pins.parts) == 2, f"expected 2 resource-part pins, got {len(real_pins.parts)}"
    assert len(real_pins.all_tarballs()) == 22, f"expected 22 tarballs, got {len(real_pins.all_tarballs())}"
    icu_pin = real_pins.parts[0]
    assert icu_pin.name == "icu4c" and icu_pin.version == "78.3"
    assert icu_pin.filename == "icu4c-78.3-sources.tgz"
    assert icu_pin.archive_rel == "sources/icu4c-78.3-sources.tgz"
    assert icu_pin.sha256 == "3a2e7a47604ba702f345878308e6fefeca612ee895cf4a5f222e7955fabfe0c0"
    check_bottle_recipe("demo", real_pins.deps[0].sha256, f'sha256 "{real_pins.deps[0].sha256}"\n# patch comment\n')
    _expect_fail(
        lambda: check_bottle_recipe("demo", real_pins.deps[0].sha256, 'sha256 "0000"\n'),
        "does not contain pinned",
        "recipe missing sha256",
    )
    _expect_fail(
        lambda: check_bottle_recipe(
            "demo", real_pins.deps[0].sha256, f'sha256 "{real_pins.deps[0].sha256}"\n  patch do\n  end\n'
        ),
        "patch",
        "recipe with patch stanza",
    )

    # 2. Every top-level entry of HEAD classified; unknown top-level entry refused.
    head_tops = run_cmd(["git", "-C", str(root), "ls-tree", "--name-only", "HEAD"]).stdout.splitlines()
    classify_top_level(head_tops)
    _expect_fail(
        lambda: classify_top_level(["Cargo.toml", "unclassified-dir"]),
        "unclassified-dir",
        "unclassified top-level entry",
    )

    # 3. Every include in HEAD resolves cleanly; also test CARGO_MANIFEST_DIR and failures.
    head_commit = run_cmd(["git", "-C", str(root), "rev-parse", "--verify", "HEAD^{commit}"]).stdout.strip()
    ls_entries = _git_ls_tree(root, head_commit)
    tracked = set(ls_entries)
    carried_head = {p for p in tracked if is_carried(p)}
    assert is_carried("Cargo.toml") and is_carried("packaging/agents/catalog.toml")
    assert is_carried("docs/licensing/provenance.md") and is_carried("docs/designs/branding-v1/src/a-mate-window.svg")
    assert not is_carried("PLAN.md") and not is_carried("docs/compat/report.md")
    for p in sorted(NOT_CARRIED_FILES):
        assert not is_carried(p), f"is_carried must be False for {p}"
        assert p not in carried_head, f"NOT_CARRIED_FILES entry leaked into carried_head: {p}"
    if "KNOWLEDGE.md" in tracked:
        assert "packaging/agents/PLAN.md" in tracked, "packaging/agents/PLAN.md not tracked in HEAD"
    for pfx in NOT_CARRIED_PREFIXES:
        assert not is_carried(pfx + "words.txt"), f"is_carried must be False under {pfx}"
        assert not is_carried(pfx + "sub/list.txt"), f"is_carried must be False under {pfx}"
        assert not any(p.startswith(pfx) for p in carried_head), f"NOT_CARRIED_PREFIXES leaked: {pfx}"
    assert is_carried("scripts/package.sh") and is_carried("scripts/public-export-other.py")
    with tempfile.TemporaryDirectory(prefix="app-src-st.") as tmp_s:
        tmp = Path(tmp_s)
        rs_wanted = {p for p in carried_head if p.endswith(".rs")}
        rs_stage = tmp / "rs"
        rs_stage.mkdir()
        _extract_git_archive(root, head_commit, rs_stage, rs_wanted)
        rs_map = {p: read_reg(rs_stage / p).decode("utf-8", "replace") for p in rs_wanted}
        docs_found = resolve_includes(rs_map, tracked, carried_head, [])
        assert all(d.startswith("docs/") for d in docs_found) and len(docs_found) > 0, "expected docs/ includes"

        # Synthetic CARGO_MANIFEST_DIR include, non-carried include, NOT_CARRIED_FILES/PREFIXES include, and --exclude conflict.
        syn_tracked = {"Cargo.toml", "crates/a/Cargo.toml", "crates/a/src/lib.rs", "docs/x.txt", "reports/r.txt"}
        syn_carried = {"Cargo.toml", "crates/a/Cargo.toml", "crates/a/src/lib.rs"}
        syn_rs = {
            "crates/a/src/lib.rs": (
                'const S: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/x.txt"));'
            ),
        }
        assert resolve_includes(syn_rs, syn_tracked, syn_carried, []) == {"docs/x.txt"}
        _expect_fail(
            lambda: resolve_includes(syn_rs, syn_tracked, syn_carried, ["docs/x.txt"]),
            "crates/a/src/lib.rs",
            "excluded include reports including file",
        )
        bad_rs = {"crates/a/src/lib.rs": 'const R: &str = include_str!("../../../reports/r.txt");'}
        _expect_fail(
            lambda: resolve_includes(bad_rs, syn_tracked, syn_carried, []),
            "reports/r.txt",
            "non-carried include refused",
        )
        for ncf in sorted(NOT_CARRIED_FILES):
            bad_ncf_rs = {"crates/a/src/lib.rs": f'const P: &str = include_str!("../../../{ncf}");'}
            _expect_fail(
                lambda m=bad_ncf_rs: resolve_includes(m, syn_tracked | NOT_CARRIED_FILES, syn_carried, []),
                ncf,
                f"NOT_CARRIED_FILES include refused ({ncf})",
            )
        bad_ncp_file = "scripts/public-export/words.txt"
        bad_ncp_rs = {"crates/a/src/lib.rs": f'const P: &str = include_str!("../../../{bad_ncp_file}");'}
        _expect_fail(
            lambda: resolve_includes(bad_ncp_rs, syn_tracked | {bad_ncp_file}, syn_carried, []),
            bad_ncp_file,
            "NOT_CARRIED_PREFIXES direct include refused",
        )
        bad_ncp_macro_rs = {
            "crates/a/src/lib.rs": 'macro_rules! m { ($n:expr) => { include_str!(concat!("../../../scripts/public-export/w-", $n, ".txt")) }; }',
        }
        _expect_fail(
            lambda: resolve_includes(bad_ncp_macro_rs, syn_tracked, syn_carried, []),
            "scripts/public-export",
            "NOT_CARRIED_PREFIXES macro include prefix refused",
        )
        saved_ncf = globals()["NOT_CARRIED_FILES"]
        try:
            globals()["NOT_CARRIED_FILES"] = saved_ncf | {"docs/x.txt"}
            _expect_fail(
                lambda: resolve_includes(syn_rs, syn_tracked, syn_carried, []),
                "docs/x.txt",
                "docs/ entry in NOT_CARRIED_FILES not pulled back in by resolve_includes",
            )
        finally:
            globals()["NOT_CARRIED_FILES"] = saved_ncf

        # 4. Hostile archives refused before unpacking anything into scratch.
        hostile_cases = [
            ("abs.tar.gz", [("/etc/passwd", tarfile.REGTYPE, b"x")], "absolute path"),
            ("dotdot.tar.gz", [("v/../../escaped", tarfile.REGTYPE, b"x")], "unsafe path component"),
            ("sym.tar.gz", [("v/link", tarfile.SYMTYPE, b"/etc/passwd")], "link or special"),
            ("lnk.tar.gz", [("v/f", tarfile.REGTYPE, b"a"), ("v/h", tarfile.LNKTYPE, b"v/f")], "link or special"),
            ("fifo.tar.gz", [("v/p", tarfile.FIFOTYPE, b"")], "link or special"),
            ("dup.tar.gz", [("v/f", tarfile.REGTYPE, b"a"), ("v/f", tarfile.REGTYPE, b"b")], "duplicate"),
            ("twotop.tar.gz", [("a/f", tarfile.REGTYPE, b"1"), ("b/f", tarfile.REGTYPE, b"2")], "more than one top"),
            (
                "case.tar.gz",
                [("v", tarfile.DIRTYPE, b""), ("v/Foo", tarfile.REGTYPE, b"a"), ("v/foo", tarfile.REGTYPE, b"b")],
                "case/Unicode folding",
            ),
            (
                "unicode.tar.gz",
                [
                    ("v", tarfile.DIRTYPE, b""),
                    ("v/caf\u00e9", tarfile.REGTYPE, b"a"),
                    ("v/cafe\u0301", tarfile.REGTYPE, b"b"),
                ],
                "case/Unicode folding",
            ),
            (
                "file-parent-dir.tar.gz",
                [("v", tarfile.DIRTYPE, b""), ("v/a", tarfile.REGTYPE, b"x"), ("v/a/sub", tarfile.DIRTYPE, b"")],
                "path conflict between file and directory",
            ),
            (
                "file-parent-file.tar.gz",
                [("v", tarfile.DIRTYPE, b""), ("v/a", tarfile.REGTYPE, b"x"), ("v/a/b", tarfile.REGTYPE, b"y")],
                "path conflict between file and directory",
            ),
        ]
        for fname, entries, err_sub in hostile_cases:
            arch = tmp / fname
            sc = tmp / f"sc-{fname}"
            sc.mkdir()
            _make_raw_targz(arch, entries)
            _expect_fail(lambda a=arch, s=sc: safe_unpack_archive(a, s), err_sub, f"hostile {fname}")
            assert not any(sc.iterdir()), f"hostile archive {fname} wrote into scratch dir!"
        nonempty = tmp / "nonempty"
        nonempty.mkdir()
        (nonempty / "x").write_text("x", encoding="utf-8")
        _expect_fail(
            lambda: safe_unpack_archive(tmp / "abs.tar.gz", nonempty),
            "must be empty",
            "non-empty scratch dir",
        )
        # Symlink archive refused by open_reg_ro (O_NOFOLLOW).
        good_arch = tmp / "good-small.tar.gz"
        _make_raw_targz(good_arch, [("v", tarfile.DIRTYPE, b""), ("v/a.txt", tarfile.REGTYPE, b"ok")])
        sym_arch = tmp / "sym-arch.tar.gz"
        sym_arch.symlink_to(good_arch)
        sc_sym = tmp / "sc-sym-arch"
        sc_sym.mkdir()
        _expect_fail(lambda: safe_unpack_archive(sym_arch, sc_sym), "cannot open archive", "symlink archive")
        assert not any(sc_sym.iterdir())

        # Pass-2 mutation mismatch refused (same file object rewound between pass 1 and pass 2).
        class _MutatingStream:
            def __init__(self, first: bytes, second: bytes) -> None:
                self._bufs = [first, second]
                self._idx = 0
                self._pos = 0

            def read(self, size: int = -1) -> bytes:
                buf = self._bufs[self._idx]
                if size is None or size < 0:
                    out = buf[self._pos :]
                    self._pos = len(buf)
                    return out
                out = buf[self._pos : self._pos + size]
                self._pos += len(out)
                return out

            def seek(self, offset: int, whence: int = 0) -> int:
                assert offset == 0 and whence == 0
                self._idx = min(self._idx + 1, len(self._bufs) - 1)
                self._pos = 0
                return 0

        alt_name_arch = tmp / "alt-name.tar.gz"
        _make_raw_targz(alt_name_arch, [("v", tarfile.DIRTYPE, b""), ("v/b.txt", tarfile.REGTYPE, b"ok")])
        alt_size_arch = tmp / "alt-size.tar.gz"
        _make_raw_targz(alt_size_arch, [("v", tarfile.DIRTYPE, b""), ("v/a.txt", tarfile.REGTYPE, b"longer")])
        alt_cnt_arch = tmp / "alt-cnt.tar.gz"
        _make_raw_targz(alt_cnt_arch, [("v", tarfile.DIRTYPE, b"")])
        good_bytes = good_arch.read_bytes()
        for lbl, mutated in (
            ("pass2 name change", alt_name_arch.read_bytes()),
            ("pass2 size change", alt_size_arch.read_bytes()),
            ("pass2 count change", alt_cnt_arch.read_bytes()),
        ):
            sc_mut = tmp / f"sc-{lbl.replace(' ', '-')}"
            sc_mut.mkdir()
            _expect_fail(
                lambda b1=good_bytes, b2=mutated, s=sc_mut: _safe_unpack_stream(_MutatingStream(b1, b2), lbl, s),
                "archive changed between passes",
                lbl,
            )

        # Limits (member count, per-member size, total size) enforced in pass 1 before writing scratch.
        lim_cnt = tmp / "lim-cnt.tar.gz"
        _make_raw_targz(
            lim_cnt,
            [
                ("v", tarfile.DIRTYPE, b""),
                ("v/1", tarfile.REGTYPE, b"a"),
                ("v/2", tarfile.REGTYPE, b"b"),
                ("v/3", tarfile.REGTYPE, b"c"),
            ],
        )
        lim_mem = tmp / "lim-mem.tar.gz"
        _make_raw_targz(lim_mem, [("v", tarfile.DIRTYPE, b""), ("v/big", tarfile.REGTYPE, b"x" * 20)])
        lim_tot = tmp / "lim-tot.tar.gz"
        _make_raw_targz(
            lim_tot,
            [("v", tarfile.DIRTYPE, b""), ("v/a", tarfile.REGTYPE, b"x" * 12), ("v/b", tarfile.REGTYPE, b"y" * 12)],
        )
        g = globals()
        saved_limits = (g["MAX_ARCHIVE_MEMBERS"], g["MAX_ARCHIVE_MEMBER_BYTES"], g["MAX_ARCHIVE_TOTAL_BYTES"])
        try:
            g["MAX_ARCHIVE_MEMBERS"] = 3
            sc_lc = tmp / "sc-lim-cnt"
            sc_lc.mkdir()
            _expect_fail(lambda: safe_unpack_archive(lim_cnt, sc_lc), "maximum member count", "member count limit")
            assert not any(sc_lc.iterdir())
            g["MAX_ARCHIVE_MEMBERS"] = saved_limits[0]

            g["MAX_ARCHIVE_MEMBER_BYTES"] = 16
            sc_lm = tmp / "sc-lim-mem"
            sc_lm.mkdir()
            _expect_fail(lambda: safe_unpack_archive(lim_mem, sc_lm), "archive member exceeds", "member size limit")
            assert not any(sc_lm.iterdir())

            g["MAX_ARCHIVE_TOTAL_BYTES"] = 20
            sc_lt = tmp / "sc-lim-tot"
            sc_lt.mkdir()
            _expect_fail(lambda: safe_unpack_archive(lim_tot, sc_lt), "total unpacked size exceeds", "total size limit")
            assert not any(sc_lt.iterdir())
        finally:
            g["MAX_ARCHIVE_MEMBERS"], g["MAX_ARCHIVE_MEMBER_BYTES"], g["MAX_ARCHIVE_TOTAL_BYTES"] = saved_limits

        # 4b. verify_cargo_and_toolchain checks [target.*], rust-toolchain.toml, and extra rust-toolchain files.
        tc_tree = tmp / "tc-tree"
        (tc_tree / ".cargo").mkdir(parents=True)
        real_cfg_text = read_reg(root / ".cargo/config.toml").decode("utf-8")
        real_tc_bytes = read_reg(root / "rust-toolchain.toml")
        (tc_tree / ".cargo/config.toml").write_text(real_cfg_text.rstrip() + "\n" + VENDOR_CONFIG_SNIPPET, encoding="utf-8")
        (tc_tree / "rust-toolchain.toml").write_bytes(real_tc_bytes)
        verify_cargo_and_toolchain(tc_tree, root)

        # Tampered [target.*] refused with commit-match guidance.
        (tc_tree / ".cargo/config.toml").write_text(
            real_cfg_text.replace("i686-w64-mingw32-gcc", "evil-linker", 1).rstrip() + "\n" + VENDOR_CONFIG_SNIPPET,
            encoding="utf-8",
        )
        _expect_fail(
            lambda: verify_cargo_and_toolchain(tc_tree, root),
            "verified from a checkout of its own commit",
            "tampered .cargo/config.toml target",
        )
        (tc_tree / ".cargo/config.toml").write_text(real_cfg_text.rstrip() + "\n" + VENDOR_CONFIG_SNIPPET, encoding="utf-8")

        # Tampered rust-toolchain.toml refused with commit-match guidance.
        (tc_tree / "rust-toolchain.toml").write_bytes(real_tc_bytes + b"\n")
        _expect_fail(
            lambda: verify_cargo_and_toolchain(tc_tree, root),
            "verified from a checkout of its own commit",
            "tampered rust-toolchain.toml",
        )
        (tc_tree / "rust-toolchain.toml").write_bytes(real_tc_bytes)

        # Extra top-level rust-toolchain file refused.
        (tc_tree / "rust-toolchain").write_text("nightly\n", encoding="utf-8")
        _expect_fail(
            lambda: verify_cargo_and_toolchain(tc_tree, root),
            "verified from a checkout of its own commit",
            "extra rust-toolchain file at top",
        )
        (tc_tree / "rust-toolchain").unlink()

        # 5. Exclude file validation & Cargo.toml edit (real Cargo.toml + multi-line Cargo.toml).
        real_cargo = read_reg(root / "Cargo.toml").decode("utf-8")
        edited = edit_cargo_toml_for_exclusions(
            real_cargo,
            {"crates/vmmate-x86", "crates/vmmate-7z"},
            {"vmmate-x86", "vmmate-7z"},
        )
        ed_toml = tomllib.loads(edited)
        assert "crates/vmmate-x86" not in ed_toml["workspace"]["members"]
        assert "crates/vmmate-7z" not in ed_toml["workspace"]["members"]
        assert "crates/vmmate" in ed_toml["workspace"]["members"]
        assert "vmmate-x86" not in ed_toml["profile"]["release"]["package"]
        assert "vmmate-7z" not in ed_toml["profile"]["dev"]["package"]
        assert "vmmate-display" in ed_toml["profile"]["release"]["package"]

        multi_cargo = (
            '[workspace]\nmembers = [\n  "crates/a",\n  "crates/b",\n]\n\n'
            "[profile.release.package.b]\nopt-level = 3\n\n"
            "[profile.release.package.a]\nopt-level = 2\n"
        )
        multi_ed = edit_cargo_toml_for_exclusions(multi_cargo, {"crates/b"}, {"b"})
        multi_parsed = tomllib.loads(multi_ed)
        assert multi_parsed["workspace"]["members"] == ["crates/a"]
        assert list(multi_parsed["profile"]["release"]["package"]) == ["a"]

        ex_ok = tmp / "ex-ok.txt"
        ex_ok.write_text("# comment\ncrates/vmmate-7z/\n", encoding="utf-8")
        assert parse_exclude_file(ex_ok, tracked) == ["crates/vmmate-7z"]
        assert validate_excluded_members(["crates/a", "crates/b"], ["crates/a"]) == {"crates/a"}
        _expect_fail(
            lambda: validate_excluded_members(["crates/a", "crates/b"], ["crates/a/Cargo.toml"]),
            "without excluding the whole crates/a",
            "exclude member Cargo.toml without member dir",
        )
        for bad_txt, sub in [
            ("crates/*\n", "globs"),
            ("../foo\n", "unsafe"),
            ("does/not/exist\n", "does not exist"),
        ]:
            bf = tmp / "ex-bad.txt"
            bf.write_text(bad_txt, encoding="utf-8")
            _expect_fail(lambda f=bf: parse_exclude_file(f, tracked), sub, f"bad exclude {bad_txt!r}")

        # 6. Fake deps.py / notices.tsv / moltenvk-sources.tsv / deps.sha256 mismatches caught by pins().
        fake = tmp / "fake-repo"
        for rel in (
            "engine/arm64/deps.py",
            "engine/deps-sources.tsv",
            "engine/moltenvk-sources.tsv",
            "engine/deps.sha256",
            "engine/notices.tsv",
            "engine/build-v2.sh",
            "engine/media/ffmpeg/build.sh",
            "scripts/resource-parts.tsv",
        ):
            dst = fake / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(read_reg(root / rel))
        assert len(pins(fake).deps) == 10
        assert len(pins(fake).moltenvk) == 8
        assert len(pins(fake).parts) == 2
        deps_src = (fake / "engine/arm64/deps.py").read_text(encoding="utf-8")
        bumped = deps_src.replace('"3.8.14"', '"3.8.15"', 1)
        assert bumped != deps_src
        (fake / "engine/arm64/deps.py").write_text(bumped, encoding="utf-8")
        _expect_fail(lambda: pins(fake), "gnutls", "bottle version bump in deps.py")
        (fake / "engine/arm64/deps.py").write_text(deps_src.replace('"2.15.0"', '"2.15.1"', 1), encoding="utf-8")
        _expect_fail(lambda: pins(fake), "freetype", "freetype version bump in deps.py")
        (fake / "engine/arm64/deps.py").write_text(deps_src, encoding="utf-8")
        notices_src = (fake / "engine/notices.tsv").read_text(encoding="utf-8")
        mvk_row = "lib/wine/aarch64-unix/libMoltenVK.dylib\t"
        bumped_notices = notices_src.replace(
            f"{mvk_row}MoltenVK (arm64 slice of the pinned Gcenx build, engine/deps.sha256)\t1.4.0\t",
            f"{mvk_row}MoltenVK (arm64 slice of the pinned Gcenx build, engine/deps.sha256)\t1.4.1\t",
            1,
        )
        assert bumped_notices != notices_src
        (fake / "engine/notices.tsv").write_text(bumped_notices, encoding="utf-8")
        _expect_fail(lambda: pins(fake), "moltenvk", "moltenvk version mismatch vs notices.tsv")
        (fake / "engine/notices.tsv").write_text(notices_src, encoding="utf-8")

        # MoltenVK dylib-sha256 mismatch against engine/deps.sha256 and missing commits in URLs.
        mvk_tsv_src = (fake / "engine/moltenvk-sources.tsv").read_text(encoding="utf-8")
        deps_sha_src = (fake / "engine/deps.sha256").read_text(encoding="utf-8")
        (fake / "engine/deps.sha256").write_text(
            deps_sha_src.replace(
                "aac02fea75b00aa23fca5af9c19fc0d4b2e0f12dc0f78b3bee57b7b67fa5b61b  libMoltenVK.dylib",
                "0" * 64 + "  libMoltenVK.dylib",
                1,
            ),
            encoding="utf-8",
        )
        _expect_fail(lambda: pins(fake), "dylib-sha256", "new libMoltenVK.dylib sha256 without updated moltenvk-sources.tsv")
        (fake / "engine/deps.sha256").write_text(deps_sha_src, encoding="utf-8")
        (fake / "engine/moltenvk-sources.tsv").write_text(
            "\n".join(l for l in mvk_tsv_src.splitlines() if not l.startswith("# dylib-sha256:")) + "\n",
            encoding="utf-8",
        )
        _expect_fail(lambda: pins(fake), "missing '# dylib-sha256:", "moltenvk-sources.tsv missing dylib-sha256 line")
        (fake / "engine/moltenvk-sources.tsv").write_text(
            mvk_tsv_src.replace("458870543b9bcf6b0edd6f90aaa776707b310d96.tar.gz", "refs/tags/v1.4.0.tar.gz", 1),
            encoding="utf-8",
        )
        _expect_fail(lambda: pins(fake), "40-hex tag commit", "moltenvk row url without tag commit")
        (fake / "engine/moltenvk-sources.tsv").write_text(
            mvk_tsv_src.replace("0a88b2d5c08708d45692b7096a0a84e7bfae366c.tar.gz", "main.tar.gz", 1),
            encoding="utf-8",
        )
        _expect_fail(lambda: pins(fake), "must contain its commit", "moltenvk dep row url without commit")
        (fake / "engine/moltenvk-sources.tsv").write_text(mvk_tsv_src, encoding="utf-8")

        # Broken scripts/resource-parts.tsv cases caught by pins().
        parts_tsv_src = (fake / "scripts/resource-parts.tsv").read_text(encoding="utf-8")
        (fake / "scripts/resource-parts.tsv").unlink()
        _expect_fail(lambda: pins(fake), "missing pinned source file", "missing scripts/resource-parts.tsv")
        for tag, body, expect_sub in (
            ("empty", "# only comments\n", "contains no resource part rows"),
            ("bad-cols", "fonts\tfonts\t-\tnone: open fonts\n", "expected 8 non-empty"),
            (
                "dup-folder",
                "fonts\tfonts\t-\tnone: a\t-\t-\t-\t-\nfonts\tfonts\t-\tnone: b\t-\t-\t-\t-\n",
                "duplicate folder",
            ),
            ("unsafe-folder", "../icu\ticu4c-78.3\tICU\tnone: x\t-\t-\t-\t-\n", "unsafe relative path"),
            ("none-no-reason", "fonts\tfonts\t-\tnone:\t-\t-\t-\t-\n", "non-empty reason"),
            (
                "none-with-pin",
                f"fonts\tfonts\t-\tnone: x\t1.0\t{'a' * 64}\t10\thttps://example.invalid/a.tgz\n",
                "requires '-'",
            ),
            (
                "bad-sha",
                "icu\ticu4c-78.3\tICU 78.3\ticu4c\t78.3\tnot-hex\t27977255\thttps://example.invalid/icu.tgz\n",
                "bad sha256",
            ),
            (
                "bad-size",
                f"icu\ticu4c-78.3\tICU 78.3\ticu4c\t78.3\t{'a' * 64}\t0\thttps://example.invalid/icu.tgz\n",
                "bad size",
            ),
            (
                "http-url",
                f"icu\ticu4c-78.3\tICU 78.3\ticu4c\t78.3\t{'a' * 64}\t100\thttp://example.invalid/icu.tgz\n",
                "url must be https",
            ),
            (
                "collide-fname",
                f"icu\ticu4c-78.3\tICU 78.3\ticu4c\t78.3\t{'a' * 64}\t100\thttps://example.invalid/freetype-2.15.0.tar.xz\n",
                "duplicate file name",
            ),
        ):
            (fake / "scripts/resource-parts.tsv").write_text(body, encoding="utf-8")
            _expect_fail(lambda: pins(fake), expect_sub, f"broken resource-parts.tsv ({tag})")
        (fake / "scripts/resource-parts.tsv").write_text(parts_tsv_src, encoding="utf-8")

        # 6b. MoltenVK ExternalRevisions/*_repo_revision cross-check (no extraction to disk).
        mvk_rev_names = {
            "spirv-cross": "SPIRV-Cross_repo_revision",
            "spirv-tools": "SPIRV-Tools_repo_revision",
            "spirv-headers": "SPIRV-Headers_repo_revision",
            "vulkan-headers": "Vulkan-Headers_repo_revision",
            "vulkan-tools": "Vulkan-Tools_repo_revision",
            "cereal": "cereal_repo_revision",
            "volk": "Volk_repo_revision",
        }
        mvk_rev_entries = [
            ("MoltenVK-1.4.0", tarfile.DIRTYPE, b""),
            ("MoltenVK-1.4.0/ExternalRevisions", tarfile.DIRTYPE, b""),
            *(
                (f"MoltenVK-1.4.0/ExternalRevisions/{mvk_rev_names[p.name]}", tarfile.REGTYPE, f"{p.version}\n".encode())
                for p in real_pins.moltenvk
                if p.name != "moltenvk"
            ),
        ]
        mvk_ok = tmp / "mvk-ok.tar.gz"
        _make_raw_targz(mvk_ok, mvk_rev_entries)
        check_moltenvk_revisions(mvk_ok, real_pins.moltenvk)

        mvk_bad_rev = tmp / "mvk-bad-rev.tar.gz"
        bad_rev_entries = list(mvk_rev_entries)
        bad_rev_entries[2] = (bad_rev_entries[2][0], tarfile.REGTYPE, ("0" * 40 + "\n").encode())
        _make_raw_targz(mvk_bad_rev, bad_rev_entries)
        _expect_fail(
            lambda: check_moltenvk_revisions(mvk_bad_rev, real_pins.moltenvk),
            "ExternalRevisions",
            "moltenvk commit mismatch",
        )

        mvk_extra_rev = tmp / "mvk-extra-rev.tar.gz"
        _make_raw_targz(
            mvk_extra_rev,
            mvk_rev_entries + [("MoltenVK-1.4.0/ExternalRevisions/ExtraDep_repo_revision", tarfile.REGTYPE, ("a" * 40 + "\n").encode())],
        )
        _expect_fail(
            lambda: check_moltenvk_revisions(mvk_extra_rev, real_pins.moltenvk),
            "unpinned=['extradep']",
            "moltenvk unpinned revision file",
        )

        mvk_missing_rev = tmp / "mvk-missing-rev.tar.gz"
        _make_raw_targz(mvk_missing_rev, mvk_rev_entries[:-1])
        _expect_fail(
            lambda: check_moltenvk_revisions(mvk_missing_rev, real_pins.moltenvk),
            "extra=",
            "moltenvk missing revision file",
        )

        # 6c. SOURCE, BUILDING.md, and SOURCES.tsv rendering (with & without --exclude, MoltenVK, branding-v1/src).
        src_tsv = render_sources_tsv(real_pins)
        assert "moltenvk/MoltenVK-1.4.0.tar.gz" in src_tsv
        assert "moltenvk/Volk-43c29e65.tar.gz" in src_tsv
        assert "icu4c-78.3-sources.tgz" in src_tsv

        src_full = render_source_file("0.1.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", [])
        assert src_full.endswith("paths left out: 0\n")
        src_excl = render_source_file(
            "0.1.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", ["crates/foo", "scripts/bar.py"]
        )
        assert src_excl.endswith("paths left out: 2\ncrates/foo\nscripts/bar.py\n")

        bmd_full = render_building_md("0.1.0", "1.95.0", "20250920", real_pins)
        assert "complete corresponding source" in bmd_full
        assert "Its source is not included" not in bmd_full
        assert "sources/moltenvk/" in bmd_full
        assert "scripts/resource-parts.tsv" in bmd_full
        assert "icu4c-78.3-sources.tgz" in bmd_full
        assert "scripts/fetch-icu.py" in bmd_full
        assert "~/.vmmate/cache/addons" in bmd_full
        assert "External/SPIRV-Tools/external/spirv-headers" in bmd_full
        assert "External/cereal" in bmd_full
        assert "External/Volk" in bmd_full
        assert "did not rebuild" in bmd_full
        assert "docs/designs/branding-v1/src/" in bmd_full
        assert "scripts/build-icons.sh" in bmd_full
        assert "docs/compat/" in bmd_full
        assert "`docs/compat/`, `docs/designs/branding-v1/`" not in bmd_full

        bmd_excl = render_building_md("0.1.0", "1.95.0", "20250920", real_pins, ["crates/foo", "scripts/bar.py"])
        assert "complete corresponding source" not in bmd_excl
        assert "crates/foo" in bmd_excl and "scripts/bar.py" in bmd_excl and "`SOURCE`" in bmd_excl

        for good_ver in ("0.0.0", "0.1.0", "1.0.0", "2.10.3", "10.20.30"):
            assert validate_release_version(good_ver) == good_ver
        for bad_ver in (
            "",
            "1.0",
            "1.0.0.0",
            "v1.0.0",
            "1.0.0-rc1",
            "1.0.0+1",
            "01.0.0",
            "1.00.0",
            "1.0.01",
            " 1.0.0",
            "1.0.0 ",
            "1.0.0\n",
            "a.b.c",
            "1.0.0/x",
        ):
            _expect_fail(
                lambda v=bad_ver: validate_release_version(v),
                "invalid version",
                f"bad release version {bad_ver!r}",
            )

        assert src_full == (
            "product: VMMate\nversion: 0.1.0\ncommit: "
            + "a" * 40
            + "\ntree: "
            + "b" * 40
            + "\ncommit date: 2026-12-23T00:00:00+00:00\npaths left out: 0\n"
        )
        src_rel = render_source_file(
            "1.0.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", [], crate_version="0.1.0"
        )
        assert "version: 1.0.0\ncrate version: 0.1.0\n" in src_rel
        parsed_rel = parse_source_file(src_rel)
        assert parsed_rel.version == "1.0.0" and parsed_rel.crate_version == "0.1.0" and parsed_rel.left_out == []
        parsed_def = parse_source_file(src_full)
        assert parsed_def.version == "0.1.0" and parsed_def.crate_version is None and parsed_def.left_out == []

        bmd_rel = render_building_md("1.0.0", "1.95.0", "20250920", real_pins)
        assert "# Building VMMate 1.0.0 from this source archive" in bmd_rel
        assert "complete corresponding source of VMMate 1.0.0:" in bmd_rel
        assert "VMMate 0.1.0" not in bmd_rel

        cli_parser = build_parser()
        assert cli_parser.parse_args(["make", "out.tar.gz", "--cache", "c"]).version is None
        assert cli_parser.parse_args(["make", "out.tar.gz", "--cache", "c", "--version", "1.0.0"]).version == "1.0.0"

        # 6d. docs/designs/branding-v1/src carrying & verify acceptance/refusal.
        assert is_carried_doc("docs/designs/branding-v1/src/a-mate-window.svg")
        assert is_carried_doc("docs/designs/branding-v1/src/b-vm/gen.py")
        assert not is_carried_doc("docs/designs/branding-v1/preview-a.png")
        assert not is_carried_doc("docs/compat/report.md")
        assert any(p.startswith("docs/designs/branding-v1/src/") for p in carried_head)

        # 6e. Private-text scan (direct unit checks + end-to-end make & verify checks).
        own_src_low = read_reg(root / "scripts/app-source.py").decode("utf-8").lower()
        assert OWNER_NAME_TOKEN not in own_src_low, "scripts/app-source.py must not contain plain owner token"
        scan_private_text(root, ["scripts/app-source.py"])
        tok = OWNER_NAME_TOKEN
        tok_cap = tok.capitalize()
        tok_up = tok.upper()
        btok = OWNER_NAME_BYTES_TOKEN
        scan_dir = tmp / "scan"
        scan_dir.mkdir()
        (scan_dir / "ok.txt").write_text(
            "/Users/anna/x /users/USER/y /Users/Shared/z /Users/vmmate/w /Users/... /Users/ö/wine\n"
            r"C:\Users\anna\doc C:\\Users\\vmmate\\x C:\users\..\windows C:\users\steam.exe" + "\n"
            "https://github.com/users/alice http://example.com/api/users/bob https:\\/\\/github.com\\/users\\/charlie\n"
            "Annas-MacBook-Air Anna's MacBook Pro Anna\u2019s MacBook Air Annas-MBP Annas-MBA ANNAS-MACBOOK\n"
            "Annas-iMac Annas-Mac-mini Annas-Mac-Studio Annas-Mac-Pro\n"
            "Annas_MacBook_Air host_Annas-MacBook-Air Anna\\'s MacBook MacBook-Pro-von-Anna MacBook-Air-de-Apple\n"
            "MacBook-Air.local the M2 MacBook Air every MacBook Air vmmate's Mac Apple's Mac Studio Apple\u2019s Mac Studio\n"
            "Bob MacBook Air Bob-MacBook-Air Bobs MacBook Air includes MacBook Air const MBA Bobs-iMacros\n"
            f"Copyright 2026 {tok_cap} Kozynenko and {tok_up} KOZYNENKO and {tok} kozynenko\n"
            f"com.{tok}.vmmate com.{tok}.vmmate.xarch com\\.{tok}\\.vmmate com\\.{tok}\\.vmmate\n"
            "councillor -----BEGIN PUBLIC KEY-----\n",
            encoding="utf-8",
        )
        (scan_dir / "vendor").mkdir()
        (scan_dir / "vendor/ignored.txt").write_text(
            "/Us" + "ers/alice/x\ncounsel\n" + tok + "\n" + "Bobs" + "-MacBook-Air\n-----BEGIN " + "EC PRIVATE KEY-----\n",
            encoding="utf-8",
        )
        (scan_dir / "licenses").mkdir()
        (scan_dir / "licenses/COPYRIGHT.txt").write_text("Short version for non-lawyers\n", encoding="utf-8")
        (scan_dir / "bin_ok.bin").write_bytes(
            b"\x00".join(
                (
                    b"\xff\xfe",
                    b"counsel",
                    b"/Users/anna/x",
                    b"https://example.com/users/alice",
                    b"Annas-MacBook-Air",
                    b"Annas_MacBook_Air",
                    b"host_Annas-MacBook-Air",
                    b"Anna's MacBook Pro",
                    b"Anna\\'s MacBook",
                    b"Anna\xe2\x80\x99s MacBook Air",
                    b"MacBook-Pro-von-Anna",
                    b"MacBook-Air-de-Apple",
                    b"MacBook-Air.local",
                    b"Apple's Mac Studio",
                    b"vmmate's Mac",
                    b"Bobs MacBook Air",
                    b"includes MacBook Air",
                    btok.capitalize() + b" Kozynenko",
                    b"com." + btok + b".vmmate.helper",
                    b"com\\." + btok + b"\\.vmmate",
                    b"",
                )
            )
        )
        # Explicit per-file owner-name allowances: exact stripped line once each passes.
        for allow_rel in sorted(OWNER_NAME_FILE_ALLOWANCES):
            ap = scan_dir / allow_rel
            ap.parent.mkdir(parents=True, exist_ok=True)
            allow_line = OWNER_NAME_FILE_ALLOWANCES[allow_rel][0]
            ap.write_text(f"fn t() {{\n    {allow_line}\n}}\n", encoding="utf-8")
        # UTF-16 clean files: LE/BE with and without BOM, plus embedded UTF-16 in binaries (even & odd offsets).
        u16_clean = (
            "/Users/anna/x https://example.com/users/alice\n"
            "Anna's MacBook Air Annas_MacBook_Air MacBook-Pro-von-Anna Bobs MacBook Air includes MacBook Air\n"
            f"Copyright {tok_cap} Kozynenko com.{tok}.vmmate com\\.{tok}\\.vmmate\n"
        )
        (scan_dir / "u16_le_bom_ok.txt").write_bytes(b"\xff\xfe" + u16_clean.encode("utf-16-le"))
        (scan_dir / "u16_be_bom_ok.txt").write_bytes(b"\xfe\xff" + u16_clean.encode("utf-16-be"))
        (scan_dir / "u16_le_nobom_ok.txt").write_bytes(u16_clean.encode("utf-16-le"))
        (scan_dir / "u16_be_nobom_ok.txt").write_bytes(u16_clean.encode("utf-16-be"))
        # Boundary aliasing checks: neutral strings at offset 0 / EOF and inside binary with garbage bytes.
        (scan_dir / "u16_le_alias_ok.txt").write_bytes("Anna's MacBook Air".encode("utf-16-le"))
        (scan_dir / "u16_be_alias_ok.txt").write_bytes(f" /Users/anna {tok_cap} Kozynenko".encode("utf-16-be"))
        (scan_dir / "u16_bin_ok.bin").write_bytes(
            b"\x89PNG\r\n\x1a\n\x01"
            + "Ask counsel about this".encode("utf-16-le")
            + b"\xca\xfe"
            + "Anna's MacBook Air".encode("utf-16-le")
            + b"\xbe\xef"
            + f"{tok_cap} Kozynenko".encode("utf-16-be")
            + b"\xde\xad"
            + f"com.{tok}.vmmate".encode("utf-16-be")
            + b"\x00\x00"
            + "/Users/anna".encode("utf-16-be")
            + b"\xbe\xef"
        )
        scan_private_text(
            scan_dir,
            [
                "ok.txt",
                "vendor/ignored.txt",
                "licenses/COPYRIGHT.txt",
                "bin_ok.bin",
                *sorted(OWNER_NAME_FILE_ALLOWANCES),
                "u16_le_bom_ok.txt",
                "u16_be_bom_ok.txt",
                "u16_le_nobom_ok.txt",
                "u16_be_nobom_ok.txt",
                "u16_le_alias_ok.txt",
                "u16_be_alias_ok.txt",
                "u16_bin_ok.bin",
            ],
        )

        # Owner-name allowance exceeded (2nd occurrence) or wrong line or wrong file fails.
        for allow_rel in sorted(OWNER_NAME_FILE_ALLOWANCES):
            ap = scan_dir / allow_rel
            allow_line = OWNER_NAME_FILE_ALLOWANCES[allow_rel][0]
            ap.write_text(f"fn t() {{\n    {allow_line}\n    {allow_line}\n}}\n", encoding="utf-8")
            _expect_fail(
                lambda r=allow_rel: scan_private_text(scan_dir, [r]),
                f"{allow_rel}:3:",
                f"owner allowance exceeded in {allow_rel}",
            )
            ap.write_text(f'fn t() {{\n    // {tok}\n}}\n', encoding="utf-8")
            _expect_fail(
                lambda r=allow_rel: scan_private_text(scan_dir, [r]),
                f"{allow_rel}:2:",
                f"non-matching line in {allow_rel}",
            )
            ap.write_text(f"fn t() {{\n    {allow_line}\n}}\n", encoding="utf-8")
            (scan_dir / "other_allow_line.txt").write_text(f"ok\n{allow_line}\n", encoding="utf-8")
            _expect_fail(
                lambda: scan_private_text(scan_dir, ["other_allow_line.txt"]),
                "other_allow_line.txt:2:",
                f"allowed line of {allow_rel} rejected in another file",
            )
        (scan_dir / "other_allow_line.rs").write_text(f'fn t() {{\n    "{tok}",\n}}\n', encoding="utf-8")
        _expect_fail(
            lambda: scan_private_text(scan_dir, ["other_allow_line.rs"]),
            "other_allow_line.rs:2:",
            "allowance line rejected in unallowed file",
        )

        for fname, content, lbl in (
            ("bad_home.txt", "ok\npath=/us" + "ers/" + "alice/proj\n", "forward-slash home path"),
            ("bad_bs1.txt", "ok\npath=C:\\Us" + "ers\\alice\\proj\n", "single-backslash home path"),
            ("bad_bs2.txt", "ok\npath=C:\\\\Us" + "ers\\\\alice\\\\proj\n", "double-backslash home path"),
            ("bad_json.txt", "ok\n\"p\":\"\\/Us" + "ers\\/alice\\/proj\"\n", "JSON-escaped home path"),
            (
                "bad_url_plus_path.txt",
                "ok\nhttps://example.com/users/alice /Us" + "ers/bob/proj\n",
                "URL followed by real home path on same line",
            ),
            ("bad_owner_plain.txt", f"ok\nhello {tok}\n", "plain owner name"),
            ("bad_owner_upper.txt", f"ok\nhello {tok_up}\n", "uppercase owner name"),
            ("bad_owner_substr.txt", f"ok\nfoo{tok_cap}Bar\n", "owner name inside longer word"),
            ("bad_owner_2sp.txt", f"ok\n{tok_cap}  Kozynenko\n", "owner full name with two spaces"),
            ("bad_owner_2line.txt", f"ok\n{tok_cap}\nKozynenko\n", "owner full name across two lines"),
            ("bad_owner_prefixed.txt", f"ok\nx{tok_cap} Kozynenko\n", "prefixed owner full name"),
            ("bad_owner_bundle_other.txt", f"ok\ncom.{tok}.other\n", "other com.<owner>.* bundle"),
            ("bad_owner_bundle_extra.txt", f"ok\ncom.{tok}.vmmate.{tok}\n", "extra owner after allowed bundle"),
            ("bad_owner_and_full.txt", f"ok\n{tok_cap} Kozynenko and {tok}\n", "full name plus bare owner"),
            ("bad_mach_air.txt", "ok\nhost=" + "Bobs" + "-MacBook-Air.local\n", "dash MacBook-Air"),
            ("bad_mach_pro.txt", "ok\nhost=" + "Bobs" + "-MacBook-Pro\n", "dash MacBook-Pro"),
            ("bad_mach_upper.txt", "ok\nhost=" + "BOBS" + "-MACBOOK\n", "uppercase dash MacBook"),
            ("bad_mach_imac.txt", "ok\nhost=" + "Bobs" + "-iMac\n", "dash iMac"),
            ("bad_mach_mini.txt", "ok\nhost=" + "Bobs" + "-Mac-mini\n", "dash Mac-mini"),
            ("bad_mach_studio.txt", "ok\nhost=" + "Bobs" + "-Mac-Studio\n", "dash Mac-Studio"),
            ("bad_mach_mpro.txt", "ok\nhost=" + "Bobs" + "-Mac-Pro\n", "dash Mac-Pro"),
            ("bad_mach_mbp.txt", "ok\nhost=" + "Bobs" + "-MBP\n", "dash MBP"),
            ("bad_mach_mba.txt", "ok\nhost=" + "Bobs" + "-MBA\n", "dash MBA"),
            ("bad_mach_under.txt", "ok\nhost=" + "Bobs" + "_MacBook_Air\n", "underscore MacBook_Air"),
            ("bad_mach_pfx.txt", "ok\nhost_" + "Bobs" + "-MacBook-Air\n", "underscore-prefixed dash MacBook-Air"),
            ("bad_mach_pfx_u.txt", "ok\nhost_" + "Bobs" + "_MacBook_Air\n", "underscore-prefixed underscore MacBook_Air"),
            ("bad_mach_esc_ap.txt", "ok\non " + "Bob\\'s " + "MacBook\n", "escaped apostrophe MacBook"),
            ("bad_mach_esc_pro.txt", "ok\non " + "Bob\\'s " + "MacBook Pro\n", "escaped apostrophe MacBook Pro"),
            ("bad_mach_von.txt", "ok\nMacBook-Pro-" + "von-Bob\n", "dash von form"),
            ("bad_mach_de.txt", "ok\nMacBook-Air-" + "de-Bob\n", "dash de form"),
            ("bad_mach_di.txt", "ok\niMac-" + "di-Bob\n", "dash di form"),
            ("bad_mach_van.txt", "ok\nMac-mini-" + "van-Bob\n", "dash van form"),
            ("bad_mach_sp_straight.txt", "ok\non " + "Bob's " + "MacBook Pro\n", "space straight apostrophe"),
            ("bad_mach_sp_curly.txt", "ok\non " + "Bob\u2019s " + "MacBook Air\n", "space curly apostrophe"),
            ("bad_mach_sp_imac.txt", "ok\non " + "BOB'S " + "IMAC\n", "space uppercase iMac"),
            ("bad_mach_sp_mini.txt", "ok\non " + "Bob's " + "Mac mini\n", "space Mac mini"),
            ("bad_mach_sp_studio.txt", "ok\non " + "Bob\u2019s " + "Mac Studio\n", "space curly Mac Studio"),
            ("bad_mach_sp_mpro.txt", "ok\non " + "Bob's " + "Mac Pro\n", "space Mac Pro"),
            ("bad_mach_sp_mbp.txt", "ok\non " + "Bob's " + "MBP\n", "space MBP"),
            ("bad_mach_sp_mba.txt", "ok\non " + "Bob\u2019s " + "MBA\n", "space curly MBA"),
        ):
            (scan_dir / fname).write_text(content, encoding="utf-8")
            _expect_fail(
                lambda f=fname: scan_private_text(scan_dir, [f]),
                f"{fname}:2:",
                f"private scan catches {lbl}",
            )

        for bname, raw_b, lbl in (
            ("bad_bin.bin", b"\xff\xfe\n/Us" + b"ers/" + b"bob/file\x00", "home path in binary"),
            ("bad_bin_bs.bin", b"\xff\xfe\nC:\\Us" + b"ers\\" + b"bob\\file\x00", "backslash home path in binary"),
            ("bad_bin_json.bin", b"\xff\xfe\n\\/Us" + b"ers\\/" + b"bob\\/file\x00", "JSON home path in binary"),
            ("bad_bin_owner.bin", b"\xff\xfe\nfoo" + btok + b"bar\x00", "owner substring in binary"),
            ("bad_bin_owner_bundle.bin", b"\xff\xfe\ncom." + btok + b".other\x00", "bad bundle in binary"),
            ("bad_bin_mach_dash.bin", b"\xff\xfe\nBobs" + b"-MacBook-Air\x00", "dash machine name in binary"),
            ("bad_bin_mach_under.bin", b"\xff\xfe\nBobs" + b"_MacBook_Air\x00", "underscore machine name in binary"),
            ("bad_bin_mach_pfx.bin", b"\xff\xfe\nhost_Bobs" + b"-MacBook-Air\x00", "prefixed machine name in binary"),
            ("bad_bin_mach_esc.bin", b"\xff\xfe\nBob\\'s " + b"MacBook\x00", "escaped apostrophe machine name in binary"),
            ("bad_bin_mach_von.bin", b"\xff\xfe\nMacBook-Pro-" + b"von-Bob\x00", "dash von machine name in binary"),
            ("bad_bin_mach_de.bin", b"\xff\xfe\nMacBook-Air-" + b"de-Bob\x00", "dash de machine name in binary"),
            ("bad_bin_mach_upper.bin", b"\xff\xfe\nBOBS" + b"-MACBOOK\x00", "uppercase machine name in binary"),
            ("bad_bin_mach_sp.bin", b"\xff\xfe\nBob's " + b"MacBook Pro\x00", "space machine name in binary"),
            ("bad_bin_mach_curly.bin", b"\xff\xfe\nBob\xe2\x80\x99s " + b"Mac Studio\x00", "curly space machine name in binary"),
            ("bad_bin_mach_mbp.bin", b"\xff\xfe\nBobs" + b"-MBP\x00", "MBP machine name in binary"),
            ("bad_bin_key.bin", b"\xff\xfe\n" + b"-----BEGIN " + b"RSA PRIVATE KEY-----\n", "private key in binary"),
        ):
            (scan_dir / bname).write_bytes(raw_b)
            _expect_fail(
                lambda f=bname: scan_private_text(scan_dir, [f]),
                f"{bname}:2:",
                f"private scan catches {lbl}",
            )

        # UTF-16 text files (LE/BE, with & without BOM) catch all 5 rule families including legal terms.
        for enc, bom_b, tag in (
            ("utf-16-le", b"\xff\xfe", "le_bom"),
            ("utf-16-le", b"", "le_nobom"),
            ("utf-16-be", b"\xfe\xff", "be_bom"),
            ("utf-16-be", b"", "be_nobom"),
        ):
            for kind, payload in (
                ("owner", f"ok\nfoo{tok}bar\n"),
                ("home", "ok\n/Us" + "ers/alice/x\n"),
                ("mach_u", "ok\n" + "Bobs" + "_MacBook_Air\n"),
                ("mach_von", "ok\nMacBook-Pro-" + "von-Bob\n"),
                ("key", "ok\n-----BEGIN " + "EC PRIVATE KEY-----\n"),
                ("legal", "ok\nAsk lawyer about this.\n"),
            ):
                u16_name = f"bad_u16_{tag}_{kind}.txt"
                (scan_dir / u16_name).write_bytes(bom_b + payload.encode(enc))
                _expect_fail(
                    lambda f=u16_name: scan_private_text(scan_dir, [f]),
                    f"{u16_name}:2:",
                    f"UTF-16 {tag} catches {kind}",
                )

        # Embedded UTF-16 inside binary files at even and odd byte offsets (LE and BE).
        for enc, tag in (("utf-16-le", "le"), ("utf-16-be", "be")):
            for pad, off_tag in ((b"\x89PNG\r\n\x1a\n", "even"), (b"\x89PNG\r\n\x1a\n\x01", "odd")):
                for kind, payload in (
                    ("owner", f"foo{tok}bar"),
                    ("home", "/Us" + "ers/alice/x"),
                    ("mach_u", "host_" + "Bobs" + "_MacBook_Air"),
                    ("mach_de", "MacBook-Air-" + "de-Bob"),
                    ("mach_esc", "Bob\\'s " + "MacBook"),
                    ("key", "-----BEGIN " + "PRIVATE KEY-----"),
                ):
                    eb_name = f"bad_u16_bin_{tag}_{off_tag}_{kind}.bin"
                    (scan_dir / eb_name).write_bytes(pad + payload.encode(enc) + b"\xbe\xef\x00\x00")
                    _expect_fail(
                        lambda f=eb_name: scan_private_text(scan_dir, [f]),
                        f"{eb_name}:3:",
                        f"embedded UTF-16 {tag} ({off_tag}) catches {kind}",
                    )
        # Non-UTF-8 private key respects PRIVATE_KEY_ALLOWLIST.
        PRIVATE_KEY_ALLOWLIST["bad_bin_key.bin"] = "self-test fixture"
        try:
            scan_private_text(scan_dir, ["bad_bin_key.bin"])
        finally:
            PRIVATE_KEY_ALLOWLIST.pop("bad_bin_key.bin", None)

        for word in ("Counsel", "counsels", "lawyer", "lawyers", "attorney", "attorneys"):
            wname = f"bad_legal_{word.lower()}.txt"
            (scan_dir / wname).write_text(f"line1\nAsk {word} about this.\n", encoding="utf-8")
            _expect_fail(
                lambda f=wname: scan_private_text(scan_dir, [f]),
                f"{wname}:2:",
                f"private scan catches {word}",
            )
        (scan_dir / "bad_key.txt").write_text(
            "hdr\n" + "-----BEGIN " + "EC PRIVATE KEY-----\nAAAA\n",
            encoding="utf-8",
        )
        _expect_fail(
            lambda: scan_private_text(scan_dir, ["bad_key.txt"]),
            "bad_key.txt:2:",
            "private scan catches private key block",
        )

        # End-to-end make scan: planted home path, owner name, machine name, UTF-16 leak, counsel sentence, key block.
        git_env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "GIT_AUTHOR_NAME": "test",
            "GIT_AUTHOR_EMAIL": "test@example.invalid",
            "GIT_COMMITTER_NAME": "test",
            "GIT_COMMITTER_EMAIL": "test@example.invalid",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null",
        }
        make_cache = tmp / "make-cache"
        make_cache.mkdir()
        for idx, (label, planted_rel, planted_bytes, expect_sub) in enumerate(
            [
                ("planted home path", "scripts/planted.py", b'x = "/Us' + b'ers/alice/work"\n', "scripts/planted.py:1:"),
                ("planted owner name", "scripts/planted.py", b'x = "' + btok + b'_local"\n', "scripts/planted.py:1:"),
                ("planted machine name", "scripts/planted.py", b'h = "' + b"Bobs" + b'_MacBook_Air"\n', "scripts/planted.py:1:"),
                ("planted dash-von machine", "scripts/planted.py", b'h = "MacBook-Pro-' + b'von-Bob"\n', "scripts/planted.py:1:"),
                (
                    "planted UTF-16LE owner in binary",
                    "scripts/planted.bin",
                    b"\x89PNG\r\n\x1a\n\x01" + f"x{tok}y".encode("utf-16-le") + b"\x00\x00",
                    "scripts/planted.bin:3:",
                ),
                ("planted counsel sentence", "scripts/planted.py", b"Note: check with counsel before shipping.\n", "scripts/planted.py:1:"),
                ("planted private key block", "scripts/planted.py", b"-----BEGIN " + b"PRIVATE KEY-----\nMIIE\n", "scripts/planted.py:1:"),
            ]
        ):
            mrepo = tmp / f"make-repo-{idx}"
            mrepo.mkdir()
            for rel in (
                "engine/arm64/deps.py",
                "engine/deps-sources.tsv",
                "engine/moltenvk-sources.tsv",
                "engine/deps.sha256",
                "engine/notices.tsv",
                "engine/build-v2.sh",
                "engine/media/ffmpeg/build.sh",
                "scripts/resource-parts.tsv",
            ):
                dst = mrepo / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                dst.write_bytes(read_reg(root / rel))
            (mrepo / "Cargo.toml").write_text('[workspace]\nmembers = []\n', encoding="utf-8")
            (mrepo / "scripts").mkdir(exist_ok=True)
            (mrepo / planted_rel).write_bytes(planted_bytes)
            run_cmd(["git", "-C", str(mrepo), "init", "-q"], env=git_env)
            run_cmd(["git", "-C", str(mrepo), "add", "-A"], env=git_env)
            run_cmd(["git", "-C", str(mrepo), "commit", "-q", "-m", "init"], env=git_env)
            out_tgz = tmp / f"out-make-{idx}.tar.gz"
            _expect_fail(
                lambda o=str(out_tgz), c=str(make_cache), r=mrepo: cmd_make(o, c, root=r),
                expect_sub,
                f"cmd_make stops on {label}",
            )
            assert not out_tgz.exists(), f"cmd_make wrote archive despite {label}"

        # End-to-end cmd_scan in a small temporary git repository.
        srepo = tmp / "scan-repo"
        (srepo / "crates/demo/src").mkdir(parents=True)
        (srepo / "scripts").mkdir(parents=True)
        (srepo / "docs").mkdir(parents=True)
        (srepo / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/demo"]\n', encoding="utf-8")
        (srepo / "crates/demo/Cargo.toml").write_text(
            '[package]\nname = "demo"\nversion = "0.1.0"\n',
            encoding="utf-8",
        )
        (srepo / "crates/demo/src/lib.rs").write_text(
            'pub const DOC: &str = include_str!("../../../docs/inc.md");\n',
            encoding="utf-8",
        )
        (srepo / "docs/inc.md").write_text("clean included doc\n", encoding="utf-8")
        (srepo / "docs/other.md").write_text("clean non-carried doc\n", encoding="utf-8")
        (srepo / "PLAN.md").write_text("clean plan\n", encoding="utf-8")
        (srepo / "scripts/ok.py").write_text("x = 1\n", encoding="utf-8")
        run_cmd(["git", "-C", str(srepo), "init", "-q"], env=git_env)
        run_cmd(["git", "-C", str(srepo), "add", "-A"], env=git_env)
        run_cmd(["git", "-C", str(srepo), "commit", "-q", "-m", "init"], env=git_env)

        planted_line = 'x = "/Us' + 'ers/alice/work"\n'
        # Clean repo passes.
        assert cmd_scan(root=srepo) == 0

        # Planted line in a carried file that is staged but not committed fails (naming file and line).
        (srepo / "scripts/staged.py").write_text("ok = 1\n" + planted_line, encoding="utf-8")
        run_cmd(["git", "-C", str(srepo), "add", "scripts/staged.py"], env=git_env)
        _expect_fail(
            lambda: cmd_scan(root=srepo),
            "scripts/staged.py:2:",
            "cmd_scan catches staged uncommitted carried file",
        )
        run_cmd(["git", "-C", str(srepo), "rm", "-q", "-f", "scripts/staged.py"], env=git_env)

        # Planted line in a carried file that is only edited (unstaged) fails (naming file and line).
        (srepo / "scripts/ok.py").write_text("x = 1\n" + planted_line, encoding="utf-8")
        _expect_fail(
            lambda: cmd_scan(root=srepo),
            "scripts/ok.py:2:",
            "cmd_scan catches unstaged edit in carried file",
        )
        (srepo / "scripts/ok.py").write_text("x = 1\n", encoding="utf-8")

        # Planted line in an included docs/ file fails (naming file and line).
        (srepo / "docs/inc.md").write_text("clean\n" + planted_line, encoding="utf-8")
        _expect_fail(
            lambda: cmd_scan(root=srepo),
            "docs/inc.md:2:",
            "cmd_scan catches edit in docs/ file included by carried .rs",
        )
        (srepo / "docs/inc.md").write_text("clean included doc\n", encoding="utf-8")

        # Same planted line in a non-carried tracked file and in an untracked file passes.
        (srepo / "PLAN.md").write_text("plan\n" + planted_line, encoding="utf-8")
        (srepo / "docs/other.md").write_text("other\n" + planted_line, encoding="utf-8")
        (srepo / "scripts/untracked.py").write_text("ok = 1\n" + planted_line, encoding="utf-8")
        run_cmd(["git", "-C", str(srepo), "add", "PLAN.md", "docs/other.md"], env=git_env)
        assert cmd_scan(root=srepo) == 0

        # Tracked carried file deleted in the working tree is skipped.
        (srepo / "scripts/ok.py").unlink()
        assert cmd_scan(root=srepo) == 0

        # Symlink (including dangling) in a tracked carried path is an error.
        (srepo / "scripts/ok.py").symlink_to("no-such-target")
        _expect_fail(
            lambda: cmd_scan(root=srepo),
            "symlink refused",
            "cmd_scan refuses symlink in working tree",
        )
        (srepo / "scripts/ok.py").unlink()
        (srepo / "scripts/ok.py").write_text("x = 1\n", encoding="utf-8")

        # End-to-end cmd_make refuses --exclude of crates/<member>/Cargo.toml without whole crates/<member>.
        mrepo_ex = tmp / "make-repo-ex"
        mrepo_ex.mkdir()
        for rel in (
            "engine/arm64/deps.py",
            "engine/deps-sources.tsv",
            "engine/moltenvk-sources.tsv",
            "engine/deps.sha256",
            "engine/notices.tsv",
            "engine/build-v2.sh",
            "engine/media/ffmpeg/build.sh",
            "scripts/resource-parts.tsv",
        ):
            dst = mrepo_ex / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(read_reg(root / rel))
        (mrepo_ex / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/demo"]\n', encoding="utf-8")
        (mrepo_ex / "crates/demo/src").mkdir(parents=True)
        (mrepo_ex / "crates/demo/Cargo.toml").write_text('[package]\nname = "demo"\nversion = "0.1.0"\n', encoding="utf-8")
        (mrepo_ex / "crates/demo/src/lib.rs").write_text("pub fn f() {}\n", encoding="utf-8")
        run_cmd(["git", "-C", str(mrepo_ex), "init", "-q"], env=git_env)
        run_cmd(["git", "-C", str(mrepo_ex), "add", "-A"], env=git_env)
        run_cmd(["git", "-C", str(mrepo_ex), "commit", "-q", "-m", "init"], env=git_env)
        ex_cargo_only = tmp / "ex-cargo-only.txt"
        ex_cargo_only.write_text("crates/demo/Cargo.toml\n", encoding="utf-8")
        _expect_fail(
            lambda: cmd_make(str(tmp / "out-ex.tar.gz"), str(make_cache), exclude_arg=str(ex_cargo_only), root=mrepo_ex),
            "without excluding the whole crates/demo",
            "cmd_make refuses excluding only crates/demo/Cargo.toml",
        )

        # End-to-end cmd_verify test: accepts docs/designs/branding-v1/src + sources/moltenvk,
        # enforces required legal/design paths unless listed in SOURCE, prints note left out,
        # refuses count mismatch in SOURCE, other docs/ files, and private text.
        v_checkout = tmp / "v-checkout"
        v_checkout.mkdir()
        dummy_bottle_tgz = tmp / "dummy-bottle.tar.gz"
        dummy_bottle_tgz.write_bytes(b"fake-bottle-tarball")
        dummy_bottle_sha = sha256_file(dummy_bottle_tgz)
        dummy_ft_tgz = tmp / "dummy-ft.tar.xz"
        dummy_ft_tgz.write_bytes(b"fake-ft-tarball")
        dummy_ft_sha = sha256_file(dummy_ft_tgz)
        dummy_wine_tgz = tmp / "crossover-sources-1.0.tar.gz"
        dummy_wine_tgz.write_bytes(b"fake-wine")
        dummy_wine_sha = sha256_file(dummy_wine_tgz)
        dummy_ff_tgz = tmp / "ffmpeg-1.0.tar.xz"
        dummy_ff_tgz.write_bytes(b"fake-ffmpeg")
        dummy_ff_sha = sha256_file(dummy_ff_tgz)
        dummy_part_tgz = tmp / "icu4c-1.0-sources.tgz"
        dummy_part_tgz.write_bytes(b"fake-icu")
        dummy_part_sha = sha256_file(dummy_part_tgz)
        dummy_dep_tgz = tmp / "SPIRV-Cross-00000000.tar.gz"
        dummy_dep_tgz.write_bytes(b"fake-spirv-cross")
        dummy_dep_sha = sha256_file(dummy_dep_tgz)
        mvk_tag_rev = "2" * 40
        dep_rev = "1" * 40
        mvk_dylib_sha = "3" * 64
        dummy_mvk_tgz = tmp / "MoltenVK-1.4.0.tar.gz"
        _make_raw_targz(
            dummy_mvk_tgz,
            [
                ("MoltenVK-1.4.0", tarfile.DIRTYPE, b""),
                ("MoltenVK-1.4.0/ExternalRevisions", tarfile.DIRTYPE, b""),
                ("MoltenVK-1.4.0/ExternalRevisions/SPIRV-Cross_repo_revision", tarfile.REGTYPE, f"{dep_rev}\n".encode()),
            ],
        )
        dummy_mvk_sha = sha256_file(dummy_mvk_tgz)

        (v_checkout / "engine/arm64").mkdir(parents=True)
        (v_checkout / "engine/media/ffmpeg").mkdir(parents=True)
        (v_checkout / ".cargo").mkdir(parents=True)
        (v_checkout / "engine/arm64/deps.py").write_text(
            f'BOTTLES = (("libfoo", "1.0", "{"0" * 64}"),)\n'
            f'FT_NAME = "freetype"\nFT_VER = "2.0"\nFT_SHA = "{dummy_ft_sha}"\n'
            f'FT_URL = "https://example.invalid/freetype-2.0.tar.xz"\n'
            f'GHCR = "https://ghcr.io/v2/homebrew/core"\nAUTH = "Authorization: Bearer QQ=="\n',
            encoding="utf-8",
        )
        (v_checkout / "engine/deps-sources.tsv").write_text(
            f"libfoo\t1.0\t{dummy_bottle_sha}\tlibfoo-1.0.tar.gz\thttps://example.invalid/libfoo-1.0.tar.gz\t-\tbottle\n"
            f"freetype\t2.0\t{dummy_ft_sha}\tfreetype-2.0.tar.xz\thttps://example.invalid/freetype-2.0.tar.xz\t-\t-\n",
            encoding="utf-8",
        )
        (v_checkout / "engine/moltenvk-sources.tsv").write_text(
            f"# dylib-sha256: {mvk_dylib_sha}\n"
            f"moltenvk\t1.4.0\t{dummy_mvk_sha}\tMoltenVK-1.4.0.tar.gz\thttps://example.invalid/MoltenVK/{mvk_tag_rev}.tar.gz\n"
            f"spirv-cross\t{dep_rev}\t{dummy_dep_sha}\tSPIRV-Cross-00000000.tar.gz\thttps://example.invalid/SPIRV-Cross/{dep_rev}.tar.gz\n",
            encoding="utf-8",
        )
        (v_checkout / "engine/deps.sha256").write_text(
            f"{mvk_dylib_sha}  libMoltenVK.dylib\n",
            encoding="utf-8",
        )
        (v_checkout / "engine/notices.tsv").write_text(
            "lib/wine/aarch64-unix/libMoltenVK.dylib\tMoltenVK\t1.4.0\tApache-2.0 AND MIT AND BSD-3-Clause\thttps://github.com/KhronosGroup/MoltenVK\n",
            encoding="utf-8",
        )
        (v_checkout / "engine/build-v2.sh").write_text(
            f'SRC_SHA={dummy_wine_sha}\nSRC_URL=https://example.invalid/crossover-sources-1.0.tar.gz\n',
            encoding="utf-8",
        )
        (v_checkout / "engine/media/ffmpeg/build.sh").write_text(
            f'VERSION=1.0\nSHA256={dummy_ff_sha}\nKEY_FPR={"A" * 40}\n',
            encoding="utf-8",
        )
        (v_checkout / "engine/media/ffmpeg/ffmpeg-release-key.asc").write_text("key\n", encoding="utf-8")
        (v_checkout / "scripts").mkdir(parents=True)
        (v_checkout / "scripts/resource-parts.tsv").write_text(
            "fonts\tfonts\t-\tnone: open fonts, unmodified\t-\t-\t-\t-\n"
            f"icu\ticu4c-1.0\tICU 1.0\ticu4c\t1.0\t{dummy_part_sha}\t{dummy_part_tgz.stat().st_size}\t"
            "https://example.invalid/icu4c-1.0-sources.tgz\n",
            encoding="utf-8",
        )
        (v_checkout / ".cargo/config.toml").write_text('[target.aarch64-apple-darwin]\nlinker = "clang"\n', encoding="utf-8")
        (v_checkout / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "1.95.0"\n', encoding="utf-8")

        v_pins = pins(v_checkout)
        base_arc_files: dict[str, tuple[Path | bytes, bool]] = {
            "SOURCE": (render_source_file("0.1.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", []).encode(), False),
            "BUILDING.md": (b"# Building\n", False),
            "LICENSE": (b"GPL\n", False),
            "NOTICE": (b"VMMate NOTICE\n", False),
            "LICENSING.md": (b"# Licensing\n", False),
            "docs/licensing/provenance.md": (b"# Provenance\n", False),
            "licenses/vmmate/GPL-3.0.txt": (b"GPL text\n", False),
            "Cargo.toml": (b'[workspace]\nmembers = ["crates/demo"]\n', False),
            "Cargo.lock": (b"# lock\n", False),
            "rust-toolchain.toml": (read_reg(v_checkout / "rust-toolchain.toml"), False),
            ".cargo/config.toml": ((read_reg(v_checkout / ".cargo/config.toml").decode() + VENDOR_CONFIG_SNIPPET).encode(), False),
            "crates/demo/Cargo.toml": (b'[package]\nname = "demo"\nversion = "0.1.0"\n', False),
            "crates/demo/src/lib.rs": (b"pub fn ok() {}\n", False),
            "crates/vmmate/Cargo.toml": (b'[package]\nname = "vmmate"\nversion = "0.1.0"\n', False),
            "crates/vmmate/release-entitlements.plist": (b"<plist/>\n", False),
            "engine/arm64/loader-entitlements.plist": (b"<plist/>\n", False),
            "engine/build-arm64.sh": (b"#!/bin/sh\n", True),
            "engine/patches/0001-demo.patch": (b"--- a\n+++ b\n", False),
            "scripts/package.sh": (b"#!/bin/sh\n", True),
            "vendor/dummy.txt": (b"vendored\n", False),
            "docs/designs/branding-v1/src/icon.svg": (b"<svg/>\n", False),
            "sources/libfoo-1.0.tar.gz": (dummy_bottle_tgz, False),
            "sources/freetype-2.0.tar.xz": (dummy_ft_tgz, False),
            "sources/moltenvk/MoltenVK-1.4.0.tar.gz": (dummy_mvk_tgz, False),
            "sources/moltenvk/SPIRV-Cross-00000000.tar.gz": (dummy_dep_tgz, False),
            "sources/crossover-sources-1.0.tar.gz": (dummy_wine_tgz, False),
            "sources/ffmpeg-1.0.tar.xz": (dummy_ff_tgz, False),
            "sources/ffmpeg-1.0.tar.xz.asc": (b"-----BEGIN PGP SIGNATURE-----\nfake\n", False),
            "sources/icu4c-1.0-sources.tgz": (dummy_part_tgz, False),
            "sources/recipes/libfoo.rb": (f'sha256 "{dummy_bottle_sha}"\n'.encode(), False),
            "sources/SOURCES.tsv": (render_sources_tsv(v_pins).encode(), False),
        }

        def _pack_verify_arc(
            name: str,
            extra: dict[str, tuple[Path | bytes, bool]] | None = None,
            drop: set[str] | None = None,
            top_dir: str = "vmmate-0.1.0-source",
        ) -> Path:
            files = {k: v for k, v in base_arc_files.items() if not drop or k not in drop}
            if extra:
                files.update(extra)
            sums = []
            for rel in sorted(files):
                src, _ = files[rel]
                dig = hashlib.sha256(src).hexdigest() if isinstance(src, bytes) else sha256_file(src)
                sums.append(f"{dig}  {rel}\n")
            files["SHA256SUMS"] = ("".join(sums).encode(), False)
            out = tmp / name
            write_reproducible_targz(out, top_dir, files, 1700000000)
            return out

        saved_find_gpg = g["find_gpg"]
        try:
            g["find_gpg"] = lambda: None
            ok_arc = _pack_verify_arc("v-ok.tar.gz")
            cmd_verify(str(ok_arc), str(tmp / "sc-v-ok"), root=v_checkout)

            # Each newly required legal/design path is refused when omitted and not listed in SOURCE.
            for label, drop_key, expect_sub in (
                ("NOTICE", "NOTICE", "missing required file: NOTICE"),
                ("LICENSING.md", "LICENSING.md", "missing required file: LICENSING.md"),
                ("docs/licensing", "docs/licensing/provenance.md", "missing required directory: docs/licensing/"),
                ("licenses", "licenses/vmmate/GPL-3.0.txt", "missing required directory: licenses/"),
                (
                    "docs/designs/branding-v1/src",
                    "docs/designs/branding-v1/src/icon.svg",
                    "missing required directory: docs/designs/branding-v1/src/",
                ),
            ):
                miss_arc = _pack_verify_arc(f"v-miss-{label.replace('/', '_')}.tar.gz", drop={drop_key})
                _expect_fail(
                    lambda a=str(miss_arc), s=str(tmp / f"sc-miss-{label.replace('/', '_')}"): cmd_verify(a, s, root=v_checkout),
                    expect_sub,
                    f"verify refuses missing {label}",
                )

            # When listed in SOURCE as left out, verify succeeds and prints 'note left out: ...'.
            import contextlib
            import io

            excl_list = ["NOTICE", "docs/licensing"]
            left_arc = _pack_verify_arc(
                "v-leftout.tar.gz",
                extra={
                    "SOURCE": (
                        render_source_file("0.1.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", excl_list).encode(),
                        False,
                    )
                },
                drop={"NOTICE", "docs/licensing/provenance.md"},
            )
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                cmd_verify(str(left_arc), str(tmp / "sc-v-leftout"), root=v_checkout)
            assert "note left out: NOTICE, docs/licensing" in buf.getvalue(), buf.getvalue()

            # SOURCE whose 'paths left out' count disagrees with its listed paths fails.
            bad_src_arc = _pack_verify_arc(
                "v-bad-source.tar.gz",
                extra={
                    "SOURCE": (
                        b"product: VMMate\nversion: 0.1.0\ncommit: "
                        + b"a" * 40
                        + b"\ntree: "
                        + b"b" * 40
                        + b"\ncommit date: 2026-12-23T00:00:00+00:00\npaths left out: 2\nNOTICE\n",
                        False,
                    )
                },
            )
            _expect_fail(
                lambda: cmd_verify(str(bad_src_arc), str(tmp / "sc-v-bad-source"), root=v_checkout),
                "disagrees with 1 listed path",
                "verify refuses SOURCE count mismatch",
            )

            for bad_doc in ("docs/designs/branding-v1/preview.png", "docs/compat/report.md", "docs/other.md"):
                bad_arc = _pack_verify_arc(f"v-bad-{bad_doc.replace('/', '_')}.tar.gz", {bad_doc: (b"nope\n", False)})
                _expect_fail(
                    lambda a=str(bad_arc), s=str(tmp / f"sc-{bad_doc.replace('/', '_')}"): cmd_verify(a, s, root=v_checkout),
                    f"non-carried docs file present in archive: {bad_doc}",
                    f"verify refuses {bad_doc}",
                )

            for bad_file in sorted(NOT_CARRIED_FILES):
                bad_arc = _pack_verify_arc(f"v-bad-{bad_file.replace('/', '_')}.tar.gz", {bad_file: (b"# internal\n", False)})
                _expect_fail(
                    lambda a=str(bad_arc), s=str(tmp / f"sc-{bad_file.replace('/', '_')}"): cmd_verify(a, s, root=v_checkout),
                    f"NOT_CARRIED_FILES entry present in archive: {bad_file}",
                    f"verify refuses {bad_file}",
                )

            for bad_pfx in NOT_CARRIED_PREFIXES:
                bad_pfile = bad_pfx + "words.txt"
                bad_arc = _pack_verify_arc(
                    f"v-bad-{bad_pfile.replace('/', '_')}.tar.gz",
                    {bad_pfile: (b"# word list\n", False)},
                )
                _expect_fail(
                    lambda a=str(bad_arc), s=str(tmp / f"sc-{bad_pfile.replace('/', '_')}"): cmd_verify(a, s, root=v_checkout),
                    f"NOT_CARRIED_PREFIXES entry present in archive: {bad_pfile}",
                    f"verify refuses {bad_pfile}",
                )

            priv_arc = _pack_verify_arc(
                "v-priv.tar.gz",
                {"scripts/leak.py": (b"x = '/Us" + b"ers/" + b"alice/secret'\n", False)},
            )
            _expect_fail(
                lambda: cmd_verify(str(priv_arc), str(tmp / "sc-v-priv"), root=v_checkout),
                "scripts/leak.py:1:",
                "verify refuses private text",
            )

            # Verify --version / crate version / top-folder / malformed SOURCE handling.
            rel_source = render_source_file(
                "1.0.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", [], crate_version="0.1.0"
            ).encode()
            rel_arc = _pack_verify_arc(
                "v-rel-ok.tar.gz",
                extra={"SOURCE": (rel_source, False)},
                top_dir="vmmate-1.0.0-source",
            )
            cmd_verify(str(rel_arc), str(tmp / "sc-v-rel-ok"), root=v_checkout)

            same_rel_source = render_source_file(
                "0.1.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", [], crate_version="0.1.0"
            ).encode()
            same_rel_arc = _pack_verify_arc(
                "v-rel-same.tar.gz",
                extra={"SOURCE": (same_rel_source, False)},
                top_dir="vmmate-0.1.0-source",
            )
            cmd_verify(str(same_rel_arc), str(tmp / "sc-v-rel-same"), root=v_checkout)

            bad_cver_source = render_source_file(
                "1.0.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", [], crate_version="0.2.0"
            ).encode()
            bad_cver_arc = _pack_verify_arc(
                "v-bad-cver.tar.gz",
                extra={"SOURCE": (bad_cver_source, False)},
                top_dir="vmmate-1.0.0-source",
            )
            _expect_fail(
                lambda: cmd_verify(str(bad_cver_arc), str(tmp / "sc-v-bad-cver"), root=v_checkout),
                "SOURCE crate version '0.2.0' does not match",
                "verify refuses wrong crate version line",
            )

            no_cver_bad_arc = _pack_verify_arc(
                "v-nocver-bad.tar.gz",
                extra={
                    "SOURCE": (
                        render_source_file("1.0.0", "a" * 40, "b" * 40, "2026-12-23T00:00:00+00:00", []).encode(),
                        False,
                    )
                },
                top_dir="vmmate-1.0.0-source",
            )
            _expect_fail(
                lambda: cmd_verify(str(no_cver_bad_arc), str(tmp / "sc-v-nocver-bad"), root=v_checkout),
                "SOURCE version '1.0.0' does not match",
                "verify refuses version mismatch without crate version line",
            )

            bad_top_rel_arc = _pack_verify_arc(
                "v-bad-top-rel.tar.gz",
                extra={"SOURCE": (rel_source, False)},
                top_dir="vmmate-0.1.0-source",
            )
            _expect_fail(
                lambda: cmd_verify(str(bad_top_rel_arc), str(tmp / "sc-v-bad-top-rel"), root=v_checkout),
                "does not match SOURCE version '1.0.0'",
                "verify refuses mismatched top folder with crate version",
            )

            bad_top_def_arc = _pack_verify_arc(
                "v-bad-top-def.tar.gz",
                top_dir="vmmate-1.0.0-source",
            )
            _expect_fail(
                lambda: cmd_verify(str(bad_top_def_arc), str(tmp / "sc-v-bad-top-def"), root=v_checkout),
                "does not match SOURCE version '0.1.0'",
                "verify refuses mismatched top folder without crate version",
            )

            good_hdr = (
                "product: VMMate\n"
                "version: 1.0.0\n"
                "crate version: 0.1.0\n"
                f"commit: {'a' * 40}\n"
                f"tree: {'b' * 40}\n"
                "commit date: 2026-12-23T00:00:00+00:00\n"
                "paths left out: 0\n"
            )
            for tag, bad_src_text, top_nm, expect_sub in (
                (
                    "dup-ver",
                    good_hdr.replace("version: 1.0.0\n", "version: 1.0.0\nversion: 1.0.0\n", 1),
                    "vmmate-1.0.0-source",
                    "duplicate 'version' line",
                ),
                (
                    "dup-cver",
                    good_hdr.replace("crate version: 0.1.0\n", "crate version: 0.1.0\ncrate version: 0.1.0\n", 1),
                    "vmmate-1.0.0-source",
                    "duplicate 'crate version' line",
                ),
                (
                    "malformed-cver-nospace",
                    good_hdr.replace("crate version: 0.1.0\n", "crate version:0.1.0\n", 1),
                    "vmmate-1.0.0-source",
                    "malformed header line",
                ),
                (
                    "malformed-cver-empty",
                    good_hdr.replace("crate version: 0.1.0\n", "crate version: \n", 1),
                    "vmmate-1.0.0-source",
                    "malformed value for 'crate version'",
                ),
                (
                    "malformed-cver-trail",
                    good_hdr.replace("crate version: 0.1.0\n", "crate version: 0.1.0 \n", 1),
                    "vmmate-1.0.0-source",
                    "malformed value for 'crate version'",
                ),
                (
                    "unknown-key",
                    good_hdr.replace("crate version: 0.1.0\n", "crate-version: 0.1.0\n", 1),
                    "vmmate-1.0.0-source",
                    "unexpected header key",
                ),
                (
                    "missing-ver",
                    good_hdr.replace("version: 1.0.0\n", "", 1),
                    "vmmate-1.0.0-source",
                    "missing required header line",
                ),
                (
                    "bad-rel-ver",
                    good_hdr.replace("version: 1.0.0\n", "version: 01.0.0\n", 1),
                    "vmmate-01.0.0-source",
                    "invalid version",
                ),
                (
                    "bad-rel-ver-pre",
                    good_hdr.replace("version: 1.0.0\n", "version: 1.0.0-rc1\n", 1),
                    "vmmate-1.0.0-rc1-source",
                    "invalid version",
                ),
            ):
                msrc_arc = _pack_verify_arc(
                    f"v-msrc-{tag}.tar.gz",
                    extra={"SOURCE": (bad_src_text.encode(), False)},
                    top_dir=top_nm,
                )
                _expect_fail(
                    lambda a=str(msrc_arc), s=str(tmp / f"sc-msrc-{tag}"): cmd_verify(a, s, root=v_checkout),
                    expect_sub,
                    f"verify refuses SOURCE {tag}",
                )

            # End-to-end cmd_make + cmd_verify with and without --version, and bad --version refusal.
            mv_repo = tmp / "mv-repo"
            mv_cache = tmp / "mv-cache"
            mv_cache.mkdir()
            shutil.copyfile(dummy_bottle_tgz, mv_cache / "libfoo-1.0.tar.gz")
            (mv_cache / "libfoo.rb").write_text(f'sha256 "{dummy_bottle_sha}"\n', encoding="utf-8")
            shutil.copyfile(dummy_ft_tgz, mv_cache / "freetype-2.0.tar.xz")
            shutil.copyfile(dummy_wine_tgz, mv_cache / "crossover-sources-1.0.tar.gz")
            shutil.copyfile(dummy_ff_tgz, mv_cache / "ffmpeg-1.0.tar.xz")
            (mv_cache / "ffmpeg-1.0.tar.xz.asc").write_bytes(b"-----BEGIN PGP SIGNATURE-----\nfake\n")
            shutil.copyfile(dummy_part_tgz, mv_cache / "icu4c-1.0-sources.tgz")

            mvk_dep_specs = (
                ("cereal", "cereal_repo_revision", "cereal-11111111.tar.gz"),
                ("vulkan-headers", "Vulkan-Headers_repo_revision", "Vulkan-Headers-11111111.tar.gz"),
                ("spirv-cross", "SPIRV-Cross_repo_revision", "SPIRV-Cross-11111111.tar.gz"),
                ("spirv-tools", "SPIRV-Tools_repo_revision", "SPIRV-Tools-11111111.tar.gz"),
                ("spirv-headers", "SPIRV-Headers_repo_revision", "SPIRV-Headers-11111111.tar.gz"),
                ("vulkan-tools", "Vulkan-Tools_repo_revision", "Vulkan-Tools-11111111.tar.gz"),
                ("volk", "Volk_repo_revision", "Volk-11111111.tar.gz"),
            )
            mv_mvk_entries = [
                ("MoltenVK-1.4.0", tarfile.DIRTYPE, b""),
                ("MoltenVK-1.4.0/ExternalRevisions", tarfile.DIRTYPE, b""),
            ]
            mv_mvk_rows: list[str] = []
            for dname, rev_file, dfname in mvk_dep_specs:
                dfp = mv_cache / dfname
                dfp.write_bytes(f"fake-{dname}\n".encode())
                dsha = sha256_file(dfp)
                mv_mvk_entries.append(
                    (f"MoltenVK-1.4.0/ExternalRevisions/{rev_file}", tarfile.REGTYPE, f"{dep_rev}\n".encode())
                )
                mv_mvk_rows.append(
                    f"{dname}\t{dep_rev}\t{dsha}\t{dfname}\thttps://example.invalid/{dname}/{dep_rev}.tar.gz"
                )
            mv_mvk_tgz = mv_cache / "MoltenVK-1.4.0.tar.gz"
            _make_raw_targz(mv_mvk_tgz, mv_mvk_entries)
            mv_mvk_sha = sha256_file(mv_mvk_tgz)

            for rel in (
                "engine/arm64/deps.py",
                "engine/deps-sources.tsv",
                "engine/deps.sha256",
                "engine/notices.tsv",
                "engine/build-v2.sh",
                "engine/media/ffmpeg/build.sh",
                "engine/media/ffmpeg/ffmpeg-release-key.asc",
                "scripts/resource-parts.tsv",
                ".cargo/config.toml",
                "rust-toolchain.toml",
            ):
                dst = mv_repo / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                dst.write_bytes(read_reg(v_checkout / rel))
            (mv_repo / "engine/moltenvk-sources.tsv").write_text(
                f"# dylib-sha256: {mvk_dylib_sha}\n"
                f"moltenvk\t1.4.0\t{mv_mvk_sha}\tMoltenVK-1.4.0.tar.gz\t"
                f"https://example.invalid/MoltenVK/{mvk_tag_rev}.tar.gz\n"
                + "\n".join(mv_mvk_rows)
                + "\n",
                encoding="utf-8",
            )
            for rel, content in (
                ("Cargo.toml", '[workspace]\nmembers = ["crates/vmmate"]\n'),
                ("Cargo.lock", "# lock\n"),
                ("LICENSE", "GPL\n"),
                ("NOTICE", "VMMate NOTICE\n"),
                ("LICENSING.md", "# Licensing\n"),
                ("docs/licensing/provenance.md", "# Provenance\n"),
                ("licenses/vmmate/GPL-3.0.txt", "GPL text\n"),
                ("docs/designs/branding-v1/src/icon.svg", "<svg/>\n"),
                ("crates/vmmate/Cargo.toml", '[package]\nname = "vmmate"\nversion = "0.1.0"\n'),
                ("crates/vmmate/src/lib.rs", "pub fn ok() {}\n"),
                ("crates/vmmate/release-entitlements.plist", "<plist/>\n"),
                ("engine/arm64/loader-entitlements.plist", "<plist/>\n"),
                ("engine/build-arm64.sh", "#!/bin/sh\n"),
                ("engine/install-llvm-mingw.sh", "#!/bin/sh\nVER=20250920\n"),
                ("engine/patches/0001-demo.patch", "--- a\n+++ b\n"),
                ("scripts/package.sh", "#!/bin/sh\n"),
            ):
                dst = mv_repo / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                dst.write_text(content, encoding="utf-8")
            run_cmd(["git", "-C", str(mv_repo), "init", "-q"], env=git_env)
            run_cmd(["git", "-C", str(mv_repo), "add", "-A"], env=git_env)
            run_cmd(["git", "-C", str(mv_repo), "commit", "-q", "-m", "init"], env=git_env)
            mv_commit = run_cmd(["git", "-C", str(mv_repo), "rev-parse", "--verify", "HEAD^{commit}"]).stdout.strip()
            mv_meta = run_cmd(["git", "-C", str(mv_repo), "show", "-s", "--format=%T%n%cI", mv_commit]).stdout.splitlines()
            mv_tree, mv_date = mv_meta[0], mv_meta[1]

            for bad_ver in ("", "1.0", "01.0.0", "1.0.0-rc1", "v1.0.0"):
                bad_out = tmp / f"mv-bad-{bad_ver or 'empty'}.tar.gz"
                _expect_fail(
                    lambda o=str(bad_out), v=bad_ver: cmd_make(o, str(mv_cache), version_arg=v, root=mv_repo),
                    "invalid version",
                    f"cmd_make refuses --version {bad_ver!r}",
                )
                assert not bad_out.exists(), f"cmd_make wrote archive for bad --version {bad_ver!r}"

            saved_find_cargo = g["find_cargo"]
            saved_run_cmd = g["run_cmd"]

            def _fake_run_cmd(
                argv: list[str],
                *,
                cwd: Path | None = None,
                env: dict[str, str] | None = None,
                text: bool = True,
            ) -> subprocess.CompletedProcess:
                if argv and argv[0] == "__fake_cargo__":
                    if len(argv) >= 2 and argv[1] == "vendor":
                        assert cwd is not None
                        vdir = Path(cwd) / "vendor"
                        vdir.mkdir(exist_ok=True)
                        (vdir / "dummy.txt").write_bytes(b"vendored\n")
                    return subprocess.CompletedProcess(argv, 0, "" if text else b"", "" if text else b"")
                return saved_run_cmd(argv, cwd=cwd, env=env, text=text)

            try:
                g["find_cargo"] = lambda: "__fake_cargo__"
                g["run_cmd"] = _fake_run_cmd

                mv_def_arc = tmp / "mv-default.tar.gz"
                cmd_make(str(mv_def_arc), str(mv_cache), root=mv_repo)
                sc_mv_def = tmp / "sc-mv-def"
                cmd_verify(str(mv_def_arc), str(sc_mv_def), root=mv_repo)
                def_root = sc_mv_def / "vmmate-0.1.0-source"
                assert def_root.is_dir()
                def_src_text = read_reg(def_root / "SOURCE").decode("utf-8")
                assert def_src_text == render_source_file("0.1.0", mv_commit, mv_tree, mv_date, [])
                assert "crate version:" not in def_src_text
                def_bmd_text = read_reg(def_root / "BUILDING.md").decode("utf-8")
                assert "# Building VMMate 0.1.0 from this source archive" in def_bmd_text

                mv_rel_arc = tmp / "mv-release.tar.gz"
                cmd_make(str(mv_rel_arc), str(mv_cache), version_arg="1.0.0", root=mv_repo)
                sc_mv_rel = tmp / "sc-mv-rel"
                cmd_verify(str(mv_rel_arc), str(sc_mv_rel), root=mv_repo)
                rel_root = sc_mv_rel / "vmmate-1.0.0-source"
                assert rel_root.is_dir()
                rel_src_text = read_reg(rel_root / "SOURCE").decode("utf-8")
                assert rel_src_text == render_source_file(
                    "1.0.0", mv_commit, mv_tree, mv_date, [], crate_version="0.1.0"
                )
                assert "version: 1.0.0\ncrate version: 0.1.0\n" in rel_src_text
                rel_bmd_text = read_reg(rel_root / "BUILDING.md").decode("utf-8")
                assert "# Building VMMate 1.0.0 from this source archive" in rel_bmd_text
                assert "complete corresponding source of VMMate 1.0.0:" in rel_bmd_text
                assert "VMMate 0.1.0" not in rel_bmd_text

                mv_mismatch_def = tmp / "vmmate-1.0.0-source.tar.gz"
                _expect_fail(
                    lambda: cmd_make(str(mv_mismatch_def), str(mv_cache), root=mv_repo),
                    "says 1.0.0 but the archive is version 0.1.0",
                    "cmd_make refuses mismatched output name without --version",
                )
                assert not mv_mismatch_def.exists()

                mv_mismatch_rel = tmp / "vmmate-0.1.0-source.tar.gz"
                _expect_fail(
                    lambda: cmd_make(str(mv_mismatch_rel), str(mv_cache), version_arg="1.0.0", root=mv_repo),
                    "says 0.1.0 but the archive is version 1.0.0",
                    "cmd_make refuses mismatched output name with --version",
                )
                assert not mv_mismatch_rel.exists()

                mv_match_rel = tmp / "vmmate-1.0.0-source.tar.gz"
                cmd_make(str(mv_match_rel), str(mv_cache), version_arg="1.0.0", root=mv_repo)
                assert mv_match_rel.is_file()
            finally:
                g["find_cargo"] = saved_find_cargo
                g["run_cmd"] = saved_run_cmd
        finally:
            g["find_gpg"] = saved_find_gpg

        # 7. Reproducible tar writer: two runs produce identical bytes, deterministic metadata.
        f1 = tmp / "a.txt"
        f1.write_bytes(b"hello\n")
        f2 = tmp / "run.sh"
        f2.write_bytes(b"#!/bin/sh\necho ok\n")
        t1, t2 = tmp / "out1.tar.gz", tmp / "out2.tar.gz"
        write_reproducible_targz(t1, "vmmate-0.1.0-source", {"b/run.sh": (f2, True), "a.txt": (f1, False)}, 1700000000)
        write_reproducible_targz(t2, "vmmate-0.1.0-source", {"a.txt": (f1, False), "b/run.sh": (f2, True)}, 1700000000)
        b1, b2 = t1.read_bytes(), t2.read_bytes()
        assert b1 == b2, "reproducible tar writer produced different bytes!"
        assert b1[4:8] == b"\x00\x00\x00\x00", "gzip header mtime must be 0"
        with tarfile.open(t1, mode="r:gz") as tf:
            ms = tf.getmembers()
            assert [m.name for m in ms] == [
                "vmmate-0.1.0-source",
                "vmmate-0.1.0-source/a.txt",
                "vmmate-0.1.0-source/b",
                "vmmate-0.1.0-source/b/run.sh",
            ]
            assert all(m.uid == 0 and m.gid == 0 and m.mtime == 1700000000 for m in ms)
            assert ms[1].mode == 0o644 and ms[3].mode == 0o755

        # 8. Shipped crates parser & sandbox profile builder.
        ship_tsv = tmp / "shipped-crates.tsv"
        ship_tsv.write_text(
            "# target\tcrate\tfeatures\tnote\n"
            "aarch64-apple-darwin\tvmmate\t-\tapp\n"
            "aarch64-pc-windows-gnullvm\tvmmate-rtlsync\tntdll\tstaticlib\n"
            "aarch64-pc-windows-gnullvm\tvmmate-heap\tntdll\tstaticlib\n",
            encoding="utf-8",
        )
        groups = parse_shipped_crates(ship_tsv)
        assert groups == [
            ("aarch64-apple-darwin", ["vmmate"], []),
            (
                "aarch64-pc-windows-gnullvm",
                ["vmmate-rtlsync", "vmmate-heap"],
                ["vmmate-rtlsync/ntdll", "vmmate-heap/ntdll"],
            ),
        ]
        sb = build_sandbox_profile([root, Path.home() / ".cargo/registry"])
        assert "(deny network*)" in sb and str(root.resolve()) in sb
        sb_file = tmp / "test.sb"
        sb_file.write_text(sb, encoding="utf-8")
        if sys.platform == "darwin":
            _verify_sandbox_denies_checkout(sb_file, root)

        # 9. Dangling dependency detection when excluding a workspace crate.
        dep_stage = tmp / "dep-stage"
        (dep_stage / "crates/app").mkdir(parents=True)
        (dep_stage / "crates/app/Cargo.toml").write_text(
            '[package]\nname = "app"\nversion = "0.1.0"\n[dependencies]\npriv = { path = "../priv" }\n',
            encoding="utf-8",
        )
        dangling = find_dangling_excluded_deps(dep_stage, ["crates/app"], {"crates/priv"}, {"priv"})
        assert len(dangling) == 1 and "app" in dangling[0] and "priv" in dangling[0]

    print(
        f"self-test passed in {time.monotonic() - t0:.2f}s "
        f"(pins={len(real_pins.deps)}+{len(real_pins.moltenvk)}+2+{len(real_pins.parts)}, head_tops={len(head_tops)}, docs_includes={len(docs_found)})"
    )
    return 0


# --- CLI -----------------------------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Fetch, build, and verify the VMMate corresponding-source archive.")
    p.add_argument("--self-test", action="store_true", help="Run fast offline self-tests (no network, no cargo).")
    sub = p.add_subparsers(dest="cmd")

    pf = sub.add_parser("fetch", help="Download/stage all pinned upstream source tarballs and bottle recipes.")
    pf.add_argument("cache", help="Destination cache directory.")
    pf.add_argument("--from", dest="from_dirs", action="append", default=[], help="Copy matching files from dir.")

    pm = sub.add_parser("make", help="Create reproducible corresponding-source archive from a git commit.")
    pm.add_argument("out", help="Output .tar.gz path.")
    pm.add_argument("--cache", required=True, help="Cache directory populated by 'fetch'.")
    pm.add_argument("--commit", default="HEAD", help="Git commit to archive (default: HEAD).")
    pm.add_argument("--exclude", default=None, help="File listing repo paths to leave out.")
    pm.add_argument("--work", default=None, help="Working directory for staging and vendoring.")
    pm.add_argument(
        "--version",
        default=None,
        help="Public release version (X.Y.Z without leading zeros); defaults to crates/vmmate/Cargo.toml version.",
    )

    sub.add_parser("scan", help="Scan carried working-tree files for private text.")

    pv = sub.add_parser("verify", help="Verify an untrusted source archive (and optionally build offline).")
    pv.add_argument("archive", help="Path to source .tar.gz archive.")
    pv.add_argument("scratch", help="Empty scratch directory for unpacking and logs.")
    pv.add_argument("--build", action="store_true", help="Build shipped-crates.tsv offline inside sandbox-exec.")
    pv.add_argument("--deny", dest="deny_dirs", action="append", default=[], help="Extra dir to deny in sandbox.")
    pv.add_argument("--target-dir", default=None, help="CARGO_TARGET_DIR for --build (default: <scratch>/target).")
    return p


def main(argv: list[str]) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()
    if args.cmd == "fetch":
        return cmd_fetch(args.cache, args.from_dirs)
    if args.cmd == "make":
        return cmd_make(args.out, args.cache, args.commit, args.exclude, args.work, args.version)
    if args.cmd == "scan":
        return cmd_scan()
    if args.cmd == "verify":
        return cmd_verify(
            args.archive,
            args.scratch,
            do_build=args.build,
            deny_args=args.deny_dirs,
            target_dir_arg=args.target_dir,
        )
    parser.print_help(sys.stderr)
    return 2


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (AppSourceError, OSError, tarfile.TarError, tomllib.TOMLDecodeError) as err:
        sys.stderr.write(f"app-source.py: error: {err}\n")
        sys.exit(1)
