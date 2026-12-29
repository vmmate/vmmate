#!/usr/bin/env python3
"""pkg-scratch.py: Safe scratch-directory resolution, ownership markers, and cleanup for scripts/package.sh.

Enforces scratch-safety invariants:
  - Rejects raw unsafe '.' / '..' path segments (including leading, embedded, and trailing).
  - Rejects symlinked/repointed parents or final components (including dangling symlinks) before mkdir;
    safely allows standard macOS root-owned /tmp -> /private/tmp (and /var -> /private/var for
    /var/folders/... and /var/tmp/...).
  - Rejects root/home/cwd/repo or ancestors, protected source/target/engine/Wine/input trees,
    SIM_APP overlaps, overlaps among stage/SIM/OUT/artifacts, and case-insensitive APFS aliases.
  - Requires a private ownership marker (.vmmate-pkg-scratch.json) bound to kind + physical path + UID,
    real directory owned by current UID, exclusively minted only on new dedicated stage/sim/modules
    directories (never adopting an unrelated preexisting directory), with parent ownership/write-bit
    validation before any removal or minting.
  - Validates all targets before any recursive cleanup (fail closed), enforces real non-symlink staged
    vmmate.app/Contents for check-stage, removes notarize-upload.zip only as a regular owned file,
    constrains chmod strictly to owned real directories via O_NOFOLLOW fds (never chmodding symlinks,
    regular files, or hardlinks), and refuses mounted filesystems (e.g. dmg-mnt).
"""

import argparse
import fcntl
import json
import os
import stat
import sys
import unicodedata
from typing import Any, List, Optional, Sequence, Set, Tuple, Union

MARKER_NAME = ".vmmate-pkg-scratch.json"
MARKER_NAME_CF = unicodedata.normalize("NFC", MARKER_NAME).casefold()
MARKER_FORMAT = 1
MARKER_OWNER = "scripts/package.sh"
VALID_KINDS = ("stage", "sim", "modules")
MODULES_DIRNAME = "modules-build"
MAX_MARKER_BYTES = 4096
DMG_DIRS = ("dmg-src", "dmg-mnt")
DMG_FILE = "dmg-rw.dmg"
STICKY_TEMP_ROOTS = ("/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp")

FORBIDDEN_SYSTEM_ROOTS = (
    "/",
    "/System",
    "/Library",
    "/Applications",
    "/Users",
    "/Volumes",
    "/private",
    "/etc",
    "/private/etc",
    "/var",
    "/private/var",
    "/var/tmp",
    "/private/var/tmp",
    "/var/folders",
    "/private/var/folders",
    "/tmp",
    "/private/tmp",
    "/bin",
    "/sbin",
    "/usr",
    "/opt",
    "/dev",
)


class ScratchError(Exception):
    """Raised when any scratch safety invariant is violated."""


class RealFS:
    """Thin POSIX filesystem wrapper (replaceable with an inert stub in regression tests)."""

    def __init__(self) -> None:
        self.platform = sys.platform

    def getuid(self) -> int:
        return os.getuid()

    def lstat(self, path: str, dir_fd: Optional[int] = None) -> os.stat_result:
        if dir_fd is None:
            return os.lstat(path)
        return os.lstat(path, dir_fd=dir_fd)

    def fstat(self, fd: int) -> os.stat_result:
        return os.fstat(fd)

    def readlink(self, path: str) -> str:
        return os.readlink(path)

    def realpath(self, path: str) -> str:
        return os.path.realpath(path)

    def listdir(self, path_or_fd: Union[str, int]) -> List[str]:
        return os.listdir(path_or_fd)

    def ismount(self, path: str) -> bool:
        return os.path.ismount(path)

    def open(self, path: str, flags: int, mode: int = 0o777, dir_fd: Optional[int] = None) -> int:
        if dir_fd is None:
            return os.open(path, flags, mode)
        return os.open(path, flags, mode, dir_fd=dir_fd)

    def close(self, fd: int) -> None:
        os.close(fd)

    def read_all(self, fd: int, max_bytes: int) -> bytes:
        chunks: List[bytes] = []
        total = 0
        while True:
            chunk = os.read(fd, max_bytes - total + 1)
            if not chunk:
                break
            total += len(chunk)
            if total > max_bytes:
                raise ScratchError("scratch marker exceeds size limit")
            chunks.append(chunk)
        return b"".join(chunks)

    def write_all(self, fd: int, data: bytes) -> None:
        view = memoryview(data)
        written = 0
        while written < len(data):
            n = os.write(fd, view[written:])
            if n <= 0:
                raise ScratchError("short write while creating scratch marker")
            written += n

    def mkdir(self, name: str, mode: int, dir_fd: Optional[int] = None) -> None:
        if dir_fd is None:
            os.mkdir(name, mode)
        else:
            os.mkdir(name, mode, dir_fd=dir_fd)

    def fchmod(self, fd: int, mode: int) -> None:
        os.fchmod(fd, mode)

    def unlink(self, name: str, dir_fd: Optional[int] = None) -> None:
        if dir_fd is None:
            os.unlink(name)
        else:
            os.unlink(name, dir_fd=dir_fd)

    def rmdir(self, name: str, dir_fd: Optional[int] = None) -> None:
        if dir_fd is None:
            os.rmdir(name)
        else:
            os.rmdir(name, dir_fd=dir_fd)

    def fd_getpath(self, fd: int) -> Optional[str]:
        if self.platform != "darwin":
            return None
        try:
            f_getpath = getattr(fcntl, "F_GETPATH", 50)
            raw = fcntl.fcntl(fd, f_getpath, bytes(1024))
            path = raw.split(b"\x00", 1)[0].decode("utf-8", "surrogateescape")
            return path if path.startswith("/") else None
        except OSError:
            return None


def _reject_unsafe_raw_segments(raw: str, label: str) -> None:
    if not raw:
        raise ScratchError("{} path is empty".format(label))
    if "\x00" in raw or "\n" in raw or "\r" in raw:
        raise ScratchError("{} path contains forbidden control character".format(label))
    for seg in raw.split("/"):
        if seg in (".", ".."):
            raise ScratchError(
                "{} path contains unsafe '.' or '..' segment: {!r}".format(label, raw)
            )


def _is_standard_macos_symlink(
    fs: RealFS, path: str, expected_rel: str, expected_real: str
) -> bool:
    if fs.platform != "darwin":
        return False
    try:
        st = fs.lstat(path)
        if not stat.S_ISLNK(st.st_mode) or st.st_uid != 0:
            return False
        target = fs.readlink(path)
        if target not in (expected_rel, expected_real):
            return False
        real_st = fs.lstat(expected_real)
        if stat.S_ISLNK(real_st.st_mode) or not stat.S_ISDIR(real_st.st_mode):
            return False
        return fs.realpath(path) == expected_real
    except OSError:
        return False


def _canonical_existing_component(fs: RealFS, parent: str, seg: str, st: Any) -> str:
    try:
        entries = fs.listdir(parent)
    except OSError:
        entries = None
    if entries is not None:
        if seg in entries:
            return seg
        target_id = (st.st_dev, st.st_ino)
        seg_cf = unicodedata.normalize("NFC", seg).casefold()
        ordered = [e for e in entries if unicodedata.normalize("NFC", e).casefold() == seg_cf]
        ordered.extend(e for e in entries if e not in ordered)
        for entry in ordered:
            try:
                est = fs.lstat(os.path.join(parent, entry))
            except OSError:
                continue
            if (est.st_dev, est.st_ino) == target_id:
                return entry
    nxt = os.path.join(parent, seg)
    fd = -1
    try:
        fd = fs.open(nxt, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        kpath = fs.fd_getpath(fd)
        if kpath:
            base = os.path.basename(kpath.rstrip("/"))
            if base:
                return base
    except OSError:
        pass
    finally:
        if fd >= 0:
            fs.close(fd)
    return seg


def resolve_strict_path(
    fs: RealFS,
    raw: str,
    cwd: str,
    label: str = "scratch",
    reject_case_alias: bool = True,
) -> str:
    """Validate raw path and resolve canonical physical path without following user symlinks."""
    _reject_unsafe_raw_segments(raw, label)
    if raw.startswith("/"):
        full = raw
    else:
        _reject_unsafe_raw_segments(cwd, "cwd")
        if not cwd.startswith("/"):
            raise ScratchError("cwd must be absolute: {!r}".format(cwd))
        full = (cwd.rstrip("/") or "") + "/" + raw

    parts = [p for p in full.split("/") if p]
    if not parts:
        raise ScratchError("{} path cannot be root '/'".format(label))

    cur = "/"
    i = 0
    while i < len(parts):
        seg = parts[i]
        nxt = os.path.join(cur, seg)
        try:
            st = fs.lstat(nxt)
        except FileNotFoundError:
            cur = os.path.join(cur, *parts[i:])
            break
        except OSError as exc:
            raise ScratchError("cannot inspect {} component {}: {}".format(label, nxt, exc))

        if stat.S_ISLNK(st.st_mode):
            if i == 0 and seg == "tmp" and _is_standard_macos_symlink(
                fs, "/tmp", "private/tmp", "/private/tmp"
            ):
                cur = "/private/tmp"
                i += 1
                continue
            if (
                i == 0
                and seg == "var"
                and len(parts) >= 2
                and parts[1] in ("folders", "tmp")
                and _is_standard_macos_symlink(fs, "/var", "private/var", "/private/var")
            ):
                cur = "/private/var"
                i += 1
                continue
            raise ScratchError(
                "{} path contains symlinked or repointed component: {}".format(label, nxt)
            )

        if not stat.S_ISDIR(st.st_mode):
            raise ScratchError("{} path component is not a directory: {}".format(label, nxt))

        real_seg = _canonical_existing_component(fs, cur, seg, st)
        if reject_case_alias and real_seg != seg:
            raise ScratchError(
                "{} path component {!r} is a case-insensitive alias of on-disk {!r} in {}".format(
                    label, seg, real_seg, cur
                )
            )
        cur = os.path.join(cur, real_seg)
        i += 1

    if cur == "/" or _cmp_parts(cur) in {_cmp_parts(r) for r in FORBIDDEN_SYSTEM_ROOTS}:
        raise ScratchError("{} path cannot be system root {}".format(label, cur))
    return cur


def _reject_marked_ancestors(
    fs: RealFS, canonical_path: str, label: str, include_self: bool = True
) -> None:
    """Reject canonical_path if equal to (when include_self) or inside any marked scratch."""
    parts = [p for p in canonical_path.split("/") if p]
    limit = len(parts) if include_self else max(0, len(parts) - 1)
    cur = "/"
    for idx in range(limit + 1):
        if idx > 0:
            nxt = os.path.join(cur, parts[idx - 1])
            try:
                st = fs.lstat(nxt)
            except FileNotFoundError:
                break
            except OSError as exc:
                raise ScratchError("cannot inspect {} ancestor {}: {}".format(label, nxt, exc))
            if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
                raise ScratchError("{} ancestor is not a real directory: {}".format(label, nxt))
            cur = nxt
        try:
            fs.lstat(os.path.join(cur, MARKER_NAME))
        except FileNotFoundError:
            continue
        except OSError as exc:
            raise ScratchError("cannot inspect marker in {} ancestor {}: {}".format(label, cur, exc))
        raise ScratchError(
            "{} ({}) is equal to or inside existing marked scratch {}".format(label, canonical_path, cur)
        )


def resolve_scratch_path(fs: RealFS, kind: str, raw: str, cwd: str) -> str:
    if kind not in ("out", "sim"):
        raise ScratchError("invalid resolve kind: {!r}".format(kind))
    label = "VMM_PKG_OUT" if kind == "out" else "VMM_PKG_SIM"
    path = resolve_strict_path(fs, raw, cwd, label=label)
    _reject_marked_ancestors(fs, path, label, include_self=(kind == "out"))
    return path


def _cmp_parts(path: str) -> Tuple[str, ...]:
    norm = unicodedata.normalize("NFC", path)
    return tuple(p.casefold() for p in norm.split("/") if p)


def _same_or_ancestor_lexical(a: str, b: str) -> bool:
    pa = _cmp_parts(a)
    pb = _cmp_parts(b)
    return len(pa) <= len(pb) and pb[: len(pa)] == pa


def _overlap_lexical(a: str, b: str) -> bool:
    return _same_or_ancestor_lexical(a, b) or _same_or_ancestor_lexical(b, a)


def _strict_descendant_lexical(child: str, parent: str) -> bool:
    pc = _cmp_parts(child)
    pp = _cmp_parts(parent)
    return len(pc) > len(pp) and pc[: len(pp)] == pp


def _add_ref_variant(fs: RealFS, out: List[str], path: str) -> None:
    if not path or path in out:
        return
    out.append(path)
    if fs.platform == "darwin" and (
        path in ("/tmp", "/var") or path.startswith(("/tmp/", "/var/"))
    ):
        priv = "/private" + path
        if priv not in out:
            out.append(priv)


def _walk_uncollapsed_ref(fs: RealFS, anchored: str) -> List[str]:
    """Expand symlinks before '..' in an anchored path; fail closed on ambiguity."""
    queue = [p for p in anchored.split("/") if p]
    cur, links, extras = "/", 0, []
    while queue:
        seg = queue.pop(0)
        if seg == ".":
            continue
        if seg == "..":
            cur = os.path.dirname(cur.rstrip("/")) or "/"
            continue
        nxt = os.path.join(cur, seg)
        try:
            st = fs.lstat(nxt)
        except FileNotFoundError:
            if ".." in queue:
                raise ScratchError("cannot resolve '..' across missing reference path {}".format(nxt))
            cur = os.path.join(cur, seg, *[p for p in queue if p != "."])
            break
        except OSError as exc:
            raise ScratchError("cannot inspect reference path {}: {}".format(nxt, exc))
        if stat.S_ISLNK(st.st_mode):
            links += 1
            if links > 40:
                raise ScratchError("symlink loop resolving reference path {!r}".format(anchored))
            if not queue:
                extras.append(nxt)
            try:
                target = fs.readlink(nxt)
            except OSError as exc:
                raise ScratchError("cannot read symlink {}: {}".format(nxt, exc))
            if target.startswith("/"):
                cur = "/"
            queue = [p for p in target.split("/") if p] + queue
            continue
        if ".." in queue and not stat.S_ISDIR(st.st_mode):
            raise ScratchError("non-directory component before '..' in reference path: {}".format(nxt))
        cur = nxt
    extras.append(cur)
    return extras


def _normalize_ref_variants(fs: RealFS, raw: str, cwd: str = "") -> List[str]:
    """Return lexical and physical variants of a reference/protected path."""
    if not raw:
        return []
    if raw.startswith("/"):
        anchored = raw
    elif cwd and cwd.startswith("/"):
        anchored = (cwd.rstrip("/") or "") + "/" + raw
    else:
        raise ScratchError("cannot anchor relative reference path without absolute cwd: {!r}".format(raw))
    out: List[str] = []
    if ".." in anchored.split("/"):
        for resolved in _walk_uncollapsed_ref(fs, anchored):
            _add_ref_variant(fs, out, resolved)
    else:
        try:
            real_raw = fs.realpath(anchored)
        except OSError as exc:
            raise ScratchError("cannot resolve reference path {!r}: {}".format(raw, exc))
        if not real_raw or not real_raw.startswith("/") or any(s in (".", "..") for s in real_raw.split("/")):
            raise ScratchError("ambiguous reference path {!r} -> {!r}".format(raw, real_raw))
        _add_ref_variant(fs, out, real_raw)
    abs_p = os.path.abspath(anchored)
    _add_ref_variant(fs, out, abs_p)
    try:
        real_abs = fs.realpath(abs_p)
        if real_abs:
            _add_ref_variant(fs, out, real_abs)
    except OSError:
        pass
    return out


def _physical_ancestry(fs: RealFS, path: str) -> Tuple[List[Tuple[int, int, Tuple[str, ...]]], Optional[Tuple[int, int]]]:
    """Return existing (dev, ino, remaining_casefolded_suffix) entries along path, plus leaf id if existing."""
    parts = [p for p in path.split("/") if p]
    ancestors: List[Tuple[int, int, Tuple[str, ...]]] = []
    cur = "/"
    try:
        rst = fs.lstat("/")
        ancestors.append((rst.st_dev, rst.st_ino, tuple(unicodedata.normalize("NFC", p).casefold() for p in parts)))
    except OSError:
        pass
    leaf_id: Optional[Tuple[int, int]] = None
    for idx, seg in enumerate(parts):
        nxt = os.path.join(cur, seg)
        try:
            st = fs.lstat(nxt)
        except OSError:
            break
        if stat.S_ISLNK(st.st_mode):
            break
        rem = tuple(unicodedata.normalize("NFC", p).casefold() for p in parts[idx + 1 :])
        ancestors.append((st.st_dev, st.st_ino, rem))
        if idx == len(parts) - 1:
            leaf_id = (st.st_dev, st.st_ino)
        cur = nxt
    return ancestors, leaf_id


def _same_or_ancestor_physical(fs: RealFS, a: str, b: str) -> bool:
    """True if path a is the same as or an ancestor of path b (case-insensitive + physical inode aware)."""
    if _same_or_ancestor_lexical(a, b):
        return True
    anc_a, _ = _physical_ancestry(fs, a)
    anc_b, _ = _physical_ancestry(fs, b)
    if not anc_a or not anc_b:
        return False
    # Check deepest existing anchor of a against all existing anchors of b.
    dev_a, ino_a, rem_a = anc_a[-1]
    for dev_b, ino_b, rem_b in anc_b:
        if dev_a == dev_b and ino_a == ino_b:
            if len(rem_a) <= len(rem_b) and rem_b[: len(rem_a)] == rem_a:
                return True
    return False


def _overlap_physical(fs: RealFS, a: str, b: str) -> bool:
    return _same_or_ancestor_physical(fs, a, b) or _same_or_ancestor_physical(fs, b, a)


def _build_ancestor_protected(fs: RealFS, home: str, cwd: str, cwd_phys: str, tmpdir: str) -> List[str]:
    paths: List[str] = list(FORBIDDEN_SYSTEM_ROOTS)
    for base in (home, cwd, cwd_phys, tmpdir):
        if base:
            paths.extend(_normalize_ref_variants(fs, base, cwd))
    if home:
        for hp in _normalize_ref_variants(fs, home, cwd):
            for sub in (".vmmate", "Projects", "Desktop", "Documents", "Downloads", "Library"):
                paths.extend(_normalize_ref_variants(fs, os.path.join(hp, sub), cwd))
    return _dedupe(paths)


def _build_overlap_protected(
    fs: RealFS, root: str, home: str, protects: Sequence[str], cwd: str
) -> List[str]:
    paths: List[str] = []
    if root:
        paths.extend(_normalize_ref_variants(fs, root, cwd))
    if home:
        for hp in _normalize_ref_variants(fs, home, cwd):
            for sub in (".vmmate/engines", ".vmmate/bases", ".vmmate/locks"):
                paths.extend(_normalize_ref_variants(fs, os.path.join(hp, sub), cwd))
    for p in protects:
        if p:
            paths.extend(_normalize_ref_variants(fs, p, cwd))
    return _dedupe(paths)


def _dedupe(items: Sequence[str]) -> List[str]:
    seen: Set[str] = set()
    out: List[str] = []
    for x in items:
        if x and x not in seen:
            seen.add(x)
            out.append(x)
    return out


class PolicyContext:
    def __init__(
        self,
        fs: RealFS,
        out_raw: str,
        stage_raw: str,
        sim_raw: str,
        root: str,
        cwd: str,
        cwd_phys: str,
        home: str,
        protects: Sequence[str],
        artifacts: Sequence[str],
        sim_app: str = "",
        tmpdir: str = "",
    ) -> None:
        self.fs = fs
        self.uid = fs.getuid()
        self.out_raw = out_raw
        self.stage_raw = stage_raw
        self.sim_raw = sim_raw
        self.root = root
        self.cwd = cwd
        self.cwd_phys = cwd_phys or cwd
        self.home = home
        self.tmpdir = tmpdir
        self.ancestor_protected = _build_ancestor_protected(
            fs, home, cwd, self.cwd_phys, tmpdir
        )
        self.overlap_protected = _build_overlap_protected(fs, root, home, protects, cwd)
        self._artifact_groups: List[List[str]] = []
        self.artifacts: List[str] = []
        for a in artifacts:
            if a:
                variants = _normalize_ref_variants(fs, a, cwd)
                self._artifact_groups.append(variants)
                self.artifacts.extend(variants)
        self.artifacts = _dedupe(self.artifacts)
        self.sim_app_variants = _normalize_ref_variants(fs, sim_app, cwd) if sim_app else []

    def _check_common_protected(self, path: str, label: str) -> None:
        for ap in self.ancestor_protected:
            if _same_or_ancestor_physical(self.fs, path, ap):
                raise ScratchError(
                    "{} ({}) is equal to or an ancestor of protected path {}".format(label, path, ap)
                )
        for op in self.overlap_protected:
            if _overlap_physical(self.fs, path, op):
                raise ScratchError(
                    "{} ({}) overlaps protected path {}".format(label, path, op)
                )

    def resolve_and_validate_out(self) -> str:
        out = resolve_scratch_path(self.fs, "out", self.out_raw, self.cwd)
        self._check_common_protected(out, "VMM_PKG_OUT")
        for art in self.artifacts:
            if _same_or_ancestor_physical(self.fs, art, out):
                raise ScratchError(
                    "VMM_PKG_OUT ({}) is equal to or inside artifact path {}".format(out, art)
                )
        for sa in self.sim_app_variants:
            if _same_or_ancestor_physical(self.fs, sa, out):
                raise ScratchError(
                    "VMM_PKG_OUT ({}) is equal to or inside VMM_PKG_SIM_APP {}".format(out, sa)
                )
        return out

    def _resolve_ref_nonfatal(self, raw: str) -> List[str]:
        """Resolve sibling scratch path for overlap checks even if not currently being mutated."""
        variants = _normalize_ref_variants(self.fs, raw, self.cwd)
        try:
            strict = resolve_strict_path(
                self.fs, raw, self.cwd, label="sibling", reject_case_alias=False
            )
            if strict not in variants:
                variants.append(strict)
        except ScratchError:
            pass
        return variants

    def resolve_and_validate_stage(self) -> Tuple[str, str]:
        out = self.resolve_and_validate_out()
        stage = resolve_strict_path(self.fs, self.stage_raw, self.cwd, label="STAGE")
        _reject_marked_ancestors(self.fs, stage, "STAGE", include_self=False)
        self._check_common_protected(stage, "STAGE")
        if not _strict_descendant_lexical(stage, out) or _same_or_ancestor_physical(self.fs, stage, out):
            raise ScratchError(
                "STAGE ({}) must be strictly inside VMM_PKG_OUT ({})".format(stage, out)
            )
        for art in self.artifacts:
            if _overlap_physical(self.fs, stage, art):
                raise ScratchError("STAGE ({}) overlaps artifact path {}".format(stage, art))
        for sa in self.sim_app_variants:
            if _overlap_physical(self.fs, stage, sa):
                raise ScratchError(
                    "STAGE ({}) overlaps VMM_PKG_SIM_APP {}".format(stage, sa)
                )
        for sim_v in self._resolve_ref_nonfatal(self.sim_raw):
            if _overlap_physical(self.fs, stage, sim_v):
                raise ScratchError("STAGE ({}) overlaps VMM_PKG_SIM ({})".format(stage, sim_v))
        return out, stage

    def resolve_and_validate_sim(self) -> Tuple[str, str]:
        out = self.resolve_and_validate_out()
        sim = resolve_scratch_path(self.fs, "sim", self.sim_raw, self.cwd)
        self._check_common_protected(sim, "VMM_PKG_SIM")
        if _same_or_ancestor_physical(self.fs, sim, out):
            raise ScratchError(
                "VMM_PKG_SIM ({}) cannot equal or contain VMM_PKG_OUT ({})".format(sim, out)
            )
        for art in self.artifacts:
            if _overlap_physical(self.fs, sim, art):
                raise ScratchError("VMM_PKG_SIM ({}) overlaps artifact path {}".format(sim, art))
        for sa in self.sim_app_variants:
            if _overlap_physical(self.fs, sim, sa):
                raise ScratchError(
                    "VMM_PKG_SIM ({}) overlaps VMM_PKG_SIM_APP {}".format(sim, sa)
                )
        for st_v in self._resolve_ref_nonfatal(self.stage_raw):
            if _overlap_physical(self.fs, sim, st_v):
                raise ScratchError("VMM_PKG_SIM ({}) overlaps STAGE ({})".format(sim, st_v))
        return out, sim

    def resolve_and_validate_modules(self) -> Tuple[str, str]:
        out = self.resolve_and_validate_out()
        modules = resolve_strict_path(
            self.fs, os.path.join(out, MODULES_DIRNAME), self.cwd, label=MODULES_DIRNAME
        )
        self._check_common_protected(modules, MODULES_DIRNAME)
        if os.path.dirname(modules) != out or os.path.basename(modules) != MODULES_DIRNAME:
            raise ScratchError(
                "{} ({}) must be exactly {}/{}".format(MODULES_DIRNAME, modules, out, MODULES_DIRNAME)
            )
        self_exact = {modules} | set(
            _normalize_ref_variants(self.fs, os.path.join(self.out_raw, MODULES_DIRNAME), self.cwd)
        )
        skipped_self = False
        for variants in self._artifact_groups:
            if not skipped_self and any(v in self_exact for v in variants):
                skipped_self = True
                continue
            for art in variants:
                if _overlap_physical(self.fs, modules, art):
                    raise ScratchError(
                        "{} ({}) overlaps artifact path {}".format(MODULES_DIRNAME, modules, art)
                    )
        for sa in self.sim_app_variants:
            if _overlap_physical(self.fs, modules, sa):
                raise ScratchError(
                    "{} ({}) overlaps VMM_PKG_SIM_APP {}".format(MODULES_DIRNAME, modules, sa)
                )
        for st_v in self._resolve_ref_nonfatal(self.stage_raw):
            if _overlap_physical(self.fs, modules, st_v):
                raise ScratchError(
                    "{} ({}) overlaps STAGE ({})".format(MODULES_DIRNAME, modules, st_v)
                )
        for sim_v in self._resolve_ref_nonfatal(self.sim_raw):
            if _overlap_physical(self.fs, modules, sim_v):
                raise ScratchError(
                    "{} ({}) overlaps VMM_PKG_SIM ({})".format(MODULES_DIRNAME, modules, sim_v)
                )
        return out, modules


def validate_marker_in_fd(
    fs: RealFS, dir_fd: int, canonical_path: str, expected_kind: str, uid: int
) -> None:
    try:
        mst = fs.lstat(MARKER_NAME, dir_fd=dir_fd)
    except FileNotFoundError:
        raise ScratchError(
            "refusing unowned preexisting {} directory (missing {}): {}".format(
                expected_kind, MARKER_NAME, canonical_path
            )
        )
    except OSError as exc:
        raise ScratchError(
            "cannot inspect {} in {}: {}".format(MARKER_NAME, canonical_path, exc)
        )

    if stat.S_ISLNK(mst.st_mode):
        raise ScratchError("scratch marker is a symlink: {}/{}".format(canonical_path, MARKER_NAME))
    if not stat.S_ISREG(mst.st_mode):
        raise ScratchError(
            "scratch marker is not a regular file: {}/{}".format(canonical_path, MARKER_NAME)
        )
    if mst.st_uid != uid:
        raise ScratchError(
            "scratch marker not owned by uid {}: {}/{}".format(uid, canonical_path, MARKER_NAME)
        )
    if mst.st_nlink != 1:
        raise ScratchError(
            "scratch marker has nlink={} (must be 1): {}/{}".format(
                mst.st_nlink, canonical_path, MARKER_NAME
            )
        )
    if (stat.S_IMODE(mst.st_mode) & 0o077) != 0:
        raise ScratchError(
            "scratch marker is not private (mode {}): {}/{}".format(
                oct(stat.S_IMODE(mst.st_mode)), canonical_path, MARKER_NAME
            )
        )
    if mst.st_size <= 0 or mst.st_size > MAX_MARKER_BYTES:
        raise ScratchError(
            "scratch marker has invalid size ({}): {}/{}".format(
                mst.st_size, canonical_path, MARKER_NAME
            )
        )

    mfd = fs.open(MARKER_NAME, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=dir_fd)
    try:
        fst = fs.fstat(mfd)
        if not stat.S_ISREG(fst.st_mode) or fst.st_uid != uid or fst.st_nlink != 1:
            raise ScratchError(
                "scratch marker metadata changed during open: {}/{}".format(
                    canonical_path, MARKER_NAME
                )
            )
        if (stat.S_IMODE(fst.st_mode) & 0o077) != 0:
            raise ScratchError(
                "scratch marker permissions not private: {}/{}".format(
                    canonical_path, MARKER_NAME
                )
            )
        raw = fs.read_all(mfd, MAX_MARKER_BYTES)
    finally:
        fs.close(mfd)

    try:
        obj = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        raise ScratchError("corrupt scratch marker in {}: {}".format(canonical_path, exc))

    if not isinstance(obj, dict):
        raise ScratchError("scratch marker must be a JSON object: {}".format(canonical_path))
    fmt = obj.get("format")
    owner = obj.get("owner")
    kind = obj.get("kind")
    mpath = obj.get("path")
    muid = obj.get("uid")
    if type(fmt) is not int or fmt != MARKER_FORMAT:
        raise ScratchError(
            "unsupported scratch marker format {!r}: {}".format(fmt, canonical_path)
        )
    if owner != MARKER_OWNER:
        raise ScratchError(
            "scratch marker owner mismatch {!r}: {}".format(owner, canonical_path)
        )
    if kind != expected_kind:
        raise ScratchError(
            "scratch marker kind {!r} != expected {!r}: {}".format(
                kind, expected_kind, canonical_path
            )
        )
    if type(muid) is not int or muid != uid:
        raise ScratchError(
            "scratch marker uid {!r} != current uid {}: {}".format(muid, uid, canonical_path)
        )
    if not isinstance(mpath, str) or mpath != canonical_path:
        raise ScratchError(
            "scratch marker path {!r} != physical path {!r}".format(mpath, canonical_path)
        )


def _preflight_tree(
    fs: RealFS,
    dir_fd: int,
    root_dev: int,
    uid: int,
    cur_path: str,
    allow_root_marker: bool = False,
) -> None:
    st = fs.fstat(dir_fd)
    if not stat.S_ISDIR(st.st_mode):
        raise ScratchError("not a directory during preflight: {}".format(cur_path))
    if st.st_dev != root_dev:
        raise ScratchError("mounted filesystem refused inside scratch: {}".format(cur_path))
    if st.st_uid != uid:
        raise ScratchError("unowned directory inside scratch (uid {}): {}".format(st.st_uid, cur_path))
    try:
        entries = fs.listdir(dir_fd)
    except OSError as exc:
        raise ScratchError("cannot list directory during preflight {}: {}".format(cur_path, exc))
    for entry in entries:
        child_path = cur_path + "/" + entry
        if unicodedata.normalize("NFC", entry).casefold() == MARKER_NAME_CF:
            if not (allow_root_marker and entry == MARKER_NAME):
                raise ScratchError("unexpected nested scratch marker refused: {}".format(child_path))
        est = fs.lstat(entry, dir_fd=dir_fd)
        if stat.S_ISLNK(est.st_mode):
            continue
        if stat.S_ISDIR(est.st_mode):
            if est.st_dev != root_dev or fs.ismount(child_path):
                raise ScratchError(
                    "mounted filesystem refused inside scratch: {}".format(child_path)
                )
            if est.st_uid != uid:
                raise ScratchError(
                    "unowned directory inside scratch (uid {}): {}".format(est.st_uid, child_path)
                )
            child_fd = fs.open(
                entry, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=dir_fd
            )
            try:
                _preflight_tree(fs, child_fd, root_dev, uid, child_path)
            finally:
                fs.close(child_fd)


def validate_existing_owned_dir(
    fs: RealFS, canonical_path: str, expected_kind: str, uid: int
) -> bool:
    """Validate an existing owned scratch directory. Returns True if present, False if absent."""
    try:
        top_st = fs.lstat(canonical_path)
    except FileNotFoundError:
        return False
    except OSError as exc:
        raise ScratchError("cannot inspect {}: {}".format(canonical_path, exc))

    if stat.S_ISLNK(top_st.st_mode):
        raise ScratchError("scratch target is a symlink: {}".format(canonical_path))
    if not stat.S_ISDIR(top_st.st_mode):
        raise ScratchError("scratch target is not a directory: {}".format(canonical_path))
    if fs.ismount(canonical_path):
        raise ScratchError("refusing mounted directory as scratch: {}".format(canonical_path))

    parent = os.path.dirname(canonical_path)
    name = os.path.basename(canonical_path)
    allow_sticky = expected_kind == "sim"
    try:
        parent_fd = fs.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        raise ScratchError("cannot open scratch parent {}: {}".format(parent, exc))
    try:
        pst = fs.fstat(parent_fd)
        _validate_dir_ownership_and_write(
            parent, pst, uid, allow_sticky_root_temp=allow_sticky, label="scratch parent"
        )
        lst = fs.lstat(name, dir_fd=parent_fd)
        if stat.S_ISLNK(lst.st_mode) or not stat.S_ISDIR(lst.st_mode):
            raise ScratchError("scratch target is not a real directory: {}".format(canonical_path))
        if lst.st_dev != pst.st_dev:
            raise ScratchError("scratch target is a mountpoint: {}".format(canonical_path))
        if lst.st_uid != uid:
            raise ScratchError(
                "scratch target not owned by uid {}: {}".format(uid, canonical_path)
            )
        if (stat.S_IMODE(lst.st_mode) & 0o022) != 0:
            raise ScratchError(
                "scratch directory is group/other-writable (mode {}): {}".format(
                    oct(stat.S_IMODE(lst.st_mode)), canonical_path
                )
            )

        dir_fd = fs.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent_fd)
        try:
            dst = fs.fstat(dir_fd)
            if not stat.S_ISDIR(dst.st_mode) or dst.st_dev != pst.st_dev or dst.st_uid != uid:
                raise ScratchError("scratch directory changed during open: {}".format(canonical_path))
            if (stat.S_IMODE(dst.st_mode) & 0o022) != 0:
                raise ScratchError("scratch directory permissions unsafe: {}".format(canonical_path))
            validate_marker_in_fd(fs, dir_fd, canonical_path, expected_kind, uid)
            _preflight_tree(fs, dir_fd, dst.st_dev, uid, canonical_path, allow_root_marker=True)
        finally:
            fs.close(dir_fd)
    finally:
        fs.close(parent_fd)
    return True


def _ensure_dir_writable(
    fs: RealFS, dir_fd: int, root_dev: int, uid: int, cur_path: str
) -> None:
    st = fs.fstat(dir_fd)
    if not stat.S_ISDIR(st.st_mode):
        raise ScratchError("not a directory during cleanup: {}".format(cur_path))
    if st.st_dev != root_dev:
        raise ScratchError("mounted filesystem appeared during cleanup: {}".format(cur_path))
    if st.st_uid != uid:
        raise ScratchError("unowned directory during cleanup: {}".format(cur_path))
    mode = stat.S_IMODE(st.st_mode)
    if (mode & 0o700) != 0o700:
        fs.fchmod(dir_fd, mode | 0o700)


def _remove_tree_contents(
    fs: RealFS,
    dir_fd: int,
    root_dev: int,
    uid: int,
    cur_path: str,
    unlink_marker_last: bool = False,
) -> None:
    _ensure_dir_writable(fs, dir_fd, root_dev, uid, cur_path)
    entries = fs.listdir(dir_fd)
    if unlink_marker_last and MARKER_NAME in entries:
        entries = [e for e in entries if e != MARKER_NAME] + [MARKER_NAME]
    for entry in entries:
        child_path = cur_path + "/" + entry
        if unicodedata.normalize("NFC", entry).casefold() == MARKER_NAME_CF:
            if not (unlink_marker_last and entry == MARKER_NAME):
                raise ScratchError(
                    "unexpected nested scratch marker during cleanup: {}".format(child_path)
                )
        est = fs.lstat(entry, dir_fd=dir_fd)
        if stat.S_ISDIR(est.st_mode):
            if est.st_dev != root_dev or fs.ismount(child_path):
                raise ScratchError(
                    "mounted filesystem refused during cleanup: {}".format(child_path)
                )
            if est.st_uid != uid:
                raise ScratchError(
                    "unowned directory refused during cleanup: {}".format(child_path)
                )
            child_fd = fs.open(
                entry, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=dir_fd
            )
            try:
                _remove_tree_contents(fs, child_fd, root_dev, uid, child_path)
            finally:
                fs.close(child_fd)
            fs.rmdir(entry, dir_fd=dir_fd)
        else:
            # Never chmod symlinks, regular files, or hardlinks: unlinking from a writable
            # owned directory does not require altering the target inode's mode.
            fs.unlink(entry, dir_fd=dir_fd)


def safe_rmtree_owned(
    fs: RealFS, canonical_path: str, expected_kind: str, uid: int
) -> None:
    """Safely remove a validated owned scratch directory using O_NOFOLLOW fds and dir-only fchmod."""
    parent = os.path.dirname(canonical_path)
    name = os.path.basename(canonical_path)
    allow_sticky = expected_kind == "sim"
    if fs.ismount(canonical_path):
        raise ScratchError("refusing mounted directory: {}".format(canonical_path))
    try:
        parent_fd = fs.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        raise ScratchError("cannot open scratch parent {}: {}".format(parent, exc))
    try:
        pst = fs.fstat(parent_fd)
        _validate_dir_ownership_and_write(
            parent, pst, uid, allow_sticky_root_temp=allow_sticky, label="scratch parent"
        )
        dir_fd = fs.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent_fd)
        try:
            dst = fs.fstat(dir_fd)
            if not stat.S_ISDIR(dst.st_mode) or dst.st_dev != pst.st_dev or dst.st_uid != uid:
                raise ScratchError("scratch directory invalid during removal: {}".format(canonical_path))
            if (stat.S_IMODE(dst.st_mode) & 0o022) != 0:
                raise ScratchError("scratch directory permissions unsafe: {}".format(canonical_path))
            validate_marker_in_fd(fs, dir_fd, canonical_path, expected_kind, uid)
            _remove_tree_contents(
                fs, dir_fd, dst.st_dev, uid, canonical_path, unlink_marker_last=True
            )
        finally:
            fs.close(dir_fd)
        fs.rmdir(name, dir_fd=parent_fd)
    finally:
        fs.close(parent_fd)


def _is_sticky_root_temp(canonical_path: str, st: Any, uid: int) -> bool:
    if _cmp_parts(canonical_path) not in {_cmp_parts(r) for r in STICKY_TEMP_ROOTS}:
        return False
    mode = stat.S_IMODE(st.st_mode)
    if st.st_uid != 0 or (mode & stat.S_ISVTX) == 0:
        return False
    return (mode & 0o003) == 0o003 or (uid == 0 and (mode & 0o300) == 0o300)


def _validate_dir_ownership_and_write(
    canonical_path: str,
    st: Any,
    uid: int,
    allow_sticky_root_temp: bool,
    label: str = "directory",
) -> None:
    if not stat.S_ISDIR(st.st_mode):
        raise ScratchError("{} is not a real directory: {}".format(label, canonical_path))
    if allow_sticky_root_temp and _is_sticky_root_temp(canonical_path, st, uid):
        return
    if st.st_uid != uid:
        raise ScratchError("{} {} is not owned by uid {}".format(label, canonical_path, uid))
    mode = stat.S_IMODE(st.st_mode)
    if (mode & 0o022) != 0:
        raise ScratchError(
            "{} {} is group/other-writable (mode {})".format(label, canonical_path, oct(mode))
        )
    if (mode & 0o300) != 0o300:
        raise ScratchError(
            "{} {} is not writable/searchable by owner (mode {})".format(
                label, canonical_path, oct(mode)
            )
        )


def _find_deepest_existing_dir(
    fs: RealFS, canonical_path: str, label: str
) -> Tuple[str, int, List[str]]:
    parts = [p for p in canonical_path.split("/") if p]
    if not parts:
        raise ScratchError("cannot create root directory")
    existing_path = "/"
    missing_idx = len(parts)
    cur_path = "/"
    for idx, seg in enumerate(parts):
        nxt_path = os.path.join(cur_path, seg)
        try:
            st = fs.lstat(nxt_path)
        except FileNotFoundError:
            missing_idx = idx
            break
        except OSError as exc:
            raise ScratchError("cannot inspect {} {}: {}".format(label, nxt_path, exc))
        if stat.S_ISLNK(st.st_mode):
            raise ScratchError("refusing symlink while checking {}: {}".format(label, nxt_path))
        if not stat.S_ISDIR(st.st_mode):
            raise ScratchError("non-directory component at {}".format(nxt_path))
        existing_path = nxt_path
        cur_path = nxt_path
    return existing_path, missing_idx, parts


def preflight_scratch_parent(
    fs: RealFS, canonical_path: str, uid: int, allow_sticky_root_temp: bool
) -> None:
    """Validate actual scratch parent (or deepest existing ancestor) before any removal or minting."""
    parent = os.path.dirname(canonical_path)
    existing_path, missing_idx, parts = _find_deepest_existing_dir(fs, parent, "scratch parent")
    allow_sticky = allow_sticky_root_temp or (missing_idx < len(parts))
    try:
        lst = fs.lstat(existing_path)
    except OSError as exc:
        raise ScratchError("cannot inspect scratch parent {}: {}".format(existing_path, exc))
    _validate_dir_ownership_and_write(
        existing_path, lst, uid, allow_sticky_root_temp=allow_sticky, label="scratch parent"
    )
    try:
        pfd = fs.open(existing_path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        raise ScratchError("cannot open scratch parent {}: {}".format(existing_path, exc))
    try:
        _validate_dir_ownership_and_write(
            existing_path,
            fs.fstat(pfd),
            uid,
            allow_sticky_root_temp=allow_sticky,
            label="scratch parent",
        )
    finally:
        fs.close(pfd)


def ensure_dir_no_symlinks(
    fs: RealFS,
    canonical_path: str,
    uid: int,
    mode: int = 0o755,
    require_owner: bool = True,
) -> None:
    """Ensure canonical_path exists as a real directory without following symlinks.

    Starts dir_fd operations from the deepest existing ancestor so non-readable (+x only,
    e.g. 0711 under /private/var/folders) system ancestors do not fail with EACCES.
    When require_owner is False (for an existing parent like /private/tmp), allows either
    a directory owned by uid (no group/other write, owner writable) or a sticky root temp dir.
    """
    existing_path, missing_idx, parts = _find_deepest_existing_dir(fs, canonical_path, "directory")
    allow_sticky_existing = (not require_owner) or (missing_idx < len(parts))
    try:
        est = fs.lstat(existing_path)
    except OSError as exc:
        raise ScratchError("cannot inspect directory {}: {}".format(existing_path, exc))
    _validate_dir_ownership_and_write(
        existing_path, est, uid, allow_sticky_root_temp=allow_sticky_existing, label="directory"
    )
    try:
        cur_fd = fs.open(existing_path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        raise ScratchError("cannot open directory {}: {}".format(existing_path, exc))
    cur_path = existing_path
    try:
        _validate_dir_ownership_and_write(
            existing_path,
            fs.fstat(cur_fd),
            uid,
            allow_sticky_root_temp=allow_sticky_existing,
            label="directory",
        )
        for seg in parts[missing_idx:]:
            nxt_path = os.path.join(cur_path, seg)
            try:
                fs.mkdir(seg, mode, dir_fd=cur_fd)
            except FileExistsError:
                pass
            st = fs.lstat(seg, dir_fd=cur_fd)
            if stat.S_ISLNK(st.st_mode):
                raise ScratchError("refusing symlink while creating directory: {}".format(nxt_path))
            if not stat.S_ISDIR(st.st_mode):
                raise ScratchError("non-directory component at {}".format(nxt_path))
            nxt_fd = fs.open(seg, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=cur_fd)
            fs.close(cur_fd)
            cur_fd = nxt_fd
            cur_path = nxt_path
            _validate_dir_ownership_and_write(
                cur_path,
                fs.fstat(cur_fd),
                uid,
                allow_sticky_root_temp=False,
                label="directory",
            )
    finally:
        fs.close(cur_fd)


def mint_exclusive_scratch(
    fs: RealFS, canonical_path: str, kind: str, uid: int
) -> None:
    """Exclusively create a brand-new dedicated scratch directory and its private marker."""
    _reject_marked_ancestors(fs, canonical_path, kind, include_self=False)
    parent = os.path.dirname(canonical_path)
    name = os.path.basename(canonical_path)
    allow_sticky = kind == "sim"
    ensure_dir_no_symlinks(fs, parent, uid, mode=0o755, require_owner=(not allow_sticky))

    try:
        parent_fd = fs.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        raise ScratchError("cannot open scratch parent {}: {}".format(parent, exc))
    try:
        pst = fs.fstat(parent_fd)
        _validate_dir_ownership_and_write(
            parent, pst, uid, allow_sticky_root_temp=allow_sticky, label="scratch parent"
        )
        try:
            fs.mkdir(name, 0o700, dir_fd=parent_fd)
        except FileExistsError:
            raise ScratchError(
                "refusing to adopt preexisting path during exclusive mint: {}".format(canonical_path)
            )
        dir_fd = fs.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent_fd)
        try:
            dst = fs.fstat(dir_fd)
            if not stat.S_ISDIR(dst.st_mode) or dst.st_dev != pst.st_dev or dst.st_uid != uid:
                raise ScratchError("newly minted scratch directory invalid: {}".format(canonical_path))
            if (stat.S_IMODE(dst.st_mode) & 0o077) != 0:
                fs.fchmod(dir_fd, 0o700)
            payload = (
                json.dumps(
                    {
                        "format": MARKER_FORMAT,
                        "owner": MARKER_OWNER,
                        "kind": kind,
                        "path": canonical_path,
                        "uid": uid,
                    },
                    sort_keys=True,
                )
                + "\n"
            ).encode("utf-8")
            mfd = fs.open(
                MARKER_NAME,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                0o600,
                dir_fd=dir_fd,
            )
            try:
                fs.write_all(mfd, payload)
                mst = fs.fstat(mfd)
                if not stat.S_ISREG(mst.st_mode) or mst.st_uid != uid or mst.st_nlink != 1:
                    raise ScratchError("newly minted marker invalid: {}".format(canonical_path))
                if (stat.S_IMODE(mst.st_mode) & 0o077) != 0:
                    fs.fchmod(mfd, 0o600)
            finally:
                fs.close(mfd)
        finally:
            fs.close(dir_fd)
    finally:
        fs.close(parent_fd)


def preflight_regular_file(fs: RealFS, parent_path: str, filename: str, uid: int) -> bool:
    """Validate that parent_path/filename, if present, is a regular file owned by uid (not symlink/dir)."""
    try:
        pst = fs.lstat(parent_path)
    except FileNotFoundError:
        return False
    if stat.S_ISLNK(pst.st_mode) or not stat.S_ISDIR(pst.st_mode):
        raise ScratchError("parent is not a real directory: {}".format(parent_path))
    pfd = fs.open(parent_path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        try:
            st = fs.lstat(filename, dir_fd=pfd)
        except FileNotFoundError:
            return False
        full = os.path.join(parent_path, filename)
        if stat.S_ISLNK(st.st_mode):
            raise ScratchError("refusing to remove symlink (regular file required): {}".format(full))
        if not stat.S_ISREG(st.st_mode):
            raise ScratchError(
                "refusing to remove non-regular file (regular file required): {}".format(full)
            )
        if st.st_uid != uid:
            raise ScratchError("refusing to remove file not owned by uid {}: {}".format(uid, full))
        return True
    finally:
        fs.close(pfd)


def unlink_regular_file(fs: RealFS, parent_path: str, filename: str, uid: int) -> None:
    pfd = fs.open(parent_path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        try:
            st = fs.lstat(filename, dir_fd=pfd)
        except FileNotFoundError:
            return
        full = os.path.join(parent_path, filename)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode) or st.st_uid != uid:
            raise ScratchError("refusing non-regular or unowned file: {}".format(full))
        fs.unlink(filename, dir_fd=pfd)
    finally:
        fs.close(pfd)


def cmd_ensure_out(ctx: PolicyContext) -> str:
    out = ctx.resolve_and_validate_out()
    ensure_dir_no_symlinks(ctx.fs, out, ctx.uid, mode=0o755)
    return out


def cmd_reset(ctx: PolicyContext, kind: str) -> str:
    if kind not in VALID_KINDS:
        raise ScratchError("invalid scratch kind: {!r}".format(kind))
    if kind == "stage":
        _, target = ctx.resolve_and_validate_stage()
    elif kind == "sim":
        _, target = ctx.resolve_and_validate_sim()
    else:
        _, target = ctx.resolve_and_validate_modules()

    preflight_scratch_parent(
        ctx.fs, target, ctx.uid, allow_sticky_root_temp=(kind == "sim")
    )
    existed = validate_existing_owned_dir(ctx.fs, target, kind, ctx.uid)
    if existed:
        safe_rmtree_owned(ctx.fs, target, kind, ctx.uid)
    mint_exclusive_scratch(ctx.fs, target, kind, ctx.uid)
    return target


def _check_real_owned_subdir(
    fs: RealFS, parent_fd: int, parent_path: str, name: str, root_dev: int, uid: int
) -> int:
    full = parent_path + "/" + name
    try:
        est = fs.lstat(name, dir_fd=parent_fd)
    except FileNotFoundError:
        raise ScratchError("staged app missing required directory: {}".format(full))
    except OSError as exc:
        raise ScratchError("cannot inspect staged app path {}: {}".format(full, exc))
    if stat.S_ISLNK(est.st_mode):
        raise ScratchError("staged app path is a symlink: {}".format(full))
    if not stat.S_ISDIR(est.st_mode):
        raise ScratchError("staged app path is not a directory: {}".format(full))
    try:
        entries = fs.listdir(parent_fd)
    except OSError as exc:
        raise ScratchError("cannot list {}: {}".format(parent_path, exc))
    if name not in entries:
        raise ScratchError(
            "staged app component {!r} is a case-insensitive alias in {}".format(name, parent_path)
        )
    if est.st_dev != root_dev or fs.ismount(full):
        raise ScratchError("staged app path is a mountpoint: {}".format(full))
    if est.st_uid != uid:
        raise ScratchError("staged app path not owned by uid {}: {}".format(uid, full))
    try:
        fd = fs.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent_fd)
    except OSError as exc:
        raise ScratchError("cannot open staged app path {}: {}".format(full, exc))
    try:
        fst = fs.fstat(fd)
        if not stat.S_ISDIR(fst.st_mode) or fst.st_dev != root_dev or fst.st_uid != uid:
            raise ScratchError("staged app directory changed during open: {}".format(full))
    except Exception:
        fs.close(fd)
        raise
    return fd


def cmd_check_stage(ctx: PolicyContext) -> str:
    """Require an existing owned stage plus real non-symlink staged vmmate.app/Contents."""
    _, stage = ctx.resolve_and_validate_stage()
    if not validate_existing_owned_dir(ctx.fs, stage, "stage", ctx.uid):
        raise ScratchError("owned stage directory does not exist: {}".format(stage))
    try:
        stage_fd = ctx.fs.open(stage, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        raise ScratchError("cannot open stage directory {}: {}".format(stage, exc))
    try:
        sst = ctx.fs.fstat(stage_fd)
        if not stat.S_ISDIR(sst.st_mode) or sst.st_uid != ctx.uid:
            raise ScratchError("stage directory invalid: {}".format(stage))
        validate_marker_in_fd(ctx.fs, stage_fd, stage, "stage", ctx.uid)
        app_fd = _check_real_owned_subdir(
            ctx.fs, stage_fd, stage, "vmmate.app", sst.st_dev, ctx.uid
        )
        try:
            contents_fd = _check_real_owned_subdir(
                ctx.fs, app_fd, stage + "/vmmate.app", "Contents", sst.st_dev, ctx.uid
            )
            ctx.fs.close(contents_fd)
        finally:
            ctx.fs.close(app_fd)
    finally:
        ctx.fs.close(stage_fd)
    return stage


def _dmg_scratch_op(ctx: PolicyContext, create_fresh: bool) -> None:
    _, stage = ctx.resolve_and_validate_stage()
    existed = validate_existing_owned_dir(ctx.fs, stage, "stage", ctx.uid)
    if not existed:
        raise ScratchError("owned stage directory does not exist: {}".format(stage))

    stage_fd = ctx.fs.open(stage, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        sst = ctx.fs.fstat(stage_fd)
        validate_marker_in_fd(ctx.fs, stage_fd, stage, "stage", ctx.uid)
        # Preflight dmg scratch paths before any mutation.
        dirs_present: List[str] = []
        for d in DMG_DIRS:
            try:
                est = ctx.fs.lstat(d, dir_fd=stage_fd)
            except FileNotFoundError:
                continue
            full = stage + "/" + d
            if stat.S_ISLNK(est.st_mode):
                raise ScratchError("dmg scratch path is a symlink: {}".format(full))
            if not stat.S_ISDIR(est.st_mode):
                raise ScratchError("dmg scratch path is not a directory: {}".format(full))
            if est.st_dev != sst.st_dev or ctx.fs.ismount(full):
                raise ScratchError("dmg scratch path is still mounted: {}".format(full))
            if est.st_uid != ctx.uid:
                raise ScratchError("dmg scratch path not owned by uid {}: {}".format(ctx.uid, full))
            cfd = ctx.fs.open(d, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=stage_fd)
            try:
                _preflight_tree(ctx.fs, cfd, sst.st_dev, ctx.uid, full)
            finally:
                ctx.fs.close(cfd)
            dirs_present.append(d)

        rw_present = False
        try:
            rst = ctx.fs.lstat(DMG_FILE, dir_fd=stage_fd)
        except FileNotFoundError:
            rst = None
        if rst is not None:
            full_rw = stage + "/" + DMG_FILE
            if stat.S_ISLNK(rst.st_mode) or not stat.S_ISREG(rst.st_mode):
                raise ScratchError("dmg scratch file is not a regular file: {}".format(full_rw))
            if rst.st_uid != ctx.uid:
                raise ScratchError("dmg scratch file not owned by uid {}: {}".format(ctx.uid, full_rw))
            rw_present = True

        # Execute cleanup after all preflight checks pass.
        for d in dirs_present:
            full = stage + "/" + d
            cfd = ctx.fs.open(d, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=stage_fd)
            try:
                _remove_tree_contents(ctx.fs, cfd, sst.st_dev, ctx.uid, full)
            finally:
                ctx.fs.close(cfd)
            ctx.fs.rmdir(d, dir_fd=stage_fd)
        if rw_present:
            ctx.fs.unlink(DMG_FILE, dir_fd=stage_fd)

        if create_fresh:
            for d in DMG_DIRS:
                ctx.fs.mkdir(d, 0o700, dir_fd=stage_fd)
    finally:
        ctx.fs.close(stage_fd)


def cmd_dmg_prep(ctx: PolicyContext) -> None:
    _dmg_scratch_op(ctx, create_fresh=True)


def cmd_dmg_clean(ctx: PolicyContext) -> None:
    _dmg_scratch_op(ctx, create_fresh=False)


def cmd_clean(ctx: PolicyContext) -> None:
    # Validate ALL targets (OUT, SIM, STAGE, notarize-upload.zip) BEFORE any deletion (fail closed).
    out, sim = ctx.resolve_and_validate_sim()
    _, stage = ctx.resolve_and_validate_stage()

    try:
        out_st = ctx.fs.lstat(out)
    except FileNotFoundError:
        out_st = None
    if out_st is not None:
        if stat.S_ISLNK(out_st.st_mode):
            raise ScratchError("VMM_PKG_OUT is not a real directory: {}".format(out))
        _validate_dir_ownership_and_write(
            out, out_st, ctx.uid, allow_sticky_root_temp=False, label="VMM_PKG_OUT"
        )

    sim_exists = validate_existing_owned_dir(ctx.fs, sim, "sim", ctx.uid)
    stage_exists = validate_existing_owned_dir(ctx.fs, stage, "stage", ctx.uid)
    upload_exists = preflight_regular_file(ctx.fs, out, "notarize-upload.zip", ctx.uid)

    # All preflight checks passed; perform cleanup.
    if sim_exists:
        safe_rmtree_owned(ctx.fs, sim, "sim", ctx.uid)
    if upload_exists:
        unlink_regular_file(ctx.fs, out, "notarize-upload.zip", ctx.uid)
    if stage_exists:
        safe_rmtree_owned(ctx.fs, stage, "stage", ctx.uid)


def cmd_remove_file(ctx: PolicyContext, target_raw: str) -> None:
    out = ctx.resolve_and_validate_out()
    _reject_unsafe_raw_segments(target_raw, "file")
    parent = resolve_strict_path(ctx.fs, os.path.dirname(target_raw), ctx.cwd, label="file parent")
    if parent != out:
        raise ScratchError("regular-file removal is restricted to VMM_PKG_OUT ({})".format(out))
    name = os.path.basename(target_raw)
    if not name or name in (".", ".."):
        raise ScratchError("invalid file name: {!r}".format(target_raw))
    if preflight_regular_file(ctx.fs, out, name, ctx.uid):
        unlink_regular_file(ctx.fs, out, name, ctx.uid)


def _add_context_args(p: argparse.ArgumentParser) -> None:
    p.add_argument("--out", required=True)
    p.add_argument("--stage", required=True)
    p.add_argument("--sim", required=True)
    p.add_argument("--root", required=True)
    p.add_argument("--cwd", required=True)
    p.add_argument("--cwd-phys", default="")
    p.add_argument("--home", required=True)
    p.add_argument("--tmpdir", default=os.environ.get("TMPDIR", ""))
    p.add_argument("--protect", action="append", default=[])
    p.add_argument("--artifact", action="append", default=[])
    p.add_argument("--sim-app", default="")


def _ctx_from_args(fs: RealFS, args: argparse.Namespace) -> PolicyContext:
    return PolicyContext(
        fs=fs,
        out_raw=args.out,
        stage_raw=args.stage,
        sim_raw=args.sim,
        root=args.root,
        cwd=args.cwd,
        cwd_phys=args.cwd_phys,
        home=args.home,
        protects=args.protect,
        artifacts=args.artifact,
        sim_app=args.sim_app,
        tmpdir=args.tmpdir,
    )


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(prog="pkg-scratch.py")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_res = sub.add_parser("resolve")
    p_res.add_argument("--kind", choices=("out", "sim"), required=True)
    p_res.add_argument("--cwd", required=True)
    p_res.add_argument("--raw", required=True)

    p_out = sub.add_parser("ensure-out")
    _add_context_args(p_out)

    p_reset = sub.add_parser("reset")
    p_reset.add_argument("--kind", choices=VALID_KINDS, required=True)
    _add_context_args(p_reset)

    p_cs = sub.add_parser("check-stage")
    _add_context_args(p_cs)

    p_dp = sub.add_parser("dmg-prep")
    _add_context_args(p_dp)

    p_dc = sub.add_parser("dmg-clean")
    _add_context_args(p_dc)

    p_cl = sub.add_parser("clean")
    _add_context_args(p_cl)

    p_rf = sub.add_parser("remove-file")
    _add_context_args(p_rf)
    p_rf.add_argument("--path", required=True)

    args = parser.parse_args(argv)
    fs = RealFS()
    try:
        if args.cmd == "resolve":
            print(resolve_scratch_path(fs, args.kind, args.raw, args.cwd))
            return 0
        ctx = _ctx_from_args(fs, args)
        if args.cmd == "ensure-out":
            cmd_ensure_out(ctx)
        elif args.cmd == "reset":
            cmd_reset(ctx, args.kind)
        elif args.cmd == "check-stage":
            cmd_check_stage(ctx)
        elif args.cmd == "dmg-prep":
            cmd_dmg_prep(ctx)
        elif args.cmd == "dmg-clean":
            cmd_dmg_clean(ctx)
        elif args.cmd == "clean":
            cmd_clean(ctx)
        elif args.cmd == "remove-file":
            cmd_remove_file(ctx, args.path)
        else:
            raise ScratchError("unknown command: {}".format(args.cmd))
        return 0
    except ScratchError as exc:
        print("pkg-scratch.py: {}".format(exc), file=sys.stderr)
        return 1
    except OSError as exc:
        print("pkg-scratch.py: filesystem error: {}".format(exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
