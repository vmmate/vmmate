// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Urgent (out-of-band) TCP data for the wineserver's socket polls (engine patch 0113 ("winsock")).
//!
//! Wine learns of urgent data from `POLLPRI`. Darwin's `poll()` never reports it: with an urgent
//! byte waiting (not inline), `poll(POLLIN | POLLPRI | POLLRDBAND)` returns no events at all
//! (host test below), so `WSAPoll`'s `POLLRDBAND`, `select`'s except set and `FD_OOB` never
//! fired. The wineserver's kqueue loop now watches `EVFILT_EXCEPT`/`NOTE_OOB` (which does fire;
//! [`vmm_sock_except_event`]), and where it asks `poll()` for one socket's state it asks
//! [`vmm_sock_pollpri`] too. Darwin keeps the mark after the byte was read, so the server tells
//! [`vmm_sock_oob_taken`] when it lets a `recv(MSG_OOB)` through.

#[cfg(target_os = "macos")]
use core::sync::atomic::AtomicI32;
use core::sync::atomic::{AtomicU64, Ordering};

const POLLPRI: i32 = 0x2;
// <sys/event.h> (not in the libc crate for Darwin)
#[cfg(target_os = "macos")]
const EVFILT_EXCEPT: i16 = -15;
const NOTE_OOB: u32 = 0x2;
#[cfg(target_os = "macos")]
use libc::EV_EOF;
/// Darwin's `EV_EOF`: the wineserver hands [`vmm_sock_except_event`] Darwin kevent flags. The Linux
/// test host (crate::host) has no kqueue; its [`mark_pending`] asks `poll()`, which reports
/// `POLLPRI` there.
#[cfg(not(target_os = "macos"))]
const EV_EOF: u16 = 0x8000;

#[cfg(target_os = "macos")]
/// The wineserver's probe kqueue (made on first use, kept). Only the wineserver probes, from its
/// one thread; host tests serialise on a test lock.
static PROBE_KQ: AtomicI32 = AtomicI32::new(-1);

#[cfg(target_os = "macos")]
fn probe_kq() -> i32 {
    let kq = PROBE_KQ.load(Ordering::Acquire);
    if kq >= 0 {
        return kq;
    }
    // SAFETY: kqueue() takes no arguments.
    let new = unsafe { libc::kqueue() };
    if new < 0 {
        return -1;
    }
    match PROBE_KQ.compare_exchange(-1, new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => new,
        Err(cur) => {
            // SAFETY: `new` is the kqueue this call created and lost the race to publish; nobody
            // else has it.
            unsafe { libc::close(new) };
            cur
        }
    }
}

/// Descriptors whose urgent byte the program has taken (`recv(MSG_OOB)` let through by the
/// server) while Darwin still reports the mark: Darwin's `NOTE_OOB` stays on until the reader
/// passes the urgent mark, also after the byte was read (Linux and Windows stop at the read).
/// One bit per descriptor below [`TAKEN_FDS`]; others are not tracked (reported as Darwin does).
/// A bit is forgotten once Darwin reports no mark (a probe, or an event without `NOTE_OOB`), so a
/// closed socket's bit on a reused descriptor lasts until that socket's first data without a mark.
/// Not covered: a new urgent byte that arrives before the reader passed the old mark is
/// indistinguishable from the old one there and stays hidden until the mark clears.
const TAKEN_FDS: usize = 65536;
static TAKEN: [AtomicU64; TAKEN_FDS / 64] = [const { AtomicU64::new(0) }; TAKEN_FDS / 64];

fn taken(fd: i32) -> bool {
    let i = fd as usize;
    i < TAKEN_FDS && TAKEN[i / 64].load(Ordering::Relaxed) & (1 << (i % 64)) != 0
}

fn set_taken(fd: i32, on: bool) {
    let i = fd as usize;
    if fd < 0 || i >= TAKEN_FDS {
        return;
    }
    if on {
        TAKEN[i / 64].fetch_or(1 << (i % 64), Ordering::Relaxed);
    } else {
        TAKEN[i / 64].fetch_and(!(1 << (i % 64)), Ordering::Relaxed);
    }
}

/// An `EVFILT_EXCEPT` event announces urgent data: fflags exactly `NOTE_OOB` and no end of file.
/// The filter also fires for ordinary data (fflags 0, data = byte count) and, with `EV_EOF`, carries
/// the socket error in fflags (a reset: 54, `ECONNRESET`).
pub fn is_urgent(flags: u16, fflags: u32) -> bool {
    fflags == NOTE_OOB && flags & EV_EOF == 0
}

/// Darwin reports an urgent mark on `fd` (see [`is_urgent`]). `poll()` cannot tell, and a
/// `recv(MSG_OOB | MSG_PEEK)` loses the byte (the next peek and the real read get `EINVAL`), so
/// this adds a one-shot `EVFILT_EXCEPT`/`NOTE_OOB` filter to the probe kqueue: it is active at
/// once when the socket has data, and is deleted again when it did not fire.
#[cfg(target_os = "macos")]
pub fn mark_pending(fd: i32) -> bool {
    let kq = probe_kq();
    if kq < 0 || fd < 0 {
        return false;
    }
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: libc::kevent is plain C data; all-zero is a valid value.
    let mut ch: libc::kevent = unsafe { core::mem::zeroed() };
    ch.ident = fd as usize;
    ch.filter = EVFILT_EXCEPT;
    ch.flags = libc::EV_ADD | libc::EV_ONESHOT;
    ch.fflags = NOTE_OOB;
    // SAFETY: an array of plain C kevent structs; all-zero is a valid value.
    let mut evs: [libc::kevent; 4] = unsafe { core::mem::zeroed() };
    // SAFETY: one change from the live local `ch`, at most 4 events into the live [kevent; 4]
    // `evs`, `zero` a live timespec.
    let n = unsafe { libc::kevent(kq, &ch, 1, evs.as_mut_ptr(), 4, &zero) };
    let mut fired = None;
    for e in evs.iter().take(n.max(0) as usize) {
        if e.ident == fd as usize && e.filter == EVFILT_EXCEPT {
            fired = Some(*e);
        }
    }
    match fired {
        Some(e) if e.flags & libc::EV_ERROR != 0 => false, // not added (not a socket)
        Some(e) => is_urgent(e.flags, e.fflags),           // one-shot: already gone
        None => {
            ch.flags = libc::EV_DELETE;
            ch.fflags = 0;
            // SAFETY: one change from the live local `ch`, no event list (null with nevents 0).
            unsafe { libc::kevent(kq, &ch, 1, core::ptr::null_mut(), 0, &zero) };
            false
        }
    }
}

/// The Linux test host: `poll()` reports `POLLPRI` while an urgent byte waits, and stops once it
/// was read.
#[cfg(target_os = "linux")]
pub fn mark_pending(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let mut p = libc::pollfd {
        fd,
        events: POLLPRI as i16,
        revents: 0,
    };
    // SAFETY: one live pollfd, no wait.
    (unsafe { libc::poll(&mut p, 1, 0) }) == 1 && p.revents as i32 & POLLPRI != 0
}

/// Urgent data waits for the program on `fd`: Darwin reports the mark and the byte was not taken.
/// When the mark is gone, a taken byte is forgotten.
pub fn oob_pending(fd: i32) -> bool {
    if !mark_pending(fd) {
        set_taken(fd, false);
        return false;
    }
    !taken(fd)
}

/// `revents` from `poll()` on `fd` asked for `events`, with `POLLPRI` added when it was asked
/// and urgent data waits ([`oob_pending`]).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sock_pollpri(fd: i32, events: i32, revents: i32) -> i32 {
    if fd < 0 || events & POLLPRI == 0 || revents & POLLPRI != 0 {
        return revents;
    }
    if oob_pending(fd) {
        revents | POLLPRI
    } else {
        revents
    }
}

/// The wineserver's kqueue loop got an `EVFILT_EXCEPT` event for `fd`: 1 when it means urgent data
/// for the program (`POLLPRI`). An event without the mark forgets a taken byte.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sock_except_event(fd: i32, flags: u32, fflags: u32) -> i32 {
    if !is_urgent(flags as u16, fflags) {
        if fflags & NOTE_OOB == 0 {
            set_taken(fd, false);
        }
        return 0;
    }
    !taken(fd) as i32
}

/// The wineserver let a `recv(MSG_OOB)` on `fd` go ahead (`taken` 1; recorded only while a mark is
/// pending), or `fd`'s socket is gone (0).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sock_oob_taken(fd: i32, taken: i32) {
    // only while Darwin reports a mark: a bit set without one would hide the next urgent byte
    set_taken(fd, taken != 0 && mark_pending(fd));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe kqueue is the (single-threaded) wineserver's: one test at a time.
    pub(super) static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pair() -> (i32, i32, i32) {
        // SAFETY: test-local socket calls: every pointer is to a live local of the size passed.
        unsafe {
            let l = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            let mut a: libc::sockaddr_in = core::mem::zeroed();
            a.sin_family = libc::AF_INET as _;
            a.sin_addr.s_addr = u32::to_be(0x7f00_0001);
            let mut al = core::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            assert_eq!(
                libc::bind(l, (&a as *const libc::sockaddr_in).cast(), al),
                0
            );
            assert_eq!(libc::listen(l, 1), 0);
            assert_eq!(
                libc::getsockname(l, (&mut a as *mut libc::sockaddr_in).cast(), &mut al),
                0
            );
            let c = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert_eq!(
                libc::connect(c, (&a as *const libc::sockaddr_in).cast(), al),
                0
            );
            let s = libc::accept(l, core::ptr::null_mut(), core::ptr::null_mut());
            assert!(s >= 0);
            (l, c, s)
        }
    }

    fn wait_oob(s: i32) -> bool {
        for _ in 0..200 {
            if oob_pending(s) {
                return true;
            }
            // SAFETY: usleep has no memory preconditions.
            unsafe { libc::usleep(5000) };
        }
        false
    }

    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "Darwin's poll() hides urgent data; Linux reports POLLPRI: Mac only"
    )]
    fn urgent_byte() {
        let _g = serial();
        let (l, c, s) = pair();
        assert_eq!(vmm_sock_pollpri(s, POLLPRI | 1, 0), 0);
        // ordinary data is not urgent (Darwin's EVFILT_EXCEPT fires for it with fflags 0)
        // SAFETY: sends 4 bytes from a 4-byte static literal.
        unsafe { assert_eq!(libc::send(c, b"data".as_ptr().cast(), 4, 0), 4) };
        // SAFETY: usleep has no memory preconditions.
        unsafe { libc::usleep(50_000) };
        assert_eq!(vmm_sock_pollpri(s, POLLPRI | 1, 1), 1);
        let mut d = [0u8; 4];
        // SAFETY: reads at most 4 bytes into the live 4-byte local `d`.
        unsafe { assert_eq!(libc::recv(s, d.as_mut_ptr().cast(), 4, 0), 4) };
        // SAFETY: sends 1 byte from a 1-byte static literal.
        unsafe { assert_eq!(libc::send(c, b"A".as_ptr().cast(), 1, libc::MSG_OOB), 1) };
        assert!(wait_oob(s));
        // what Darwin's poll says (nothing), and what the server now hears
        let mut p = libc::pollfd {
            fd: s,
            events: libc::POLLIN | libc::POLLPRI,
            revents: 0,
        };
        // SAFETY: `p` is one live local pollfd and nfds is 1.
        unsafe { libc::poll(&mut p, 1, 0) };
        assert_eq!(p.revents as i32 & POLLPRI, 0);
        assert_eq!(
            vmm_sock_pollpri(s, (libc::POLLIN | libc::POLLPRI) as i32, p.revents as i32) & POLLPRI,
            POLLPRI
        );
        // not asked for: unchanged
        assert_eq!(vmm_sock_pollpri(s, libc::POLLIN as i32, 0), 0);
        // asking does not lose the byte
        let mut b = 0u8;
        // SAFETY: reads at most 1 byte into the live local `b`.
        unsafe {
            assert_eq!(
                libc::recv(s, (&mut b as *mut u8).cast(), 1, libc::MSG_OOB),
                1
            )
        };
        assert_eq!(b, b'A');
        // read: no longer pending
        assert_eq!(vmm_sock_pollpri(s, POLLPRI, 0), 0);
        // SAFETY: closes the test's own sockets, not used afterwards.
        unsafe {
            libc::close(c);
            libc::close(s);
            libc::close(l);
        }
    }

    #[test]
    fn reset_is_not_urgent() {
        let _g = serial();
        let (l, c, s) = pair();
        let lg = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: `lg` is a live linger of the size passed; closes the test's own client socket.
        unsafe {
            libc::setsockopt(
                c,
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&lg as *const libc::linger).cast(),
                8,
            );
            libc::close(c);
            libc::usleep(50_000);
        }
        assert_eq!(vmm_sock_pollpri(s, POLLPRI, 0), 0);
        // SAFETY: closes the test's own sockets, not used afterwards.
        unsafe {
            libc::close(s);
            libc::close(l);
        }
    }

    #[test]
    fn not_a_socket() {
        let _g = serial();
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a live [i32; 2], the array pipe() fills.
        unsafe { assert_eq!(libc::pipe(fds.as_mut_ptr()), 0) };
        assert_eq!(vmm_sock_pollpri(fds[0], POLLPRI, 0), 0);
        // SAFETY: closes the test's own pipe ends, not used afterwards.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "Darwin keeps the urgent mark after the read: Mac only"
    )]
    fn taken_byte_is_hidden_until_the_mark_is_passed() {
        let _g = serial();
        let (l, c, s) = pair();
        // SAFETY: sends from static literals of the lengths passed.
        unsafe {
            assert_eq!(libc::send(c, b"ab".as_ptr().cast(), 2, 0), 2);
            assert_eq!(libc::send(c, b"U".as_ptr().cast(), 1, libc::MSG_OOB), 1);
            assert_eq!(libc::send(c, b"cd".as_ptr().cast(), 2, 0), 2);
        }
        assert!(wait_oob(s));
        // the server lets the OOB read through, the program reads the byte
        vmm_sock_oob_taken(s, 1);
        let mut b = [0u8; 8];
        // SAFETY: reads at most 1 byte into the live 8-byte local `b`.
        unsafe { assert_eq!(libc::recv(s, b.as_mut_ptr().cast(), 1, libc::MSG_OOB), 1) };
        // Darwin still reports the mark; the program does not see urgent data any more
        assert!(mark_pending(s));
        assert_eq!(vmm_sock_pollpri(s, POLLPRI, 0), 0);
        assert_eq!(vmm_sock_except_event(s, 0, NOTE_OOB), 0);
        // read past the mark: the mark goes and the taken bit with it ("cd" may still be in
        // flight on a loaded host, so keep reading for a bounded time)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while mark_pending(s) && std::time::Instant::now() < deadline {
            // SAFETY: reads at most 8 bytes into the live 8-byte local `b`.
            unsafe { libc::recv(s, b.as_mut_ptr().cast(), 8, libc::MSG_DONTWAIT) };
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!mark_pending(s));
        assert_eq!(vmm_sock_pollpri(s, POLLPRI, 0), 0);
        assert!(!taken(s));
        // a new urgent byte is seen again
        // SAFETY: sends 1 byte from a 1-byte static literal.
        unsafe { assert_eq!(libc::send(c, b"V".as_ptr().cast(), 1, libc::MSG_OOB), 1) };
        assert!(wait_oob(s));
        // SAFETY: closes the test's own sockets, not used afterwards.
        unsafe {
            libc::close(c);
            libc::close(s);
            libc::close(l);
        }
    }

    #[test]
    fn except_events() {
        let _g = serial();
        vmm_sock_oob_taken(-1, 1); // ignored
        assert_eq!(vmm_sock_except_event(70_000, 0, NOTE_OOB), 1); // untracked descriptor
        assert_eq!(vmm_sock_except_event(5, 0, 0), 0); // ordinary data
        assert_eq!(vmm_sock_except_event(5, EV_EOF as u32, 54), 0); // reset
        assert_eq!(vmm_sock_except_event(5, EV_EOF as u32, NOTE_OOB), 0); // error 2 at EOF
        set_taken(5, true);
        assert_eq!(vmm_sock_except_event(5, 0, NOTE_OOB), 0);
        assert_eq!(vmm_sock_except_event(5, 0, 0), 0);
        assert!(!taken(5));
        assert_eq!(vmm_sock_except_event(5, 0, NOTE_OOB), 1);
    }
}
