#!/usr/bin/env python3 -I
import argparse
import calendar
import datetime
import fcntl
import hashlib
import json
import os
import plistlib
import re
import runpy
import secrets
import stat
import struct
import sys
import urllib.parse
import zipfile
import zlib
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

sys.dont_write_bytecode = True

TRUSTED_ROOT = Path(__file__).resolve().parents[2]
VERSION_RE = re.compile(r"^(?:0|[1-9][0-9]{0,8})\.(?:0|[1-9][0-9]{0,8})\.(?:0|[1-9][0-9]{0,8})$")
BUILD_RE, DATE_RE = re.compile(r"^[1-9][0-9]{0,17}$"), re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$")
HEX40_RE, HEX64_RE, HEX64_CI_RE = (
    re.compile(r"^[0-9a-f]{40}$"),
    re.compile(r"^[0-9a-f]{64}$"),
    re.compile(r"^[0-9a-fA-F]{64}$"),
)
UUID_RE = re.compile(r"^[0-9a-fA-F]{8}-(?:[0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$")
DOMAIN_RE = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$")
TLD_RE, PATH_RE, PLACEHOLDER_RE, BAD_PCT_RE = (
    re.compile(r"^[a-z]{2,63}$"),
    re.compile(r"^[A-Za-z0-9/._~%+-]+$"),
    re.compile(r"<[^<>\n]+>"),
    re.compile(r"%(?![0-9A-Fa-f]{2})"),
)
BAD_HOST_SUFFIXES, BAD_EXAMPLE_DOMAINS = (
    (".local", ".localhost", ".invalid", ".example", ".test"),
    ("example.com", "example.net", "example.org"),
)
DRAFT_PATTERNS = (
    ("DRAFT FOR LAWYER", re.compile(r"\bdraft\s+for\s+lawyer\b", re.IGNORECASE)),
    ("draft for counsel", re.compile(r"\bdraft\s+for\s+counsel\b", re.IGNORECASE)),
    ("awaits counsel", re.compile(r"\bawaits\s+counsel\b", re.IGNORECASE)),
    ("no release exists yet", re.compile(r"\bno\s+release\s+exists\s+yet\b", re.IGNORECASE)),
    ("no grant is in force", re.compile(r"\bno\s+grant\s+(?:is\s+)?in\s+force\b", re.IGNORECASE)),
    ("no licence has been granted", re.compile(r"\bno\s+licen[cs]e\s+(?:has\s+been\s+)?granted\b", re.IGNORECASE)),
    (
        "nothing in this repository is published",
        re.compile(r"\bnothing\s+in\s+this\s+repository\s+is\s+published\b", re.IGNORECASE),
    ),
)
URL_TOKEN_SPLIT_RE = re.compile(r"[^a-z0-9]+")
OFFER_VERSION_LINE_RE = re.compile(r"^\s*vmmate\s+version\s*:", re.IGNORECASE)
OFFER_FREEZE_LINE_RE = re.compile(r"^\s*vmmate\s+freeze\s*:", re.IGNORECASE)
MANIFEST_KEYS = frozenset({"version", "freeze", "date", "offer_url", "offer_sha256"})
MUTABLE_SEGS = frozenset(
    {
        "latest",
        "main",
        "master",
        "head",
        "develop",
        "nightly",
        "canary",
        "edge",
        "snapshot",
        "snapshots",
        "branch",
        "branches",
        "heads",
    }
)
VMMATE_LICENSES = ("GPL-3.0.txt", "LGPL-2.1.txt", "CC0-1.0.txt")
GPL3_SHA256 = "3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986"
LICENSING_REQUIRED_IDS = ("GPL-3.0-or-later", "LGPL-2.1-or-later", "CC0-1.0")
VMMATE_REPO_LIC_FILES = frozenset({"SOURCES.tsv", *VMMATE_LICENSES})
VMMATE_APP_LIC_FILES = frozenset({"LICENSE", "LICENSING.md", "NOTICE", "SOURCES.tsv", *VMMATE_LICENSES})
LOADER_DIR = "Contents/SharedSupport/engine/Contents/Resources/wine/lib/wine/aarch64-unix"
REQUIRED_LOADER_REL = f"{LOADER_DIR}/wine.app/Contents/Info.plist"
OPTIONAL_LOADER_RELS = tuple(
    f"{LOADER_DIR}/{n}.app/Contents/Info.plist" for n in ("wine-low", "wine-game", "wine-low-game")
)
ENGINE_MANIFEST_REL = "Contents/SharedSupport/engine/Contents/Resources/vmmate-engine.json"
PROVENANCE_REL, NOTICES_REL = "Contents/Resources/vmmate-provenance.json", "Contents/Resources/NOTICES"
VMMATE_LICENSES_REL, WINE_LGPL_REL, WINE_LICENSE_REL, WINE_AUTHORS_REL = (
    "Contents/Resources/licenses/vmmate",
    "Contents/Resources/licenses/Wine-LGPL-2.1.txt",
    "Contents/Resources/licenses/Wine-LICENSE.txt",
    "Contents/Resources/licenses/Wine-AUTHORS.txt",
)
WINE_LEGAL_RELS = (WINE_LGPL_REL, WINE_LICENSE_REL, WINE_AUTHORS_REL)
STATE_LOCK, STATE_FILE, STATE_SCHEMA = "build-number.lock", "build-number.json", 1
MAX_SMALL, MAX_BIG = 64 * 1024, 16 * 1024 * 1024
_NS_CACHE: Dict[str, Dict[str, Any]] = {}


class PolicyError(Exception):
    pass


def require(cond: Any, msg: str) -> None:
    if not cond:
        raise PolicyError(msg)


def _guard(label: str, fn: Any, *args: Any, **kw: Any) -> Any:
    try:
        return fn(*args, **kw)
    except (OSError, ValueError, UnicodeDecodeError) as exc:
        raise PolicyError(f"{label}: {exc}")


def _trusted_ns(rel: str) -> Dict[str, Any]:
    ns = _NS_CACHE.get(rel)
    if ns is None:
        cur = TRUSTED_ROOT
        for part in Path(rel).parts:
            cur = cur / part
            st = _guard(str(cur), cur.lstat)
            require(not stat.S_ISLNK(st.st_mode), f"trusted script symlink refused: {cur}")
        require(stat.S_ISREG(st.st_mode), f"trusted script not regular: {cur}")
        ns = _NS_CACHE[rel] = runpy.run_path(str(cur))
    return ns


def _pi() -> Dict[str, Any]:
    return _trusted_ns("scripts/pkg-integrity.py")


def _cl() -> Dict[str, Any]:
    return _trusted_ns("scripts/check-licences.py")


def _read_bytes(path: Path, max_bytes: Optional[int], label: str) -> bytes:
    return _guard(label, _pi()["_read_bytes_nofollow"], str(path), max_bytes=max_bytes)


def _loads_json(raw: bytes, label: str) -> Dict[str, Any]:
    return _guard(label, _pi()["_loads_release_json_object"], raw, label)


def _utf8(raw: bytes, label: str) -> str:
    return _guard(f"{label} UTF-8", raw.decode, "utf-8")


def _check_lic(data: bytes, label: str) -> None:
    prob = _cl()["licence_text_problem"](data)
    require(prob is None, f"{label}: {prob}")
    require(bool(data.strip()), f"{label}: whitespace-only")


def find_draft_marker(text: str) -> Optional[str]:
    for label, pat in DRAFT_PATTERNS:
        if pat.search(text):
            return label
    return None


def _require_no_draft(text: str, label: str) -> None:
    hit = find_draft_marker(text)
    require(hit is None, f"{label} contains draft/pre-release marker: {hit}")


def _check_offer_binding(text: str, ver: str, freeze: str, offer_url: str, label: str) -> None:
    _require_no_draft(text, label)
    lines = text.splitlines()
    ver_line, frz_line = f"vmmate version: {ver}", f"vmmate freeze: {freeze}"
    require(
        [l for l in lines if OFFER_VERSION_LINE_RE.match(l)] == [ver_line],
        f"{label} must contain exact standalone line {ver_line!r} exactly once",
    )
    require(
        [l for l in lines if OFFER_FREEZE_LINE_RE.match(l)] == [frz_line],
        f"{label} must contain exact standalone line {frz_line!r} exactly once",
    )
    require(offer_contains_exact_url_token(text, offer_url), f"{label} missing exact offer_url token")


def _read_rel(base: Path, rel: str, max_bytes: int) -> bytes:
    _guard(rel, _pi()["_check_no_symlink_components"], str(base), rel)
    return _read_bytes(base / rel, max_bytes, rel)


def _ensure_external(path: Path, repo_root: Path, label: str) -> None:
    require(
        path.is_absolute() and not path.resolve().is_relative_to(repo_root.resolve()),
        f"{label} must be absolute and external to repo: {path}",
    )


def validate_version(version: Any) -> str:
    require(isinstance(version, str) and VERSION_RE.fullmatch(version), f"invalid version {version!r}")
    return version


def offer_contains_exact_url_token(text: str, offer_url: str) -> bool:
    return any(tok == offer_url or tok.lstrip("([\"'").rstrip(".,;:)]\"'") == offer_url for tok in text.split())


def validate_build_number(build: Any) -> int:
    require(not isinstance(build, bool) and isinstance(build, (int, str)), f"invalid build number {build!r}")
    s = str(build)
    require(BUILD_RE.fullmatch(s) and 1 <= int(s) <= (10**18) - 1, f"invalid build number {build!r}")
    return int(s)


def _validated_url_segments(url: Any) -> List[str]:
    require(
        isinstance(url, str) and 0 < len(url) <= 2048 and all(33 <= ord(c) < 127 for c in url), "offer_url invalid"
    )
    require(
        url.startswith("https://")
        and not any(c in url for c in "\\[]<>?#")
        and "[LINK" not in url
        and not PLACEHOLDER_RE.search(url),
        f"offer_url invalid: {url!r}",
    )
    p = urllib.parse.urlsplit(url)
    require(
        p.scheme == "https"
        and not p.query
        and not p.fragment
        and "@" not in p.netloc
        and p.username is None
        and p.password is None,
        f"offer_url invalid: {url!r}",
    )
    require(_guard("offer_url port", lambda: p.port) in (None, 443), f"offer_url non-443 port: {url!r}")
    host = (p.hostname or "").lower()
    require(
        p.netloc in (host, f"{host}:443") and url == f"https://{p.netloc}{p.path}",
        f"offer_url noncanonical authority: {url!r}",
    )
    require(
        DOMAIN_RE.fullmatch(host)
        and host != "localhost"
        and not host.endswith(BAD_HOST_SUFFIXES)
        and host not in BAD_EXAMPLE_DOMAINS
        and not any(host.endswith("." + d) for d in BAD_EXAMPLE_DOMAINS)
        and TLD_RE.fullmatch(host.rsplit(".", 1)[-1]),
        f"offer_url invalid host: {url!r}",
    )
    require(
        p.path.startswith("/")
        and p.path != "/"
        and "//" not in p.path
        and PATH_RE.fullmatch(p.path)
        and not BAD_PCT_RE.search(p.path),
        f"offer_url invalid path: {url!r}",
    )
    dec = _guard("offer_url path decode", urllib.parse.unquote, p.path, "utf-8", "strict")
    require(
        dec.count("/") == p.path.count("/")
        and "%" not in dec
        and not any(c in dec for c in "\\[]<>?#")
        and all(ord(c) >= 32 and not (127 <= ord(c) <= 159) for c in dec),
        f"offer_url unsafe decoded path: {url!r}",
    )
    segs = [s for s in dec.split("/") if s]
    require(
        segs
        and all(
            s not in (".", "..")
            and s.lower() not in MUTABLE_SEGS
            and not any(tok in MUTABLE_SEGS for tok in URL_TOKEN_SPLIT_RE.split(s.lower()) if tok)
            for s in segs
        ),
        f"offer_url mutable/dot segment: {url!r}",
    )
    return segs


def validate_immutable_https_url(url: Any) -> str:
    _validated_url_segments(url)
    return url


def load_release_manifest(manifest_path: str, repo_root: Optional[Path] = None) -> Dict[str, str]:
    require(isinstance(manifest_path, str) and bool(manifest_path), "VMM_PKG_RELEASE is required")
    mp = Path(manifest_path)
    require(mp.is_absolute(), f"VMM_PKG_RELEASE must be absolute: {manifest_path!r}")
    if repo_root is not None:
        _ensure_external(mp, repo_root, "VMM_PKG_RELEASE")
    obj = _loads_json(_read_bytes(mp, MAX_SMALL, "VMM_PKG_RELEASE"), "VMM_PKG_RELEASE")
    require(
        set(obj) == MANIFEST_KEYS and all(isinstance(obj[k], str) for k in MANIFEST_KEYS),
        "VMM_PKG_RELEASE schema mismatch",
    )
    ver = validate_version(obj["version"])
    require(
        HEX40_RE.fullmatch(obj["freeze"]) and DATE_RE.fullmatch(obj["date"]), "invalid manifest freeze or date"
    )
    _guard("manifest date", datetime.date.fromisoformat, obj["date"])
    segs = _validated_url_segments(obj["offer_url"])
    require(
        any(s in (f"v{ver}", ver, obj["freeze"]) for s in segs),
        f"offer_url path must identify cut as complete v{ver}, {ver}, or freeze segment: {obj['offer_url']!r}",
    )
    require(HEX64_RE.fullmatch(obj["offer_sha256"]), "invalid manifest sha256")
    return {k: obj[k] for k in MANIFEST_KEYS}


def validate_notice_file(notice_path: Path) -> bytes:
    raw = _read_bytes(notice_path, MAX_BIG, "NOTICE")
    _check_lic(raw, "NOTICE")
    _require_no_draft(_utf8(raw, "NOTICE"), "NOTICE")
    return raw


def validate_licensing_file(licensing_path: Path) -> bytes:
    raw = _read_bytes(licensing_path, MAX_BIG, "LICENSING.md")
    _check_lic(raw, "LICENSING.md")
    text = _utf8(raw, "LICENSING.md")
    _require_no_draft(text, "LICENSING.md")
    for lid in LICENSING_REQUIRED_IDS:
        require(
            re.search(rf"(?<![A-Za-z0-9-]){re.escape(lid)}(?![A-Za-z0-9-])", text),
            f"LICENSING.md must name {lid}",
        )
    return raw


def _check_vmmate_legal_entries(ldir: Path, allowed: Set[str], required: Set[str], label: str) -> None:
    entries = list(_guard(label, ldir.iterdir))
    names = {p.name for p in entries}
    extra = sorted(names - allowed)
    require(not extra, f"unexpected file(s) in {label}: {', '.join(extra)}")
    missing = sorted(required - names)
    require(not missing, f"missing file(s) in {label}: {', '.join(missing)}")
    for p in entries:
        _require_reg_file(p, f"{label}/{p.name}")


def validate_release_inputs(
    repo_root: str,
    manifest_path: str,
    offer_path: str,
    expected_freeze: Optional[str] = None,
    expected_version: Optional[str] = None,
) -> Dict[str, Any]:
    root, pi = Path(repo_root), _pi()
    m = load_release_manifest(manifest_path, root)
    if expected_version:
        require(m["version"] == expected_version, f"manifest version {m['version']} != {expected_version}")
    if expected_freeze:
        require(
            m["freeze"] == _guard("freeze", pi["_canonicalize_freeze"], str(root), expected_freeze),
            "manifest freeze != VMM_PKG_FREEZE",
        )
    head, clean = pi["_git_repo_state"](str(root))
    require(head == m["freeze"], "git HEAD != manifest freeze")
    require(clean is True, "git checkout is dirty (release requires a clean working tree)")
    notice_b = validate_notice_file(root / "NOTICE")
    lic_b = _read_bytes(root / "LICENSE", MAX_BIG, "LICENSE")
    _check_lic(lic_b, "LICENSE")
    _require_no_draft(_utf8(lic_b, "LICENSE"), "LICENSE")
    licensing_b = validate_licensing_file(root / "LICENSING.md")
    _guard("licenses/vmmate", pi["_check_no_symlink_components"], str(root), "licenses/vmmate")
    vdir = root / "licenses" / "vmmate"
    require(stat.S_ISDIR(vdir.lstat().st_mode), "licenses/vmmate not a directory")
    _check_vmmate_legal_entries(vdir, set(VMMATE_REPO_LIC_FILES), set(VMMATE_REPO_LIC_FILES), "licenses/vmmate")
    sources_tsv_b = _read_bytes(vdir / "SOURCES.tsv", MAX_BIG, "licenses/vmmate/SOURCES.tsv")
    rows, errs = pi["_parse_sources_tsv"](str(vdir))
    require(not errs, "; ".join(errs))
    smap, vlics = dict(rows), {}
    require(set(smap) == set(VMMATE_LICENSES), f"licenses/vmmate/SOURCES.tsv entries mismatch: {sorted(smap)}")
    for fn in VMMATE_LICENSES:
        require(fn in smap, f"SOURCES.tsv missing {fn}")
        data = _read_bytes(vdir / fn, MAX_BIG, f"licenses/vmmate/{fn}")
        _check_lic(data, fn)
        require(hashlib.sha256(data).hexdigest() == smap[fn], f"licenses/vmmate/{fn} sha256 mismatch")
        _require_no_draft(_utf8(data, fn), f"licenses/vmmate/{fn}")
        vlics[fn] = data
    require(
        hashlib.sha256(vlics["GPL-3.0.txt"]).hexdigest() == GPL3_SHA256,
        "licenses/vmmate/GPL-3.0.txt sha256 != GPL3_SHA256",
    )
    require(lic_b == vlics["GPL-3.0.txt"], "root LICENSE bytes != licenses/vmmate/GPL-3.0.txt")
    require(
        isinstance(offer_path, str) and bool(offer_path) and offer_path != "unresolved",
        "approved VMM_PKG_SOURCE_OFFER required",
    )
    _ensure_external(Path(offer_path), root, "VMM_PKG_SOURCE_OFFER")
    ok, info, offer_b = pi["_read_and_check_offer"](offer_path)
    require(ok and info == m["offer_sha256"], f"VMM_PKG_SOURCE_OFFER invalid/hash mismatch: {info}")
    offer_t = _utf8(offer_b, "VMM_PKG_SOURCE_OFFER")
    _check_offer_binding(offer_t, m["version"], m["freeze"], m["offer_url"], "VMM_PKG_SOURCE_OFFER")
    return {
        "manifest": m,
        "notice_bytes": notice_b,
        "license_bytes": lic_b,
        "licensing_bytes": licensing_b,
        "sources_tsv_bytes": sources_tsv_b,
        "vmmate_licenses": vlics,
        "offer_bytes": offer_b,
    }


def _write_nofollow(path: Path, data: bytes, mode: int = 0o644) -> None:
    if os.path.lexists(path):
        st = path.lstat()
        require(
            not stat.S_ISLNK(st.st_mode) and stat.S_ISREG(st.st_mode), f"refusing to overwrite non-regular: {path}"
        )
        path.unlink()
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0), mode)
    with os.fdopen(fd, "wb") as fh:
        fh.write(data)
        os.fchmod(fh.fileno(), mode)


def stage_vmmate_legal_files(app_path: str, ev: Dict[str, Any]) -> None:
    app = Path(app_path)
    _guard(VMMATE_LICENSES_REL, _pi()["_check_no_symlink_components"], str(app), VMMATE_LICENSES_REL)
    dst = app / VMMATE_LICENSES_REL
    require(stat.S_ISDIR(dst.lstat().st_mode), f"missing {VMMATE_LICENSES_REL}")
    _check_vmmate_legal_entries(dst, set(VMMATE_APP_LIC_FILES), set(VMMATE_REPO_LIC_FILES), VMMATE_LICENSES_REL)
    for fn, blob in (
        ("NOTICE", ev["notice_bytes"]),
        ("LICENSE", ev["license_bytes"]),
        ("LICENSING.md", ev["licensing_bytes"]),
    ):
        _write_nofollow(dst / fn, blob)
    _check_vmmate_legal_entries(dst, set(VMMATE_APP_LIC_FILES), set(VMMATE_APP_LIC_FILES), VMMATE_LICENSES_REL)


def verify_release_app(
    app_path: str,
    repo_root: str,
    manifest_path: str,
    offer_path: str,
    expected_freeze: Optional[str] = None,
    expected_version: Optional[str] = None,
) -> Dict[str, str]:
    ev = validate_release_inputs(repo_root, manifest_path, offer_path, expected_freeze, expected_version)
    m, app, pi = ev["manifest"], Path(app_path), _pi()
    ver, frz = m["version"], m["freeze"]
    require(
        os.path.lexists(app) and not app.is_symlink() and stat.S_ISDIR(app.lstat().st_mode),
        f"invalid app bundle: {app}",
    )

    def read_plist(rel: str) -> Dict[str, Any]:
        d = _guard(rel, plistlib.loads, _read_rel(app, rel, 256 * 1024))
        require(isinstance(d, dict), f"{rel} not dict")
        return d

    ap = read_plist("Contents/Info.plist")
    build = str(validate_build_number(ap.get("CFBundleVersion")))
    require(
        ap.get("CFBundleShortVersionString") == ver and ap.get("CFBundleVersion") == build,
        "app Info.plist version/build mismatch",
    )
    for rel in [REQUIRED_LOADER_REL, *(r for r in OPTIONAL_LOADER_RELS if os.path.lexists(app / r))]:
        lp = read_plist(rel)
        require(
            lp.get("CFBundleShortVersionString") == ver and lp.get("CFBundleVersion") == build,
            f"{rel} version/build mismatch",
        )
    require(
        _loads_json(_read_rel(app, ENGINE_MANIFEST_REL, 1024 * 1024), ENGINE_MANIFEST_REL).get("package")
        == f"vmmate {ver} (scripts/package.sh)",
        "engine manifest version mismatch",
    )
    prov = _loads_json(_read_rel(app, PROVENANCE_REL, 4 * 1024 * 1024), PROVENANCE_REL)
    src, est, so = prov.get("source"), prov.get("engine_stamp"), prov.get("source_offer")
    require(
        prov.get("mode") == "release"
        and prov.get("version") == ver
        and prov.get("build") == build
        and prov.get("freeze") == frz
        and prov.get("publishable") is True
        and isinstance(src, dict)
        and src.get("commit") == frz
        and src.get("clean") is True
        and isinstance(est, dict)
        and est.get("present") is True
        and isinstance(so, dict)
        and so.get("state") == "provided"
        and so.get("sha256") == m["offer_sha256"],
        "provenance release invariants failed",
    )
    _guard(NOTICES_REL, pi["_verify_offer_in_notices"], str(app), ev["offer_bytes"], m["offer_sha256"])
    nt = _utf8(_read_bytes(app / NOTICES_REL, MAX_BIG, NOTICES_REL), NOTICES_REL)
    _check_offer_binding(nt, ver, frz, m["offer_url"], NOTICES_REL)
    nl = nt.splitlines()
    require(bool(nl) and nl[0] == f"VMMate {ver}: licences", f"{NOTICES_REL} invariants failed")
    _guard(VMMATE_LICENSES_REL, pi["_check_no_symlink_components"], str(app), VMMATE_LICENSES_REL)
    ldir = app / VMMATE_LICENSES_REL
    require(stat.S_ISDIR(ldir.lstat().st_mode), f"missing {VMMATE_LICENSES_REL}")
    _check_vmmate_legal_entries(ldir, set(VMMATE_APP_LIC_FILES), set(VMMATE_APP_LIC_FILES), VMMATE_LICENSES_REL)
    for fn, exp in sorted(
        {
            "NOTICE": ev["notice_bytes"],
            "LICENSE": ev["license_bytes"],
            "LICENSING.md": ev["licensing_bytes"],
            "SOURCES.tsv": ev["sources_tsv_bytes"],
            **ev["vmmate_licenses"],
        }.items()
    ):
        got = _read_rel(app, f"{VMMATE_LICENSES_REL}/{fn}", MAX_BIG)
        require(got == exp, f"staged {fn} mismatch")
        _require_no_draft(_utf8(got, fn), f"staged {fn}")
    for rel in WINE_LEGAL_RELS:
        _check_lic(_read_rel(app, rel, MAX_BIG), rel)
    return {
        "version": ver,
        "build": build,
        "freeze": frz,
        "offer_sha256": m["offer_sha256"],
    }


def _check_safe_parent(d: Path, uid: int) -> None:
    st = _guard(str(d), d.lstat)
    sticky = (
        str(d) in ("/private/tmp", "/tmp", "/private/var/tmp", "/var/tmp")
        and st.st_uid == 0
        and bool(stat.S_IMODE(st.st_mode) & stat.S_ISVTX)
    )
    require(
        not stat.S_ISLNK(st.st_mode)
        and stat.S_ISDIR(st.st_mode)
        and (sticky or (st.st_uid == uid and (stat.S_IMODE(st.st_mode) & 0o022) == 0)),
        f"state_dir parent unsafe: {d}",
    )


def _format_utc_build(dt: datetime.datetime) -> int:
    return (
        dt.year * 100_000_000
        + dt.month * 1_000_000
        + dt.day * 10_000
        + dt.hour * 100
        + dt.minute
    )


def _next_utc_build_after(last: int) -> int:
    if last < 202001010000:
        return 202001010000
    require(last < 999912312359, f"build number overflow: {last}")
    year, rem = divmod(last, 100_000_000)
    month, rem = divmod(rem, 1_000_000)
    day, rem = divmod(rem, 10_000)
    hour, minute = divmod(rem, 100)
    try:
        if month == 0:
            nxt_dt = datetime.datetime(year, 1, 1, 0, 0, tzinfo=datetime.timezone.utc)
        elif month > 12:
            nxt_dt = datetime.datetime(year + 1, 1, 1, 0, 0, tzinfo=datetime.timezone.utc)
        else:
            max_day = calendar.monthrange(year, month)[1]
            if day == 0:
                nxt_dt = datetime.datetime(year, month, 1, 0, 0, tzinfo=datetime.timezone.utc)
            elif day > max_day:
                nxt_dt = datetime.datetime(
                    year, month, max_day, 0, 0, tzinfo=datetime.timezone.utc
                ) + datetime.timedelta(days=1)
            else:
                base = datetime.datetime(year, month, day, 0, 0, tzinfo=datetime.timezone.utc)
                if hour >= 24:
                    nxt_dt = base + datetime.timedelta(days=1)
                elif minute >= 60:
                    nxt_dt = base + datetime.timedelta(hours=hour + 1)
                else:
                    nxt_dt = base + datetime.timedelta(hours=hour, minutes=minute + 1)
    except (OverflowError, ValueError) as exc:
        raise PolicyError(f"build number overflow: {last}: {exc}")
    nxt = validate_build_number(_format_utc_build(nxt_dt))
    require(nxt > last, f"build number did not advance past {last}")
    return nxt


def allocate_build_number(state_dir: str, now: Optional[datetime.datetime] = None) -> str:
    uid = os.getuid()
    require(
        isinstance(state_dir, str) and state_dir.startswith("/") and not any(c in state_dir for c in "\x00\n\r"),
        "invalid state_dir",
    )
    raw_parts = state_dir.split("/")
    parts = [p for p in raw_parts if p]
    require("." not in raw_parts and ".." not in raw_parts and len(parts) >= 2, "invalid state_dir path")
    if (
        sys.platform == "darwin"
        and parts[0] in ("tmp", "var")
        and (parts[0] == "tmp" or parts[1] in ("folders", "tmp"))
    ):
        rl = f"/{parts[0]}"
        if os.path.islink(rl) and os.lstat(rl).st_uid == 0 and os.path.realpath(rl) == f"/private{rl}":
            parts = ["private", *parts]
    canon = Path("/", *parts)
    for anc in list(reversed(canon.parents))[1:] + [canon]:
        if os.path.lexists(anc):
            st = _guard(str(anc), anc.lstat)
            require(not stat.S_ISLNK(st.st_mode) and stat.S_ISDIR(st.st_mode), f"state_dir unsafe: {anc}")
    _check_safe_parent(next((a for a in canon.parents if os.path.lexists(a)), Path("/")), uid)
    nofollow, nonblock = getattr(os, "O_NOFOLLOW", 0), getattr(os, "O_NONBLOCK", 0)
    dflags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | nofollow
    dir_fd = lock_fd = -1
    try:
        for d in (canon.parent, canon):
            try:
                os.mkdir(str(d), 0o700)
            except FileExistsError:
                pass
        _check_safe_parent(canon.parent, uid)
        dir_fd = os.open(str(canon), dflags)
        dst = os.fstat(dir_fd)
        require(
            stat.S_ISDIR(dst.st_mode) and dst.st_uid == uid and (stat.S_IMODE(dst.st_mode) & 0o077) == 0,
            f"state_dir not uid mode 700: {canon}",
        )
        lock_fd = os.open(STATE_LOCK, os.O_RDWR | os.O_CREAT | nofollow | nonblock, 0o600, dir_fd=dir_fd)
        lst = os.fstat(lock_fd)
        require(
            stat.S_ISREG(lst.st_mode)
            and lst.st_uid == uid
            and lst.st_nlink == 1
            and (stat.S_IMODE(lst.st_mode) & 0o077) == 0,
            "unsafe lock",
        )
        fcntl.flock(lock_fd, fcntl.LOCK_EX)
        try:
            last: Optional[int] = None
            try:
                sfd = os.open(STATE_FILE, os.O_RDONLY | nofollow | nonblock, dir_fd=dir_fd)
            except FileNotFoundError:
                sfd = -1
            if sfd >= 0:
                try:
                    fst = os.fstat(sfd)
                    require(
                        stat.S_ISREG(fst.st_mode)
                        and fst.st_uid == uid
                        and fst.st_nlink == 1
                        and (stat.S_IMODE(fst.st_mode) & 0o077) == 0
                        and 0 < fst.st_size <= 4096,
                        "unsafe state file",
                    )
                    raw = os.read(sfd, 4097)
                finally:
                    os.close(sfd)
                require(len(raw) <= 4096, "state file too large")
                obj = _loads_json(raw, STATE_FILE)
                require(
                    set(obj) == {"schema", "last_build"}
                    and type(obj["schema"]) is int
                    and obj["schema"] == STATE_SCHEMA
                    and type(obj["last_build"]) is int,
                    "corrupt state file",
                )
                last = validate_build_number(obj["last_build"])
            dt = now or datetime.datetime.now(datetime.timezone.utc)
            dt = dt.astimezone(datetime.timezone.utc) if dt.tzinfo is not None else dt
            now_stamp = validate_build_number(_format_utc_build(dt))
            nxt = _next_utc_build_after(last) if last is not None and now_stamp <= last else now_stamp
            payload = (json.dumps({"schema": STATE_SCHEMA, "last_build": nxt}, sort_keys=True) + "\n").encode(
                "utf-8"
            )
            tmp = f".build-number.{os.getpid()}.{secrets.token_hex(8)}.tmp"
            tfd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | nofollow, 0o600, dir_fd=dir_fd)
            try:
                with os.fdopen(tfd, "wb") as fh:
                    fh.write(payload)
                    fh.flush()
                    os.fchmod(fh.fileno(), 0o600)
                    os.fsync(fh.fileno())
                os.replace(tmp, STATE_FILE, src_dir_fd=dir_fd, dst_dir_fd=dir_fd) if os.replace in getattr(
                    os, "supports_dir_fd", set()
                ) else os.replace(str(canon / tmp), str(canon / STATE_FILE))
                os.fsync(dir_fd)
            except Exception:
                try:
                    os.unlink(tmp, dir_fd=dir_fd)
                except OSError:
                    pass
                raise
            return str(nxt)
        finally:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
    except OSError as exc:
        raise PolicyError(f"build state error in {canon}: {exc}")
    finally:
        if lock_fd >= 0:
            os.close(lock_fd)
        if dir_fd >= 0:
            os.close(dir_fd)


def extract_notary_submission_id(submit_path: str) -> str:
    sid = _loads_json(_read_bytes(Path(submit_path), MAX_BIG, "notary submit JSON"), "notary submit JSON").get(
        "id"
    )
    require(isinstance(sid, str) and UUID_RE.fullmatch(sid), f"notary submit invalid UUID id: {sid!r}")
    return sid


NOTARY_APP_RELS = (
    "Contents/MacOS/vmmate",
    "Contents/MacOS/vmmate-statusbar",
    "Contents/Info.plist",
    "Contents/Resources/vmmate-provenance.json",
)
NOTARY_RECEIPT_FILE = "notary-receipt.sha256"
NOTARY_ZIP_ROOT = "vmmate.app"
NOTARY_ZIP_CHUNK = 256 * 1024
NOTARY_ZIP_MAX_ENTRIES = 100000


def _require_real_dir(path: Path, label: str) -> None:
    require(
        os.path.lexists(path) and not path.is_symlink() and stat.S_ISDIR(path.lstat().st_mode),
        f"invalid {label}: {path}",
    )


def _require_reg_file(path: Path, label: str) -> os.stat_result:
    require(os.path.lexists(path), f"missing {label}: {path}")
    st = path.lstat()
    require(not stat.S_ISLNK(st.st_mode) and stat.S_ISREG(st.st_mode), f"{label} not regular non-symlink: {path}")
    return st


def _check_notary_evidence(
    submit_path: str,
    log_path: str,
    actual_sha: Optional[str],
    submit_rc: int = 0,
    log_rc: int = 0,
    pre_errs: Sequence[str] = (),
) -> Tuple[Dict[str, Any], List[str], bytes, bytes]:
    diags, errs = [], list(pre_errs)
    log_obj, sub_obj, log_b, sub_b, sub_id = None, None, b"", b"", None
    if os.path.lexists(log_path):
        try:
            _require_reg_file(Path(log_path), "notary log JSON")
            log_b = _read_bytes(Path(log_path), MAX_BIG, "notary log JSON")
            log_obj = _loads_json(log_b, "notary log JSON")
            iss = log_obj.get("issues")
            diags.append(
                f"notary log: status {log_obj.get('status')} ({log_obj.get('statusSummary')}), statusCode={log_obj.get('statusCode')!r}, issues={len(iss) if isinstance(iss, list) else iss!r}"
            )
            if isinstance(iss, list):
                diags.extend(
                    f"  {i.get('severity')}: {i.get('path')}: {i.get('message')}"
                    if isinstance(i, dict)
                    else f"  issue: {i!r}"
                    for i in iss[:30]
                )
        except PolicyError as exc:
            errs.append(str(exc))
    else:
        errs.append(f"missing notary log JSON: {log_path}")
    if type(submit_rc) is not int or submit_rc != 0:
        errs.append(f"notarytool submit exited {submit_rc!r}")
    if type(log_rc) is not int or log_rc != 0:
        errs.append(f"notarytool log exited {log_rc!r}")
    try:
        _require_reg_file(Path(submit_path), "notary submit JSON")
        sub_b = _read_bytes(Path(submit_path), MAX_BIG, "notary submit JSON")
        sub_obj = _loads_json(sub_b, "notary submit JSON")
    except PolicyError as exc:
        errs.append(str(exc))
    expected_sha = actual_sha
    if expected_sha is None and log_obj is not None:
        ls0 = log_obj.get("sha256")
        if isinstance(ls0, str) and HEX64_CI_RE.fullmatch(ls0):
            expected_sha = ls0.lower()
    if sub_obj is not None:
        if sub_obj.get("status") != "Accepted":
            errs.append(f"submit status {sub_obj.get('status')!r} != 'Accepted'")
        if isinstance(sub_obj.get("id"), str) and UUID_RE.fullmatch(sub_obj["id"]):
            sub_id = sub_obj["id"]
        else:
            errs.append(f"submit id invalid: {sub_obj.get('id')!r}")
        ss = sub_obj.get("sha256")
        if ss is not None and (
            not isinstance(ss, str)
            or not HEX64_CI_RE.fullmatch(ss)
            or (expected_sha and ss.lower() != expected_sha)
        ):
            errs.append(f"submit sha256 mismatch: {ss!r}")
    if log_obj is not None:
        jid, sc, ls = log_obj.get("jobId"), log_obj.get("statusCode"), log_obj.get("sha256")
        if not isinstance(jid, str) or not UUID_RE.fullmatch(jid) or (sub_id and jid != sub_id):
            errs.append(f"log jobId {jid!r} != {sub_id!r}")
        if log_obj.get("status") != "Accepted":
            errs.append(f"log status {log_obj.get('status')!r} != 'Accepted'")
        if type(sc) is not int or sc != 0:
            errs.append(f"log statusCode {sc!r} != 0")
        if "issues" not in log_obj or (
            log_obj["issues"] is not None
            and (not isinstance(log_obj["issues"], list) or len(log_obj["issues"]) != 0)
        ):
            errs.append("log issues must be null or []")
        if (
            not isinstance(ls, str)
            or not HEX64_CI_RE.fullmatch(ls)
            or (expected_sha and ls.lower() != expected_sha)
        ):
            errs.append(f"log sha256 {ls!r} != {expected_sha}")
    if errs:
        raise PolicyError(("\n".join(diags) + "\nBAD " if diags else "") + "; ".join(errs))
    return (
        {
            "id": sub_id,
            "sha256": expected_sha,
            "status": "Accepted",
            "statusCode": 0,
            "statusSummary": log_obj.get("statusSummary"),
        },
        diags,
        sub_b,
        log_b,
    )


def _verify_notary_upload(
    submit_path: str, log_path: str, submitted_file: str, submit_rc: int = 0, log_rc: int = 0
) -> Tuple[Dict[str, Any], List[str], bytes, bytes]:
    actual_sha, pre_errs = None, []
    try:
        _require_reg_file(Path(submitted_file), "submitted file")
        actual_sha = _pi()["sha256_raw_file"](submitted_file)
    except (PolicyError, OSError, ValueError) as exc:
        pre_errs.append(f"submitted file: {exc}")
    return _check_notary_evidence(submit_path, log_path, actual_sha, submit_rc, log_rc, pre_errs)


def verify_notary_result(
    submit_path: str, log_path: str, submitted_file: str, submit_rc: int = 0, log_rc: int = 0
) -> Tuple[Dict[str, Any], List[str]]:
    res, diags, _, _ = _verify_notary_upload(submit_path, log_path, submitted_file, submit_rc, log_rc)
    return res, diags


def _fstat_token(st: os.stat_result) -> Tuple[int, int, int, int, int]:
    return (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)


def _open_reg_nofollow(path: Path, label: str) -> Tuple[Any, os.stat_result]:
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    try:
        fd = os.open(str(path), flags)
    except OSError as exc:
        raise PolicyError(f"{label}: {exc}")
    try:
        st = os.fstat(fd)
        require(stat.S_ISREG(st.st_mode), f"{label} not regular non-symlink: {path}")
        return os.fdopen(fd, "rb"), st
    except Exception:
        os.close(fd)
        raise


def _sha256_stream(fh: Any, label: str) -> Tuple[str, int]:
    h, total = hashlib.sha256(), 0
    try:
        for chunk in iter(lambda: fh.read(NOTARY_ZIP_CHUNK), b""):
            total += len(chunk)
            h.update(chunk)
    except OSError as exc:
        raise PolicyError(f"{label}: {exc}")
    return h.hexdigest(), total


def _stage_notary_app_identity(app_dir: Path) -> Tuple[Dict[str, str], Dict[str, int]]:
    _require_real_dir(app_dir, "app bundle")
    pi = _pi()
    hashes: Dict[str, str] = {}
    sizes: Dict[str, int] = {}
    for rel in NOTARY_APP_RELS:
        _guard(rel, pi["_check_no_symlink_components"], str(app_dir), rel)
        fh, st = _open_reg_nofollow(app_dir / rel, rel)
        with fh:
            require(st.st_size > 0, f"empty app identity file: {rel}")
            digest, total = _sha256_stream(fh, rel)
            require(total == st.st_size, f"staged app identity size changed during read: {rel}")
        hashes[rel], sizes[rel] = digest, st.st_size
    return hashes, sizes


def _zip_notary_app_hashes(fh: Any, expected_sizes: Dict[str, int]) -> Dict[str, str]:
    validate_name = _pi()["_validate_zip_member_name"]
    targets_ci = {f"{NOTARY_ZIP_ROOT}/{rel}".casefold(): rel for rel in NOTARY_APP_RELS}
    parents_ci = {NOTARY_ZIP_ROOT.casefold(): NOTARY_ZIP_ROOT}
    for rel in NOTARY_APP_RELS:
        parts = rel.split("/")
        for i in range(1, len(parts)):
            p = f"{NOTARY_ZIP_ROOT}/{'/'.join(parts[:i])}"
            parents_ci[p.casefold()] = p
    found: Dict[str, zipfile.ZipInfo] = {}
    seen_ci: Set[str] = set()
    try:
        fh.seek(0)
        with zipfile.ZipFile(fh, "r") as zf:
            infos = zf.infolist()
            require(
                len(infos) <= NOTARY_ZIP_MAX_ENTRIES,
                f"submitted zip entry count {len(infos)} exceeds cap {NOTARY_ZIP_MAX_ENTRIES}",
            )
            for info in infos:
                orig_name = info.orig_filename
                raw_name = info.filename
                require(
                    orig_name == raw_name and "\x00" not in orig_name and not raw_name.endswith("//"),
                    f"unsafe zip entry name: {orig_name!r}",
                )
                require((info.flag_bits & 0x2041) == 0, f"encrypted zip entry refused: {raw_name!r}")
                rel, name_is_dir = _guard("submitted zip", validate_name, raw_name)
                ext_mode = (info.external_attr >> 16) & 0xFFFF
                ifmt = stat.S_IFMT(ext_mode)
                require(
                    ifmt in (0, stat.S_IFREG, stat.S_IFDIR, stat.S_IFLNK),
                    f"unsupported special file in submitted zip: {raw_name!r}",
                )
                is_symlink = stat.S_ISLNK(ext_mode)
                dos_dir = bool(info.external_attr & 0x10)
                is_dir = (not is_symlink) and (name_is_dir or stat.S_ISDIR(ext_mode) or (ifmt == 0 and dos_dir))
                top = rel.split("/", 1)[0]
                if top == "__MACOSX":
                    require(not is_symlink, f"symlink not permitted under __MACOSX: {raw_name!r}")
                    if not is_dir:
                        require(
                            os.path.basename(rel).startswith("._"),
                            f"unexpected entry under __MACOSX: {raw_name!r}",
                        )
                    continue
                require(top == NOTARY_ZIP_ROOT, f"submitted zip root must be {NOTARY_ZIP_ROOT}: {raw_name!r}")
                rel_ci = rel.casefold()
                require(rel_ci not in seen_ci, f"duplicate/case-aliased zip entry: {raw_name!r}")
                seen_ci.add(rel_ci)
                if rel_ci in parents_ci:
                    require(
                        rel == parents_ci[rel_ci] and is_dir,
                        f"submitted zip parent not exact directory: {raw_name!r}",
                    )
                    continue
                app_rel = targets_ci.get(rel_ci)
                if app_rel is None:
                    continue
                exact = f"{NOTARY_ZIP_ROOT}/{app_rel}"
                require(rel == exact, f"case-aliased identity member in submitted zip: {raw_name!r}")
                require(
                    not is_symlink
                    and not is_dir
                    and not dos_dir
                    and ifmt in (0, stat.S_IFREG)
                    and (ext_mode & 0o7000) == 0,
                    f"submitted zip identity member not regular file: {raw_name!r}",
                )
                found[app_rel] = info
            missing = [rel for rel in NOTARY_APP_RELS if rel not in found]
            require(not missing, f"submitted zip missing identity member(s): {', '.join(missing)}")
            hashes: Dict[str, str] = {}
            for rel in NOTARY_APP_RELS:
                info, exp_size = found[rel], expected_sizes[rel]
                require(
                    info.file_size == exp_size,
                    f"submitted zip member {rel} size {info.file_size} != staged {exp_size}",
                )
                h, total = hashlib.sha256(), 0
                with zf.open(info, "r") as src:
                    while True:
                        rem = exp_size - total
                        chunk = src.read(min(NOTARY_ZIP_CHUNK, rem + 1))
                        if not chunk:
                            break
                        total += len(chunk)
                        require(
                            total <= exp_size,
                            f"submitted zip member {rel} exceeds expected size ({exp_size})",
                        )
                        h.update(chunk)
                require(total == exp_size, f"submitted zip member {rel} size {total} != staged {exp_size}")
                hashes[rel] = h.hexdigest()
            return hashes
    except PolicyError:
        raise
    except (
        zipfile.BadZipFile,
        zipfile.LargeZipFile,
        zlib.error,
        struct.error,
        RuntimeError,
        NotImplementedError,
        EOFError,
        OSError,
        ValueError,
    ) as exc:
        raise PolicyError(f"submitted zip invalid: {exc}")


def _notary_receipt_digest(
    sub_b: bytes, log_b: bytes, id_b: bytes, upload_sha: str, app_hashes: Dict[str, str]
) -> str:
    require(isinstance(upload_sha, str) and bool(HEX64_RE.fullmatch(upload_sha)), "invalid upload sha256")
    h = hashlib.sha256(b"vmmate-notary-receipt-v1\n")
    h.update(f"upload:{upload_sha}\n".encode("ascii"))
    for tag, blob in (("notary-submit.json", sub_b), ("notary-log.json", log_b), ("notary-id.txt", id_b)):
        h.update(f"ev:{tag}:{hashlib.sha256(blob).hexdigest()}\n".encode("ascii"))
    for rel in NOTARY_APP_RELS:
        app_sha = app_hashes.get(rel)
        require(isinstance(app_sha, str) and bool(HEX64_RE.fullmatch(app_sha)), f"invalid app digest: {rel}")
        h.update(f"app:{rel}:{app_sha}\n".encode("ascii"))
    return h.hexdigest()


def compute_notary_receipt(
    submit_path: str, log_path: str, submitted_file: str, app_path: str, submit_rc: int = 0, log_rc: int = 0
) -> Tuple[Dict[str, Any], List[str], str]:
    fh, zip_tok, actual_sha, pre_errs = None, None, None, []
    try:
        try:
            fh, st = _open_reg_nofollow(Path(submitted_file), "submitted file")
            zip_tok = _fstat_token(st)
            actual_sha, total = _sha256_stream(fh, "submitted file")
            require(
                total == st.st_size and _fstat_token(os.fstat(fh.fileno())) == zip_tok,
                "submitted file changed during hashing",
            )
        except (PolicyError, OSError, ValueError) as exc:
            pre_errs.append(f"submitted file: {exc}")
        res, diags, sub_b, log_b = _check_notary_evidence(
            submit_path, log_path, actual_sha, submit_rc, log_rc, pre_errs
        )
        require(fh is not None and zip_tok is not None, "submitted file not open")
        stage_hashes, stage_sizes = _stage_notary_app_identity(Path(app_path))
        require(
            _fstat_token(_guard("submitted file", os.fstat, fh.fileno())) == zip_tok,
            "submitted zip changed before identity verification",
        )
        zip_hashes = _zip_notary_app_hashes(fh, stage_sizes)
        require(
            _fstat_token(_guard("submitted file", os.fstat, fh.fileno())) == zip_tok,
            "submitted zip changed during identity verification",
        )
        id_b = (res["id"] + "\n").encode("ascii")
        zip_digest = _notary_receipt_digest(sub_b, log_b, id_b, res["sha256"], zip_hashes)
        stage_digest = _notary_receipt_digest(sub_b, log_b, id_b, res["sha256"], stage_hashes)
        require(
            secrets.compare_digest(zip_digest, stage_digest),
            "staged app identity does not match submitted zip",
        )
        return res, diags, zip_digest
    finally:
        if fh is not None:
            fh.close()


def record_notary_receipt(ev_dir: str, app_path: str, expected_digest: str) -> str:
    ev = Path(ev_dir)
    _require_real_dir(ev, "notary evidence dir")
    require(
        isinstance(expected_digest, str) and bool(HEX64_RE.fullmatch(expected_digest)), "invalid receipt digest"
    )
    res, _, sub_b, log_b = _check_notary_evidence(
        str(ev / "notary-submit.json"), str(ev / "notary-log.json"), None
    )
    id_b = (res["id"] + "\n").encode("ascii")
    stage_hashes, _ = _stage_notary_app_identity(Path(app_path))
    want = _notary_receipt_digest(sub_b, log_b, id_b, res["sha256"], stage_hashes)
    require(secrets.compare_digest(want, expected_digest), "notary receipt digest mismatch at record")
    id_p, rcpt_p = ev / "notary-id.txt", ev / NOTARY_RECEIPT_FILE
    for target, lbl in ((id_p, "notary-id.txt"), (rcpt_p, NOTARY_RECEIPT_FILE)):
        if os.path.lexists(target):
            _require_reg_file(target, lbl)
    _write_nofollow(id_p, id_b, 0o644)
    _write_nofollow(rcpt_p, (want + "\n").encode("ascii"), 0o644)
    return want


def verify_notary_receipt(ev_dir: str, app_path: str) -> Dict[str, str]:
    ev = Path(ev_dir)
    _require_real_dir(ev, "notary evidence dir")
    res, _, sub_b, log_b = _check_notary_evidence(
        str(ev / "notary-submit.json"), str(ev / "notary-log.json"), None
    )
    id_p = ev / "notary-id.txt"
    _require_reg_file(id_p, "notary-id.txt")
    id_b = _read_bytes(id_p, MAX_SMALL, "notary-id.txt")
    require(id_b == (res["id"] + "\n").encode("ascii"), "notary-id.txt mismatch")
    stage_hashes, _ = _stage_notary_app_identity(Path(app_path))
    want = _notary_receipt_digest(sub_b, log_b, id_b, res["sha256"], stage_hashes)
    rcpt_p = ev / NOTARY_RECEIPT_FILE
    _require_reg_file(rcpt_p, NOTARY_RECEIPT_FILE)
    got = _read_bytes(rcpt_p, MAX_SMALL, NOTARY_RECEIPT_FILE)
    require(secrets.compare_digest(got, (want + "\n").encode("ascii")), f"{NOTARY_RECEIPT_FILE} mismatch")
    return {"id": res["id"], "sha256": res["sha256"], "receipt": want}


def main(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(prog="package_policy.py")
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("resolve-version")
    p.add_argument("--mode", choices=("release", "dev"), required=True)
    p.add_argument("--release", default="")
    p.add_argument("--root", default=str(TRUSTED_ROOT))
    p.add_argument("--cargo-version", default="")
    for name in ("check-release-inputs", "stage-legal", "verify-app"):
        sp = sub.add_parser(name)
        for flag in ("--root", "--release", "--offer"):
            sp.add_argument(flag, required=True)
        sp.add_argument("--freeze", default="")
        sp.add_argument("--version", default="")
        if name in ("stage-legal", "verify-app"):
            sp.add_argument("--app", required=True)
    sub.add_parser("allocate-build").add_argument("--state-dir", required=True)
    sub.add_parser("notary-id").add_argument("--submit", required=True)
    nv = sub.add_parser("notary-verify")
    for flag in ("--submit", "--log", "--file"):
        nv.add_argument(flag, required=True)
    nv.add_argument("--submit-rc", type=int, required=True)
    nv.add_argument("--log-rc", type=int, required=True)
    nv.add_argument("--app", default=None)
    nr = sub.add_parser("notary-receipt")
    nr_sub = nr.add_subparsers(dest="nr_cmd", required=True)
    for nr_name in ("verify", "record"):
        nsp = nr_sub.add_parser(nr_name)
        nsp.add_argument("--dir", required=True)
        nsp.add_argument("--app", required=True)
        if nr_name == "record":
            nsp.add_argument("--digest", required=True)
    a = ap.parse_args(argv)
    try:
        if a.cmd == "resolve-version":
            print(
                load_release_manifest(a.release, Path(a.root))["version"]
                if a.mode == "release"
                else validate_version(a.cargo_version)
            )
        elif a.cmd in ("check-release-inputs", "stage-legal"):
            ev = validate_release_inputs(a.root, a.release, a.offer, a.freeze or None, a.version or None)
            if a.cmd == "check-release-inputs":
                m = ev["manifest"]
                print(f"release-policy: OK (version {m['version']}, freeze {m['freeze'][:12]}, date {m['date']})")
            else:
                stage_vmmate_legal_files(a.app, ev)
                print(f"release-policy stage-legal: OK (version {ev['manifest']['version']})")
        elif a.cmd == "verify-app":
            r = verify_release_app(a.app, a.root, a.release, a.offer, a.freeze or None, a.version or None)
            print(
                f"release-policy verify-app: OK (version {r['version']}, build {r['build']}, freeze {r['freeze'][:12]})"
            )
        elif a.cmd == "allocate-build":
            print(allocate_build_number(a.state_dir))
        elif a.cmd == "notary-id":
            print(extract_notary_submission_id(a.submit))
        elif a.cmd == "notary-verify":
            if a.app is None:
                r, diags = verify_notary_result(a.submit, a.log, a.file, a.submit_rc, a.log_rc)
                receipt = None
            else:
                r, diags, receipt = compute_notary_receipt(a.submit, a.log, a.file, a.app, a.submit_rc, a.log_rc)
            for line in diags:
                print(line)
            print(f"notary-verify: OK (id {r['id']}, sha256 {r['sha256'][:16]}...)")
            if receipt is not None:
                print(f"notary-receipt: {receipt}")
        elif a.cmd == "notary-receipt":
            if a.nr_cmd == "verify":
                r = verify_notary_receipt(a.dir, a.app)
                print(f"notary-receipt: OK (id {r['id']}, sha256 {r['sha256'][:16]}...)")
            else:
                d = record_notary_receipt(a.dir, a.app, a.digest)
                print(f"notary-receipt: recorded ({d[:16]}...)")
        return 0
    except (PolicyError, OSError) as exc:
        print(f"package_policy.py: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
