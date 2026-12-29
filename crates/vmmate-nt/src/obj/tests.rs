// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The writer and a client on one in-memory mirror: a model of the server's handle table
//! (lowest free index, generations, in-place changes, closes from outside) against the
//! client's queued closes and descriptor cache. The statics are process-wide, so every test
//! takes LOCK and starts from a fresh mirror.

use super::TEST_LOCK as LOCK;
use super::layout::*;
use super::words::{W_DEBUG_SEEN, W_TOKEN_EPOCH, W_TOKEN_IMP};
use super::*;

pub(super) struct Env {
    _buf: Vec<u64>,
    _wbuf: Vec<u64>,
    pub(super) v: View,
    /// the server's words (crate::obj::words): here one buffer the server writes and the client
    /// reads; in an engine the client's mapping of it is read-only
    pub(super) w: View,
}

fn env() -> Env {
    env_with(FEAT_PUSH_FD | FEAT_CLOSE_QUEUE)
}

/// A fresh mirror announcing `features` (TOK1's tests add FEAT_TOKEN_EPOCH).
pub(super) fn env_with(features: u32) -> Env {
    let mut buf = vec![0u64; TOTAL_SIZE / 8];
    let v = View {
        base: buf.as_mut_ptr().cast(),
        len: TOTAL_SIZE,
    };
    let mut wbuf = vec![0u64; words::SIZE / 8];
    let w = View {
        base: wbuf.as_mut_ptr().cast(),
        len: words::SIZE,
    };
    writer::attach(v);
    writer::reset_token_counters_for_tests();
    writer::set_token_fast_for_tests(Some(true));
    words::server_attach(w, 0x1234);
    writer::publish_words();
    writer::format(&v, 0x1234, 1, features);
    mirror::detach();
    set_features_for_tests(0, -1);
    slots::reset_for_tests();
    Env {
        _buf: buf,
        _wbuf: wbuf,
        v,
        w,
    }
}

/// The server's table for one process, as Wine's: lowest free index.
pub(super) struct Proc {
    pid: u32,
    pub(super) region: usize,
    /// (object, access, type, flags) per index
    entries: Vec<Option<(u64, u32, u8, u8)>>,
    pub(super) closed: Vec<usize>,
}

impl Proc {
    pub(super) fn new(pid: u32) -> Proc {
        let region = writer::proc_new(pid).expect("a region");
        Proc {
            pid,
            region,
            entries: Vec::new(),
            closed: Vec::new(),
        }
    }

    pub(super) fn alloc(&mut self, obj: u64, access: u32, ty: u8, flags: u8) -> u32 {
        let i = self
            .entries
            .iter()
            .position(|e| e.is_none())
            .unwrap_or_else(|| {
                self.entries.push(None);
                self.entries.len() - 1
            });
        self.entries[i] = Some((obj, access, ty, flags));
        writer::set(self.region, i, access, obj, ty, flags, true);
        ((i + 1) << 2) as u32
    }

    pub(super) fn close(&mut self, handle: u32) -> u32 {
        let i = index_of(handle).unwrap();
        match self.entries.get(i).copied().flatten() {
            None => STATUS_INVALID_HANDLE,
            Some((_, access, _, _)) if access & ACCESS_PROTECT != 0 => 0xc000_0235,
            Some(_) => {
                self.entries[i] = None;
                writer::clear(self.region, i);
                self.closed.push(i);
                0
            }
        }
    }

    pub(super) fn change(&mut self, handle: u32, access: u32, flags: u8) {
        let i = index_of(handle).unwrap();
        let e = self.entries[i].as_mut().unwrap();
        e.1 = access;
        e.3 = flags;
        writer::set(self.region, i, access, e.0, e.2, flags, false);
    }

    /// What the server does before every request and on the doorbell.
    pub(super) fn drain(&mut self) -> usize {
        let mut n = 0;
        if writer::drain_begin() {
            while let Some((r, i)) = writer::take() {
                assert_eq!(r, self.region);
                assert_eq!(self.close(((i + 1) << 2) as u32), 0, "a queued close fails");
                n += 1;
            }
        }
        n
    }
}

pub(super) fn client(e: &Env, p: &Proc) {
    let (region, features) = mirror::validate(&e.v, 0x1234, p.pid).expect("own region");
    assert_eq!(region, p.region);
    mirror::attach(e.v, region, features, p.pid);
    assert!(words::client_attach(e.w, 0x1234), "the server's words");
    let cfg = crate::config::Config::default();
    set_features_for_tests(decide(&cfg, features, true), -1);
}

fn close(h: u32) -> Option<i32> {
    let mut fd = -2;
    // SAFETY: `fd` is a live i32, the out pointer vmm_nt_close writes.
    (unsafe { vmm_nt_close(h, &mut fd) } == 1).then_some(fd)
}

const DEFER: u8 = F_DEFER | F_FD;

#[test]
fn features_from_switches() {
    use crate::config::Config;
    let all = FEAT_PUSH_FD | FEAT_CLOSE_QUEUE;
    let d = Config::default();
    assert_eq!(
        decide(&d, all, true),
        OBJ_CACHE | OBJ_MIRROR | OBJ_PUSH | OBJ_CLOSE
    );
    assert_eq!(
        decide(&d, 0, true),
        OBJ_CACHE,
        "no mirror: Wine's cache semantics only"
    );
    assert_eq!(
        decide(&d, all, false),
        OBJ_CACHE | OBJ_MIRROR | OBJ_PUSH,
        "no doorbell"
    );
    let cfg = |vars: &'static [(&'static str, &'static str)]| {
        Config::from_env(&|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.as_bytes()))
    };
    assert_eq!(decide(&cfg(&[("VMMATE_NT", "0")]), all, true), 0);
    assert_eq!(decide(&cfg(&[("VMMATE_NT_OBJ", "0")]), all, true), 0);
    assert_eq!(
        decide(&cfg(&[("VMMATE_NT_OFF", "get_handle_fd")]), all, true),
        0
    );
    assert_eq!(
        decide(&cfg(&[("VMMATE_NT_OFF", "NtClose")]), all, true),
        OBJ_CACHE | OBJ_MIRROR | OBJ_PUSH
    );
    assert_eq!(
        decide(&cfg(&[("VMMATE_NT_OFF", "push_fd")]), all, true),
        OBJ_CACHE | OBJ_MIRROR | OBJ_CLOSE
    );
    assert_eq!(
        decide(&cfg(&[("VMMATE_NT_VERIFY", "OBJ")]), all, true),
        OBJ_CACHE | OBJ_MIRROR | OBJ_PUSH | OBJ_VERIFY,
        "verify queues nothing"
    );
    assert_eq!(
        decide(
            &cfg(&[("VMMATE_NT_ONLY", "NtQueryPerformanceCounter")]),
            all,
            true
        ),
        0
    );
}

#[test]
fn k3_local_handles_are_never_ours() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let p = Proc::new(0x70);
    client(&e, &p);
    for h in [
        crate::sync::HBASE as u32 + 4,
        crate::sync::HBASE as u32 + 0x400,
    ] {
        assert!(crate::sync::is_local(h as u64));
        assert_eq!(index_of(h), None);
        assert_eq!(close(h), None);
        assert_eq!(vmm_nt_handle_gen(h), 0);
        assert_eq!(vmm_nt_fd_add(h, 1, 0, 1, 1, 0), 0);
        assert_eq!(vmm_nt_fd_remove(h), -1);
        assert!(live(h).is_none());
    }
}

#[test]
fn regions_directory_and_reuse() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let a = Proc::new(0x20);
    let b = Proc::new(0x24);
    assert_ne!(a.region, b.region);
    assert_eq!(mirror::validate(&e.v, 0x1234, 0x24).unwrap().0, b.region);
    assert!(
        mirror::validate(&e.v, 0x9999, 0x24).is_none(),
        "another server's mirror"
    );
    assert!(
        mirror::validate(&e.v, 0x1234, 0x28).is_none(),
        "unknown pid"
    );
    writer::proc_gone(a.region, 0x20);
    assert!(mirror::validate(&e.v, 0x1234, 0x20).is_none());
    // a freed region is reused last (round robin), and a reused pid gets the new region
    let c = Proc::new(0x20);
    assert_ne!(c.region, a.region);
    assert_eq!(mirror::validate(&e.v, 0x1234, 0x20).unwrap().0, c.region);
    // all regions in use: the next process runs without a mirror
    let mut n = 0;
    while writer::proc_new(0x1000 + n * 4).is_some() {
        n += 1;
    }
    assert_eq!(n as usize, REGIONS - 2);
}

#[test]
fn queued_close_is_applied_once_by_generation() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x40);
    client(&e, &p);
    let h = p.alloc(0xabc0, 0x12019f, ty::FILE, DEFER);
    // a cached descriptor for it
    // SAFETY: a NUL-terminated C string literal path.
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    let hgen = vmm_nt_handle_gen(h);
    assert_eq!(hgen, 1);
    assert_eq!(vmm_nt_fd_add(h, hgen, fd, 1, 3, 0x20), 1);
    let mut got = -1;
    assert_eq!(
        // SAFETY: `got` is a live i32; the other out pointers are null, which vmm_nt_fd_get allows.
        unsafe {
            vmm_nt_fd_get(
                h,
                &mut got,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    assert_eq!(got, fd);
    // the close is queued and hands the descriptor back
    assert_eq!(close(h), Some(fd));
    // SAFETY: the queued close handed the descriptor back to this test, which owns it now.
    unsafe { libc::close(fd) };
    assert_eq!(
        // SAFETY: `got` is a live i32; the other out pointers are null, which vmm_nt_fd_get allows.
        unsafe {
            vmm_nt_fd_get(
                h,
                &mut got,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        STATUS_INVALID_HANDLE,
        "closed: not cached"
    );
    // a second close of the same value goes to the server (which drains, then fails it)
    assert_eq!(close(h), None);
    assert_eq!(p.drain(), 1);
    assert_eq!(p.close(h), STATUS_INVALID_HANDLE);
    assert_eq!(p.closed, vec![0]);
    // the value is reused with a new generation: closable again
    let h2 = p.alloc(0xdef0, 0x120089, ty::FILE, DEFER);
    assert_eq!(h2, h);
    assert_eq!(vmm_nt_handle_gen(h2), 2);
    assert_eq!(close(h2), Some(-1));
    assert_eq!(p.drain(), 1);
    assert_eq!(p.drain(), 0, "nothing pending");
}

#[test]
fn not_queued_when_the_server_must_decide() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x44);
    client(&e, &p);
    let pipe = p.alloc(1, 0x12019f, ty::PIPE, 0);
    let protected = p.alloc(2, 0x1f0003 | ACCESS_PROTECT, ty::EVENT, F_DEFER);
    let event = p.alloc(3, 0x1f0003, ty::EVENT, F_DEFER);
    assert_eq!(close(pipe), None);
    assert_eq!(close(protected), None);
    assert_eq!(close(0x9000), None, "not a live handle");
    assert_eq!(
        close(((REGION_ENTRIES + 1) << 2) as u32),
        None,
        "beyond the mirror"
    );
    assert_eq!(close(0x544a4def ^ 4), None, "a global handle");
    // flags change in place: the generation stays and the queued close still applies
    assert_eq!(close(event), Some(-1));
    p.change(event, 0x1f0003, 0);
    assert_eq!(p.drain(), 1);
    // no OBJ_CLOSE (VMMATE_NT_OFF=NtClose, verify): nothing is queued
    let ev2 = p.alloc(4, 0x1f0003, ty::EVENT, F_DEFER);
    set_features_for_tests(OBJ_CACHE | OBJ_MIRROR | OBJ_VERIFY, -1);
    assert_eq!(close(ev2), None);
    assert_eq!(vmm_nt_close_predict(ev2), 1);
    assert_eq!(vmm_nt_close_predict(pipe), 0);
}

#[test]
fn stale_and_forged_queue_slots_close_nothing() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x48);
    client(&e, &p);
    let h = p.alloc(7, 0x1f0003, ty::EVENT, F_DEFER);
    // queued, then the handle is closed by someone else and the index reused before the drain
    assert_eq!(close(h), Some(-1));
    // (the server applies queued closes before any request, so this happens only from
    // outside a request: simulate it directly)
    let i = index_of(h).unwrap();
    p.entries[i] = None;
    writer::clear(p.region, i);
    let h2 = p.alloc(8, 0x1f0003, ty::EVENT, F_DEFER);
    assert_eq!(h2, h);
    assert_eq!(p.drain(), 0, "the new handle survives");
    assert!(p.entries[i].is_some());
    // forged slots: wrong generation, index out of range, an empty index
    let q = View::queue(p.region);
    e.v.a64(q + 8)
        .unwrap()
        .store(((i as u64 + 1) << 32) | 99, Ordering::Relaxed);
    e.v.a64(q + 16)
        .unwrap()
        .store(((REGION_ENTRIES as u64 + 5) << 32) | 1, Ordering::Relaxed);
    e.v.a64(q + 24)
        .unwrap()
        .store((500u64 << 32) | 1, Ordering::Relaxed);
    e.v.a64(H_DIRTY)
        .unwrap()
        .fetch_or(u64::MAX, Ordering::Relaxed);
    e.v.a32(H_PENDING).unwrap().store(1, Ordering::Relaxed);
    assert_eq!(p.drain(), 0);
    assert!(p.entries[i].is_some());
}

#[test]
fn full_queue_falls_back() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x4c);
    client(&e, &p);
    let hs: Vec<u32> = (0..QUEUE_SLOTS + 2)
        .map(|k| p.alloc(k as u64 + 1, 0x1f0003, ty::EVENT, F_DEFER))
        .collect();
    let queued = hs.iter().filter(|&&h| close(h).is_some()).count();
    assert_eq!(queued, QUEUE_SLOTS);
    // the two left are still open and closable again after a drain
    let left: Vec<u32> = hs
        .iter()
        .copied()
        .filter(|&h| !slots::is_closing(index_of(h).unwrap(), 1))
        .collect();
    assert_eq!(left.len(), 2);
    assert_eq!(p.drain(), QUEUE_SLOTS);
    for h in left {
        assert_eq!(close(h), Some(-1));
    }
    assert_eq!(p.drain(), 2);
}

#[test]
fn cache_follows_the_mirror() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x50);
    client(&e, &p);
    let h = p.alloc(9, 0x12019f, ty::FILE, DEFER);
    // SAFETY: a NUL-terminated C string literal path.
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    // a generation read before a request that the handle no longer has is not cached
    assert_eq!(vmm_nt_fd_add(h, 0, fd, 1, 1, 0), 0);
    assert_eq!(vmm_nt_fd_add(h, vmm_nt_handle_gen(h), fd, 1, 1, 0), 1);
    // closed from outside (DUPLICATE_CLOSE_SOURCE by another process) and reused: a miss
    let i = index_of(h).unwrap();
    p.entries[i] = None;
    writer::clear(p.region, i);
    let mut got = -1;
    // SAFETY: `got` is a live &mut i32; the other out pointers are null, which vmm_nt_fd_get
    // allows.
    let get = |h: u32, got: &mut i32| unsafe {
        vmm_nt_fd_get(
            h,
            got,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(get(h, &mut got), STATUS_INVALID_HANDLE);
    let h2 = p.alloc(10, 0x12019f, ty::FILE, DEFER);
    assert_eq!(get(h2, &mut got), STATUS_INVALID_HANDLE);
    // caching the new handle's descriptor closes the stale one
    // SAFETY: a NUL-terminated C string literal path.
    let fd2 = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert_eq!(vmm_nt_fd_add(h2, vmm_nt_handle_gen(h2), fd2, 1, 1, 0), 1);
    // SAFETY: F_GETFD takes no pointer; a closed fd just fails.
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
    assert_eq!(get(h2, &mut got), 0);
    assert_eq!(got, fd2);
    assert_eq!(vmm_nt_fd_remove(h2), fd2);
    // SAFETY: the table handed the descriptor back (removed above); this test owns it.
    unsafe { libc::close(fd2) };
    // errors: cached per generation
    assert_eq!(
        vmm_nt_fd_add_error(h2, vmm_nt_handle_gen(h2), 0xc000_0024),
        1
    );
    assert_eq!(get(h2, &mut got), 0xc000_0024);
    // without a mirror: Wine's semantics (any generation)
    set_features_for_tests(OBJ_CACHE, -1);
    let h3 = 0x0008_0000;
    // SAFETY: a NUL-terminated C string literal path.
    let fd3 = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert_eq!(vmm_nt_fd_add(h3, 0, fd3, 1, 1, 0), 1);
    assert_eq!(get(h3, &mut got), 0);
    assert_eq!(vmm_nt_fd_remove(h3), fd3);
    // SAFETY: the table handed the descriptor back (removed above); this test owns it.
    unsafe { libc::close(fd3) };
}

#[test]
fn doorbell_rings_on_the_first_pending_close() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x54);
    client(&e, &p);
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a live [i32; 2], the array pipe() fills.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: fcntl flag change on the pipe this test created; no pointers.
    unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) };
    set_features_for_tests(features(), fds[1]);
    let a = p.alloc(1, 0x1f0003, ty::EVENT, F_DEFER);
    let b = p.alloc(2, 0x1f0003, ty::EVENT, F_DEFER);
    let c = p.alloc(3, 0x1f0003, ty::EVENT, F_DEFER);
    assert!(close(a).is_some());
    assert!(close(b).is_some());
    let mut buf = [0u8; 8];
    assert_eq!(
        // SAFETY: reads at most 8 bytes into the live 8-byte local `buf`.
        unsafe { libc::read(fds[0], buf.as_mut_ptr().cast(), 8) },
        1,
        "one ring for two closes"
    );
    assert_eq!(p.drain(), 2);
    assert!(close(c).is_some());
    assert_eq!(
        // SAFETY: reads at most 8 bytes into the live 8-byte local `buf`.
        unsafe { libc::read(fds[0], buf.as_mut_ptr().cast(), 8) },
        1,
        "rings again after a drain"
    );
    assert_eq!(p.drain(), 1);
    // mode 1 (default): nothing at the close, one ring at the next wait, none when drained
    BELL_MODE.store(1, Ordering::Relaxed);
    let d = p.alloc(4, 0x1f0003, ty::EVENT, F_DEFER);
    let e2 = p.alloc(5, 0x1f0003, ty::EVENT, F_DEFER);
    // SAFETY: reads at most 8 bytes into the caller's live [u8; 8].
    let rd = |buf: &mut [u8; 8]| unsafe { libc::read(fds[0], buf.as_mut_ptr().cast(), 8) };
    assert!(close(d).is_some());
    assert_eq!(rd(&mut buf), -1, "no ring at the close");
    vmm_nt_obj_flush();
    assert_eq!(rd(&mut buf), 1, "ring before the wait");
    vmm_nt_obj_flush();
    assert_eq!(rd(&mut buf), -1, "once");
    assert!(close(e2).is_some());
    assert_eq!(p.drain(), 2);
    vmm_nt_obj_flush();
    assert_eq!(rd(&mut buf), -1, "already applied");
    // SAFETY: closes the test's own pipe ends, not used afterwards.
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
}

#[test]
fn process_gone_empties_its_queue() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x58);
    client(&e, &p);
    let h = p.alloc(1, 0x1f0003, ty::EVENT, F_DEFER);
    assert!(close(h).is_some());
    // the process dies before a drain: the server closes its table itself
    for i in 0..p.entries.len() {
        if p.entries[i].take().is_some() {
            writer::clear(p.region, i);
        }
    }
    writer::proc_gone(p.region, p.pid);
    assert!(!mirror::owns_region());
    // a late close of the dead process queues nothing
    assert_eq!(close(h), None);
    let mut q = Proc::new(0x5c);
    let _ = q.alloc(5, 0x1f0003, ty::EVENT, F_DEFER);
    assert_eq!(q.drain(), 0);
}

#[test]
fn corrupt_mapping_is_harmless() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x60);
    client(&e, &p);
    let hs: Vec<u32> = (0..32)
        .map(|k| p.alloc(k + 1, 0x12019f, ty::FILE, DEFER))
        .collect();
    // scribble over the region, the queue, the directory and the header's words
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..20_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let off = match x % 4 {
            0 => View::entry(p.region, (x >> 8) as usize % 64),
            1 => View::queue(p.region) + ((x >> 8) as usize % QUEUE_SLOTS) * 8,
            2 => H_DIRTY + ((x >> 8) as usize % DIRTY_WORDS) * 8,
            _ => View::dir_slot((x >> 8) as usize % DIR_SLOTS),
        } & !7;
        e.v.a64(off)
            .unwrap()
            .store(x.rotate_left(17), Ordering::Relaxed);
        let h = hs[(x >> 20) as usize % hs.len()];
        let _ = close(h);
        let mut fd = -1;
        // SAFETY: `fd` is a live i32; the other out pointers are null, which vmm_nt_fd_get allows.
        let _ = unsafe {
            vmm_nt_fd_get(
                h,
                &mut fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        let _ = vmm_nt_handle_gen(h);
        if x.is_multiple_of(7) {
            e.v.a32(H_PENDING).unwrap().store(1, Ordering::Relaxed);
            if writer::drain_begin() {
                while let Some((r, i)) = writer::take() {
                    assert!(r < REGIONS && i < REGION_ENTRIES);
                }
            }
        }
    }
}

/// Random interleavings of the server's own changes, closes from outside, drains and the
/// client's queued closes: every queued close is applied exactly once to the handle the client
/// closed, never to a reuse of its value.
#[test]
fn model_random_interleavings() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x64);
    client(&e, &p);
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut rnd = |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    // object ids the client believes it closed, and the server's closes of them
    let mut client_closed: Vec<u64> = Vec::new();
    let mut objs = 1u64;
    for _ in 0..40_000 {
        match rnd(10) {
            0..=2 => {
                let fl = if rnd(5) == 0 { 0 } else { F_DEFER };
                p.alloc(objs, 0x1f0003, ty::EVENT, fl);
                objs += 1;
            }
            3..=5 => {
                let live: Vec<usize> = (0..p.entries.len())
                    .filter(|&i| p.entries[i].is_some())
                    .collect();
                if let Some(&i) = live.get(rnd(live.len().max(1) as u64) as usize) {
                    let h = ((i + 1) << 2) as u32;
                    let obj = p.entries[i].unwrap().0;
                    if close(h).is_some() {
                        client_closed.push(obj);
                    } else {
                        // through the server: the request drains first
                        p.drain();
                        let _ = p.close(h);
                    }
                }
            }
            6 => {
                // an in-place change (attributes, closability)
                let live: Vec<usize> = (0..p.entries.len())
                    .filter(|&i| p.entries[i].is_some())
                    .collect();
                if let Some(&i) = live.get(rnd(live.len().max(1) as u64) as usize) {
                    let fl = if rnd(2) == 0 { 0 } else { F_DEFER };
                    p.change(((i + 1) << 2) as u32, 0x1f0003, fl);
                }
            }
            7 => {
                // any request, or the doorbell
                p.drain();
            }
            _ => {
                // the next request is an open: drain, then allocate
                p.drain();
                p.alloc(objs, 0x1f0003, ty::EVENT, F_DEFER);
                objs += 1;
            }
        }
        // invariant: no live server entry is an object the client already closed and whose
        // close was applied... checked at the end; here: queued objects are still live or closed
    }
    p.drain();
    // every object the client closed is gone from the server's table
    for obj in &client_closed {
        assert!(
            !p.entries.iter().flatten().any(|e| e.0 == *obj),
            "object {obj} closed by the client is still open"
        );
    }
    assert!(!client_closed.is_empty());
}

/// K7c: the debug word is sticky, written before the assignment it guards, and a words object
/// made later starts with it (the server keeps its own copy).
#[test]
fn debug_seen_is_sticky_across_format() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    writer::vmm_ht_debug_seen();
    assert_eq!(e.w.a32(W_DEBUG_SEEN).unwrap().load(Ordering::Relaxed), 1);
    let e2 = env();
    assert_eq!(e2.w.a32(W_DEBUG_SEEN).unwrap().load(Ordering::Relaxed), 1);
    assert!(!procself::debug_free_in(FEAT_DEBUG_SEEN, Some(1)));
}

/// K8b review F1/F6: the creator's note of a thread created suspended is keyed by the thread
/// object (any handle finds it), used up by the first resume through any handle, dropped by a
/// suspend through any handle, and refused once the server bumped the process's first-resume
/// epoch (a suspend or resume from another process, or through a handle the mirror does not see).
#[test]
fn held_first_resume_by_object_and_epoch() {
    use super::life::*;
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x40);
    client(&e, &p);
    held_reset_for_tests();
    let region = p.region;
    let take = |h: u32| {
        let mut g = 0u32;
        // SAFETY: `g` is a live u32.
        let tid = unsafe { vmm_start_held_take(h, &mut g, core::ptr::null_mut()) };
        // the server's post handling claims the in-flight slot (K8c)
        assert_eq!(tid != 0, post_claim_in(&e.v, region, tid, g));
        (tid, g)
    };
    const ALL: u32 = 0x1f_ffff;
    let h1 = p.alloc(0x9000, ALL, ty::THREAD, 0);
    let h2 = p.alloc(0x9000, ALL, ty::THREAD, 0); // DuplicateHandle / OpenThread
    let h3 = p.alloc(0x9000, 0x0800, ty::THREAD, 0); // no THREAD_SUSPEND_RESUME

    // the first resume through another handle takes the note; no second post through h1
    let ep = vmm_start_epoch();
    assert_eq!(vmm_start_held_note(h1, 0x104, 7, ep), 1);
    assert_eq!(
        take(h3),
        (0, 0),
        "no access: the server fails it, the note stays"
    );
    assert_eq!(take(h2), (0x104, 7));
    assert_eq!(take(h1).0, 0, "used up");

    // ResumeThread(h2) went to the server first (not noted), SuspendThread(h2), ResumeThread(h1):
    // the suspend drops the note, h1's resume makes the round trip (review F1's hang)
    assert_eq!(vmm_start_held_note(h1, 0x104, 7, vmm_start_epoch()), 1);
    vmm_start_held_drop(h2);
    assert_eq!(take(h1).0, 0, "dropped by the suspend through h2");

    // another process suspended (or resumed) the thread before the creator's first resume: the
    // server bumped the epoch, the creator's resume makes the round trip and gets the real count
    assert_eq!(vmm_start_held_note(h1, 0x104, 7, vmm_start_epoch()), 1);
    life::epoch_bump_in(&e.v, p.region, p.pid);
    assert_ne!(vmm_start_epoch(), ep);
    assert_eq!(take(h1).0, 0, "epoch moved");
    assert_eq!(take(h1).0, 0, "and the note is gone");
    // another pid's bump in a reused region does not touch ours
    let ep2 = vmm_start_epoch();
    assert_eq!(vmm_start_held_note(h1, 0x104, 7, ep2), 1);
    assert_eq!(epoch_get(&e.v, p.region, p.pid + 4), 0);
    assert_eq!(take(h1), (0x104, 7));

    // a pseudo-handle never drops notes; an unknown handle value drops them all
    assert_eq!(vmm_start_held_note(h1, 0x104, 7, ep2), 1);
    vmm_start_held_drop((-2i32) as u32);
    assert_eq!(take(h2), (0x104, 7));
    assert_eq!(vmm_start_held_note(h1, 0x104, 7, ep2), 1);
    vmm_start_held_drop(0x7_fff0);
    assert_eq!(take(h1).0, 0);

    // a thread object at the address of one that died unresumed: the new note replaces the old
    assert_eq!(vmm_start_held_note(h1, 0x104, 7, ep2), 1);
    assert_eq!(vmm_start_held_note(h1, 0x108, 8, ep2), 1);
    assert_eq!(take(h2), (0x108, 8));
    assert_eq!(take(h1).0, 0);

    // a full table is emptied for the new note
    let mut hs = Vec::new();
    for i in 0..64u64 {
        let h = p.alloc(0xa000 + i * 16, ALL, ty::THREAD, 0);
        assert_eq!(vmm_start_held_note(h, 0x200 + i as u32, 1, ep2), 1);
        hs.push(h);
    }
    assert_eq!(vmm_start_held_note(h1, 0x10c, 9, ep2), 1);
    assert_eq!(take(h1), (0x10c, 9));
    assert_eq!(take(hs[0]).0, 0, "evicted: a normal resume");
    held_reset_for_tests();
}

/// K8c review (previous-count race): a posted first resume is in flight from the take until the
/// server reads it. A suspend or resume from another process that reaches the thread first finds
/// the in-flight slot and applies the posted resume before itself (the creator's count 1 is then
/// true); a take that sees the epoch moved gets its slot back and makes the round trip, unless
/// the server claimed it (then it is done and nothing is posted).
#[test]
fn posted_first_resume_in_flight_slot() {
    use super::life::*;
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x44);
    client(&e, &p);
    held_reset_for_tests();
    post_reset_in(&e.v, p.region);
    const ALL: u32 = 0x1f_ffff;
    let h = p.alloc(0x9100, ALL, ty::THREAD, 0);
    let take = |h: u32| {
        let (mut g, mut done) = (0u32, 0u32);
        // SAFETY: live u32s.
        let tid = unsafe { vmm_start_held_take(h, &mut g, &mut done) };
        (tid, g, done)
    };

    // the normal case: the take leaves the slot for the server's post handling, which claims it
    assert_eq!(vmm_start_held_note(h, 0x204, 9, vmm_start_epoch()), 1);
    assert_eq!(take(h), (0x204, 9, 0));
    assert!(
        post_claim_in(&e.v, p.region, 0x204, 9),
        "the post finds its slot"
    );
    assert!(!post_claim_in(&e.v, p.region, 0x204, 9), "once");

    // the server's touch came first (epoch bumped, then the slot claimed): resumed already
    assert_eq!(vmm_start_held_note(h, 0x204, 10, vmm_start_epoch()), 1);
    let off = post_open_in(&e.v, p.region, 0x204, 10).unwrap();
    life::epoch_bump_in(&e.v, p.region, p.pid);
    assert!(post_claim_in(&e.v, p.region, 0x204, 10));
    assert!(
        !post_cancel_in(&e.v, off, 0x204, 10),
        "claimed: the client cannot take it back"
    );

    // the epoch moved and no server claim: the take gets its slot back, a normal resume
    held_reset_for_tests();
    let ep = vmm_start_epoch();
    assert_eq!(vmm_start_held_note(h, 0x204, 11, ep), 1);
    life::epoch_bump_in(&e.v, p.region, p.pid);
    assert_eq!(take(h), (0, 0, 0));
    assert!(
        !post_claim_in(&e.v, p.region, 0x204, 11),
        "the slot went back"
    );

    // full slots (posts the server has not read yet): the round trip
    for g in 20..20 + POST_SLOTS as u32 {
        assert!(post_open_in(&e.v, p.region, 0x300, g).is_some());
    }
    assert_eq!(vmm_start_held_note(h, 0x204, 12, vmm_start_epoch()), 1);
    assert_eq!(take(h), (0, 0, 0));
    post_reset_in(&e.v, p.region);
    held_reset_for_tests();
}

// ---------------------------------------------------------------- CON3 (docs/designs/con3-srv-shm.md)

fn tmp_server_dir(tag: &str) -> (std::path::PathBuf, i32) {
    let d = std::env::temp_dir().join(std::format!("vmm-con3-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let mut c = std::os::unix::ffi::OsStrExt::as_bytes(d.as_os_str()).to_vec();
    c.push(0);
    // SAFETY: a NUL-terminated path.
    let fd = unsafe { libc::open(c.as_ptr().cast(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(fd >= 0);
    (d, fd)
}

#[test]
fn con3_the_switch_and_its_kill_switch_are_the_servers() {
    use crate::config::Config;
    let cfg = |vars: &'static [(&'static str, &'static str)]| {
        Config::from_env(&|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.as_bytes()))
    };
    assert!(writer::server_shm(&cfg(&[])), "on by default (all-on)");
    assert!(crate::section::views::server_shm(&cfg(&[])));
    let off = cfg(&[("VMMATE_SRV_SHM", "0")]);
    assert!(!writer::server_shm(&off) && !crate::section::views::server_shm(&off));
    let on = cfg(&[("VMMATE_SRV_SHM", "1")]);
    assert!(writer::server_shm(&on) && crate::section::views::server_shm(&on));
    let h = cfg(&[
        ("VMMATE_SRV_SHM", "1"),
        ("VMMATE_NT_OFF", "srv_shm_handles"),
    ]);
    assert!(!writer::server_shm(&h) && crate::section::views::server_shm(&h));
    let v = cfg(&[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT_OFF", "srv_shm_views")]);
    assert!(writer::server_shm(&v) && !crate::section::views::server_shm(&v));
}

/// Switch off (`VMMATE_SRV_SHM=0`, set for the server here): today's files, and nothing published.
#[test]
fn con3_switch_off_keeps_the_files() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let shm = writer::set_srv_shm_for_tests(false);
    let (d, dfd) = tmp_server_dir("off");
    let before = crate::shmobj::vmm_shared_fd(crate::shmobj::tag::HANDLES);
    // SAFETY: the test's directory descriptor.
    let bell = unsafe { writer::vmm_ht_init(dfd, 0x1234) };
    assert!(bell >= 0);
    assert!(d.join("vmmate-handles").is_file());
    assert!(d.join("vmmate-handles-bell").exists());
    assert_eq!(
        crate::shmobj::vmm_shared_fd(crate::shmobj::tag::HANDLES),
        before,
        "nothing published"
    );
    // SAFETY: the test's descriptors.
    unsafe {
        writer::vmm_ht_remove(dfd);
        libc::close(bell);
        libc::close(dfd);
    }
    drop(shm);
    let _ = std::fs::remove_dir_all(&d);
}

/// With the switch, a server that cannot make the object makes today's files instead,
/// before any client asks, and publishes nothing: nothing published always means the server made
/// the files, never a path left for another process to plant.
#[test]
fn con3_a_failed_object_falls_back_to_the_files() {
    use crate::shmobj::{tag, tests::FAIL_CREATE, vmm_shared_fd};
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (d, dfd) = tmp_server_dir("fallback");
    std::fs::write(d.join("vmmate-handles"), b"planted").unwrap();
    let before = (vmm_shared_fd(tag::HANDLES), vmm_shared_fd(tag::BELL));
    FAIL_CREATE.with(|f| f.set(true));
    // SAFETY: the test's directory descriptor.
    let bell = unsafe { writer::init_shm(dfd, 0x1234) };
    FAIL_CREATE.with(|f| f.set(false));
    assert!(bell >= 0, "the FIFO's read end");
    let m = std::fs::metadata(d.join("vmmate-handles")).unwrap();
    assert_eq!(
        m.len(),
        TOTAL_SIZE as u64,
        "the server's file replaced the planted one"
    );
    assert!(d.join("vmmate-handles-bell").exists());
    assert_eq!(
        (vmm_shared_fd(tag::HANDLES), vmm_shared_fd(tag::BELL)),
        before,
        "nothing published"
    );
    mirror::detach();
    // SAFETY: the test's descriptors.
    unsafe {
        writer::vmm_ht_remove(dfd);
        libc::close(bell);
        libc::close(dfd);
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn con3_the_mirror_comes_from_an_object_nobody_can_resize() {
    use crate::shmobj::{self, tag, tests::dup, tests::try_resize};
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (d, dfd) = tmp_server_dir("on");
    for n in [
        "vmmate-handles",
        "vmmate-handles.tmp",
        "vmmate-handles-bell",
    ] {
        std::fs::write(d.join(n), b"a previous server's").unwrap();
    }
    // SAFETY: the test's directory descriptor.
    let bell = unsafe { writer::init_shm(dfd, 0x1234) };
    assert!(bell >= 0, "the doorbell's read end");
    assert_eq!(
        std::fs::read_dir(&d).unwrap().count(),
        0,
        "no file in the server directory"
    );
    let fd = shmobj::vmm_shared_fd(tag::HANDLES);
    let bw = shmobj::vmm_shared_fd(tag::BELL);
    assert!(fd >= 0 && bw >= 0);
    mirror::detach();
    set_features_for_tests(0, -1);
    slots::reset_for_tests();
    let mut p = Proc::new(0x50);
    // the client maps what the server sent (a copy of the server's descriptor: the same object)
    // SAFETY: the test's own copy, closed by open_fd.
    let features = unsafe { mirror::open_fd(dup(fd), 0x1234, 0x50) };
    assert_ne!(features & FEAT_CLOSE_QUEUE, 0);
    assert_eq!(mirror::region(), Some(p.region));
    let cfg = crate::config::Config::default();
    set_features_for_tests(decide(&cfg, features, true), -1);
    // an attacker holding the client's descriptor tries to resize it the whole time
    let stop = std::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
    let rounds = std::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let (s, rn) = (stop.clone(), rounds.clone());
    let attacker = dup(fd);
    let t = std::thread::spawn(move || {
        let mut n = 0;
        while !s.load(Ordering::Relaxed) {
            n += try_resize(attacker, TOTAL_SIZE);
            #[cfg(target_os = "linux")]
            {
                n += crate::shmobj::tests::try_resize_reopened(attacker, TOTAL_SIZE);
            }
            rn.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the thread's descriptor.
        unsafe { libc::close(attacker) };
        n
    });
    while rounds.load(Ordering::Relaxed) < 1 {
        std::thread::yield_now();
    }
    let mut expect = std::vec::Vec::new();
    for round in 0..40u64 {
        let hs: std::vec::Vec<u32> = (0..32)
            .map(|i| p.alloc(0x1000 + round * 64 + i, 0x1f0003, ty::EVENT, F_DEFER))
            .collect();
        for &h in &hs {
            assert_eq!(close(h), Some(-1), "queued");
            expect.push(index_of(h).unwrap());
        }
        // the doorbell: a client rings, only the server's end reads
        // SAFETY: plain write on the published write end.
        assert_eq!(unsafe { libc::write(bw, b"r".as_ptr().cast(), 1) }, 1);
        assert_eq!(p.drain(), 32);
    }
    // the closes above overlap the attacker's rounds; it keeps going until it made a few
    while rounds.load(Ordering::Relaxed) < 3 {
        std::thread::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    assert!(t.join().unwrap() >= 5, "the attacker ran");
    let mut got = p.closed.clone();
    let mut want = expect;
    got.sort_unstable();
    want.sort_unstable();
    assert_eq!(got, want, "every queued close applied once");
    // SAFETY: the server's read end holds the 40 rings; a client copy of the write end cannot read.
    unsafe {
        let mut b = [0u8; 64];
        assert_eq!(libc::read(bell, b.as_mut_ptr().cast(), 64), 40);
        let c = dup(bw);
        assert_eq!(libc::read(c, b.as_mut_ptr().cast(), 1), -1);
        libc::close(c);
        libc::close(bell);
        libc::close(dfd);
    }
    mirror::detach();
    let _ = std::fs::remove_dir_all(&d);
}

/// What the stand-in fetch below does: 0 sends the server's published objects for the asked tags,
/// 1 sends nothing (a server without the switch), 2 sends a one-page object for every tag.
static FETCH_MODE: AtomicU32 = AtomicU32::new(0);
static FETCHES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// C2: the bit every request carries unless `VMMATE_NT_OFF=srv_shm_batch`.
fn one_message() -> u32 {
    if crate::shmobj::batch::on() {
        crate::shmobj::batch::BATCH
    } else {
        0
    }
}

fn conring_bits() -> u32 {
    if crate::file::conring::vmm_conring_wanted() != 0 {
        crate::shmobj::tag::bit(crate::shmobj::tag::CONRING_HDR)
            | crate::shmobj::tag::bit(crate::shmobj::tag::CONRING_DATA)
    } else {
        0
    }
}

extern "C" fn fetch_for_tests(mask: u32) -> u32 {
    use crate::shmobj::{self, tag};
    FETCHES.lock().unwrap().push(mask);
    let mut sent = 0;
    for t in 1..=tag::MAX {
        if mask & tag::bit(t) == 0 {
            continue;
        }
        let fd = match FETCH_MODE.load(Ordering::Relaxed) {
            0 => shmobj::vmm_shared_fd(t),
            1 => -1,
            _ => shmobj::create(shmobj::PAGE, false).map_or(-1, |o| o.fd),
        };
        if fd >= 0 {
            shmobj::vmm_shared_fd_put(t, shmobj::tests::dup(fd));
            sent |= tag::bit(t);
        }
    }
    sent
}

/// One process start's mirror and views source, from a fresh stash.
fn start_client(
    mode: u32,
    shm: bool,
    expect: bool,
    path: &std::ffi::CStr,
    pid: u32,
) -> ((u32, bool), bool, Vec<u32>) {
    crate::shmobj::reset_client();
    FETCHES.lock().unwrap().clear();
    FETCH_MODE.store(mode, Ordering::Relaxed);
    crate::shmobj::vmm_shared_fds_hook(Some(fetch_for_tests));
    mirror::detach();
    // SAFETY: a NUL-terminated path.
    let m = unsafe { mirror::source(shm, expect, path.as_ptr(), 0x1234, pid) };
    // SAFETY: NULL: no views file.
    let views = unsafe { crate::section::views::client_source(shm, expect, core::ptr::null()) };
    crate::shmobj::vmm_shared_fds_close();
    let masks = FETCHES.lock().unwrap().clone();
    crate::shmobj::reset_client();
    (m, views.is_some_and(|v| v.1), masks)
}

/// CON3 §2: with the switch a process asks once and maps the server's objects; without it, it
/// asks for the server's words only and uses the path; with the switch, a server that sent nothing although it makes
/// objects (its create failed) leaves the mirror off and the path unopened (a file
/// there was planted); only the server's kill switch (it made the file) leaves the path; an
/// unmappable object leaves the mirror off, never the path.
#[test]
fn con3_a_client_asks_only_with_the_switch() {
    use crate::shmobj::tag;
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (d, dfd) = tmp_server_dir("client");
    // SAFETY: the test's directory descriptor.
    let bell = unsafe { writer::init_shm(dfd, 0x1234) };
    assert!(bell >= 0);
    // the views object, as vmm_views_init makes it (formatted, published)
    let views = crate::shmobj::create(crate::section::views::USED, false).expect("views object");
    crate::shmobj::publish(tag::VIEWS, views.fd);
    let pid = 0x60;
    let p = Proc::new(pid);
    // a valid mirror file at the path (a copy of the object's header, directory and queues, as a
    // planted one would be): the path was used exactly when the answer is (features, false)
    // (copied through a mapping: a macOS POSIX shm descriptor has no read or lseek, ESPIPE)
    {
        use std::io::Write;
        let fd = crate::shmobj::tests::dup(crate::shmobj::vmm_shared_fd(tag::HANDLES));
        // SAFETY: the test's own copy, closed by map_fd.
        let o = unsafe { crate::shmobj::map_fd(fd, TOTAL_SIZE, false) }.expect("read-only mapping");
        // SAFETY: REGIONS_OFF bytes of a TOTAL_SIZE-byte mapping, unmapped after the copy.
        let head = unsafe { core::slice::from_raw_parts(o, REGIONS_OFF) }.to_vec();
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(o.cast(), TOTAL_SIZE) };
        let mut f = std::fs::File::create(d.join("vmmate-handles")).unwrap();
        f.write_all(&head).unwrap();
        f.set_len(TOTAL_SIZE as u64).unwrap();
    }
    let path =
        std::ffi::CString::new(d.join("vmmate-handles").as_os_str().as_encoded_bytes()).unwrap();

    let (m, v, masks) = start_client(0, false, false, &path, pid);
    assert!(m.0 != 0 && !m.1, "switch off: the path");
    assert!(!v);
    assert_eq!(
        masks,
        [tag::bit(tag::SRV_WORDS) | conring_bits() | one_message()],
        "one request, for the server's words (and console ring when wanted) without SRV_SHM"
    );

    let (m, v, masks) = start_client(0, true, true, &path, pid);
    assert!(m.0 & FEAT_CLOSE_QUEUE != 0 && m.1, "the server's mirror");
    assert!(v, "the server's views");
    assert_eq!(masks.len(), 1, "one request");
    let want = tag::bit(tag::HANDLES) | tag::bit(tag::VIEWS) | tag::bit(tag::BELL);
    assert_eq!(masks[0] & want, want);
    assert_eq!(mirror::region(), Some(p.region));

    let (m, v, masks) = start_client(1, true, true, &path, pid);
    assert_eq!(
        (m, v, masks.len()),
        ((0, false), false, 1),
        "nothing sent although the server makes objects: off, the path never opened"
    );

    let (m, v, masks) = start_client(1, true, false, &path, pid);
    assert!(
        m.0 != 0 && !m.1,
        "the server's kill switch: its file at the path"
    );
    assert_eq!((v, masks.len()), (false, 1));

    let (m, v, masks) = start_client(2, true, true, &path, pid);
    assert_eq!(
        (m, v, masks.len()),
        ((0, true), false, 1),
        "unmappable: off, not the path"
    );
    // SAFETY: the test's descriptors.
    unsafe {
        libc::close(bell);
        libc::close(dfd);
    }
    mirror::detach();
    let _ = std::fs::remove_dir_all(&d);
}

/// The server's words are an object of their own that no client can write. The server
/// makes it whatever the shm switch says, a process gets its descriptor in the one request it
/// makes at start, and through that descriptor or the mapping every way to write fails (a writable
/// mapping, mprotect, write(2), a read-write reopen, a store), while the server's changes stay
/// visible. Before the fix the words were a page of the mirror, which a client could mprotect
/// back or map again from the file.
#[test]
fn server_words_are_an_object_no_client_can_write() {
    use crate::shmobj::{self, tag};
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (d, dfd) = tmp_server_dir("words");
    writer::set_token_fast_for_tests(Some(true));
    let shm = writer::set_srv_shm_for_tests(false);
    // SAFETY: the test's directory descriptor.
    let bell = unsafe { writer::vmm_ht_init(dfd, 0x4321) };
    assert!(bell >= 0);
    assert!(
        d.join("vmmate-handles").exists(),
        "no shm switch: the mirror is the file"
    );
    let wfd = shmobj::vmm_shared_fd(tag::SRV_WORDS);
    assert!(wfd >= 0, "the words object, published without the switch");
    let pid = 0x64;
    let p = Proc::new(pid);
    let path =
        std::ffi::CString::new(d.join("vmmate-handles").as_os_str().as_encoded_bytes()).unwrap();
    shmobj::reset_client();
    FETCHES.lock().unwrap().clear();
    FETCH_MODE.store(0, Ordering::Relaxed);
    shmobj::vmm_shared_fds_hook(Some(fetch_for_tests));
    mirror::detach();
    // SAFETY: a NUL-terminated path.
    let (features, from_shm) = unsafe { mirror::source(false, false, path.as_ptr(), 0x4321, pid) };
    assert!(!from_shm);
    assert_eq!(mirror::region(), Some(p.region));
    assert_eq!(
        features & (FEAT_TOKEN_EPOCH | FEAT_DEBUG_SEEN),
        FEAT_TOKEN_EPOCH | FEAT_DEBUG_SEEN,
        "the features that read the words"
    );
    assert_eq!(
        *FETCHES.lock().unwrap(),
        [tag::bit(tag::SRV_WORDS) | conring_bits() | one_message()]
    );
    let w = words::view().expect("the client's words");
    // a process holding a copy of the descriptor, and the client's own mapping
    let attacker = shmobj::tests::dup(wfd);
    assert!(shmobj::tests::try_write(attacker, w.base, words::SIZE, true) >= 4);
    assert!(shmobj::tests::try_resize(attacker, words::SIZE) >= 5);
    // SAFETY: the test's own copy (closed by map_fd).
    let writable = unsafe { shmobj::map_fd(shmobj::tests::dup(wfd), words::SIZE, true) };
    assert!(writable.is_none(), "a writable client mapping");
    let e0 = w.a64(W_TOKEN_EPOCH).unwrap().load(Ordering::Acquire);
    writer::vmm_ht_token_changed(0, 0);
    assert_eq!(
        w.a64(W_TOKEN_EPOCH).unwrap().load(Ordering::Acquire),
        e0 + 1,
        "the server's change is visible"
    );
    // the mirror file no longer holds a word a client reads: the same change left it alone
    {
        use std::os::unix::fs::FileExt;
        let (from, to) = (QUEUES_OFF + REGIONS * QUEUE_SIZE, life::THRINFO_OFF);
        let mut gap = vec![0xffu8; to - from];
        std::fs::File::open(d.join("vmmate-handles"))
            .unwrap()
            .read_exact_at(&mut gap, from as u64)
            .unwrap();
        assert!(
            gap.iter().all(|b| *b == 0),
            "nothing between the queues and the life areas"
        );
    }
    // a server of another start time, or a descriptor that is not the words object: not used
    // SAFETY: the test's own copies (closed by client_open).
    unsafe {
        assert!(!words::client_open(shmobj::tests::dup(wfd), 0x9999));
        assert!(words::view().is_none());
        let other = shmobj::create(words::SIZE, true).expect("object");
        assert!(!words::client_open(shmobj::tests::dup(other.fd), 0x4321));
        assert!(!words::client_open(-1, 0x4321));
        assert!(words::client_open(shmobj::tests::dup(wfd), 0x4321));
        libc::close(other.fd);
        libc::munmap(other.base.cast(), other.len);
    }
    // SAFETY: the test's descriptors.
    unsafe {
        libc::close(attacker);
        writer::vmm_ht_remove(dfd);
        libc::close(bell);
        libc::close(dfd);
    }
    mirror::detach();
    words::server_detach();
    shmobj::vmm_shared_fds_close();
    shmobj::reset_client();
    drop(shm);
    let _ = std::fs::remove_dir_all(&d);
}

/// Without the words object nothing reads a word. A client that got no descriptor
/// (or one it cannot use) masks the token and debug features and keeps the mirror's handle part;
/// a server that could not make the object does not announce them.
#[test]
fn without_the_words_object_the_word_features_are_off() {
    use crate::shmobj::{self, tag, tests::FAIL_CREATE};
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (d, dfd) = tmp_server_dir("nowords");
    writer::set_token_fast_for_tests(Some(true));
    let shm = writer::set_srv_shm_for_tests(false);
    // SAFETY: the test's directory descriptor.
    let bell = unsafe { writer::vmm_ht_init(dfd, 0x4321) };
    assert!(bell >= 0);
    let all = writer::server_features(true);
    assert_eq!(
        all & words::FEATURES & !FEAT_TOKEN_SD,
        FEAT_TOKEN_EPOCH | FEAT_DEBUG_SEEN
    );
    let pid = 0x65;
    let p = Proc::new(pid);
    let path =
        std::ffi::CString::new(d.join("vmmate-handles").as_os_str().as_encoded_bytes()).unwrap();
    for mode in [1, 2] {
        // 1: the request brings nothing; 2: it brings an object that is not the server's words
        shmobj::reset_client();
        FETCH_MODE.store(mode, Ordering::Relaxed);
        shmobj::vmm_shared_fds_hook(Some(fetch_for_tests));
        mirror::detach();
        // SAFETY: a NUL-terminated path.
        let (features, _) = unsafe { mirror::source(false, false, path.as_ptr(), 0x4321, pid) };
        assert_ne!(
            features & FEAT_PUSH_FD,
            0,
            "mode {mode}: the mirror is used"
        );
        assert_eq!(
            features & words::FEATURES,
            0,
            "mode {mode}: no word feature"
        );
        assert_eq!(mirror::region(), Some(p.region));
        assert!(words::view().is_none());
        set_features_for_tests(OBJ_MIRROR, -1);
        assert!(
            token::words().is_none(),
            "mode {mode}: no token word is read"
        );
        shmobj::vmm_shared_fds_close();
    }
    FETCH_MODE.store(0, Ordering::Relaxed);
    // the server side: no object, no announcement, and one line on its stderr (verify 2 L2)
    let lost = writer::words_lost_for_tests();
    FAIL_CREATE.with(|f| f.set(true));
    // SAFETY: the test's directory descriptor.
    let bell2 = unsafe { writer::vmm_ht_init(dfd, 0x4321) };
    FAIL_CREATE.with(|f| f.set(false));
    assert!(bell2 >= 0, "the mirror itself is made");
    assert_eq!(
        writer::words_lost_for_tests(),
        lost + 1,
        "the server says so"
    );
    assert!(words::server_view().is_none());
    assert_eq!(writer::server_features(true) & words::FEATURES, 0);
    // SAFETY: the test's descriptor.
    unsafe { libc::close(bell2) };
    writer::vmm_ht_token_changed(1, 0); // counted privately, stored nowhere
    writer::vmm_ht_token_changed(-1, 0);
    // SAFETY: the test's descriptors.
    unsafe {
        writer::vmm_ht_remove(dfd);
        libc::close(bell);
        libc::close(dfd);
    }
    mirror::detach();
    set_features_for_tests(0, -1);
    shmobj::publish(tag::SRV_WORDS, -1);
    shmobj::reset_client();
    drop(shm);
    let _ = std::fs::remove_dir_all(&d);
}

/// The server decides from its own counters and only stores them. A word forged in
/// the object (possible here, where the test owns the buffer; not in an engine) is replaced by
/// the server's value at its next change instead of being added to.
#[test]
fn the_server_never_reads_its_words_back() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env_with(FEAT_PUSH_FD | FEAT_CLOSE_QUEUE | FEAT_TOKEN_EPOCH);
    let (epoch, imp) = (
        e.w.a64(W_TOKEN_EPOCH).unwrap(),
        e.w.a32(W_TOKEN_IMP).unwrap(),
    );
    writer::vmm_ht_token_changed(1, 0);
    assert_eq!(
        (epoch.load(Ordering::Relaxed), imp.load(Ordering::Relaxed)),
        (1, 1)
    );
    // forged: "no thread impersonates", and an epoch far ahead
    imp.store(0, Ordering::Relaxed);
    epoch.store(1000, Ordering::Relaxed);
    writer::vmm_ht_token_changed(1, 0);
    assert_eq!(
        (epoch.load(Ordering::Relaxed), imp.load(Ordering::Relaxed)),
        (2, 2),
        "the server's own counts"
    );
    imp.store(0, Ordering::Relaxed);
    writer::vmm_ht_token_changed(-2, 0);
    assert_eq!(
        (epoch.load(Ordering::Relaxed), imp.load(Ordering::Relaxed)),
        (3, 0)
    );
    e.w.a32(W_DEBUG_SEEN).unwrap().store(7, Ordering::Relaxed);
    writer::publish_words();
    assert!(e.w.a32(W_DEBUG_SEEN).unwrap().load(Ordering::Relaxed) <= 1);
}

/// Publishing a life record into every one of the 4,096 slots changes no hidden
/// slot, no close-queue word and no header or directory word. On 6e5049de the hidden slots lay on
/// life records 0-127 (and the server words on record 2048), so the first records overwrote them.
#[test]
fn life_records_never_touch_the_hidden_slots_or_queues() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    for r in 0..REGIONS {
        for s in 0..HIDDEN_SLOTS {
            let w = 0x5a5a_0000_0000_0000 | ((r as u64) << 8) | s as u64;
            e.v.a64(View::hidden(r, s))
                .unwrap()
                .store(w, Ordering::Relaxed);
        }
        for s in 0..=QUEUE_SLOTS {
            let w = 0x7b7b_0000_0000_0000 | ((r as u64) << 8) | s as u64;
            e.v.a64(View::queue(r) + s * 8)
                .unwrap()
                .store(w, Ordering::Relaxed);
        }
    }
    let head = |v: &View| -> Vec<u64> {
        (0..QUEUES_OFF / 8)
            .map(|i| v.a64(i * 8).unwrap().load(Ordering::Relaxed))
            .collect()
    };
    let head0 = head(&e.v);
    let mut seen = vec![false; life::LIFE_SLOTS];
    let mut left = life::LIFE_SLOTS;
    let mut obj = 0x1000u64;
    while left != 0 {
        obj += 0x40;
        assert!(obj < 0x4000_0000, "every slot is reachable");
        let slot = life::slot_of(obj);
        if seen[slot] {
            continue;
        }
        seen[slot] = true;
        left -= 1;
        assert!(life::put_in(
            &e.v,
            life::KIND_THREAD,
            obj,
            &[0xee; life::DATA_MAX]
        ));
    }
    for r in 0..REGIONS {
        for s in 0..HIDDEN_SLOTS {
            let w = 0x5a5a_0000_0000_0000 | ((r as u64) << 8) | s as u64;
            assert_eq!(
                e.v.a64(View::hidden(r, s)).unwrap().load(Ordering::Relaxed),
                w,
                "hidden slot {s} of region {r}"
            );
        }
        for s in 0..=QUEUE_SLOTS {
            let w = 0x7b7b_0000_0000_0000 | ((r as u64) << 8) | s as u64;
            assert_eq!(
                e.v.a64(View::queue(r) + s * 8)
                    .unwrap()
                    .load(Ordering::Relaxed),
                w,
                "queue word {s} of region {r}"
            );
        }
    }
    assert_eq!(e.v.a64(H_MAGIC).unwrap().load(Ordering::Relaxed), MAGIC);
    assert!(head(&e.v) == head0, "the header and the directory");
}

/// The server's get_handle hides only what its own record knows as a token handle
/// with read-only access. A slot naming any other live entry (another type, a token handle with
/// more access or a reserved bit) is ignored, and a keepable token handle changed in place to
/// more access stops being hidden. On 6e5049de any live entry a slot named was refused.
#[test]
fn the_server_hides_only_keepable_token_handles() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x70);
    let region = p.region;
    let name = |slot: usize, h: u32| {
        let i = index_of(h).unwrap();
        let g = e.v.read_entry(region, i).unwrap().hgen;
        e.v.a64(View::hidden(region, slot))
            .unwrap()
            .store(((i as u64 + 1) << 32) | g as u64, Ordering::Release);
        i as u32
    };
    let event = p.alloc(0x100, 0x1f_0003, ty::EVENT, F_DEFER);
    let file = p.alloc(0x200, 0x12_0089, ty::FILE, DEFER);
    let all_access = p.alloc(0x300, 0xf_01ff, ty::TOKEN, 0);
    let token = p.alloc(0x300, 0x8, ty::TOKEN, 0);
    let r = p.region as i32;
    for (slot, h) in [event, file, all_access].into_iter().enumerate() {
        let i = name(slot, h);
        assert_eq!(
            writer::vmm_ht_hidden(r, i, 0),
            0,
            "handle {h:#x} is refused"
        );
        assert_eq!(writer::vmm_ht_hidden(r, i, 1), 0);
    }
    let i = name(3, token);
    assert_eq!(
        writer::vmm_ht_hidden(r, i, 0),
        1,
        "a query-only token handle"
    );
    // made inheritable in place (a reserved access bit): no longer one a client may keep
    p.change(token, 0x8 | ACCESS_INHERIT, 0);
    assert_eq!(writer::vmm_ht_hidden(r, i, 0), 0);
    p.change(token, 0x8, 0);
    assert_eq!(writer::vmm_ht_hidden(r, i, 0), 1);
    // closed and the index given to an event of the generation the slot is rewritten to
    assert_eq!(p.close(token), 0);
    let again = p.alloc(0x400, 0x1f_0003, ty::EVENT, F_DEFER);
    assert_eq!(again, token);
    name(3, again);
    assert_eq!(writer::vmm_ht_hidden(r, i, 0), 0);
    // out of range
    assert_eq!(writer::vmm_ht_hidden(-1, i, 0), 0);
    assert_eq!(writer::vmm_ht_hidden(REGIONS as i32, i, 0), 0);
    assert_eq!(writer::vmm_ht_hidden(r, REGION_ENTRIES as u32, 0), 0);
    assert_eq!(writer::vmm_ht_hidden(i32::MAX, u32::MAX, 0), 0);
}

/// With the token fast path off in the server's own configuration its get_handle
/// hides nothing, whatever a slot says, and it does not announce FEAT_TOKEN_SD, so no client
/// keeps a handle under it. The object mirror announces what the file mirror does.
#[test]
fn a_server_with_the_token_switch_off_hides_nothing() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env();
    let mut p = Proc::new(0x71);
    let token = p.alloc(0x300, 0x8, ty::TOKEN, 0);
    let i = index_of(token).unwrap();
    let g = e.v.read_entry(p.region, i).unwrap().hgen;
    e.v.a64(View::hidden(p.region, 0))
        .unwrap()
        .store(((i as u64 + 1) << 32) | g as u64, Ordering::Release);
    assert_eq!(writer::vmm_ht_hidden(p.region as i32, i as u32, 0), 1);
    writer::set_token_fast_for_tests(Some(false));
    assert_eq!(writer::vmm_ht_hidden(p.region as i32, i as u32, 0), 0);
    writer::vmm_ht_token_sd_hooked();
    assert_eq!(writer::server_features(true) & FEAT_TOKEN_SD, 0);
    writer::set_token_fast_for_tests(Some(true));
    assert_eq!(
        writer::server_features(true) & words::FEATURES,
        words::FEATURES,
        "the glue, the switch and the words object: all three word features"
    );
    assert_eq!(
        writer::server_features(false) & FEAT_CLOSE_QUEUE,
        0,
        "no doorbell: no close queue"
    );
    words::server_detach();
    assert_eq!(writer::server_features(true) & words::FEATURES, 0);
    // the default configuration (no variable set in the test process) is on
    writer::set_token_fast_for_tests(None);
    assert_eq!(writer::vmm_ht_hidden(p.region as i32, i as u32, 0), 1);
}

#[test]
fn live_settled_distinguishes_transient_reuse_pending_and_invalid() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    mirror::detach();
    slots::reset_for_tests();
    pending::reset_for_tests();
    const IDX: usize = 7100;
    let len = View::entry(0, IDX) + ENTRY_SIZE;
    let mut buf = vec![0u64; len.div_ceil(8)];
    let v = View {
        base: buf.as_mut_ptr().cast(),
        len,
    };

    // Empty and out-of-range entries are None, never Busy.
    assert_eq!(
        live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
        LiveObs::None
    );
    assert_eq!(
        live_settled_in_view(&v, 0, IDX + 1, 4, None::<fn()>),
        LiveObs::None
    );
    assert_eq!(
        live_settled_in_view(&v, REGIONS, IDX, 4, None::<fn()>),
        LiveObs::None
    );
    assert_eq!(
        live_settled_in_view(&v, 0, REGION_ENTRIES, 4, None::<fn()>),
        LiveObs::None
    );

    let b_a = word_b(0x9900, ty::THREAD, F_LIVE);
    assert_eq!(v.write_entry(0, IDX, 0x1f_ffff, b_a, true), Some(1));
    let mut hook_calls = 0u32;
    let LiveObs::Live(e) = live_settled_in_view(
        &v,
        0,
        IDX,
        4,
        Some(|| {
            hook_calls += 1;
        }),
    ) else {
        panic!("expected live entry");
    };
    assert_eq!(hook_calls, 0);
    assert_eq!(
        (e.obj, e.hgen, e.ty, e.access),
        (0x9900, 1, ty::THREAD, 0x1f_ffff)
    );

    // Paused odd writer: Busy without hook, and bounded once-only hook on persistent odd.
    let off = View::entry(0, IDX);
    let seq = v.a32(off + E_SEQ).unwrap();
    let cur_seq = seq.load(Ordering::Acquire);
    seq.store(cur_seq | 1, Ordering::Release);
    v.a64(off + E_B)
        .unwrap()
        .store(word_b(0xdead, ty::EVENT, F_LIVE), Ordering::Relaxed);
    assert_eq!(
        live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
        LiveObs::Busy
    );
    assert_eq!(
        live_settled_in_view(
            &v,
            0,
            IDX,
            4,
            Some(|| {
                hook_calls += 1;
            }),
        ),
        LiveObs::Busy
    );
    assert_eq!(hook_calls, 1);

    // Inheritance-only update (same generation) settles to A when finished during the hook.
    let LiveObs::Live(e2) = live_settled_in_view(
        &v,
        0,
        IDX,
        4,
        Some(|| {
            hook_calls += 1;
            assert_eq!(
                v.write_entry(0, IDX, 0x1f_ffff | ACCESS_INHERIT, b_a, false),
                Some(1)
            );
        }),
    ) else {
        panic!("expected settled entry after inheritance update");
    };
    assert_eq!(hook_calls, 2);
    assert_eq!(
        (e2.obj, e2.hgen, e2.access),
        (0x9900, 1, 0x1f_ffff | ACCESS_INHERIT)
    );

    // Known generation mismatch returns Busy immediately without calling the hook.
    let b_b = word_b(0xaa00, ty::THREAD, F_LIVE);
    assert_eq!(v.write_entry(0, IDX, 0x1f_ffff, b_b, true), Some(2));
    assert_eq!(
        live_settled_with_gen(
            &v,
            0,
            IDX,
            1,
            4,
            Some(|| {
                hook_calls += 1;
            }),
        ),
        LiveObs::Busy
    );
    assert_eq!(hook_calls, 2);
    let LiveObs::Live(eb) = live_settled_with_gen(&v, 0, IDX, 2, 4, None::<fn()>) else {
        panic!("expected live entry for matching generation");
    };
    assert_eq!((eb.obj, eb.hgen), (0xaa00, 2));

    // Closing entry returns None.
    assert!(slots::mark_closing(IDX, 2));
    assert_eq!(
        live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
        LiveObs::None
    );
    slots::unmark_closing(IDX, 2);

    // Reserved entry resolves via pending::resolve only when registered.
    let b_res = word_b(0, ty::THREAD, F_RESERVED);
    assert_eq!(v.write_entry(0, IDX, 0, b_res, true), Some(3));
    assert_eq!(
        live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
        LiveObs::None
    );
    assert!(pending::add(
        IDX,
        3,
        0x1f_ffff,
        ty::THREAD,
        0xbb00,
        |_, _| true
    ));
    let LiveObs::Live(ep) = live_settled_in_view(&v, 0, IDX, 4, None::<fn()>) else {
        panic!("expected resolved pending entry");
    };
    assert!(ep.live());
    assert_eq!((ep.obj, ep.hgen, ep.ty), (0xbb00, 3, ty::THREAD));
    pending::remove(IDX, 3);

    // Closed entry returns None.
    assert_eq!(v.write_entry(0, IDX, 0, 0, false), Some(3));
    assert_eq!(
        live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
        LiveObs::None
    );
}

#[test]
fn file_features_after_obj_init() {
    const CHILD: &str = "VMM_NT_TEST_OBJ_INIT_FILE_FEATURES";
    if let Ok(mode) = std::env::var(CHILD) {
        use crate::file::{
            FILE_CONSOLE_MODE, FILE_CONSOLE_RING, FILE_DIR_CACHE, FILE_HIDDEN_BIT, FILE_IO_DONE,
            FILE_IO_VEC, FILE_LOCAL_CREATE, FILE_LOCAL_LINK, FILE_LOCAL_OPEN, FILE_LOCAL_OVERWRITE,
            vmm_nt_file_features,
        };
        use crate::shmobj::{self, tag};

        let (d, dfd) = tmp_server_dir(&std::format!("obj-init-{mode}"));
        // SAFETY: the test's directory descriptor.
        let bell = unsafe { writer::vmm_ht_init(dfd, 0x1234) };
        assert!(bell >= 0, "server mirror");
        let pid = 0x68;
        let _p = Proc::new(pid);
        FETCHES.lock().unwrap().clear();
        FETCH_MODE.store(0, Ordering::Relaxed);
        shmobj::vmm_shared_fds_hook(Some(fetch_for_tests));

        assert!(!decided());
        if mode == "early" || mode == "early-default" {
            let before = vmm_nt_file_features();
            assert_eq!(before & FILE_LOCAL_OPEN, 0, "no mirror before init");
        }

        // SAFETY: NULL paths; VMMATE_SRV_SHM defaults on so the mirror comes from shmobj.
        let obj_f = unsafe { vmm_nt_obj_init(core::ptr::null(), core::ptr::null(), 0x1234, pid) };
        assert!(decided());
        assert_eq!(
            obj_f & (OBJ_MIRROR | OBJ_CACHE),
            OBJ_MIRROR | OBJ_CACHE,
            "obj features {obj_f:#x}"
        );
        let masks = FETCHES.lock().unwrap().clone();
        assert_eq!(masks.len(), 1, "one fetch request: {masks:?}");
        let want_ring = tag::bit(tag::CONRING_HDR) | tag::bit(tag::CONRING_DATA);
        let ff = vmm_nt_file_features();
        if mode.ends_with("-default") {
            assert_eq!(
                masks[0] & want_ring,
                0,
                "default mode must not ask for the console ring objects: {masks:#x?}"
            );
            assert_eq!(
                ff,
                FILE_IO_DONE | FILE_IO_VEC,
                "default file features {ff:#x}"
            );
        } else {
            assert_eq!(
                masks[0] & want_ring,
                want_ring,
                "fetch_once did not ask for the console ring objects: {masks:#x?}"
            );
            let want = FILE_LOCAL_OPEN
                | FILE_LOCAL_CREATE
                | FILE_LOCAL_LINK
                | FILE_LOCAL_OVERWRITE
                | FILE_DIR_CACHE
                | FILE_HIDDEN_BIT
                | FILE_CONSOLE_MODE
                | FILE_CONSOLE_RING;
            assert_eq!(
                ff & want,
                want,
                "file features {ff:#x} missing {:#x}",
                want & !ff
            );
        }

        shmobj::vmm_shared_fds_close();
        // SAFETY: the test's descriptors.
        unsafe {
            libc::close(bell);
            libc::close(dfd);
        }
        let _ = std::fs::remove_dir_all(&d);
        return;
    }

    for (mode, file_inproc) in [
        ("init", true),
        ("early", true),
        ("init-default", false),
        ("early-default", false),
    ] {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "obj::tests::file_features_after_obj_init",
            "--test-threads=1",
        ])
        .env(CHILD, mode);
        for var in [
            "VMMATE_SRV_SHM",
            "VMMATE_CON_RING",
            "VMMATE_NPIPE_INPROC",
            "VMMATE_NT",
            "VMMATE_NT_OBJ",
            "VMMATE_NT_FILE",
            "VMMATE_NT_ON",
            "VMMATE_NT_OFF",
            "VMMATE_NT_ONLY",
            "VMMATE_NT_VERIFY",
            "VMMATE_NT_OBJ_BELL",
            "VMMATE_HANDLEMIRROR",
        ] {
            cmd.env_remove(var);
        }
        if file_inproc {
            cmd.env("VMMATE_NT_ON", "file_inproc");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "child ({mode}): {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "child ({mode}) ran no test: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
