// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! C2's one message over a real socket pair: what a well-formed server sends arrives whole and in
//! order, a patch 0065 push message read first is handed back intact, and anything else fails
//! with nothing left open.

use super::*;
use crate::shmobj::named_off;

fn pair() -> (i32, i32) {
    let mut s = [0i32; 2];
    assert_eq!(
        // SAFETY: plain socketpair into a local array.
        unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, s.as_mut_ptr()) },
        0
    );
    (s[0], s[1])
}

fn null() -> i32 {
    // SAFETY: plain open of a constant path.
    let f = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert!(f >= 0);
    f
}

fn close(f: i32) {
    // SAFETY: a descriptor the test owns.
    unsafe { libc::close(f) };
}

fn ino(f: i32) -> (u64, u64) {
    // SAFETY: fstat into a local.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: fstat into a local.
    let r = unsafe { libc::fstat(f, &mut st) };
    assert_eq!(r, 0);
    (st.st_dev as u64, st.st_ino as u64)
}

/// A pipe whose write end is the "object": once every copy of it is closed, its read end sees
/// end of file. That shows a failed receive left no descriptor open, without racing other tests
/// for descriptor numbers.
fn pipe() -> (i32, i32) {
    let mut p = [0i32; 2];
    // SAFETY: plain pipe into a local array, then non-blocking reads.
    unsafe {
        assert_eq!(libc::pipe(p.as_mut_ptr()), 0);
        libc::fcntl(p[0], libc::F_SETFL, libc::O_NONBLOCK);
    }
    (p[0], p[1])
}

fn no_writer_left(r: i32) -> bool {
    let mut b = [0u8; 1];
    // SAFETY: a non-blocking read into a local.
    unsafe { libc::read(r, b.as_mut_ptr().cast(), 1) == 0 }
}

fn dup(f: i32) -> i32 {
    // SAFETY: plain dup.
    unsafe { libc::dup(f) }
}

/// A raw message: `data` with one SCM_RIGHTS per entry of `groups`.
fn raw_send(sock: i32, data: &[u8], groups: &[&[i32]]) {
    assert_eq!(try_send(sock, data, groups), data.len() as isize);
}

/// [`raw_send`]'s sendmsg result (XNU refuses some shapes Linux sends, e.g. two SCM_RIGHTS).
fn try_send(sock: i32, data: &[u8], groups: &[&[i32]]) -> isize {
    #[repr(C, align(8))]
    struct Cmsg([u8; 2048]);
    let mut cbuf = Cmsg([0; 2048]);
    // SAFETY: locals sized for the test's groups.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut _,
            iov_len: data.len(),
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        let mut total = 0usize;
        for g in groups {
            total += libc::CMSG_SPACE((g.len() * 4) as u32) as usize;
        }
        if total > 0 {
            msg.msg_control = cbuf.0.as_mut_ptr().cast();
            msg.msg_controllen = total as _;
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            for g in groups {
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN((g.len() * 4) as u32) as _;
                core::ptr::copy_nonoverlapping(
                    g.as_ptr(),
                    libc::CMSG_DATA(c).cast::<i32>(),
                    g.len(),
                );
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        libc::sendmsg(sock, &msg, 0)
    }
}

fn pending(sock: i32) -> isize {
    let mut b = [0u8; 64];
    // SAFETY: a non-blocking peek into a local.
    unsafe {
        libc::recv(
            sock,
            b.as_mut_ptr().cast(),
            b.len(),
            libc::MSG_DONTWAIT | libc::MSG_PEEK,
        )
    }
}

#[test]
fn every_object_in_one_message() {
    let (s, c) = pair();
    let objs: Vec<i32> = (0..tag::MAX).map(|_| null()).collect();
    let fd = |t: u32| objs[(t - 1) as usize];
    let sent = send_with(s, TAGS | BATCH, &fd).unwrap();
    assert_eq!(sent, TAGS | BATCH);
    let mut got = Vec::new();
    assert_eq!(
        recv_with(c, sent, &mut |t, f| got.push((t, f))),
        Ok(Recv::Done)
    );
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        (1..=tag::MAX).collect::<Vec<_>>()
    );
    for &(t, f) in &got {
        assert_eq!(ino(f), ino(fd(t)));
        assert_ne!(
            // SAFETY: fcntl on a received descriptor.
            unsafe { libc::fcntl(f, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        close(f);
    }
    assert!(pending(c) < 0, "one message, all read");
    objs.into_iter().chain([s, c]).for_each(close);
}

#[test]
fn only_objects_that_exist_and_none_at_all() {
    let (s, c) = pair();
    let a = null();
    let fd = |t: u32| {
        if t == tag::HANDLES || t == tag::SRV_WORDS {
            a
        } else {
            -1
        }
    };
    let mask = tag::bit(tag::HANDLES) | tag::bit(tag::REGISTRY) | tag::bit(tag::SRV_WORDS) | BATCH;
    let sent = send_with(s, mask, &fd).unwrap();
    assert_eq!(
        sent,
        BATCH | tag::bit(tag::HANDLES) | tag::bit(tag::SRV_WORDS)
    );
    let mut got = Vec::new();
    assert_eq!(
        recv_with(c, sent, &mut |t, f| {
            got.push(t);
            close(f)
        }),
        Ok(Recv::Done)
    );
    assert_eq!(got, vec![3, 12]);

    // nothing exists: nothing is sent, nothing is read
    let sent = send_with(s, mask, &|_| -1).unwrap();
    assert_eq!(sent, BATCH);
    assert!(pending(c) < 0);
    assert_eq!(
        recv_with(c, sent, &mut |_, _| panic!("no descriptor")),
        Ok(Recv::Done)
    );
    [a, s, c].into_iter().for_each(close);
}

#[test]
fn a_push_message_read_first_is_handed_back() {
    let (s, c) = pair();
    let pushed = null();
    let mut push = PUSH_TAG.to_ne_bytes().to_vec();
    push.extend_from_slice(b"rest-of-push");
    raw_send(s, &push, &[&[pushed]]);
    let obj = null();
    let sent = send_with(s, tag::bit(tag::VIEWS) | BATCH, &|_| obj).unwrap();
    let mut got = Vec::new();
    let Ok(Recv::Push(f)) = recv_with(c, sent, &mut |t, f| got.push((t, f))) else {
        panic!("push first")
    };
    assert_eq!(ino(f), ino(pushed));
    let mut rest = [0u8; 12];
    // SAFETY: reading into a local.
    assert_eq!(unsafe { libc::read(c, rest.as_mut_ptr().cast(), 12) }, 12);
    assert_eq!(&rest, b"rest-of-push");
    assert_eq!(
        recv_with(c, sent, &mut |t, f| got.push((t, f))),
        Ok(Recv::Done)
    );
    assert_eq!(got.len(), 1);
    assert_eq!(ino(got[0].1), ino(obj));
    [f, got[0].1, pushed, obj, s, c].into_iter().for_each(close);
}

#[test]
fn a_split_word_still_arrives() {
    let (s, c) = pair();
    let a = null();
    let w = BATCH_TAG.to_ne_bytes();
    raw_send(s, &w[..2], &[&[a]]);
    raw_send(s, &w[2..], &[]);
    let mut got = 0;
    assert_eq!(
        recv_with(c, BATCH | tag::bit(tag::BELL), &mut |_, f| {
            got += 1;
            close(f)
        }),
        Ok(Recv::Done)
    );
    assert_eq!(got, 1);
    [a, s, c].into_iter().for_each(close);
}

#[test]
fn anything_else_fails_and_leaves_nothing_open() {
    let three = BATCH | tag::bit(1) | tag::bit(2) | tag::bit(3);
    let w = BATCH_TAG.to_ne_bytes();
    let cases: [(&str, [u8; 4], &[usize]); 6] = [
        ("wrong word", (FD_TAG | 1).to_ne_bytes(), &[3]),
        ("one short", w, &[2]),
        ("one extra", w, &[4]),
        ("two SCM_RIGHTS", w, &[2, 1]),
        ("many more than announced", w, &[70]),
        ("no descriptor", w, &[]),
    ];
    for (what, data, groups) in cases {
        // Linux delivers the two as one SCM_RIGHTS with all three descriptors, which is valid
        if cfg!(target_os = "linux") && what == "two SCM_RIGHTS" {
            continue;
        }
        let (r, wr) = pipe();
        let copies: Vec<Vec<i32>> = groups
            .iter()
            .map(|&n| (0..n).map(|_| dup(wr)).collect())
            .collect();
        let slices: Vec<&[i32]> = copies.iter().map(|g| &g[..]).collect();
        let (s, c) = pair();
        let sent = try_send(s, &data, &slices);
        copies.iter().flatten().copied().chain([wr]).for_each(close);
        if sent != data.len() as isize {
            // this kernel cannot even send that shape, so no server can
            assert!(sent < 0, "{what}: partial send");
            [s, c, r].into_iter().for_each(close);
            continue;
        }
        assert_eq!(
            recv_with(c, three, &mut |_, _| panic!("{what}: put")),
            Err(RecvError::Protocol),
            "{what}"
        );
        [s, c].into_iter().for_each(close);
        assert!(
            no_writer_left(r),
            "{what}: a received descriptor was left open"
        );
        close(r);
    }
    // a bit past the tags: refused before reading
    let (s, c) = pair();
    assert_eq!(
        recv_with(c, BATCH | (1 << 20), &mut |_, _| {}),
        Err(RecvError::Protocol)
    );
    // the server went away
    close(s);
    assert_eq!(recv_with(c, three, &mut |_, _| {}), Err(RecvError::Closed));
    close(c);
}

#[test]
fn a_gone_client_is_epipe() {
    let (s, c) = pair();
    close(c);
    let a = null();
    // SAFETY: the test process must not die of SIGPIPE (the wineserver ignores it too).
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    assert_eq!(send_with(s, BATCH | tag::bit(1), &|_| a), Err(libc::EPIPE));
    [a, s].into_iter().for_each(close);
}

#[test]
fn switch_and_machine() {
    assert!(named_off(b"srv_shm_batch", b"srv_shm_batch"));
    assert!(named_off(b"srv_shm_user, srv_shm_batch", b"srv_shm_batch"));
    assert!(named_off(b"all", b"srv_shm_batch"));
    assert!(!named_off(b"srv_shm_user", b"srv_shm_batch"));
    assert!(!named_off(b"", b"srv_shm_batch"));
    set_on_for_tests(Some(false));
    assert!(!on());
    set_on_for_tests(Some(true));
    assert!(on());
    set_on_for_tests(None);

    note_machine(tag::bit(3), 0x14c);
    assert_eq!(server_machine(), 0, "an old reply reports no machine");
    note_machine(BATCH, 0x14c);
    assert_eq!(server_machine(), 0x14c);
}
