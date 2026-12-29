// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! CON4 tests of the switch decision, page rounding, usable descriptors and descriptor passing
//! (Linux: sealed memfds; CON2's and CON3's object tests run in vmmate-nt through its re-export).

use super::*;

std::thread_local! {
    /// [`create`] fails on this thread (the servers' fallback to their files).
    pub static FAIL_CREATE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a [u8]> + 'a {
    move |n: &str| {
        vars.iter()
            .find(|(k, _)| *k == n)
            .map(|(_, v)| v.as_bytes())
    }
}

#[test]
fn the_switch_follows_config_rules_and_kills_name_families() {
    let d = |vars: &[(&str, &str)]| decide(&env(vars));
    assert_eq!(d(&[]), 7, "on by default (all-on)");
    assert_eq!(d(&[("VMMATE_SRV_SHM", "0")]), 0, "the kill switch");
    assert_eq!(d(&[("VMMATE_SRV_SHM", "1")]), 7);
    assert_eq!(d(&[("VMMATE_SRV_SHM", " 1 ")]), 7);
    assert_eq!(d(&[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT", "0")]), 0);
    assert_eq!(d(&[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT", "OFF")]), 0);
    assert_eq!(d(&[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT", "1")]), 7);
    assert_eq!(d(&[("VMMATE_SRV_SHM", "yes")]), 7);
    let off = |v: &str| d(&[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT_OFF", v)]);
    assert_eq!(off("srv_shm_registry"), 1 | Family::User.bit());
    assert_eq!(off("NtClose, srv_shm_user"), 1 | Family::Registry.bit());
    assert_eq!(off("srv_shm_user srv_shm_registry"), 1);
    assert_eq!(off("all"), 1);
    assert_eq!(off("*"), 1);
    assert_eq!(off("srv_shm_handles"), 7);
    assert_eq!(
        off("SRV_SHM_USER"),
        7,
        "names are exact, as VMMATE_NT_OFF's"
    );
}

#[test]
fn objects_round_up_to_whole_pages() {
    assert_eq!(round_up(1), PAGE);
    assert_eq!(round_up(PAGE), PAGE);
    assert_eq!(round_up(PAGE + 1), 2 * PAGE);
    for len in [
        crate::layout::TOTAL_SIZE,
        crate::proto::TOTAL_SIZE,
        crate::user::TOTAL_SIZE,
        crate::user::RW_SIZE,
    ] {
        let r = round_up(len);
        assert!(r >= len && r - len < PAGE && r.is_multiple_of(PAGE));
    }
}

fn pair() -> [i32; 2] {
    let mut sv = [-1; 2];
    // SAFETY: plain socketpair into a local array.
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) };
    assert_eq!(rc, 0);
    sv
}

fn close(fds: &[i32]) {
    for &fd in fds {
        // SAFETY: the test's descriptors.
        unsafe { libc::close(fd) };
    }
}

fn same_object(a: i32, b: i32) -> bool {
    // SAFETY: zeroed stat buffers, plain fstat.
    unsafe {
        let (mut x, mut y): (libc::stat, libc::stat) = (core::mem::zeroed(), core::mem::zeroed());
        libc::fstat(a, &mut x) == 0
            && libc::fstat(b, &mut y) == 0
            && x.st_ino == y.st_ino
            && x.st_dev == y.st_dev
    }
}

#[test]
fn descriptors_travel_with_one_byte_and_arrive_close_on_exec() {
    let _g = crate::srvshm::tests::lock();
    let sv = pair();
    let a = create(PAGE, false).unwrap();
    let b = create(PAGE, true).unwrap();
    assert!(send_with_fds(sv[0], b'R', &[a.fd, b.fd]));
    let mut out = [-1; 4];
    let (byte, n) = recv_with_fds(sv[1], 1000, &mut out).unwrap();
    assert_eq!((byte, n), (b'R', 2));
    assert!(same_object(out[0], a.fd) && same_object(out[1], b.fd));
    for &fd in &out[..2] {
        // SAFETY: plain fcntl.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }
    close(&out[..2]);
    // a plain byte: no descriptor
    assert!(send_with_fds(sv[0], b'S', &[]));
    assert_eq!(recv_with_fds(sv[1], 1000, &mut out), Some((b'S', 0)));
    // more descriptors than the caller takes: the rest are closed, not leaked
    assert!(send_with_fds(sv[0], b'R', &[a.fd, b.fd, a.fd]));
    let mut two = [-1; 2];
    assert_eq!(recv_with_fds(sv[1], 1000, &mut two), Some((b'R', 2)));
    close(&two);
    assert!(!send_with_fds(sv[0], b'R', &[a.fd; 5]), "at most 4");
    // nothing comes: a timeout; the peer goes: the end of the stream
    assert_eq!(recv_with_fds(sv[1], 50, &mut out), None);
    close(&[sv[0]]);
    assert_eq!(recv_with_fds(sv[1], 1000, &mut out), None);
    close(&[sv[1], a.fd, b.fd]);
}

#[test]
fn a_usable_descriptor_is_sealed_long_enough_and_writable_only_when_it_should_be() {
    let _g = crate::srvshm::tests::lock();
    let rw = create(2 * PAGE, false).unwrap();
    let ro = create(2 * PAGE, true).unwrap();
    assert!(usable(rw.fd, 2 * PAGE, true));
    assert!(
        !usable(rw.fd, 2 * PAGE, false),
        "a writable descriptor where a read-only one is due"
    );
    assert!(usable(ro.fd, 2 * PAGE - 1, false));
    assert!(!usable(ro.fd, 2 * PAGE, true));
    assert!(!usable(rw.fd, 3 * PAGE, true), "too short");
    assert!(!usable(-1, 1, true));
    // an unsealed memfd (a file a process could truncate)
    // SAFETY: plain libc calls on the test's descriptor.
    #[cfg(target_os = "linux")]
    unsafe {
        let fd = libc::memfd_create(c"x".as_ptr(), libc::MFD_CLOEXEC);
        assert_eq!(libc::ftruncate(fd, (2 * PAGE) as libc::off_t), 0);
        assert!(!usable(fd, PAGE, true));
        libc::close(fd);
    }
    close(&[rw.fd, ro.fd]);
}
