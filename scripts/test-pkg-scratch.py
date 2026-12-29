#!/usr/bin/env python3
"""test-pkg-scratch.py: Inert in-memory regression tests for scripts/pkg-scratch.py and scripts/package.sh.

Uses an in-memory virtual filesystem stub (InMemoryFS) with zero real filesystem mutations,
zero subprocesses, and read-only static source checks on scripts/package.sh.
"""

import errno
import importlib.util
import json
import os
import stat
import sys
import unicodedata
from typing import Any, Dict, List, Optional, Tuple, Union

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SCRATCH_PATH = os.path.join(REPO_ROOT, "scripts", "pkg-scratch.py")
PACKAGE_SH_PATH = os.path.join(REPO_ROOT, "scripts", "package.sh")
_PKG_SCRATCH_MOD: Any = None


def _load_pkg_scratch() -> Any:
    global _PKG_SCRATCH_MOD
    if _PKG_SCRATCH_MOD is None:
        spec = importlib.util.spec_from_file_location("pkg_scratch", SCRATCH_PATH)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        _PKG_SCRATCH_MOD = mod
    return _PKG_SCRATCH_MOD


class _Inode:
    def __init__(
        self,
        ino: int,
        dev: int,
        mode: int,
        uid: int,
        data: bytes = b"",
        target: str = "",
        children: Optional[Dict[str, "_Inode"]] = None,
    ) -> None:
        self.ino = ino
        self.dev = dev
        self.mode = mode
        self.uid = uid
        self.data = data
        self.target = target
        self.children: Dict[str, _Inode] = {} if children is None else children
        self.nlink = 2 if stat.S_ISDIR(mode) else 1


class _FakeStat:
    def __init__(self, inode: _Inode) -> None:
        self.st_mode = inode.mode
        self.st_ino = inode.ino
        self.st_dev = inode.dev
        self.st_nlink = inode.nlink
        self.st_uid = inode.uid
        self.st_gid = 20
        self.st_size = len(inode.data) if stat.S_ISREG(inode.mode) else 0


class InMemoryFS:
    """Inert virtual APFS-like filesystem stub (case-insensitive, supports symlinks, hardlinks, mounts, dir_fd)."""

    def __init__(self, uid: int = 501, platform: str = "darwin", case_insensitive: bool = True) -> None:
        self.uid = uid
        self.platform = platform
        self.case_insensitive = case_insensitive
        self._next_ino = 10
        self._next_fd = 100
        self._fds: Dict[int, Tuple[_Inode, int, str]] = {}  # fd -> (inode, offset, path_hint)
        self.root = _Inode(ino=2, dev=1, mode=stat.S_IFDIR | 0o755, uid=0)
        self.mounts: set = set()
        self.mutations: List[Tuple[str, Any]] = []
        self.fchmod_targets: List[Tuple[str, int, int]] = []  # (path_hint, ino, mode)
        self.unlink_order: List[str] = []

    def getuid(self) -> int:
        return self.uid

    def _alloc_ino(self) -> int:
        self._next_ino += 1
        return self._next_ino

    def _find_child_key(self, parent: _Inode, name: str) -> Optional[str]:
        if name in parent.children:
            return name
        if self.case_insensitive:
            want = unicodedata.normalize("NFC", name).casefold()
            for k in parent.children:
                if unicodedata.normalize("NFC", k).casefold() == want:
                    return k
        return None

    def _walk(
        self,
        path: str,
        follow_last: bool = False,
        dir_fd: Optional[int] = None,
        _seen_links: int = 0,
    ) -> Tuple[_Inode, str]:
        if dir_fd is not None and not path.startswith("/"):
            if dir_fd not in self._fds:
                raise OSError(errno.EBADF, "bad file descriptor")
            cur, _, cur_path = self._fds[dir_fd]
            if not stat.S_ISDIR(cur.mode):
                raise OSError(errno.ENOTDIR, "not a directory")
            parts = [p for p in path.split("/") if p]
        else:
            cur = self.root
            cur_path = "/"
            parts = [p for p in path.split("/") if p]

        seen_links = _seen_links
        idx = 0
        while idx < len(parts):
            seg = parts[idx]
            is_last = idx == len(parts) - 1
            if not stat.S_ISDIR(cur.mode):
                raise OSError(errno.ENOTDIR, "not a directory", cur_path)
            if seg == ".":
                idx += 1
                continue
            if seg == "..":
                cur_path = os.path.dirname(cur_path.rstrip("/")) or "/"
                cur, cur_path = self._walk(cur_path, follow_last=True, _seen_links=seen_links)
                idx += 1
                continue
            key = self._find_child_key(cur, seg)
            if key is None:
                raise FileNotFoundError(errno.ENOENT, "no such file or directory", os.path.join(cur_path, seg))
            nxt = cur.children[key]
            nxt_path = os.path.join(cur_path, key)
            if stat.S_ISLNK(nxt.mode) and (not is_last or follow_last):
                seen_links += 1
                if seen_links > 20:
                    raise OSError(errno.ELOOP, "too many symlinks", nxt_path)
                if nxt.target.startswith("/"):
                    expanded = nxt.target
                else:
                    expanded = os.path.join(cur_path, nxt.target)
                rest = parts[idx + 1 :]
                combined = os.path.join(expanded, *rest) if rest else expanded
                return self._walk(combined, follow_last=follow_last, _seen_links=seen_links)
            cur = nxt
            cur_path = nxt_path
            idx += 1
        return cur, cur_path

    # Helpers to populate the virtual tree (not counted as tested code mutations).
    def _ensure_dir(self, path: str, default_mode: int = 0o755, default_uid: Optional[int] = None, default_dev: int = 1) -> _Inode:
        owner = self.uid if default_uid is None else default_uid
        cur = self.root
        for seg in [p for p in path.split("/") if p]:
            key = self._find_child_key(cur, seg)
            if key is None:
                node = _Inode(
                    ino=self._alloc_ino(),
                    dev=default_dev,
                    mode=stat.S_IFDIR | default_mode,
                    uid=owner,
                )
                cur.children[seg] = node
                cur = node
            else:
                cur = cur.children[key]
        return cur

    def seed_dir(self, path: str, mode: int = 0o755, uid: Optional[int] = None, dev: int = 1) -> _Inode:
        owner = self.uid if uid is None else uid
        parent_path = os.path.dirname(path.rstrip("/")) or "/"
        name = os.path.basename(path.rstrip("/"))
        if not name:
            return self.root
        parent = self._ensure_dir(parent_path)
        key = self._find_child_key(parent, name)
        if key is None:
            node = _Inode(ino=self._alloc_ino(), dev=dev, mode=stat.S_IFDIR | mode, uid=owner)
            parent.children[name] = node
            return node
        cur = parent.children[key]
        cur.mode = stat.S_IFDIR | mode
        cur.uid = owner
        cur.dev = dev
        return cur

    def seed_file(
        self, path: str, data: bytes = b"x", mode: int = 0o644, uid: Optional[int] = None, dev: int = 1
    ) -> _Inode:
        parent_path = os.path.dirname(path)
        name = os.path.basename(path)
        parent = self._ensure_dir(parent_path)
        owner = self.uid if uid is None else uid
        node = _Inode(ino=self._alloc_ino(), dev=dev, mode=stat.S_IFREG | mode, uid=owner, data=data)
        parent.children[name] = node
        return node

    def seed_hardlink(self, existing_path: str, link_path: str) -> _Inode:
        inode, _ = self._walk(existing_path, follow_last=False)
        parent = self._ensure_dir(os.path.dirname(link_path))
        parent.children[os.path.basename(link_path)] = inode
        inode.nlink += 1
        return inode

    def seed_symlink(self, path: str, target: str, uid: Optional[int] = None) -> _Inode:
        parent = self._ensure_dir(os.path.dirname(path))
        owner = self.uid if uid is None else uid
        node = _Inode(ino=self._alloc_ino(), dev=1, mode=stat.S_IFLNK | 0o777, uid=owner, target=target)
        parent.children[os.path.basename(path)] = node
        return node

    def seed_alias_dir(self, existing_path: str, alias_path: str) -> _Inode:
        """Mount the exact same directory inode under another path (simulates APFS firmlink/bind alias)."""
        inode, _ = self._walk(existing_path, follow_last=False)
        parent = self._ensure_dir(os.path.dirname(alias_path))
        parent.children[os.path.basename(alias_path)] = inode
        return inode

    def seed_marker(
        self,
        dir_path: str,
        kind: str,
        marker_path: Optional[str] = None,
        uid: Optional[int] = None,
        json_uid: Optional[int] = None,
        mode: int = 0o600,
        owner: str = "scripts/package.sh",
        fmt: Any = 1,
        dir_mode: int = 0o700,
    ) -> _Inode:
        file_uid = self.uid if uid is None else uid
        payload_uid = file_uid if json_uid is None else json_uid
        self.seed_dir(dir_path, mode=dir_mode, uid=file_uid)
        payload = json.dumps(
            {
                "format": fmt,
                "owner": owner,
                "kind": kind,
                "path": dir_path if marker_path is None else marker_path,
                "uid": payload_uid,
            },
            sort_keys=True,
        ).encode("utf-8") + b"\n"
        return self.seed_file(
            os.path.join(dir_path, ".vmmate-pkg-scratch.json"),
            data=payload,
            mode=mode,
            uid=file_uid,
        )

    def clear_log(self) -> None:
        self.mutations.clear()
        self.fchmod_targets.clear()
        self.unlink_order.clear()

    def exists(self, path: str) -> bool:
        try:
            self._walk(path, follow_last=False)
            return True
        except OSError:
            return False

    # FS interface required by pkg-scratch.py
    def lstat(self, path: str, dir_fd: Optional[int] = None) -> _FakeStat:
        node, _ = self._walk(path, follow_last=False, dir_fd=dir_fd)
        return _FakeStat(node)

    def fstat(self, fd: int) -> _FakeStat:
        if fd not in self._fds:
            raise OSError(errno.EBADF, "bad fd")
        return _FakeStat(self._fds[fd][0])

    def readlink(self, path: str) -> str:
        node, _ = self._walk(path, follow_last=False)
        if not stat.S_ISLNK(node.mode):
            raise OSError(errno.EINVAL, "not a symlink", path)
        return node.target

    def realpath(self, path: str) -> str:
        if not path.startswith("/"):
            path = os.path.abspath(path)
        cur = self.root
        cur_path = "/"
        parts = [p for p in path.split("/") if p]
        seen_links = 0
        idx = 0
        while idx < len(parts):
            seg = parts[idx]
            if seg == ".":
                idx += 1
                continue
            if seg == "..":
                cur_path = os.path.dirname(cur_path.rstrip("/")) or "/"
                cur, cur_path = self._walk(cur_path, follow_last=True, _seen_links=seen_links)
                idx += 1
                continue
            if not stat.S_ISDIR(cur.mode):
                return os.path.abspath(os.path.join(cur_path, *parts[idx:]))
            key = self._find_child_key(cur, seg)
            if key is None:
                return os.path.abspath(os.path.join(cur_path, *parts[idx:]))
            nxt = cur.children[key]
            nxt_path = os.path.join(cur_path, key)
            if stat.S_ISLNK(nxt.mode):
                seen_links += 1
                if seen_links > 20:
                    return os.path.abspath(os.path.join(cur_path, *parts[idx:]))
                expanded = nxt.target if nxt.target.startswith("/") else os.path.join(cur_path, nxt.target)
                parts = [p for p in expanded.split("/") if p] + parts[idx + 1 :]
                cur = self.root
                cur_path = "/"
                idx = 0
                continue
            cur = nxt
            cur_path = nxt_path
            idx += 1
        return cur_path

    def listdir(self, path_or_fd: Union[str, int]) -> List[str]:
        if isinstance(path_or_fd, int):
            if path_or_fd not in self._fds:
                raise OSError(errno.EBADF, "bad fd")
            node = self._fds[path_or_fd][0]
        else:
            node, _ = self._walk(path_or_fd, follow_last=True)
        if not stat.S_ISDIR(node.mode):
            raise OSError(errno.ENOTDIR, "not a directory")
        if (stat.S_IMODE(node.mode) & 0o400) == 0 and node.uid == self.uid:
            raise PermissionError(errno.EACCES, "permission denied")
        if node.uid != self.uid and (stat.S_IMODE(node.mode) & 0o004) == 0:
            raise PermissionError(errno.EACCES, "permission denied")
        return list(node.children.keys())

    def ismount(self, path: str) -> bool:
        return path in self.mounts

    def open(self, path: str, flags: int, mode: int = 0o777, dir_fd: Optional[int] = None) -> int:
        nofollow = bool(flags & os.O_NOFOLLOW)
        want_dir = bool(flags & os.O_DIRECTORY)
        want_create = bool(flags & os.O_CREAT)
        want_excl = bool(flags & os.O_EXCL)

        if want_create:
            if dir_fd is not None and not path.startswith("/"):
                parent, _, parent_path = self._fds[dir_fd]
                name = path
            else:
                parent, parent_path = self._walk(os.path.dirname(path), follow_last=True)
                name = os.path.basename(path)
            if (stat.S_IMODE(parent.mode) & 0o200) == 0 and parent.uid == self.uid:
                raise PermissionError(errno.EACCES, "directory not writable")
            existing_key = self._find_child_key(parent, name)
            if existing_key is not None:
                if want_excl:
                    raise FileExistsError(errno.EEXIST, "file exists", name)
                node = parent.children[existing_key]
                if nofollow and stat.S_ISLNK(node.mode):
                    raise OSError(errno.ELOOP, "symlink", name)
            else:
                node = _Inode(ino=self._alloc_ino(), dev=parent.dev, mode=stat.S_IFREG | mode, uid=self.uid)
                parent.children[name] = node
                self.mutations.append(("create", os.path.join(parent_path, name)))
            fd = self._next_fd
            self._next_fd += 1
            self._fds[fd] = (node, 0, os.path.join(parent_path, name))
            return fd

        node, resolved = self._walk(path, follow_last=not nofollow, dir_fd=dir_fd)
        if nofollow and stat.S_ISLNK(node.mode):
            raise OSError(errno.ELOOP, "symlink", resolved)
        if want_dir and not stat.S_ISDIR(node.mode):
            raise OSError(errno.ENOTDIR, "not a directory", resolved)
        if stat.S_ISDIR(node.mode):
            if node.uid == self.uid and (stat.S_IMODE(node.mode) & 0o400) == 0:
                raise PermissionError(errno.EACCES, "not readable", resolved)
            if node.uid != self.uid and (stat.S_IMODE(node.mode) & 0o004) == 0:
                raise PermissionError(errno.EACCES, "not readable", resolved)
        fd = self._next_fd
        self._next_fd += 1
        self._fds[fd] = (node, 0, resolved)
        return fd

    def close(self, fd: int) -> None:
        self._fds.pop(fd, None)

    def read_all(self, fd: int, max_bytes: int) -> bytes:
        node, _, _ = self._fds[fd]
        if len(node.data) > max_bytes:
            raise _load_pkg_scratch().ScratchError("scratch marker exceeds size limit")
        return node.data

    def write_all(self, fd: int, data: bytes) -> None:
        node, _, path_hint = self._fds[fd]
        node.data += data
        self.mutations.append(("write", path_hint))

    def mkdir(self, name: str, mode: int, dir_fd: Optional[int] = None) -> None:
        if dir_fd is not None and not name.startswith("/"):
            parent, _, parent_path = self._fds[dir_fd]
            leaf = name
        else:
            parent, parent_path = self._walk(os.path.dirname(name), follow_last=True)
            leaf = os.path.basename(name)
        if parent.uid == self.uid and (stat.S_IMODE(parent.mode) & 0o200) == 0:
            raise PermissionError(errno.EACCES, "parent dir not writable", parent_path)
        if parent.uid != self.uid and (stat.S_IMODE(parent.mode) & 0o002) == 0:
            raise PermissionError(errno.EACCES, "parent dir not writable", parent_path)
        if self._find_child_key(parent, leaf) is not None:
            raise FileExistsError(errno.EEXIST, "exists", leaf)
        node = _Inode(ino=self._alloc_ino(), dev=parent.dev, mode=stat.S_IFDIR | mode, uid=self.uid)
        parent.children[leaf] = node
        self.mutations.append(("mkdir", os.path.join(parent_path, leaf)))

    def fchmod(self, fd: int, mode: int) -> None:
        node, _, path_hint = self._fds[fd]
        ftype = stat.S_IFMT(node.mode)
        node.mode = ftype | (mode & 0o7777)
        self.mutations.append(("fchmod", path_hint, mode))
        self.fchmod_targets.append((path_hint, node.ino, mode))

    def unlink(self, name: str, dir_fd: Optional[int] = None) -> None:
        if dir_fd is not None and not name.startswith("/"):
            parent, _, parent_path = self._fds[dir_fd]
            leaf = name
        else:
            parent, parent_path = self._walk(os.path.dirname(name), follow_last=True)
            leaf = os.path.basename(name)
        if (stat.S_IMODE(parent.mode) & 0o200) == 0:
            raise PermissionError(errno.EACCES, "parent dir not writable", parent_path)
        key = self._find_child_key(parent, leaf)
        if key is None:
            raise FileNotFoundError(errno.ENOENT, "missing", leaf)
        target = parent.children[key]
        if stat.S_ISDIR(target.mode):
            raise IsADirectoryError(errno.EISDIR, "is a directory", leaf)
        del parent.children[key]
        target.nlink = max(0, target.nlink - 1)
        full = os.path.join(parent_path, key)
        self.mutations.append(("unlink", full))
        self.unlink_order.append(key)

    def rmdir(self, name: str, dir_fd: Optional[int] = None) -> None:
        if dir_fd is not None and not name.startswith("/"):
            parent, _, parent_path = self._fds[dir_fd]
            leaf = name
        else:
            parent, parent_path = self._walk(os.path.dirname(name), follow_last=True)
            leaf = os.path.basename(name)
        if (stat.S_IMODE(parent.mode) & 0o200) == 0:
            raise PermissionError(errno.EACCES, "parent dir not writable", parent_path)
        key = self._find_child_key(parent, leaf)
        if key is None:
            raise FileNotFoundError(errno.ENOENT, "missing", leaf)
        target = parent.children[key]
        if not stat.S_ISDIR(target.mode):
            raise NotADirectoryError(errno.ENOTDIR, "not a dir", leaf)
        if target.children:
            raise OSError(errno.ENOTEMPTY, "directory not empty", leaf)
        del parent.children[key]
        self.mutations.append(("rmdir", os.path.join(parent_path, key)))

    def fd_getpath(self, fd: int) -> Optional[str]:
        if fd in self._fds:
            return self._fds[fd][2]
        return None


def _base_fs() -> InMemoryFS:
    fs = InMemoryFS(uid=501, platform="darwin", case_insensitive=True)
    fs.seed_dir("/private", mode=0o755, uid=0)
    fs.seed_dir("/private/tmp", mode=0o1777, uid=0)
    fs.seed_symlink("/tmp", "private/tmp", uid=0)
    fs.seed_dir("/private/var/folders", mode=0o755, uid=0)
    fs.seed_dir("/private/var/folders/ab/cdef/T", mode=0o700, uid=501)
    # Simulate search-only (+x, non-readable) system ancestor under /private/var/folders.
    fs.seed_dir("/private/var/folders/ab", mode=0o711, uid=0)
    fs.seed_symlink("/var", "private/var", uid=0)
    fs.seed_dir("/Users/anna/.vmmate/dist", mode=0o755, uid=501)
    fs.seed_dir("/Users/anna/.vmmate/engines/wine-arm64x-wow-dev", mode=0o755, uid=501)
    fs.seed_dir("/Users/anna/.vmmate/wine-ref/cx/sources/wine", mode=0o755, uid=501)
    fs.seed_dir("/Users/anna/.vmmate/wine-ref/build", mode=0o755, uid=501)
    fs.seed_dir("/Users/anna/Projects/vmmate/target", mode=0o755, uid=501)
    fs.seed_dir("/Users/anna/Downloads", mode=0o700, uid=501)
    fs.clear_log()
    return fs


def _make_ctx(
    ps: Any,
    fs: InMemoryFS,
    out_raw: str = "/Users/anna/.vmmate/dist",
    stage_raw: Optional[str] = None,
    sim_raw: Optional[str] = None,
    cwd: str = "/Users/anna/Projects/vmmate",
    cwd_phys: str = "/Users/anna/Projects/vmmate",
    sim_app: str = "",
    extra_protects: Tuple[str, ...] = (),
    extra_artifacts: Tuple[str, ...] = (),
    home: str = "/Users/anna",
) -> Any:
    st = (out_raw.rstrip("/") + "/stage") if stage_raw is None else stage_raw
    sm = (out_raw.rstrip("/") + "/clean-mac") if sim_raw is None else sim_raw
    protects = (
        "/Users/anna/Projects/vmmate/target",
        "/Users/anna/.vmmate/engines/wine-arm64x-wow-dev",
        "/Users/anna/.vmmate/wine-ref/cx/sources/wine",
        "/Users/anna/.vmmate/wine-ref/build",
        "/Users/anna/Downloads/vmmate_xarch_Developer_ID.provisionprofile",
    ) + extra_protects
    artifacts = (
        out_raw.rstrip("/") + "/vmmate-0.1.0.zip",
        out_raw.rstrip("/") + "/vmmate-0.1.0.dmg",
        out_raw.rstrip("/") + "/appcast.json",
        out_raw.rstrip("/") + "/build-stamp.json",
        out_raw.rstrip("/") + "/modules-build",
        out_raw.rstrip("/") + "/notarize-upload.zip",
    ) + extra_artifacts
    return ps.PolicyContext(
        fs=fs,
        out_raw=out_raw,
        stage_raw=st,
        sim_raw=sm,
        root="/Users/anna/Projects/vmmate",
        cwd=cwd,
        cwd_phys=cwd_phys,
        home=home,
        protects=protects,
        artifacts=artifacts,
        sim_app=sim_app,
        tmpdir="/var/folders/ab/cdef/T",
    )


def _expect_err(ps: Any, fn: Any, needle: str = "") -> str:
    try:
        fn()
    except ps.ScratchError as exc:
        msg = str(exc)
        if needle and needle.lower() not in msg.lower():
            raise AssertionError("expected {!r} in error {!r}".format(needle, msg))
        return msg
    raise AssertionError("expected ScratchError (needle={!r}), but succeeded".format(needle))


def test_raw_dot_parent_and_symlinks(ps: Any) -> None:
    fs = _base_fs()
    bad_raws = [
        "",
        ".",
        "./",
        "..",
        "../out",
        "./out",
        "a/./b",
        "a/../b",
        "a/.",
        "a/./",
        "a/..",
        "a/../",
        "/tmp/out/.",
        "/tmp/out/..",
        "/tmp/out/..///",
        "link/../data",
        "/tmp/bad\x00name",
        "/tmp/bad\nname",
        "/",
        "///",
        "/tmp",
        "/private/tmp",
        "/Users",
    ]
    for raw in bad_raws:
        _expect_err(
            ps,
            lambda r=raw: ps.resolve_strict_path(fs, r, "/Users/anna/work", label="VMM_PKG_SIM"),
        )
    assert fs.mutations == []

    # Standard macOS /tmp -> /private/tmp and /var/folders/... -> /private/var/folders/... allowed.
    assert ps.resolve_strict_path(fs, "/tmp/pkgout", "/Users/anna/work", label="VMM_PKG_OUT") == "/private/tmp/pkgout"
    assert (
        ps.resolve_strict_path(fs, "/var/folders/ab/cdef/T/u1/pkgout", "/Users/anna/work", label="VMM_PKG_OUT")
        == "/private/var/folders/ab/cdef/T/u1/pkgout"
    )

    # Non-root or repointed /tmp symlink must be refused.
    fs_bad_tmp = _base_fs()
    fs_bad_tmp.seed_symlink("/tmp", "/Users/anna", uid=0)
    _expect_err(
        ps,
        lambda: ps.resolve_strict_path(fs_bad_tmp, "/tmp/pkgout", "/Users/anna/work"),
        "symlink",
    )

    # Symlinked parent, symlinked final, dangling parent, dangling final all refused before mkdir.
    fs.seed_dir("/private/tmp/real-target")
    fs.seed_symlink("/private/tmp/link-parent", "/private/tmp/real-target")
    fs.seed_symlink("/private/tmp/dangling-parent", "/private/tmp/does-not-exist")
    fs.clear_log()
    for p in (
        "/tmp/link-parent/sub",
        "/tmp/link-parent",
        "/tmp/dangling-parent/sub",
        "/tmp/dangling-parent",
    ):
        _expect_err(ps, lambda q=p: ps.resolve_strict_path(fs, q, "/Users/anna/work"), "symlink")
    assert fs.mutations == []


def test_protected_and_overlap_rules(ps: Any) -> None:
    fs = _base_fs()
    # Forbidden roots/home/cwd/repo/ancestors and protected trees.
    bad_sims = [
        "/",
        "/Users",
        "/Users/anna",
        "/Users/anna/.vmmate",
        "/Users/anna/Projects",
        "/Users/anna/Projects/vmmate",
        "/Users/anna/Projects/vmmate/sub",
        "/Users/anna/Projects/vmmate/target",
        "/Users/anna/.vmmate/engines/wine-arm64x-wow-dev",
        "/Users/anna/.vmmate/engines/wine-arm64x-wow-dev/sub",
        "/Users/anna/.vmmate/wine-ref/cx/sources/wine",
        "/Users/anna/.vmmate/wine-ref/cx",
        "/Users/anna/.vmmate/wine-ref/build",
        "/Users/anna/.vmmate/dist",
        "/Users/anna/.vmmate/dist/stage",
        "/Users/anna/.vmmate/dist/stage/nested",
        "/Users/anna/.vmmate/dist/vmmate-0.1.0.zip",
        "/Users/anna/.vmmate/dist/modules-build",
        "/var/folders/ab/cdef/T",
        "/private/var/folders/ab/cdef/T",
    ]
    for sim in bad_sims:
        ctx = _make_ctx(ps, fs, sim_raw=sim)
        _expect_err(ps, lambda c=ctx: ps.cmd_reset(c, "sim"))
    assert fs.mutations == []

    # CWD and ancestor of CWD refused.
    fs.seed_dir("/private/tmp/caller/sub")
    fs.clear_log()
    for sim in ("/private/tmp/caller/sub", "/private/tmp/caller"):
        ctx = _make_ctx(
            ps,
            fs,
            sim_raw=sim,
            cwd="/private/tmp/caller/sub",
            cwd_phys="/private/tmp/caller/sub",
        )
        _expect_err(ps, lambda c=ctx: ps.cmd_reset(c, "sim"))
    assert fs.mutations == []

    # Supported simulate from stage app: SIM_APP inside STAGE is allowed when resetting SIM,
    # while SIM overlapping SIM_APP is refused.
    fs.seed_dir("/Users/anna/.vmmate/dist/stage/vmmate.app/Contents")
    fs.clear_log()
    ctx_ok = _make_ctx(
        ps,
        fs,
        sim_app="/Users/anna/.vmmate/dist/stage/vmmate.app",
    )
    minted = ps.cmd_reset(ctx_ok, "sim")
    assert minted == "/Users/anna/.vmmate/dist/clean-mac"
    assert fs.exists("/Users/anna/.vmmate/dist/clean-mac/.vmmate-pkg-scratch.json")

    fs.clear_log()
    for bad_sim in (
        "/Users/anna/.vmmate/dist/stage/vmmate.app",
        "/Users/anna/.vmmate/dist/stage/vmmate.app/Contents",
        "/Users/anna/.vmmate/dist/stage",
    ):
        ctx_bad = _make_ctx(
            ps,
            fs,
            sim_raw=bad_sim,
            sim_app="/Users/anna/.vmmate/dist/stage/vmmate.app",
        )
        _expect_err(ps, lambda c=ctx_bad: ps.cmd_reset(c, "sim"))
    # Mutating STAGE while SIM_APP points into STAGE is also refused.
    ctx_stage_overlap = _make_ctx(
        ps,
        fs,
        sim_app="/Users/anna/.vmmate/dist/stage/vmmate.app",
    )
    _expect_err(ps, lambda: ps.cmd_reset(ctx_stage_overlap, "stage"), "VMM_PKG_SIM_APP")
    assert fs.mutations == []

    # Supported test-updater temp output under /private/var/folders/... works cleanly.
    fs.seed_dir("/private/var/folders/ab/cdef/T/vmmate-updater-e2e.abc123")
    fs.clear_log()
    ctx_upd = _make_ctx(
        ps,
        fs,
        out_raw="/private/var/folders/ab/cdef/T/vmmate-updater-e2e.abc123/pkgout",
    )
    out_dir = ps.cmd_ensure_out(ctx_upd)
    assert out_dir == "/private/var/folders/ab/cdef/T/vmmate-updater-e2e.abc123/pkgout"


def test_apfs_case_and_inode_aliases(ps: Any) -> None:
    fs = _base_fs()
    # Non-existing case-folded collision: STAGE vs SIM = .../STAGE.
    ctx_case = _make_ctx(ps, fs, sim_raw="/Users/anna/.vmmate/dist/STAGE")
    _expect_err(ps, lambda: ps.cmd_reset(ctx_case, "sim"), "STAGE")
    assert fs.mutations == []

    # Existing on-disk case alias refused during resolution.
    fs.seed_marker("/Users/anna/.vmmate/dist/clean-mac", kind="sim")
    fs.clear_log()
    _expect_err(
        ps,
        lambda: ps.resolve_strict_path(fs, "/Users/anna/.vmmate/dist/CLEAN-MAC", "/Users/anna/work"),
        "case-insensitive alias",
    )
    _expect_err(
        ps,
        lambda: ps.resolve_strict_path(fs, "/Users/ANNA/Projects/vmmate", "/Users/anna/work"),
        "case-insensitive alias",
    )

    # Physical inode alias (e.g., APFS firmlink /System/Volumes/Data/Users/anna/...).
    fs.seed_alias_dir("/Users/anna/Projects/vmmate", "/DataAlias/repo")
    fs.clear_log()
    ctx_alias = _make_ctx(ps, fs, sim_raw="/DataAlias/repo/sub")
    _expect_err(ps, lambda: ps.cmd_reset(ctx_alias, "sim"), "overlaps protected")
    assert fs.mutations == []


def test_marker_ownership_and_exclusive_mint(ps: Any) -> None:
    fs = _base_fs()
    # Preexisting unrelated directory (no marker) is NEVER adopted or deleted.
    fs.seed_dir("/private/tmp/out/stage", mode=0o700)
    fs.seed_file("/private/tmp/out/stage/keep.txt", data=b"user-data")
    fs.clear_log()
    ctx = _make_ctx(ps, fs, out_raw="/tmp/out")
    _expect_err(ps, lambda: ps.cmd_reset(ctx, "stage"), "unowned preexisting")
    assert fs.mutations == []
    assert fs.exists("/private/tmp/out/stage/keep.txt")

    # Minting on a brand-new dedicated directory succeeds with 0700 dir and 0600 marker.
    ctx_new = _make_ctx(ps, fs, out_raw="/tmp/fresh-out")
    stage_path = ps.cmd_reset(ctx_new, "stage")
    assert stage_path == "/private/tmp/fresh-out/stage"
    dst = fs.lstat(stage_path)
    assert stat.S_IMODE(dst.st_mode) == 0o700
    mst = fs.lstat(stage_path + "/.vmmate-pkg-scratch.json")
    assert stat.S_IMODE(mst.st_mode) == 0o600

    # Wrong kind, wrong path, wrong uid, bool format, non-private mode, symlink, hardlink, wide dir mode.
    bad_cases = [
        ("wrong_kind", lambda f: f.seed_marker("/private/tmp/b1/clean-mac", kind="stage")),
        ("wrong_path", lambda f: f.seed_marker("/private/tmp/b2/clean-mac", kind="sim", marker_path="/private/tmp/other")),
        ("wrong_uid", lambda f: f.seed_marker("/private/tmp/b3/clean-mac", kind="sim", uid=999)),
        ("wrong_json_uid", lambda f: f.seed_marker("/private/tmp/b4/clean-mac", kind="sim", json_uid=999)),
        ("bool_fmt", lambda f: f.seed_marker("/private/tmp/b5/clean-mac", kind="sim", fmt=True)),
        ("world_readable_marker", lambda f: f.seed_marker("/private/tmp/b6/clean-mac", kind="sim", mode=0o644)),
        ("group_writable_dir", lambda f: f.seed_marker("/private/tmp/b7/clean-mac", kind="sim", dir_mode=0o775)),
    ]
    for idx, (name, setup) in enumerate(bad_cases, start=1):
        sub_fs = _base_fs()
        setup(sub_fs)
        sub_fs.clear_log()
        c = _make_ctx(ps, sub_fs, out_raw="/private/tmp/b{}".format(idx))
        _expect_err(ps, lambda cc=c: ps.cmd_reset(cc, "sim"))
        assert sub_fs.mutations == [], "unexpected mutations for {}".format(name)

    # Hardlinked marker (nlink == 2) refused.
    fs_hl = _base_fs()
    fs_hl.seed_marker("/private/tmp/hl/clean-mac", kind="sim")
    fs_hl.seed_hardlink("/private/tmp/hl/clean-mac/.vmmate-pkg-scratch.json", "/private/tmp/outside-marker")
    fs_hl.clear_log()
    _expect_err(ps, lambda: ps.cmd_reset(_make_ctx(ps, fs_hl, out_raw="/private/tmp/hl"), "sim"), "nlink")
    assert fs_hl.mutations == []

    # Symlink marker refused.
    fs_sl = _base_fs()
    fs_sl.seed_dir("/private/tmp/sl/clean-mac", mode=0o700)
    fs_sl.seed_file("/private/tmp/real-marker.json", data=b"{}", mode=0o600)
    fs_sl.seed_symlink("/private/tmp/sl/clean-mac/.vmmate-pkg-scratch.json", "/private/tmp/real-marker.json")
    fs_sl.clear_log()
    _expect_err(ps, lambda: ps.cmd_reset(_make_ctx(ps, fs_sl, out_raw="/private/tmp/sl"), "sim"), "symlink")
    assert fs_sl.mutations == []


def test_clean_fail_closed_and_regular_upload_zip(ps: Any) -> None:
    # 1. Valid SIM + unmarked STAGE -> fail closed with ZERO mutations (SIM stays intact).
    fs = _base_fs()
    fs.seed_marker("/private/tmp/c1/clean-mac", kind="sim")
    fs.seed_dir("/private/tmp/c1/stage", mode=0o700)
    fs.clear_log()
    _expect_err(ps, lambda: ps.cmd_clean(_make_ctx(ps, fs, out_raw="/private/tmp/c1")), "unowned")
    assert fs.mutations == []
    assert fs.exists("/private/tmp/c1/clean-mac")

    # 2. Unmarked SIM + valid STAGE -> fail closed with ZERO mutations (STAGE stays intact).
    fs2 = _base_fs()
    fs2.seed_dir("/private/tmp/c2/clean-mac", mode=0o700)
    fs2.seed_marker("/private/tmp/c2/stage", kind="stage")
    fs2.clear_log()
    _expect_err(ps, lambda: ps.cmd_clean(_make_ctx(ps, fs2, out_raw="/private/tmp/c2")), "unowned")
    assert fs2.mutations == []
    assert fs2.exists("/private/tmp/c2/stage")

    # 3. notarize-upload.zip as directory or symlink -> fail closed with ZERO mutations.
    for kind in ("dir", "symlink"):
        fs3 = _base_fs()
        fs3.seed_marker("/private/tmp/c3/clean-mac", kind="sim")
        fs3.seed_marker("/private/tmp/c3/stage", kind="stage")
        if kind == "dir":
            fs3.seed_dir("/private/tmp/c3/notarize-upload.zip", mode=0o700)
        else:
            fs3.seed_file("/private/tmp/other.zip", data=b"zip")
            fs3.seed_symlink("/private/tmp/c3/notarize-upload.zip", "/private/tmp/other.zip")
        fs3.clear_log()
        _expect_err(ps, lambda: ps.cmd_clean(_make_ctx(ps, fs3, out_raw="/private/tmp/c3")))
        assert fs3.mutations == []
        assert fs3.exists("/private/tmp/c3/clean-mac")
        assert fs3.exists("/private/tmp/c3/stage")

    # 4. All valid (SIM, STAGE, regular owned notarize-upload.zip) -> cleaned cleanly.
    fs4 = _base_fs()
    fs4.seed_marker("/private/tmp/c4/clean-mac", kind="sim")
    fs4.seed_marker("/private/tmp/c4/stage", kind="stage")
    fs4.seed_file("/private/tmp/c4/notarize-upload.zip", data=b"zip")
    fs4.seed_file("/private/tmp/c4/vmmate-0.1.0.zip", data=b"keep-release")
    fs4.clear_log()
    ps.cmd_clean(_make_ctx(ps, fs4, out_raw="/private/tmp/c4"))
    assert not fs4.exists("/private/tmp/c4/clean-mac")
    assert not fs4.exists("/private/tmp/c4/stage")
    assert not fs4.exists("/private/tmp/c4/notarize-upload.zip")
    assert fs4.exists("/private/tmp/c4/vmmate-0.1.0.zip")


def test_dir_only_fchmod_and_hardlink_symlink_safety(ps: Any) -> None:
    fs = _base_fs()
    fs.seed_marker("/private/tmp/ro/clean-mac", kind="sim")
    # External files/dirs that must NEVER be modified or traversed.
    ext_file = fs.seed_file("/private/tmp/ext/shared.txt", data=b"secret", mode=0o444)
    ext_dir = fs.seed_dir("/private/tmp/ext/ro-dir", mode=0o555)
    fs.seed_file("/private/tmp/ext/ro-dir/keep.txt", data=b"keep", mode=0o444)

    # Inside SIM: read-only directory (0555) containing a hardlink to ext_file and symlinks to ext_dir/ext_file.
    app_dir = fs.seed_dir("/private/tmp/ro/clean-mac/Applications/vmmate.app", mode=0o755)
    fs.seed_hardlink("/private/tmp/ext/shared.txt", "/private/tmp/ro/clean-mac/Applications/vmmate.app/hard.txt")
    fs.seed_symlink("/private/tmp/ro/clean-mac/Applications/vmmate.app/link-dir", "/private/tmp/ext/ro-dir")
    fs.seed_symlink("/private/tmp/ro/clean-mac/Applications/vmmate.app/link-file", "/private/tmp/ext/shared.txt")
    app_dir.mode = stat.S_IFDIR | 0o555  # make directory read-only like chmod -R a-w

    fs.clear_log()
    ps.cmd_clean(_make_ctx(ps, fs, out_raw="/private/tmp/ro"))

    # SIM removed, external files/dirs and their modes completely untouched.
    assert not fs.exists("/private/tmp/ro/clean-mac")
    assert fs.exists("/private/tmp/ext/shared.txt")
    assert stat.S_IMODE(ext_file.mode) == 0o444
    assert fs.exists("/private/tmp/ext/ro-dir/keep.txt")
    assert stat.S_IMODE(ext_dir.mode) == 0o555

    # Every fchmod call targeted ONLY an owned directory inside SIM, never a file/hardlink/symlink.
    assert fs.fchmod_targets, "expected dir-only fchmod on read-only app subdir"
    for path_hint, ino, _ in fs.fchmod_targets:
        assert path_hint.startswith("/private/tmp/ro/clean-mac"), path_hint
        assert ino != ext_file.ino
        assert ino != ext_dir.ino
    # Marker was unlinked last in the root directory.
    assert fs.unlink_order[-1] == ".vmmate-pkg-scratch.json"


def test_mounted_dmg_mnt_protection(ps: Any) -> None:
    fs = _base_fs()
    fs.seed_marker("/private/tmp/dm/stage", kind="stage")
    fs.seed_marker("/private/tmp/dm/clean-mac", kind="sim")
    # Simulate a mounted DMG volume at stage/dmg-mnt (different st_dev and listed in mounts).
    fs.seed_dir("/private/tmp/dm/stage/dmg-mnt", mode=0o755, dev=99)
    fs.mounts.add("/private/tmp/dm/stage/dmg-mnt")
    fs.seed_file("/private/tmp/dm/stage/dmg-mnt/inside-volume.txt", data=b"vol", dev=99)
    fs.clear_log()

    ctx = _make_ctx(ps, fs, out_raw="/private/tmp/dm")
    _expect_err(ps, lambda: ps.cmd_dmg_prep(ctx), "mounted")
    _expect_err(ps, lambda: ps.cmd_dmg_clean(ctx), "mounted")
    _expect_err(ps, lambda: ps.cmd_reset(ctx, "stage"), "mounted")
    _expect_err(ps, lambda: ps.cmd_clean(ctx), "mounted")
    assert fs.mutations == []
    assert fs.exists("/private/tmp/dm/stage/dmg-mnt/inside-volume.txt")
    assert fs.exists("/private/tmp/dm/clean-mac")

    # Once unmounted (same st_dev, not in mounts), dmg-prep and dmg-clean succeed cleanly,
    # including nested .background/background.tiff inside dmg-src.
    fs2 = _base_fs()
    fs2.seed_marker("/private/tmp/dm2/stage", kind="stage")
    fs2.seed_dir("/private/tmp/dm2/stage/dmg-mnt", mode=0o700, dev=1)
    fs2.seed_dir("/private/tmp/dm2/stage/dmg-src/.background", mode=0o700, dev=1)
    fs2.seed_file("/private/tmp/dm2/stage/dmg-src/.background/background.tiff", data=b"II*", dev=1)
    fs2.seed_file("/private/tmp/dm2/stage/dmg-rw.dmg", data=b"dmg", dev=1)
    fs2.clear_log()
    ctx2 = _make_ctx(ps, fs2, out_raw="/private/tmp/dm2")
    ps.cmd_dmg_prep(ctx2)
    assert fs2.exists("/private/tmp/dm2/stage/dmg-src")
    assert not fs2.exists("/private/tmp/dm2/stage/dmg-src/.background")
    assert fs2.exists("/private/tmp/dm2/stage/dmg-mnt")
    assert not fs2.exists("/private/tmp/dm2/stage/dmg-rw.dmg")
    fs2.seed_dir("/private/tmp/dm2/stage/dmg-src/.background", mode=0o700, dev=1)
    fs2.seed_file("/private/tmp/dm2/stage/dmg-src/.background/background.tiff", data=b"II*", dev=1)
    ps.cmd_dmg_clean(ctx2)
    assert not fs2.exists("/private/tmp/dm2/stage/dmg-src")
    assert not fs2.exists("/private/tmp/dm2/stage/dmg-mnt")

    # dmg-rw.dmg as directory is refused (never recursively deleted).
    fs3 = _base_fs()
    fs3.seed_marker("/private/tmp/dm3/stage", kind="stage")
    fs3.seed_dir("/private/tmp/dm3/stage/dmg-rw.dmg", mode=0o700, dev=1)
    fs3.clear_log()
    _expect_err(ps, lambda: ps.cmd_dmg_prep(_make_ctx(ps, fs3, out_raw="/private/tmp/dm3")), "regular file")
    assert fs3.mutations == []


def test_modules_reset_and_clean_preservation(ps: Any) -> None:
    assert "modules" in ps.VALID_KINDS

    # Positive fresh mint, refresh of existing owned modules-build, and clean preservation.
    fs = _base_fs()
    ctx = _make_ctx(ps, fs, out_raw="/tmp/mod-ok")
    mod_path = ps.cmd_reset(ctx, "modules")
    assert mod_path == "/private/tmp/mod-ok/modules-build"
    assert stat.S_IMODE(fs.lstat(mod_path).st_mode) == 0o700
    marker_path = mod_path + "/.vmmate-pkg-scratch.json"
    assert stat.S_IMODE(fs.lstat(marker_path).st_mode) == 0o600
    marker_obj = json.loads(fs._walk(marker_path)[0].data.decode("utf-8"))
    assert marker_obj == {
        "format": 1,
        "kind": "modules",
        "owner": "scripts/package.sh",
        "path": mod_path,
        "uid": 501,
    }

    # Populate prior module outputs (including a read-only subdir) and verify refresh replaces them.
    old_dir = fs.seed_dir(mod_path + "/gdi32/system32", mode=0o755)
    fs.seed_file(mod_path + "/gdi32/system32/gdi32.dll", data=b"old-dll")
    old_dir.mode = stat.S_IFDIR | 0o555
    fs.clear_log()
    refreshed = ps.cmd_reset(ctx, "modules")
    assert refreshed == mod_path
    assert not fs.exists(mod_path + "/gdi32/system32/gdi32.dll")
    assert fs.exists(marker_path)
    assert fs.unlink_order[-1] == ".vmmate-pkg-scratch.json"

    # Preserve clean behavior: cmd_clean removes sim/stage/notarize-upload.zip, NOT modules-build.
    fs.seed_marker("/private/tmp/mod-ok/stage", kind="stage")
    fs.seed_marker("/private/tmp/mod-ok/clean-mac", kind="sim")
    fs.seed_file("/private/tmp/mod-ok/notarize-upload.zip", data=b"zip")
    fs.seed_file(mod_path + "/gdi32/keep.dll", data=b"keep-mod")
    fs.clear_log()
    ps.cmd_clean(ctx)
    assert not fs.exists("/private/tmp/mod-ok/stage")
    assert not fs.exists("/private/tmp/mod-ok/clean-mac")
    assert not fs.exists("/private/tmp/mod-ok/notarize-upload.zip")
    assert fs.exists(mod_path + "/gdi32/keep.dll")
    assert fs.exists(marker_path)

    # Targeted negatives: symlinks (real + dangling), non-dir, case alias, unowned/no-adoption,
    # wrong marker kind, wrong owner, group-writable, stale mounts.
    fs_sym = _base_fs()
    fs_sym.seed_dir("/private/tmp/outside-mod")
    fs_sym.seed_symlink("/private/tmp/ms1/modules-build", "/private/tmp/outside-mod")
    fs_sym.clear_log()
    _expect_err(ps, lambda: ps.cmd_reset(_make_ctx(ps, fs_sym, out_raw="/tmp/ms1"), "modules"), "symlink")
    assert fs_sym.mutations == []

    fs_dang = _base_fs()
    fs_dang.seed_symlink("/private/tmp/ms2/modules-build", "/private/tmp/nonexistent-mod")
    fs_dang.clear_log()
    _expect_err(ps, lambda: ps.cmd_reset(_make_ctx(ps, fs_dang, out_raw="/tmp/ms2"), "modules"), "symlink")
    assert fs_dang.mutations == []

    fs_file = _base_fs()
    fs_file.seed_file("/private/tmp/ms3/modules-build", data=b"file")
    fs_file.clear_log()
    _expect_err(ps, lambda: ps.cmd_reset(_make_ctx(ps, fs_file, out_raw="/tmp/ms3"), "modules"), "not a directory")
    assert fs_file.mutations == []

    fs_case = _base_fs()
    fs_case.seed_marker("/private/tmp/ms4/MODULES-BUILD", kind="modules")
    fs_case.clear_log()
    _expect_err(
        ps,
        lambda: ps.cmd_reset(_make_ctx(ps, fs_case, out_raw="/tmp/ms4"), "modules"),
        "case-insensitive alias",
    )
    assert fs_case.mutations == []

    fs_unowned = _base_fs()
    fs_unowned.seed_dir("/private/tmp/ms5/modules-build", mode=0o700)
    fs_unowned.seed_file("/private/tmp/ms5/modules-build/user.txt", data=b"keep")
    fs_unowned.clear_log()
    _expect_err(
        ps,
        lambda: ps.cmd_reset(_make_ctx(ps, fs_unowned, out_raw="/tmp/ms5"), "modules"),
        "unowned preexisting",
    )
    assert fs_unowned.mutations == []
    assert fs_unowned.exists("/private/tmp/ms5/modules-build/user.txt")

    for idx, (setup, needle) in enumerate(
        (
            (lambda f, p: f.seed_marker(p, kind="stage"), "marker kind"),
            (lambda f, p: f.seed_marker(p, kind="sim"), "marker kind"),
            (lambda f, p: f.seed_marker(p, kind="modules", uid=999), "not owned"),
            (lambda f, p: f.seed_marker(p, kind="modules", dir_mode=0o775), "group/other-writable"),
        ),
        start=6,
    ):
        sub_fs = _base_fs()
        target = "/private/tmp/ms{}/modules-build".format(idx)
        setup(sub_fs, target)
        sub_fs.clear_log()
        _expect_err(
            ps,
            lambda f=sub_fs, i=idx: ps.cmd_reset(_make_ctx(ps, f, out_raw="/tmp/ms{}".format(i)), "modules"),
            needle,
        )
        assert sub_fs.mutations == []

    # Stale mount at modules-build itself and inside modules-build/gdi32.
    fs_mnt1 = _base_fs()
    fs_mnt1.seed_marker("/private/tmp/mm1/modules-build", kind="modules")
    fs_mnt1.mounts.add("/private/tmp/mm1/modules-build")
    fs_mnt1.clear_log()
    _expect_err(ps, lambda: ps.cmd_reset(_make_ctx(ps, fs_mnt1, out_raw="/tmp/mm1"), "modules"), "mounted")
    assert fs_mnt1.mutations == []

    fs_mnt2 = _base_fs()
    fs_mnt2.seed_marker("/private/tmp/mm2/modules-build", kind="modules")
    fs_mnt2.seed_dir("/private/tmp/mm2/modules-build/gdi32", mode=0o755, dev=99)
    fs_mnt2.mounts.add("/private/tmp/mm2/modules-build/gdi32")
    fs_mnt2.clear_log()
    _expect_err(ps, lambda: ps.cmd_reset(_make_ctx(ps, fs_mnt2, out_raw="/tmp/mm2"), "modules"), "mounted")
    assert fs_mnt2.mutations == []

    # Overlap checks: sim, stage, sim_app, protected, artifacts other than modules-build itself.
    fs_ov = _base_fs()
    out_d = "/Users/anna/.vmmate/dist"
    overlap_cases = (
        (_make_ctx(ps, fs_ov, sim_raw=out_d + "/modules-build"), "VMM_PKG_SIM"),
        (_make_ctx(ps, fs_ov, sim_raw=out_d + "/modules-build/sub"), "VMM_PKG_SIM"),
        (_make_ctx(ps, fs_ov, stage_raw=out_d + "/modules-build"), "STAGE"),
        (_make_ctx(ps, fs_ov, stage_raw=out_d + "/modules-build/sub"), "STAGE"),
        (_make_ctx(ps, fs_ov, sim_app=out_d + "/modules-build/vmmate.app"), "VMM_PKG_SIM_APP"),
        (_make_ctx(ps, fs_ov, extra_protects=(out_d + "/modules-build",)), "overlaps protected"),
        (_make_ctx(ps, fs_ov, extra_artifacts=(out_d + "/modules-build/appcast.json",)), "overlaps artifact"),
        (_make_ctx(ps, fs_ov, extra_artifacts=(out_d + "/modules-build",)), "overlaps artifact"),
        (_make_ctx(ps, fs_ov, extra_artifacts=(out_d + "/MODULES-BUILD",)), "overlaps artifact"),
    )
    for bad_ctx, needle in overlap_cases:
        fs_ov.clear_log()
        _expect_err(ps, lambda c=bad_ctx: ps.cmd_reset(c, "modules"), needle)
        assert fs_ov.mutations == []


def test_check_stage_and_sim_app_support(ps: Any) -> None:
    # Positive check-stage: owned stage + real non-symlink vmmate.app/Contents (with internal bundle symlink).
    fs = _base_fs()
    fs.seed_marker("/private/tmp/cs-ok/stage", kind="stage")
    fs.seed_dir("/private/tmp/cs-ok/stage/vmmate.app/Contents/MacOS", mode=0o755)
    fs.seed_file("/private/tmp/cs-ok/stage/vmmate.app/Contents/MacOS/vmmate", data=b"bin", mode=0o755)
    fs.seed_symlink("/private/tmp/cs-ok/stage/vmmate.app/Contents/MacOS/vmmate-link", "vmmate")
    fs.clear_log()
    ctx = _make_ctx(ps, fs, out_raw="/tmp/cs-ok")
    assert ps.cmd_check_stage(ctx) == "/private/tmp/cs-ok/stage"
    assert fs.mutations == []

    # SIM_APP=stage/vmmate.app is refused by stage-writing check-stage, yet still works for simulate.
    ctx_sim_app = _make_ctx(
        ps,
        fs,
        out_raw="/tmp/cs-ok",
        sim_app="/private/tmp/cs-ok/stage/vmmate.app",
    )
    _expect_err(ps, lambda: ps.cmd_check_stage(ctx_sim_app), "VMM_PKG_SIM_APP")
    assert fs.mutations == []
    assert ps.cmd_reset(ctx_sim_app, "sim") == "/private/tmp/cs-ok/clean-mac"
    assert fs.exists("/private/tmp/cs-ok/clean-mac/.vmmate-pkg-scratch.json")

    # Negative check-stage cases (all fail closed with zero mutations).
    def _seed_stage(f: InMemoryFS, base: str) -> str:
        st = base + "/stage"
        f.seed_marker(st, kind="stage")
        return st

    # 1. Missing stage.
    fs1 = _base_fs()
    fs1.seed_dir("/private/tmp/cs1")
    fs1.clear_log()
    _expect_err(ps, lambda: ps.cmd_check_stage(_make_ctx(ps, fs1, out_raw="/tmp/cs1")), "does not exist")
    assert fs1.mutations == []

    # 2. Unmarked preexisting stage (even with vmmate.app/Contents).
    fs2 = _base_fs()
    fs2.seed_dir("/private/tmp/cs2/stage/vmmate.app/Contents")
    fs2.clear_log()
    _expect_err(ps, lambda: ps.cmd_check_stage(_make_ctx(ps, fs2, out_raw="/tmp/cs2")), "unowned preexisting")
    assert fs2.mutations == []

    # 3. Wrong marker kind.
    fs3 = _base_fs()
    fs3.seed_marker("/private/tmp/cs3/stage", kind="modules")
    fs3.seed_dir("/private/tmp/cs3/stage/vmmate.app/Contents")
    fs3.clear_log()
    _expect_err(ps, lambda: ps.cmd_check_stage(_make_ctx(ps, fs3, out_raw="/tmp/cs3")), "marker kind")
    assert fs3.mutations == []

    # 4. Missing vmmate.app, missing Contents, symlinks, files, case aliases, unowned, mounted.
    neg_cases = [
        ("missing_app", lambda f, st: None, "missing required directory"),
        ("missing_contents", lambda f, st: f.seed_dir(st + "/vmmate.app"), "missing required directory"),
        (
            "symlink_app",
            lambda f, st: (
                f.seed_dir("/private/tmp/ext-app/Contents"),
                f.seed_symlink(st + "/vmmate.app", "/private/tmp/ext-app"),
            ),
            "symlink",
        ),
        (
            "dangling_app",
            lambda f, st: f.seed_symlink(st + "/vmmate.app", "/private/tmp/no-such-app"),
            "symlink",
        ),
        (
            "file_app",
            lambda f, st: f.seed_file(st + "/vmmate.app", data=b"not-a-dir"),
            "not a directory",
        ),
        (
            "case_alias_app",
            lambda f, st: f.seed_dir(st + "/VMMATE.APP/Contents"),
            "case-insensitive alias",
        ),
        (
            "symlink_contents",
            lambda f, st: (
                f.seed_dir(st + "/vmmate.app"),
                f.seed_dir("/private/tmp/ext-contents"),
                f.seed_symlink(st + "/vmmate.app/Contents", "/private/tmp/ext-contents"),
            ),
            "symlink",
        ),
        (
            "dangling_contents",
            lambda f, st: (
                f.seed_dir(st + "/vmmate.app"),
                f.seed_symlink(st + "/vmmate.app/Contents", "/private/tmp/no-such-contents"),
            ),
            "symlink",
        ),
        (
            "file_contents",
            lambda f, st: (
                f.seed_dir(st + "/vmmate.app"),
                f.seed_file(st + "/vmmate.app/Contents", data=b"not-a-dir"),
            ),
            "not a directory",
        ),
        (
            "case_alias_contents",
            lambda f, st: (
                f.seed_dir(st + "/vmmate.app"),
                f.seed_dir(st + "/vmmate.app/CONTENTS"),
            ),
            "case-insensitive alias",
        ),
        (
            "unowned_contents",
            lambda f, st: (
                f.seed_dir(st + "/vmmate.app"),
                f.seed_dir(st + "/vmmate.app/Contents", uid=999),
            ),
            "unowned",
        ),
        (
            "mounted_contents",
            lambda f, st: (
                f.seed_dir(st + "/vmmate.app"),
                f.seed_dir(st + "/vmmate.app/Contents", dev=99),
                f.mounts.add(st + "/vmmate.app/Contents"),
            ),
            "mounted",
        ),
    ]
    for idx, (label, setup, needle) in enumerate(neg_cases, start=10):
        sub_fs = _base_fs()
        base = "/private/tmp/cs{}".format(idx)
        st = _seed_stage(sub_fs, base)
        setup(sub_fs, st)
        sub_fs.clear_log()
        _expect_err(
            ps,
            lambda f=sub_fs, i=idx: ps.cmd_check_stage(_make_ctx(ps, f, out_raw="/tmp/cs{}".format(i))),
            needle,
        )
        assert sub_fs.mutations == [], "unexpected mutations for {}".format(label)


def test_parent_ownership_and_write_bits_preflight(ps: Any) -> None:
    # Bad parents must fail BEFORE deleting any existing marked scratch directory.
    bad_parents = (
        ("other_uid", 999, 0o755, "not owned"),
        ("group_writable", 501, 0o775, "group/other-writable"),
        ("world_writable", 501, 0o777, "group/other-writable"),
        ("owner_sticky_world_writable", 501, 0o1777, "group/other-writable"),
        ("readonly_owner", 501, 0o500, "not writable/searchable"),
        ("non_temp_root_sticky", 0, 0o1777, "not owned"),
    )
    for kind, leaf in (("sim", "clean-mac"), ("stage", "stage"), ("modules", "modules-build")):
        for idx, (label, p_uid, p_mode, needle) in enumerate(bad_parents, start=1):
            # Existing marked scratch inside bad parent -> must NOT delete or mutate anything.
            fs = _base_fs()
            parent = "/private/tmp/bp-{}-{}".format(kind, idx)
            target = parent + "/" + leaf
            fs.seed_dir(parent, mode=p_mode, uid=p_uid)
            fs.seed_marker(target, kind=kind)
            fs.seed_file(target + "/keep.txt", data=b"preserve-me")
            fs.clear_log()
            ctx = _make_ctx(ps, fs, out_raw=parent)
            _expect_err(ps, lambda c=ctx, k=kind: ps.cmd_reset(c, k), needle)
            assert fs.mutations == [], "deleted/mutated before parent check for {}/{}".format(kind, label)
            assert fs.exists(target + "/.vmmate-pkg-scratch.json")
            assert fs.exists(target + "/keep.txt")

            # Absent scratch inside bad parent -> refused with zero mutations.
            fs_absent = _base_fs()
            fs_absent.seed_dir(parent, mode=p_mode, uid=p_uid)
            fs_absent.clear_log()
            ctx_absent = _make_ctx(ps, fs_absent, out_raw=parent)
            _expect_err(ps, lambda c=ctx_absent, k=kind: ps.cmd_reset(c, k), needle)
            assert fs_absent.mutations == [], "mutated bad parent for absent {}/{}".format(kind, label)

    # /private/tmp missing sticky bit or not writable must fail closed without deleting existing SIM.
    for mode in (0o777, 0o1555):
        fs_bt = _base_fs()
        fs_bt.seed_dir("/private/tmp", mode=mode, uid=0)
        fs_bt.seed_marker("/private/tmp/existing-sim", kind="sim")
        fs_bt.seed_file("/private/tmp/existing-sim/keep.txt", data=b"keep")
        fs_bt.clear_log()
        ctx_bt = _make_ctx(ps, fs_bt, sim_raw="/tmp/existing-sim")
        _expect_err(ps, lambda c=ctx_bt: ps.cmd_reset(c, "sim"), "not owned")
        assert fs_bt.mutations == []
        assert fs_bt.exists("/private/tmp/existing-sim/keep.txt")

    # Supported temp roots MUST keep working: /tmp, /var/tmp, and /var/folders/.../T.
    fs_ok = _base_fs()
    fs_ok.seed_dir("/private/var/tmp", mode=0o1777, uid=0)
    fs_ok.clear_log()

    ctx_tmp_sim = _make_ctx(ps, fs_ok, sim_raw="/tmp/direct-sim")
    assert ps.cmd_reset(ctx_tmp_sim, "sim") == "/private/tmp/direct-sim"
    fs_ok.seed_file("/private/tmp/direct-sim/old.txt", data=b"old")
    assert ps.cmd_reset(ctx_tmp_sim, "sim") == "/private/tmp/direct-sim"
    assert not fs_ok.exists("/private/tmp/direct-sim/old.txt")
    ps.cmd_clean(ctx_tmp_sim)
    assert not fs_ok.exists("/private/tmp/direct-sim")

    ctx_vartmp_sim = _make_ctx(ps, fs_ok, sim_raw="/var/tmp/direct-sim")
    assert ps.cmd_reset(ctx_vartmp_sim, "sim") == "/private/var/tmp/direct-sim"
    assert ps.cmd_reset(ctx_vartmp_sim, "sim") == "/private/var/tmp/direct-sim"

    ctx_tmpdir = _make_ctx(ps, fs_ok, out_raw="/var/folders/ab/cdef/T/pkgout-run")
    assert ps.cmd_ensure_out(ctx_tmpdir) == "/private/var/folders/ab/cdef/T/pkgout-run"
    assert ps.cmd_reset(ctx_tmpdir, "modules") == "/private/var/folders/ab/cdef/T/pkgout-run/modules-build"
    assert ps.cmd_reset(ctx_tmpdir, "stage") == "/private/var/folders/ab/cdef/T/pkgout-run/stage"
    assert ps.cmd_reset(ctx_tmpdir, "sim") == "/private/var/folders/ab/cdef/T/pkgout-run/clean-mac"


def test_package_sh_static_wiring() -> None:
    with open(PACKAGE_SH_PATH, "r", encoding="utf-8") as fh:
        src = fh.read()

    # Destructive OUT and SIM resolution must use pkg-scratch.py resolve, not abspath wrapper.
    assert 'pkg-scratch.py" resolve --kind out' in src
    assert 'pkg-scratch.py" resolve --kind sim' in src
    assert 'OUT=$(resolve_invocation_path' not in src
    assert 'SIM=$(resolve_invocation_path' not in src

    # Destructive steps must use pkg_scratch instead of raw recursive chmod/rm.
    assert 'pkg_scratch reset --kind stage' in src
    assert 'pkg_scratch reset --kind sim' in src
    assert 'pkg_scratch clean' in src
    assert 'pkg_scratch dmg-prep' in src
    assert 'pkg_scratch dmg-clean' in src
    assert 'chmod -R u+w "$SIM"' not in src
    assert 'rm -rf "$SIM"' not in src
    assert 'rm -rf "$STAGE"' not in src
    assert 'rm -rf "$src" "$rw" "$mnt"' not in src
    assert '\nmkdir -p "$OUT"\n' not in src

    # DMG background HiDPI TIFF and TCC-free Finder layout wiring.
    assert 'tiffutil -cathidpicheck' in src
    assert '.background/background.tiff' in src
    assert 'scripts/dmg-layout.py' in src
    assert '-volname VMMate' in src
    assert '--volname VMMate' in src

    # Unrelated feed checker and replay floor remain intact.
    assert "VMM_PKG_SEQUENCE_FLOOR" in src
    assert "MACOS_FLOOR" in src
    assert "feed_make()" in src


def test_source_offer_symlink_dotdot_protection(ps: Any) -> None:
    fs = _base_fs()
    fs.seed_dir("/private/tmp/so-out", mode=0o755)
    fs.seed_marker("/private/tmp/so-out/stage", kind="stage")
    fs.seed_dir("/private/tmp/so-out/stage/vmmate.app", mode=0o755)
    fs.seed_file("/private/tmp/so-out/stage/offer.txt", data=b"approved-offer")
    fs.seed_dir("/private/tmp/so-work/X", mode=0o755)
    fs.seed_symlink("/private/tmp/so-work/X/current", "/private/tmp/so-out/stage/vmmate.app")
    fs.clear_log()

    for offer in ("/private/tmp/so-work/X/current/../offer.txt", "X/current/../offer.txt"):
        ctx = _make_ctx(
            ps,
            fs,
            out_raw="/private/tmp/so-out",
            cwd="/private/tmp/so-work",
            cwd_phys="/private/tmp/so-work",
            extra_protects=(offer,),
        )
        _expect_err(ps, lambda c=ctx: ps.cmd_reset(c, "stage"), "/private/tmp/so-out/stage/offer.txt")
        _expect_err(ps, lambda c=ctx: ps.cmd_clean(c), "/private/tmp/so-out/stage/offer.txt")
    assert fs.mutations == []
    assert fs.exists("/private/tmp/so-out/stage/offer.txt")

    # Ambiguous '..' traversal (dangling target or symlink loop) fails closed before mutation.
    fs.seed_symlink("/private/tmp/so-work/X/dangling", "/private/tmp/so-out/stage/missing-app")
    fs.seed_symlink("/private/tmp/so-work/X/loop", "/private/tmp/so-work/X/loop")
    fs.clear_log()
    for bad_offer, needle in (
        ("/private/tmp/so-work/X/dangling/../offer.txt", "missing reference path"),
        ("/private/tmp/so-work/X/loop/../offer.txt", "symlink loop"),
        ("X/loop/../offer.txt", "symlink loop"),
    ):
        _expect_err(
            ps,
            lambda o=bad_offer: _make_ctx(
                ps, fs, out_raw="/private/tmp/so-out", cwd="/private/tmp/so-work", cwd_phys="/private/tmp/so-work", extra_protects=(o,)
            ),
            needle,
        )
    assert fs.mutations == []

    # Negative control: symlink/.. resolving outside scratch does not false-positive.
    fs.seed_dir("/private/tmp/so-out2", mode=0o755)
    fs.seed_dir("/private/tmp/so-safe/sub", mode=0o755)
    fs.seed_file("/private/tmp/so-safe/offer.txt", data=b"safe-offer")
    fs.seed_symlink("/private/tmp/so-work/X/safe", "/private/tmp/so-safe/sub")
    fs.clear_log()
    ctx_ok = _make_ctx(
        ps,
        fs,
        out_raw="/private/tmp/so-out2",
        cwd="/private/tmp/so-work",
        cwd_phys="/private/tmp/so-work",
        extra_protects=("X/safe/../offer.txt",),
    )
    assert ps.cmd_reset(ctx_ok, "stage") == "/private/tmp/so-out2/stage"


def test_two_context_nesting_and_nested_markers(ps: Any) -> None:
    fs = _base_fs()
    fs.seed_dir("/private/tmp/ctx-a", mode=0o755)
    fs.seed_marker("/private/tmp/custom-sim-a", kind="sim")
    fs.seed_marker("/private/tmp/ctx-a/modules-build", kind="modules")
    fs.seed_marker("/private/tmp/ctx-a/stage", kind="stage")
    fs.seed_marker("/private/tmp/bad-uid-mark", kind="sim", uid=999)
    fs.seed_dir("/private/tmp/bad-json-mark", mode=0o700)
    fs.seed_file("/private/tmp/bad-json-mark/.vmmate-pkg-scratch.json", data=b"{bad", mode=0o600)
    fs.seed_dir("/private/tmp/sym-mark", mode=0o700)
    fs.seed_symlink("/private/tmp/sym-mark/.vmmate-pkg-scratch.json", "/private/tmp/nope")
    fs.clear_log()

    cwd = "/Users/anna/Projects/vmmate"
    for bad_out in (
        "/private/tmp/custom-sim-a",
        "/private/tmp/custom-sim-a/out-b",
        "/private/tmp/custom-sim-a/deep/nested/out-b",
        "/private/tmp/ctx-a/modules-build",
        "/private/tmp/ctx-a/modules-build/out-b",
        "/private/tmp/ctx-a/modules-build/deep/nested/out-b",
        "/private/tmp/bad-uid-mark/out-b",
        "/private/tmp/bad-json-mark/out-b",
        "/private/tmp/sym-mark/out-b",
    ):
        _expect_err(ps, lambda p=bad_out: ps.resolve_scratch_path(fs, "out", p, cwd), "marked scratch")
        ctx_b = _make_ctx(ps, fs, out_raw=bad_out)
        _expect_err(ps, lambda c=ctx_b: ps.cmd_ensure_out(c), "marked scratch")
        _expect_err(ps, lambda c=ctx_b: ps.cmd_reset(c, "stage"), "marked scratch")
        _expect_err(ps, lambda c=ctx_b: ps.cmd_clean(c), "marked scratch")

    # Refuse SIM or scratch mint under another marked ancestor; own matching root remains permitted.
    _expect_err(
        ps,
        lambda: ps.resolve_scratch_path(fs, "sim", "/private/tmp/custom-sim-a/nested-sim", cwd),
        "marked scratch",
    )
    ctx_bad_sim = _make_ctx(ps, fs, out_raw="/private/tmp/ctx-b", sim_raw="/private/tmp/custom-sim-a/nested-sim")
    _expect_err(ps, lambda: ps.cmd_reset(ctx_bad_sim, "sim"), "marked scratch")
    _expect_err(
        ps,
        lambda: ps.mint_exclusive_scratch(fs, "/private/tmp/ctx-a/modules-build/sub-sim", "sim", 501),
        "marked scratch",
    )
    assert ps.resolve_scratch_path(fs, "sim", "/private/tmp/custom-sim-a", cwd) == "/private/tmp/custom-sim-a"
    assert fs.mutations == []

    # Preexisting nested marker inside A's SIM or modules protects retained ZIP on A clean/reset.
    fs.seed_file("/private/tmp/custom-sim-a/out-b/vmmate-0.1.0.zip", data=b"retained-zip")
    fs.seed_marker("/private/tmp/custom-sim-a/out-b/stage", kind="stage")
    fs.seed_file("/private/tmp/ctx-a/modules-build/out-b/vmmate-0.1.0.zip", data=b"retained-mod-zip")
    fs.seed_marker("/private/tmp/ctx-a/modules-build/out-b/clean-mac", kind="sim")
    fs.clear_log()
    ctx_a = _make_ctx(ps, fs, out_raw="/private/tmp/ctx-a", sim_raw="/private/tmp/custom-sim-a")
    _expect_err(ps, lambda: ps.cmd_clean(ctx_a), "unexpected nested scratch marker")
    _expect_err(ps, lambda: ps.cmd_reset(ctx_a, "sim"), "unexpected nested scratch marker")
    _expect_err(ps, lambda: ps.cmd_reset(ctx_a, "modules"), "unexpected nested scratch marker")
    assert fs.mutations == []
    assert fs.exists("/private/tmp/custom-sim-a/out-b/vmmate-0.1.0.zip")
    assert fs.exists("/private/tmp/ctx-a/modules-build/out-b/vmmate-0.1.0.zip")
    assert fs.exists("/private/tmp/ctx-a/stage")

    # Unexpected nested symlink and case-alias markers refused during dmg/stage preflight.
    for idx, setup in enumerate(
        (
            lambda f, st: f.seed_symlink(st + "/dmg-src/.vmmate-pkg-scratch.json", "/private/tmp/nope"),
            lambda f, st: f.seed_file(st + "/dmg-mnt/.VMMATE-PKG-SCRATCH.JSON", data=b"{}"),
        ),
        start=1,
    ):
        fs_d = _base_fs()
        base = "/private/tmp/dmg-nest-{}".format(idx)
        fs_d.seed_dir(base, mode=0o755)
        fs_d.seed_marker(base + "/stage", kind="stage")
        fs_d.seed_dir(base + "/stage/dmg-src", mode=0o700)
        fs_d.seed_dir(base + "/stage/dmg-mnt", mode=0o700)
        setup(fs_d, base + "/stage")
        fs_d.clear_log()
        ctx_d = _make_ctx(ps, fs_d, out_raw=base)
        _expect_err(ps, lambda c=ctx_d: ps.cmd_dmg_prep(c), "unexpected nested scratch marker")
        _expect_err(ps, lambda c=ctx_d: ps.cmd_dmg_clean(c), "unexpected nested scratch marker")
        _expect_err(ps, lambda c=ctx_d: ps.cmd_reset(c, "stage"), "unexpected nested scratch marker")
        assert fs_d.mutations == []

    # Successful sibling OUT B and normal OUT/{stage,clean-mac,modules-build} remain valid.
    ctx_sib = _make_ctx(ps, fs, out_raw="/private/tmp/ctx-b")
    assert ps.resolve_scratch_path(fs, "out", "/private/tmp/ctx-b", cwd) == "/private/tmp/ctx-b"
    assert ps.cmd_ensure_out(ctx_sib) == "/private/tmp/ctx-b"
    assert ps.cmd_reset(ctx_sib, "stage") == "/private/tmp/ctx-b/stage"
    assert ps.cmd_reset(ctx_sib, "sim") == "/private/tmp/ctx-b/clean-mac"
    assert ps.cmd_reset(ctx_sib, "modules") == "/private/tmp/ctx-b/modules-build"
    ps.cmd_clean(ctx_sib)
    assert not fs.exists("/private/tmp/ctx-b/stage")
    assert not fs.exists("/private/tmp/ctx-b/clean-mac")
    assert fs.exists("/private/tmp/ctx-b/modules-build/.vmmate-pkg-scratch.json")


def test_symlinked_vmmate_home_protection(ps: Any) -> None:
    fs = _base_fs()
    cases = [
        ("/private/tmp/home-sym", "/private/tmp/home-sym/.vmmate-data", "/private/tmp/home-sym/.vmmate-data"),
        ("/private/tmp/home-real", "/private/tmp/home-real/.vmmate", None),
    ]
    for home, data, link_target in cases:
        fs.seed_dir(data, mode=0o755)
        fs.seed_dir(data + "/engines/wine-arm64x-wow-ref1", mode=0o755)
        fs.seed_dir(data + "/bases/win64-ref1-full", mode=0o755)
        fs.seed_dir(data + "/locks", mode=0o755)
        if link_target is not None:
            fs.seed_symlink(home + "/.vmmate", link_target)
        fs.clear_log()
        for bad in (
            data,
            data + "/engines",
            data + "/bases",
            data + "/locks",
            data + "/engines/wine-arm64x-wow-ref1",
            data + "/bases/win64-ref1-full",
        ):
            ctx_out = _make_ctx(ps, fs, out_raw=bad, home=home)
            _expect_err(ps, lambda c=ctx_out: ps.cmd_ensure_out(c))
            ctx_sim = _make_ctx(ps, fs, out_raw=data + "/dist", sim_raw=bad, home=home)
            _expect_err(ps, lambda c=ctx_sim: ps.cmd_reset(c, "sim"))
        assert fs.mutations == []
        assert ps.cmd_ensure_out(_make_ctx(ps, fs, out_raw=data + "/dist", home=home)) == data + "/dist"

    home_rel = "/private/tmp/home-sym-empty"
    data_rel = home_rel + "/.vmmate-data"
    fs.seed_dir(data_rel, mode=0o755)
    fs.seed_symlink(home_rel + "/.vmmate", ".vmmate-data")
    fs.clear_log()
    for bad in (data_rel, data_rel + "/engines", data_rel + "/bases", data_rel + "/locks"):
        ctx = _make_ctx(ps, fs, out_raw=bad, home=home_rel)
        _expect_err(ps, lambda c=ctx: ps.cmd_ensure_out(c))
    assert fs.mutations == []
    assert ps.cmd_ensure_out(_make_ctx(ps, fs, out_raw=data_rel + "/dist", home=home_rel)) == data_rel + "/dist"

    home_missing = "/private/tmp/home-missing"
    fs.seed_dir(home_missing, mode=0o755)
    fs.clear_log()
    for bad in (
        home_missing + "/.vmmate",
        home_missing + "/.vmmate/engines",
        home_missing + "/.vmmate/bases",
        home_missing + "/.vmmate/locks",
    ):
        ctx = _make_ctx(ps, fs, out_raw=bad, home=home_missing)
        _expect_err(ps, lambda c=ctx: ps.cmd_ensure_out(c))
    assert fs.mutations == []
    assert (
        ps.cmd_ensure_out(_make_ctx(ps, fs, out_raw=home_missing + "/.vmmate/dist", home=home_missing))
        == home_missing + "/.vmmate/dist"
    )


def main() -> int:
    ps = _load_pkg_scratch()
    test_raw_dot_parent_and_symlinks(ps)
    test_protected_and_overlap_rules(ps)
    test_apfs_case_and_inode_aliases(ps)
    test_marker_ownership_and_exclusive_mint(ps)
    test_clean_fail_closed_and_regular_upload_zip(ps)
    test_dir_only_fchmod_and_hardlink_symlink_safety(ps)
    test_mounted_dmg_mnt_protection(ps)
    test_modules_reset_and_clean_preservation(ps)
    test_check_stage_and_sim_app_support(ps)
    test_parent_ownership_and_write_bits_preflight(ps)
    test_package_sh_static_wiring()
    test_source_offer_symlink_dotdot_protection(ps)
    test_two_context_nesting_and_nested_markers(ps)
    test_symlinked_vmmate_home_protection(ps)
    print("test-pkg-scratch.py: all inert regression checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
