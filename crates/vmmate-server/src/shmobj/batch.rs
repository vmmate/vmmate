// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! C2 (docs/designs/rt-small-plan.md): every descriptor of request `vmm_shared_fds` in
//! one message on the process's fd socket, instead of one Wine fd message per object.
//!
//! The client sets [`BATCH`] in the request's mask. No object has tag 32, so an old wineserver
//! ignores the bit and sends one message per object as before. A new one sends one message, the
//! 4-byte word [`BATCH_TAG`] with one SCM_RIGHTS holding the descriptors in increasing tag order,
//! and echoes [`BATCH`] in `sent`. Its reply also carries the process's machine (0 from an old
//! server, whose replies are zeroed), so ntdll's registry bridge needs no `get_process_info`
//! ([`server_machine`]). Kill switch: `VMMATE_NT_OFF=srv_shm_batch`, read by the client (the
//! server answers both formats).

use core::sync::atomic::{AtomicU8, AtomicU16, Ordering};

use super::{FD_TAG, env, errno, named_off, tag, trim};

/// The request's mask bit asking for one message.
pub const BATCH: u32 = 1 << 31;
/// The one message's data word: never a handle (handles are multiples of 4), an object's
/// `FD_TAG | n`, patch 0065's [`PUSH_TAG`] nor `vmm_lock_area`'s 1.
pub const BATCH_TAG: u32 = FD_TAG | 0xff;
/// Patch 0065's VMM_PUSH_TAG (engine/nt/vmmate_nt.h): the first word of another thread's
/// create_file descriptor message, which any receiver may read first.
pub const PUSH_TAG: u32 = 0xfeed_f00d;
/// Every object tag's mask bit.
const TAGS: u32 = (1 << tag::MAX) - 1;
const MAXFD: usize = tag::MAX as usize;
/// Send-side control buffer: room for MAXFD descriptors.
const CBUF: usize = 256;
/// Receive-side control buffer: as large as any control data a sender can pass (XNU refuses
/// more than MCLBYTES, 2048, in sendmsg). XNU installs every descriptor of a message before it
/// copies the control data out, so a smaller buffer would truncate and leak the rest into this
/// process where nobody can close them; with this one a server that sends too many is caught
/// and every descriptor closed. (Linux closes what does not fit itself.)
const RCBUF: usize = 2048 + 64;

/// 0: not read yet, 1: off, 2: on.
static ON: AtomicU8 = AtomicU8::new(0);
static MACHINE: AtomicU16 = AtomicU16::new(0);

/// Does this process ask for one message (`VMMATE_NT_OFF` does not name `srv_shm_batch`)?
pub fn on() -> bool {
    match ON.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = !named_off(trim(env("VMMATE_NT_OFF").unwrap_or(b"")), b"srv_shm_batch");
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// Tests: force the switch (None: read the environment again).
#[doc(hidden)]
pub fn set_on_for_tests(on: Option<bool>) {
    ON.store(on.map_or(0, |o| if o { 2 } else { 1 }), Ordering::Relaxed);
}

/// The process machine the server reported with its one-message reply (0: none reported).
pub fn server_machine() -> u16 {
    MACHINE.load(Ordering::Relaxed)
}

/// Stores the reply's machine when `sent` is a one-message reply.
pub fn note_machine(sent: u32, machine: u16) {
    if sent & BATCH != 0 {
        MACHINE.store(machine, Ordering::Relaxed);
    }
}

/// Server: the objects of `mask` that exist (`fd`: an object's descriptor, -1 if none) in one
/// message on `sock`. Ok(the reply's `sent`, with [`BATCH`]); Err(errno) when the message did
/// not go out whole (EPIPE: the client is gone). Nothing is sent when no object exists.
pub fn send_with(sock: i32, mask: u32, fd: &dyn Fn(u32) -> i32) -> Result<u32, i32> {
    let mut fds = [-1i32; MAXFD];
    let (mut n, mut sent) = (0, BATCH);
    for t in 1..=tag::MAX {
        if mask & tag::bit(t) == 0 {
            continue;
        }
        let f = fd(t);
        if f >= 0 {
            fds[n] = f;
            n += 1;
            sent |= tag::bit(t);
        }
    }
    if n == 0 {
        return Ok(sent);
    }
    let mut word = BATCH_TAG.to_ne_bytes();
    #[repr(C, align(8))]
    struct Cmsg([u8; CBUF]);
    let mut cbuf = Cmsg([0; CBUF]);
    // SAFETY: msghdr, the word and the control buffer are locals; CMSG_SPACE of at most
    // MAXFD * 4 bytes fits CBUF. sendmsg reads them only; the descriptors stay the server's.
    unsafe {
        let bytes = (n * 4) as u32;
        let mut iov = libc::iovec {
            iov_base: word.as_mut_ptr().cast(),
            iov_len: 4,
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.0.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(bytes) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(bytes) as _;
        core::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<i32>(), n);
        loop {
            let r = libc::sendmsg(sock, &msg, 0);
            if r == 4 {
                return Ok(sent);
            }
            if r < 0 {
                let e = *errno();
                if e == libc::EINTR {
                    continue;
                }
                return Err(e);
            }
            return Err(libc::EIO);
        }
    }
}

/// What [`recv_with`] read.
#[derive(Debug, PartialEq, Eq)]
pub enum Recv {
    /// `sent` named no descriptor, or every one went to `put`.
    Done,
    /// A patch 0065 push message came first: its descriptor (-1: none); its first word is read,
    /// the rest of it is still in the stream for ntdll's `vmm_push_stash`. Call again after.
    Push(i32),
}

/// Why [`recv_with`] failed (nothing it received is left open).
#[derive(Debug, PartialEq, Eq)]
pub enum RecvError {
    /// The server closed the socket.
    Closed,
    /// Anything but exactly the message `sent` announced.
    Protocol,
}

/// Client, after a one-message reply (`sent` has [`BATCH`]): receives that message from `sock`
/// and hands each descriptor to `put(tag, fd)` in tag order (close-on-exec). The checks: the word
/// is [`BATCH_TAG`], one SCM_RIGHTS with exactly one descriptor per tag `sent` names, no
/// truncated control data (the buffer holds anything a sender can pass; should XNU still
/// truncate, its `cmsg_len` keeps counting what it dropped, so only what fits is read).
pub fn recv_with(sock: i32, sent: u32, put: &mut dyn FnMut(u32, i32)) -> Result<Recv, RecvError> {
    if sent & !(BATCH | TAGS) != 0 {
        return Err(RecvError::Protocol);
    }
    let want = (sent & TAGS).count_ones() as usize;
    if want == 0 {
        return Ok(Recv::Done);
    }
    let mut word = [0u8; 4];
    let mut fds = [-1i32; RCBUF / 4];
    let (mut got, mut rights, mut extra) = (0usize, 0, false);
    #[repr(C, align(8))]
    struct Cmsg([u8; RCBUF]);
    let mut cbuf = Cmsg([0; RCBUF]);
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    let close_all = |fds: &[i32]| {
        for &f in fds {
            // SAFETY: descriptors this call received and nobody else holds.
            unsafe { libc::close(f) };
        }
    };
    // SAFETY: recvmsg into locals; every descriptor in the control data goes to `fds` (or is
    // closed at once when there is no room), and `fds` is handed to `put` or closed.
    let (n, ctrunc) = unsafe {
        let mut iov = libc::iovec {
            iov_base: word.as_mut_ptr().cast(),
            iov_len: 4,
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.0.as_mut_ptr().cast();
        msg.msg_controllen = RCBUF as _;
        let n = loop {
            let n = libc::recvmsg(sock, &mut msg, flags);
            if n < 0 && *errno() == libc::EINTR {
                continue;
            }
            break n;
        };
        if n < 0 {
            let e = *errno();
            return Err(if e == libc::EPIPE || e == libc::ECONNRESET {
                RecvError::Closed
            } else {
                RecvError::Protocol
            });
        }
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                rights += 1;
                let p = libc::CMSG_DATA(c).cast::<i32>();
                let room = (msg.msg_controllen as usize)
                    .saturating_sub(p.cast::<u8>().offset_from(cbuf.0.as_ptr()) as usize);
                let len = ((*c).cmsg_len as usize)
                    .saturating_sub(libc::CMSG_LEN(0) as usize)
                    .min(room);
                for i in 0..len / 4 {
                    let f = p.add(i).read_unaligned();
                    libc::fcntl(f, libc::F_SETFD, libc::FD_CLOEXEC);
                    if got < fds.len() {
                        fds[got] = f;
                        got += 1;
                    } else {
                        libc::close(f);
                        extra = true;
                    }
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        (n as usize, msg.msg_flags & libc::MSG_CTRUNC != 0)
    };
    if n == 0 {
        close_all(&fds[..got]);
        return Err(RecvError::Closed);
    }
    // a stream may split the word; the rest carries no control data
    let mut have = n;
    while have < 4 {
        // SAFETY: reading into the rest of a local buffer.
        let r = unsafe { libc::read(sock, word[have..].as_mut_ptr().cast(), 4 - have) };
        // SAFETY: errno read right after the call.
        if r < 0 && unsafe { *errno() } == libc::EINTR {
            continue;
        }
        if r <= 0 {
            close_all(&fds[..got]);
            return Err(if r == 0 {
                RecvError::Closed
            } else {
                RecvError::Protocol
            });
        }
        have += r as usize;
    }
    let w = u32::from_ne_bytes(word);
    if w == PUSH_TAG {
        // as Wine's receive_one_fd: one descriptor per push message
        let first = if got > 0 { fds[0] } else { -1 };
        close_all(&fds[got.min(1)..got]);
        return Ok(Recv::Push(first));
    }
    if w != BATCH_TAG || ctrunc || extra || rights != 1 || got != want {
        close_all(&fds[..got]);
        return Err(RecvError::Protocol);
    }
    let mut i = 0;
    for t in 1..=tag::MAX {
        if sent & tag::bit(t) != 0 {
            put(t, fds[i]);
            i += 1;
        }
    }
    Ok(Recv::Done)
}

#[cfg(test)]
mod tests;
