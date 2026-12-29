//! The broker's channel to the panel helper: a `SOCK_STREAM` socketpair carrying frames of a
//! 4-byte little-endian length and one [`Record`], each frame with at most one descriptor
//! (`SCM_RIGHTS`) attached to its first byte. The receiver reads exactly one length header per
//! `recvmsg`, so a descriptor can only arrive with the frame it was sent with. The channel builds on
//! every Unix (its tests run on Linux too); the file calls need `O_NOFOLLOW_ANY` and are macOS only.

use crate::{MAX_RECORD, Record};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// `O_NOFOLLOW_ANY` (macOS 11+): no symbolic link anywhere in the path.
#[cfg(target_os = "macos")]
pub const O_NOFOLLOW_ANY: i32 = 0x2000_0000;

/// A peer that closed gives EPIPE, not SIGPIPE (macOS sets `SO_NOSIGPIPE` on the socket instead).
#[cfg(not(target_os = "macos"))]
const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(target_os = "macos")]
const SEND_FLAGS: libc::c_int = 0;

/// Control buffer of one receive: room for 12 descriptors on Linux, 13 on Darwin. Every frame
/// [`send`] makes carries at most one, so a truncation only comes from a foreign peer.
const CMSG_BUF: usize = 64;

fn retry(n: isize) -> io::Result<Option<usize>> {
    if n >= 0 {
        return Ok(Some(n as usize));
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::Interrupted {
        Ok(None)
    } else {
        Err(e)
    }
}

/// Send `rec` with `fd` attached (when given).
pub fn send(sock: RawFd, rec: &Record, fd: Option<RawFd>) -> io::Result<()> {
    let body = rec.encode();
    if body.len() > MAX_RECORD {
        return Err(io::Error::other("record too large"));
    }
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(body.as_bytes());
    let mut sent = 0;
    while sent < frame.len() {
        let mut iov = libc::iovec {
            iov_base: frame[sent..].as_ptr() as *mut libc::c_void,
            iov_len: frame.len() - sent,
        };
        let mut cbuf = [0u8; CMSG_BUF];
        // SAFETY: a zeroed msghdr is valid; the pointers set below outlive the call.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if let (0, Some(fd)) = (sent, fd) {
            // SAFETY: pure size computations.
            let (space, len) = unsafe {
                (
                    libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32),
                    libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32),
                )
            };
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            // SAFETY: msg_control points at cbuf, large enough for one header and one int.
            unsafe {
                let c = libc::CMSG_FIRSTHDR(&msg);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = len as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd);
            }
        }
        // SAFETY: msg describes valid buffers.
        if let Some(n) = retry(unsafe { libc::sendmsg(sock, &msg, SEND_FLAGS) })? {
            sent += n;
        }
    }
    Ok(())
}

/// Receive one frame: its record and the descriptor that came with it. `Ok(None)` when the
/// other side closed before a frame. A damaged frame is an error; extra descriptors are closed.
pub fn recv(sock: RawFd) -> io::Result<Option<(Record, Option<OwnedFd>)>> {
    let mut head = [0u8; 4];
    let mut got = 0;
    let mut fd: Option<OwnedFd> = None;
    while got < head.len() {
        let mut iov = libc::iovec {
            iov_base: head[got..].as_mut_ptr().cast(),
            iov_len: head.len() - got,
        };
        let mut cbuf = [0u8; CMSG_BUF];
        // SAFETY: a zeroed msghdr is valid; the buffers outlive the call.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.len() as _;
        // SAFETY: msg describes valid buffers.
        let Some(n) = retry(unsafe { libc::recvmsg(sock, &mut msg, 0) })? else {
            continue;
        };
        let fds = take_fds(&msg)?;
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            // a descriptor did not fit: the frame cannot be trusted to carry its own file, and
            // every descriptor that did arrive is closed (dropped here). XNU installs every sent
            // descriptor even when its number does not fit the buffer (rustix#1683): those are
            // open in this process and cannot be found, so no peer may send more than fit. Ours
            // send at most one per frame (`send`; the panel helper uses it), well inside CMSG_BUF.
            drop(fds);
            return Err(io::Error::other("descriptor data truncated"));
        }
        for f in fds {
            // the first is the frame's; any more are closed
            if fd.is_none() {
                fd = Some(f);
            }
        }
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        got += n;
    }
    let len = u32::from_le_bytes(head) as usize;
    if len > MAX_RECORD {
        return Err(io::Error::other("frame too large"));
    }
    let mut body = vec![0u8; len];
    let mut at = 0;
    while at < len {
        // SAFETY: body[at..] is a valid writable buffer of len - at bytes.
        let Some(n) = retry(unsafe { libc::read(sock, body[at..].as_mut_ptr().cast(), len - at) })?
        else {
            continue;
        };
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        at += n;
    }
    let rec = Record::parse(&body).ok_or_else(|| io::Error::other("damaged record"))?;
    Ok(Some((rec, fd)))
}

/// The descriptors of `msg`'s control data, every one owned (dropping them closes them). The walk
/// never reads past `msg_controllen`: a header's `cmsg_len` is bounded by what is left of the
/// buffer (after MSG_CTRUNC, Darwin reports the length that did not fit), and a header that runs
/// past the end is the last one read. A header shorter than a header is damaged data: an error,
/// and the descriptors taken before it are closed.
#[allow(
    clippy::unnecessary_cast,
    reason = "msg_controllen and cmsg_len are u32 on Darwin, usize on Linux"
)]
fn take_fds(msg: &libc::msghdr) -> io::Result<Vec<OwnedFd>> {
    let mut fds = Vec::new();
    if msg.msg_control.is_null() {
        return Ok(fds);
    }
    let total = msg.msg_controllen as usize;
    let hdr = std::mem::size_of::<libc::cmsghdr>();
    // SAFETY: pure size computations.
    let (head, unit) = unsafe {
        (
            libc::CMSG_LEN(0) as usize,
            (libc::CMSG_SPACE(1) - libc::CMSG_SPACE(0)) as usize,
        )
    };
    let base = msg.msg_control.cast::<u8>().cast_const();
    let mut off = 0usize;
    while total.saturating_sub(off) >= hdr {
        // SAFETY: off + hdr <= total, inside the control buffer recvmsg filled.
        let c: libc::cmsghdr = unsafe { std::ptr::read_unaligned(base.add(off).cast()) };
        let len = c.cmsg_len as usize;
        if len < head {
            return Err(io::Error::other("damaged control data"));
        }
        let room = total - off;
        if c.cmsg_level == libc::SOL_SOCKET && c.cmsg_type == libc::SCM_RIGHTS {
            let n = len.min(room).saturating_sub(head) / std::mem::size_of::<RawFd>();
            for i in 0..n {
                // SAFETY: off + head + (i + 1) * 4 <= off + min(len, room) <= total; every
                // descriptor in an SCM_RIGHTS message is a new one this process owns.
                let owned = unsafe {
                    let raw = std::ptr::read_unaligned(
                        base.add(off + head + i * std::mem::size_of::<RawFd>())
                            .cast::<RawFd>(),
                    );
                    OwnedFd::from_raw_fd(raw)
                };
                // SAFETY: owned is open.
                unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
                fds.push(owned);
            }
        }
        if len >= room {
            break;
        }
        off += len.div_ceil(unit) * unit;
    }
    Ok(fds)
}

/// Whether `sock` has a frame (or its end) to read within `ms`.
pub fn readable(sock: RawFd, ms: i32) -> io::Result<bool> {
    let mut p = libc::pollfd {
        fd: sock,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: p is one valid pollfd.
        let n = unsafe { libc::poll(&mut p, 1, ms) };
        if n >= 0 {
            return Ok(n > 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// A connected pair, both ends close-on-exec and without SIGPIPE.
pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: fds is a valid out array of two.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both were just created and are owned here.
    let (a, b) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for f in [&a, &b] {
        // SAFETY: f is open.
        unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        #[cfg(target_os = "macos")]
        {
            let one: libc::c_int = 1;
            // SAFETY: f is open; a valid option value (a peer that closed gives EPIPE, not SIGPIPE).
            unsafe {
                libc::setsockopt(
                    f.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&raw const one).cast(),
                    std::mem::size_of::<libc::c_int>() as u32,
                )
            };
        }
    }
    Ok((a, b))
}

/// Open a file the person picked in an Open panel, in the process that ran the panel (the pick's
/// right belongs to it): read-write when the file allows it (a write-back still needs the
/// person's yes), else read-only. Never through a link, never blocking on a FIFO.
#[cfg(target_os = "macos")]
pub fn open_pick(path: &std::path::Path) -> io::Result<(OwnedFd, bool)> {
    let c = cpath(path)?;
    let base = libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY | O_NOFOLLOW_ANY;
    // SAFETY: c is a valid C string.
    let fd = unsafe { libc::open(c.as_ptr(), base | libc::O_RDWR) };
    if fd >= 0 {
        // SAFETY: just opened, owned here.
        return Ok((unsafe { OwnedFd::from_raw_fd(fd) }, true));
    }
    let e = io::Error::last_os_error();
    if !matches!(
        e.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::EROFS | libc::ETXTBSY | libc::EISDIR)
    ) {
        return Err(e);
    }
    // SAFETY: c is a valid C string.
    let fd = unsafe { libc::open(c.as_ptr(), base | libc::O_RDONLY) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, owned here.
    Ok((unsafe { OwnedFd::from_raw_fd(fd) }, false))
}

/// Open the target of a Save panel for writing, making it (empty, 0644) when it is not there.
/// An existing file is opened without truncation: the Mac file changes only at a write-back.
/// Returns whether this call made it.
#[cfg(target_os = "macos")]
pub fn create_target(path: &std::path::Path) -> io::Result<(OwnedFd, bool)> {
    let c = cpath(path)?;
    let base = libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY | O_NOFOLLOW_ANY | libc::O_RDWR;
    // SAFETY: c is a valid C string.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            base | libc::O_CREAT | libc::O_EXCL,
            0o644 as libc::c_uint,
        )
    };
    if fd >= 0 {
        // SAFETY: just opened, owned here.
        return Ok((unsafe { OwnedFd::from_raw_fd(fd) }, true));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::EEXIST) {
        return Err(e);
    }
    // SAFETY: c is a valid C string.
    let fd = unsafe { libc::open(c.as_ptr(), base) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, owned here.
    Ok((unsafe { OwnedFd::from_raw_fd(fd) }, false))
}

/// Remove a Save target this process made, only while `path` is still that file (`fd`'s) and
/// still empty. The folder is opened with no link anywhere on its path and the name is judged
/// and removed in that folder, so a parent swapped for a link meanwhile cannot redirect it.
/// True when it was removed.
#[cfg(target_os = "macos")]
pub fn remove_created(path: &std::path::Path, fd: &OwnedFd) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other("not a file path"));
    };
    let pc = cpath(parent)?;
    let nc =
        std::ffi::CString::new(name.as_bytes()).map_err(|_| io::Error::other("NUL in path"))?;
    // SAFETY: pc is a valid C string.
    let d = unsafe {
        libc::open(
            pc.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | O_NOFOLLOW_ANY,
        )
    };
    if d < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, owned here.
    let dir = unsafe { OwnedFd::from_raw_fd(d) };
    // SAFETY: zeroed stat buffers are valid out parameters.
    let (mut a, mut b): (libc::stat, libc::stat) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    // SAFETY: fd is open and a is a valid out buffer.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut a) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: dir is open, nc a valid name, b a valid out buffer; the name itself is not followed.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            nc.as_ptr(),
            &mut b,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if a.st_dev != b.st_dev || a.st_ino != b.st_ino || a.st_size != 0 {
        return Ok(false);
    }
    // SAFETY: dir is open, nc a valid name.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), nc.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(target_os = "macos")]
fn cpath(path: &std::path::Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    if !path.is_absolute() {
        return Err(io::Error::other("not an absolute path"));
    }
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::other("NUL in path"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};

    fn write_raw(fd: &OwnedFd, b: &[u8]) {
        // SAFETY: a valid buffer.
        unsafe { libc::write(fd.as_raw_fd(), b.as_ptr().cast(), b.len()) };
    }

    #[test]
    fn frames_carry_their_own_descriptor() {
        let (a, b) = pair().unwrap();
        assert!(!readable(b.as_raw_fd(), 10).unwrap());
        let p = std::env::temp_dir().join(format!("filewire-fd-{}", std::process::id()));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&p)
            .unwrap();
        let _ = std::fs::remove_file(&p);
        f.write_all(b"hello").unwrap();
        let mut r1 = Record::new();
        r1.put("kind", "pick").put("x", &"y".repeat(100_000));
        let mut r2 = Record::new();
        r2.put("kind", "done");
        let raw = f.as_raw_fd();
        let (s1, s2) = (r1.clone(), r2.clone());
        let writer = std::thread::spawn(move || {
            send(a.as_raw_fd(), &s1, Some(raw)).unwrap();
            send(a.as_raw_fd(), &s2, None).unwrap();
        });
        let (g1, fd1) = recv(b.as_raw_fd()).unwrap().unwrap();
        assert_eq!(g1, r1);
        let mut got = std::fs::File::from(fd1.unwrap());
        got.rewind().unwrap();
        let mut s = String::new();
        got.read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello");
        let (g2, fd2) = recv(b.as_raw_fd()).unwrap().unwrap();
        assert_eq!(g2, r2);
        assert!(fd2.is_none());
        writer.join().unwrap();
        assert!(recv(b.as_raw_fd()).unwrap().is_none());
    }

    /// Send one valid frame whose control data holds `n` descriptors (the sender never does this).
    fn send_with_fds(sock: &OwnedFd, fds: &[RawFd]) {
        let mut r = Record::new();
        r.put("kind", "pick");
        let body = r.encode();
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        let data = std::mem::size_of_val(fds) as u32;
        // SAFETY: pure size computations.
        let (space, len) = unsafe { (libc::CMSG_SPACE(data), libc::CMSG_LEN(data)) };
        let mut cbuf = vec![0u64; (space as usize).div_ceil(8)];
        let mut iov = libc::iovec {
            iov_base: frame.as_mut_ptr().cast(),
            iov_len: frame.len(),
        };
        // SAFETY: a zeroed msghdr is valid; every pointer set below outlives the call, and cbuf
        // holds one header with all of fds.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = len as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr(),
                libc::CMSG_DATA(c).cast::<RawFd>(),
                fds.len(),
            );
            assert_eq!(
                libc::sendmsg(sock.as_raw_fd(), &msg, SEND_FLAGS),
                frame.len() as isize
            );
        }
    }

    /// A pipe: (read end, non-blocking; write end).
    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut p = [0 as RawFd; 2];
        // SAFETY: p is a valid out array of two.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        // SAFETY: both just made, owned here; the read end stops blocking.
        unsafe {
            libc::fcntl(p[0], libc::F_SETFL, libc::O_NONBLOCK);
            (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1]))
        }
    }

    /// No copy of the pipe's write end is open anywhere in this process: its read end sees EOF.
    fn no_writer_left(r: &OwnedFd) -> bool {
        let mut b = [0u8; 1];
        // SAFETY: a valid buffer of one byte; r is open and non-blocking.
        unsafe { libc::read(r.as_raw_fd(), b.as_mut_ptr().cast(), 1) == 0 }
    }

    #[test]
    fn a_frame_whose_descriptors_did_not_fit_is_an_error_and_leaks_none() {
        let (r, w) = pipe();
        let (_r2, w2) = pipe();
        let (a, b) = pair().unwrap();
        // SAFETY: a pure size computation.
        let fit = (CMSG_BUF - unsafe { libc::CMSG_LEN(0) } as usize) / std::mem::size_of::<RawFd>();
        // more than CMSG_BUF holds: the kernel truncates the control data (MSG_CTRUNC). The ones
        // that fit are copies of w; the rest are copies of w2, because XNU installs those too
        // although their numbers never reach us (rustix#1683): they stay open on Darwin, and
        // only a sender that stays within the buffer (ours: one per frame) avoids that.
        let mut fds = vec![w.as_raw_fd(); fit];
        fds.resize(20, w2.as_raw_fd());
        send_with_fds(&a, &fds);
        drop((w, w2));
        let e = recv(b.as_raw_fd()).unwrap_err();
        assert!(e.to_string().contains("truncated"), "{e}");
        // what was never received goes with the sockets; what was received must be closed
        drop((a, b));
        assert!(no_writer_left(&r), "a received descriptor leaked");

        let (x, _y) = pair().unwrap();
        let (a, b) = pair().unwrap();
        send_with_fds(&a, &[x.as_raw_fd()]);
        let (rec, fd) = recv(b.as_raw_fd()).unwrap().unwrap();
        assert_eq!(rec.get("kind"), Some("pick"));
        assert!(fd.is_some(), "one descriptor fits");
    }

    #[test]
    fn extra_descriptors_in_a_frame_are_closed() {
        let (r, w) = pipe();
        let (x, _y) = pair().unwrap();
        let (a, b) = pair().unwrap();
        send_with_fds(&a, &[x.as_raw_fd(), w.as_raw_fd(), w.as_raw_fd()]);
        drop(w);
        let (_, fd) = recv(b.as_raw_fd()).unwrap().unwrap();
        assert!(fd.is_some());
        assert!(no_writer_left(&r), "the extra descriptors are closed");
    }

    #[test]
    fn a_control_header_shorter_than_a_header_is_damaged() {
        let mut cbuf = [0u64; 8];
        // SAFETY: a zeroed msghdr is valid; cbuf outlives it and holds a whole header.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            assert!(!c.is_null());
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = 4 as _;
            assert!(take_fds(&msg).is_err());
        }
    }

    #[test]
    fn a_header_longer_than_the_buffer_is_read_only_to_its_end() {
        let (r, w) = pipe();
        // SAFETY: pure size computations.
        let (space, head) = unsafe {
            (
                libc::CMSG_SPACE(2 * std::mem::size_of::<RawFd>() as u32) as usize,
                libc::CMSG_LEN(0) as usize,
            )
        };
        // the buffer is followed by bytes that must never be read as descriptors
        let mut cbuf = vec![0xffu8; space + 64];
        // SAFETY: a zeroed msghdr is valid; cbuf outlives it, holds a header and two descriptors
        // (dups of the pipe's write end, owned by the walk once read), as after MSG_CTRUNC.
        let fds = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(20 * std::mem::size_of::<RawFd>() as u32) as _;
            for i in 0..2 {
                let d = libc::dup(w.as_raw_fd());
                std::ptr::write_unaligned(cbuf.as_mut_ptr().add(head + i * 4).cast::<RawFd>(), d);
            }
            take_fds(&msg).unwrap()
        };
        assert_eq!(fds.len(), 2, "only what lies inside the buffer");
        drop((fds, w));
        assert!(no_writer_left(&r));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_created_target_is_never_removed_through_a_linked_folder() {
        let d = std::env::temp_dir().join(format!("filewire-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("real")).unwrap();
        let d = std::fs::canonicalize(&d).unwrap();
        let t = d.join("real/new.txt");
        let (fd, made) = create_target(&t).unwrap();
        assert!(made);
        // the folder is moved and a link takes its place, pointing at the same file
        std::fs::rename(d.join("real"), d.join("moved")).unwrap();
        std::os::unix::fs::symlink(d.join("moved"), d.join("real")).unwrap();
        assert!(
            remove_created(&t, &fd).is_err(),
            "a link on the path is refused"
        );
        assert!(d.join("moved/new.txt").exists());
        assert!(remove_created(&d.join("moved/new.txt"), &fd).unwrap());
        assert!(!d.join("moved/new.txt").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn picks_open_without_links_and_targets_are_made_once() {
        let d = std::env::temp_dir().join(format!("filewire-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(&d).unwrap();
        let f = d.join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        let (_, w) = open_pick(&f).unwrap();
        assert!(w);
        std::os::unix::fs::symlink(&f, d.join("l.txt")).unwrap();
        assert!(open_pick(&d.join("l.txt")).is_err());
        std::os::unix::fs::symlink(&d, d.join("dirlink")).unwrap();
        assert!(open_pick(&d.join("dirlink/a.txt")).is_err());
        assert!(open_pick(std::path::Path::new("rel.txt")).is_err());
        let mut p = std::fs::metadata(&f).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o444);
        std::fs::set_permissions(&f, p).unwrap();
        let (_, w) = open_pick(&f).unwrap();
        assert!(!w, "a read-only file opens read-only");

        let t = d.join("new.txt");
        let (fd, made) = create_target(&t).unwrap();
        assert!(made);
        let (fd2, made2) = create_target(&t).unwrap();
        assert!(!made2);
        drop(fd2);
        assert!(
            create_target(&d.join("l.txt")).is_err(),
            "a link target is refused"
        );
        assert!(remove_created(&t, &fd).unwrap());
        assert!(!t.exists());
        let (fd, _) = create_target(&t).unwrap();
        std::fs::write(&t, b"data").unwrap();
        assert!(!remove_created(&t, &fd).unwrap(), "written meanwhile: kept");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn oversized_short_and_damaged_frames_are_errors() {
        let (a, b) = pair().unwrap();
        write_raw(&a, &(MAX_RECORD as u32 + 1).to_le_bytes());
        assert!(recv(b.as_raw_fd()).is_err());

        let (a, b) = pair().unwrap();
        let mut frame = 3u32.to_le_bytes().to_vec();
        frame.extend_from_slice(b"\xff\xfe\n");
        write_raw(&a, &frame);
        assert!(recv(b.as_raw_fd()).is_err());

        let (a, b) = pair().unwrap();
        write_raw(&a, &[9, 0]);
        drop(a);
        assert!(recv(b.as_raw_fd()).is_err());

        let (a, b) = pair().unwrap();
        write_raw(&a, &9u32.to_le_bytes());
        write_raw(&a, b"kind");
        drop(a);
        assert!(recv(b.as_raw_fd()).is_err());
    }
}
