"""Host-side access to guest-writable paths of an environment, never through a link (fix-ctl, F-new-fixctl).

Everything under an environment's directory (drive_c, the census and reqlog folders, system.reg) is
writable by the sandboxed guest, which may plant symlinks and FIFOs there (the profile denies hard
links, not symlinks or FIFOs) and may swap any path component for a link at any time while a host
script runs. A host script that opens, writes, copies or removes such a path by name follows the
link with the person's full rights: `open(pfx/gpu-dump, "w")` truncates `~/.zshrc`, `copytree`
copies `~/.ssh` into a results folder, a FIFO hangs a read.

`GuestDir(env_dir, parts)` walks env_dir -> parts again for every access, one O_NOFOLLOW directory
descriptor per step, and opens the leaf relative to the last descriptor:
- reads: O_NOFOLLOW|O_NONBLOCK, regular files with one link only, capped (head or tail);
- writes: an existing entry is unlinked, the file created with O_CREAT|O_EXCL|O_NOFOLLOW;
- copies out: regular files only (links, FIFOs, devices skipped), capped per file and in total;
- removal: descriptor-based (unlinkat/rmdir relative to an O_NOFOLLOW descriptor), so a link is
  removed itself and never followed.
A link anywhere on the way fails the access (RuntimeError for the walk, None / False / 0 for the
leaf helpers) instead of reaching a host file.

  python3 -I scripts/guestio.py --selftest
"""
import os
import stat
import sys

DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
READ_CAP = 8 << 20


def decode(raw):
    """Text of a guest log: UTF-16 by its BOM or its NULs, else UTF-8 (lossy)."""
    if raw.startswith((b"\xff\xfe", b"\xfe\xff")):
        return raw.decode("utf-16", "replace")
    if raw[1:2] == b"\x00" or raw.count(b"\x00") > len(raw) // 4:
        return raw.decode("utf-16-le", "replace")
    return raw.decode("utf-8", "replace")


def _split(name):
    """A relative path inside the guest folder as components ('a/b' -> ('a', 'b')); never '..' or absolute."""
    if isinstance(name, (tuple, list)):
        parts = tuple(name)
    else:
        parts = tuple(p for p in name.split("/") if p)
    if not parts or any(p in (".", "..") or "/" in p or "\0" in p for p in parts) or str(name).startswith("/"):
        raise ValueError(f"not a relative guest path: {name!r}")
    return parts


class GuestDir:
    """`env_dir`/`parts` (a guest-writable folder of an environment), accessed only through
    O_NOFOLLOW directory descriptors. `create`: make the missing folders during the first walk
    (never through a link planted earlier). `env_dir` itself is the controller's (it may be reached
    through ~/.vmmate's own links) and is opened normally."""

    def __init__(self, env_dir, parts=(), create=False):
        self.root = env_dir
        self.parts = tuple(parts)
        if create:
            os.close(self._walk(self.parts, create=True))
        self.path = os.path.join(env_dir, *self.parts)

    def sub(self, *names, create=False):
        return GuestDir(self.root, self.parts + _split("/".join(names)), create=create)

    def _walk(self, parts, create=False):
        try:
            fd = os.open(self.root, os.O_RDONLY | os.O_DIRECTORY)
        except OSError as e:
            raise RuntimeError(f"{self.root}: {e}") from e
        try:
            for part in parts:
                if create:
                    try:
                        os.mkdir(part, 0o755, dir_fd=fd)
                    except FileExistsError:
                        pass
                try:
                    nfd = os.open(part, DIR_FLAGS, dir_fd=fd)
                except OSError as e:
                    raise RuntimeError(f"{part} in {self.root} is not a directory inside the environment") from e
                os.close(fd)
                fd = nfd
            return fd
        except BaseException:
            os.close(fd)
            raise

    def _parent(self, name):
        """(descriptor of the leaf's folder, leaf name); RuntimeError when the walk meets a link."""
        parts = _split(name)
        return self._walk(self.parts + parts[:-1]), parts[-1]

    def lstat(self, name):
        try:
            dfd, leaf = self._parent(name)
        except RuntimeError:
            return None
        try:
            return os.stat(leaf, dir_fd=dfd, follow_symlinks=False)
        except OSError:
            return None
        finally:
            os.close(dfd)

    def is_file(self, name):
        st = self.lstat(name)
        return bool(st and stat.S_ISREG(st.st_mode))

    def is_dir(self, name):
        st = self.lstat(name)
        return bool(st and stat.S_ISDIR(st.st_mode))

    def listdir(self, name=None):
        """Entry names of the folder (or of its subfolder `name`); [] when it is absent or a link."""
        try:
            fd = self._walk(self.parts + (_split(name) if name else ()))
        except RuntimeError:
            return []
        try:
            return sorted(os.listdir(fd))
        finally:
            os.close(fd)

    def open_regular(self, name):
        """(fd, stat) of a regular, singly linked file, or None (absent, a link, a FIFO, a device)."""
        try:
            dfd, leaf = self._parent(name)
        except RuntimeError:
            return None
        try:
            # O_NONBLOCK: a FIFO planted under this name must not block the open (regular files
            # ignore the flag; anything else is refused below)
            fd = os.open(leaf, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dfd)
        except OSError:
            return None
        finally:
            os.close(dfd)
        st = os.fstat(fd)
        # (a hard link to a file elsewhere is not the guest's output either)
        if not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
            os.close(fd)
            return None
        return fd, st

    def read_bytes(self, name, limit=READ_CAP, tail=False):
        """A regular file's bytes, at most `limit` (its first, or with `tail` its last); None when
        absent or not a regular file."""
        got = self.open_regular(name)
        if got is None:
            return None
        fd, st = got
        with os.fdopen(fd, "rb") as f:
            bom = b""
            if tail and st.st_size > limit:
                # a UTF-16 log keeps its BOM and its 2-byte alignment (also while it is being
                # written: an odd size)
                head = f.read(2)
                if head in (b"\xff\xfe", b"\xfe\xff"):
                    bom = head
                f.seek((st.st_size - limit + 1) & ~1)
            raw = f.read(limit)
            if bom and len(raw) % 2:
                raw = raw[:-1]  # half a UTF-16 unit still being written
            return bom + raw

    def read(self, name, limit=READ_CAP, tail=False):
        """Decoded text of a regular file (see read_bytes); '' when absent or not a regular file."""
        raw = self.read_bytes(name, limit, tail)
        return decode(raw) if raw else ""

    def write(self, name, data):
        """`name` replaced by a new regular file holding `data` (a link there is removed, never
        followed). RuntimeError when the walk to its folder meets a link."""
        if isinstance(data, str):
            data = data.encode()
        dfd, leaf = self._parent(name)
        try:
            try:
                os.unlink(leaf, dir_fd=dfd)
            except FileNotFoundError:
                pass
            except IsADirectoryError:
                raise RuntimeError(f"{name} in {self.path} is a directory")
            except PermissionError:
                # macOS reports EPERM for unlink of a directory
                raise RuntimeError(f"{name} in {self.path} cannot be replaced")
            fd = os.open(leaf, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o644, dir_fd=dfd)
            with os.fdopen(fd, "wb") as f:
                f.write(data)
        finally:
            os.close(dfd)

    def append(self, name, data):
        """Append `data` to an existing regular, singly linked file (never a link, a FIFO or a
        device). False when there is no such file."""
        if isinstance(data, str):
            data = data.encode()
        try:
            dfd, leaf = self._parent(name)
        except RuntimeError:
            return False
        try:
            fd = os.open(leaf, os.O_WRONLY | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dfd)
        except OSError:
            return False
        finally:
            os.close(dfd)
        with os.fdopen(fd, "ab") as f:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
                return False
            f.write(data)
        return True

    def remove(self, name):
        """Remove `name` whatever it is (a file, a link itself, a FIFO, a whole tree) without
        following any link. False when its folder cannot be reached or it is absent."""
        try:
            dfd, leaf = self._parent(name)
        except RuntimeError:
            return False
        try:
            return _remove_at(dfd, leaf)
        finally:
            os.close(dfd)

    def copy_out(self, name, dest, limit=READ_CAP * 8):
        """Copy a regular file to the host path `dest` (at most `limit` bytes; a newly created
        file). False when it is absent or not a regular file."""
        got = self.open_regular(name)
        if got is None:
            return False
        fd, _ = got
        with os.fdopen(fd, "rb") as src:
            _write_new(dest, src, limit)
        return True

    def copy_tree_out(self, name, dest, limit=1 << 30, max_files=100000):
        """Copy the regular files and folders below `name` to `dest` (created); links, FIFOs and
        devices are skipped. Stops at `limit` bytes or `max_files` files in total. Returns the
        number of files copied (0 when `name` is absent or not a folder)."""
        try:
            fd = self._walk(self.parts + _split(name))
        except RuntimeError:
            return 0
        budget = {"bytes": limit, "files": max_files, "n": 0}
        try:
            _copy_tree_fd(fd, dest, budget)
        finally:
            os.close(fd)
        return budget["n"]


def _remove_at(dfd, leaf):
    try:
        st = os.stat(leaf, dir_fd=dfd, follow_symlinks=False)
    except FileNotFoundError:
        return False
    if not stat.S_ISDIR(st.st_mode):
        os.unlink(leaf, dir_fd=dfd)
        return True
    try:
        fd = os.open(leaf, DIR_FLAGS, dir_fd=dfd)
    except OSError:
        # swapped for a link since the lstat: remove the link itself
        os.unlink(leaf, dir_fd=dfd)
        return True
    try:
        for entry in os.listdir(fd):
            _remove_at(fd, entry)
    finally:
        os.close(fd)
    os.rmdir(leaf, dir_fd=dfd)
    return True


def _write_new(dest, src, limit):
    with open(dest, "wb") as out:
        left = limit
        while left > 0:
            chunk = src.read(min(left, 1 << 20))
            if not chunk:
                break
            out.write(chunk)
            left -= len(chunk)


def _copy_tree_fd(fd, dest, budget):
    os.makedirs(dest, exist_ok=True)
    for entry in sorted(os.listdir(fd)):
        if budget["files"] <= 0 or budget["bytes"] <= 0:
            return
        try:
            st = os.stat(entry, dir_fd=fd, follow_symlinks=False)
        except OSError:
            continue
        if stat.S_ISDIR(st.st_mode):
            try:
                cfd = os.open(entry, DIR_FLAGS, dir_fd=fd)
            except OSError:
                continue
            try:
                _copy_tree_fd(cfd, os.path.join(dest, entry), budget)
            finally:
                os.close(cfd)
        elif stat.S_ISREG(st.st_mode):
            try:
                ffd = os.open(entry, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
            except OSError:
                continue
            with os.fdopen(ffd, "rb") as src:
                fst = os.fstat(src.fileno())
                if not stat.S_ISREG(fst.st_mode) or fst.st_nlink != 1:
                    continue
                n = min(fst.st_size, budget["bytes"])
                _write_new(os.path.join(dest, entry), src, n)
                budget["bytes"] -= n
                budget["files"] -= 1
                budget["n"] += 1


def selftest():
    import tempfile
    with tempfile.TemporaryDirectory() as tmp:
        env = os.path.join(tmp, "env")
        os.makedirs(env)
        secret = os.path.join(tmp, "secret")
        open(secret, "w").write("host file")
        hostdir = os.path.join(tmp, "hostdir")
        os.makedirs(hostdir)
        open(os.path.join(hostdir, "id_rsa"), "w").write("host key")
        g = GuestDir(env, ("drive_c", "vmmate"), create=True)
        d = g.path
        assert os.path.isdir(d)
        g.write("a.log", b"hello\n")
        assert g.read("a.log") == "hello\n" and g.is_file("a.log")
        assert g.read("a.log", 3) == "hel" and g.read("a.log", 4, tail=True) == "llo\n"
        # a symlink leaf: never read, a write replaces the link and leaves its target alone
        os.symlink(secret, os.path.join(d, "gpu-dump"))
        assert g.read("gpu-dump") == "" and g.read_bytes("gpu-dump") is None and not g.is_file("gpu-dump")
        assert not g.copy_out("gpu-dump", os.path.join(tmp, "out1"))
        assert not os.path.exists(os.path.join(tmp, "out1"))
        g.write("gpu-dump", "1 2 3\n")
        assert open(secret).read() == "host file" and not os.path.islink(os.path.join(d, "gpu-dump"))
        # a FIFO: refused without blocking, removed as itself
        fifo = os.path.join(d, "d3d.log")
        os.mkfifo(fifo)
        assert g.read("d3d.log") == "" and not g.copy_out("d3d.log", os.path.join(tmp, "out2"))
        assert g.remove("d3d.log") and not os.path.exists(fifo)
        # a hard link to a host file is never read
        os.link(secret, os.path.join(d, "hard"))
        assert g.read("hard") == ""
        os.unlink(os.path.join(d, "hard"))
        # a copied tree skips links and FIFOs, a linked subfolder is not entered
        os.makedirs(os.path.join(d, "dump", "sub"))
        g.write("dump/pass0.png", b"png")
        g.write("dump/sub/trace.txt", b"trace")
        os.symlink(secret, os.path.join(d, "dump", "leak"))
        os.symlink(hostdir, os.path.join(d, "dump", "ssh"))
        os.mkfifo(os.path.join(d, "dump", "pipe"))
        out = os.path.join(tmp, "out")
        assert g.copy_tree_out("dump", out) == 2
        assert sorted(os.listdir(out)) == ["pass0.png", "sub"], os.listdir(out)
        assert open(os.path.join(out, "sub", "trace.txt")).read() == "trace"
        assert g.copy_tree_out("dump", os.path.join(tmp, "capped"), limit=2) == 1
        # removal of a tree removes the links themselves, never their targets
        assert g.remove("dump") and not os.path.exists(os.path.join(d, "dump"))
        assert open(secret).read() == "host file" and os.listdir(hostdir) == ["id_rsa"]
        # a symlinked directory in the middle of the walk: every access refuses it
        os.makedirs(os.path.join(hostdir, "inner"))
        os.symlink(hostdir, os.path.join(d, "dl"))
        assert g.read("dl/id_rsa") == "" and g.listdir("dl") == []
        assert not g.remove("dl/id_rsa") and os.path.exists(os.path.join(hostdir, "id_rsa"))
        assert g.copy_tree_out("dl", os.path.join(tmp, "out3")) == 0
        try:
            g.write("dl/x", b"x")
            raise AssertionError("a write through a linked folder was accepted")
        except RuntimeError:
            pass
        assert g.remove("dl") and sorted(os.listdir(hostdir)) == ["id_rsa", "inner"]
        # the guest folder itself (or drive_c) swapped for a link after the start
        os.rename(d, d + ".old")
        os.symlink(hostdir, d)
        assert g.read("id_rsa") == "" and not g.is_file("id_rsa") and not g.remove("id_rsa")
        try:
            g.write("id_rsa", b"x")
            raise AssertionError("a write through a linked guest folder was accepted")
        except RuntimeError:
            pass
        assert open(os.path.join(hostdir, "id_rsa")).read() == "host key"
        os.unlink(d)
        os.rename(d + ".old", d)
        env2 = os.path.join(tmp, "env2")
        os.makedirs(env2)
        target = os.path.join(tmp, "target")
        os.makedirs(target)
        os.symlink(target, os.path.join(env2, "drive_c"))
        try:
            GuestDir(env2, ("drive_c", "vmmate"), create=True)
            raise AssertionError("a linked drive_c was accepted at the start")
        except RuntimeError:
            pass
        assert os.listdir(target) == [], "nothing is created through a link"
        for bad in ("../x", "/etc/passwd", "a/../b", ""):
            try:
                g.read(bad)
                raise AssertionError(f"{bad!r} accepted")
            except ValueError:
                pass
        # append: only to a regular file, never through a link or into a FIFO
        assert g.append("a.log", "more\n") and g.read("a.log") == "hello\nmore\n"
        os.symlink(secret, os.path.join(d, "app.log"))
        assert not g.append("app.log", "x") and open(secret).read() == "host file"
        os.mkfifo(os.path.join(d, "app2.log"))
        assert not g.append("app2.log", "x")
        # a large file is read capped
        g.write("big", b"x" * 100000)
        assert len(g.read_bytes("big", 1000)) == 1000
        assert decode("CB 2\n".encode("utf-16-le")) == "CB 2\n"
    print("guestio selftest ok")
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        sys.exit(selftest())
    sys.exit(__doc__)
