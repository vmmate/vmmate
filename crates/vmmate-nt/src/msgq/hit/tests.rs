// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Host tests of the hit-test cache: the table's rules, and the server's stamp reaching every live
//! msgq object.

use super::super::srv;
use super::*;
extern crate std;
use std::sync::Arc;
use std::vec::Vec;

const K: Key = Key {
    parent: 0x20,
    x: 100,
    y: 200,
    dpi: 96,
};

#[test]
fn an_answer_is_used_only_under_the_stamp_it_was_asked_with() {
    let t = Table::new();
    let mut out = [0u32; 127];
    assert_eq!(t.get(5, K, &mut out), None);
    assert!(t.put(5, K, &[0x30, 0x20], false).stored);
    assert_eq!(t.get(5, K, &mut out), Some(2));
    assert_eq!(&out[..2], &[0x30, 0x20]);
    assert_eq!(t.get(6, K, &mut out), None, "a window changed since");
    assert_eq!(t.get(0, K, &mut out), None, "stamp 0: the switch is off");
    assert_eq!(t.get(5, Key { x: 101, ..K }, &mut out), None);
    assert_eq!(t.get(5, Key { y: 201, ..K }, &mut out), None);
    assert_eq!(t.get(5, Key { dpi: 144, ..K }, &mut out), None);
    assert_eq!(t.get(5, Key { parent: 0x21, ..K }, &mut out), None);
}

#[test]
fn an_empty_answer_is_an_answer() {
    let t = Table::new();
    let mut out = [0u32; 4];
    assert!(t.put(9, K, &[], false).stored);
    assert_eq!(t.get(9, K, &mut out), Some(0));
}

#[test]
fn stamp_zero_and_long_lists_are_never_kept() {
    let t = Table::new();
    let mut out = [0u32; 127];
    assert!(!t.put(0, K, &[1], false).stored);
    let long: Vec<u32> = (1..=MAXH as u32 + 1).collect();
    assert!(!t.put(3, K, &long, false).stored);
    assert_eq!(t.get(3, K, &mut out), None);
    let full: Vec<u32> = (1..=MAXH as u32).collect();
    assert!(t.put(3, K, &full, false).stored);
    assert_eq!(t.get(3, K, &mut out), Some(MAXH));
    assert_eq!(&out[..MAXH], &full[..]);
}

#[test]
fn a_list_bigger_than_the_callers_buffer_is_a_miss() {
    let t = Table::new();
    let mut out = [0u32; 2];
    assert!(t.put(3, K, &[1, 2, 3], false).stored);
    assert_eq!(t.get(3, K, &mut out), None);
}

#[test]
fn an_older_answer_never_replaces_a_newer_one_for_the_same_key() {
    let t = Table::new();
    let mut out = [0u32; 8];
    assert!(t.put(8, K, &[0x40], false).stored);
    assert!(!t.put(7, K, &[0x41], false).stored);
    assert_eq!(t.get(8, K, &mut out), Some(1));
    assert_eq!(out[0], 0x40);
    assert!(t.put(9, K, &[0x42], false).stored);
    assert_eq!(t.get(9, K, &mut out), Some(1));
    assert_eq!(out[0], 0x42);
    assert_eq!(t.get(8, K, &mut out), None, "one entry per key");
}

#[test]
fn new_keys_take_the_slots_round_robin() {
    let t = Table::new();
    let mut out = [0u32; 8];
    for i in 0..=ENTRIES as i32 {
        assert!(t.put(4, Key { x: i, ..K }, &[i as u32], false).stored);
    }
    assert_eq!(
        t.get(4, Key { x: 0, ..K }, &mut out),
        None,
        "the oldest went"
    );
    for i in 1..=ENTRIES as i32 {
        assert_eq!(t.get(4, Key { x: i, ..K }, &mut out), Some(1));
        assert_eq!(out[0], i as u32);
    }
}

#[test]
fn verify_compares_with_the_entry_of_the_same_stamp_only() {
    let t = Table::new();
    assert_eq!(
        t.put(2, K, &[1, 2], true),
        Put {
            stored: true,
            same: None
        }
    );
    assert_eq!(t.put(2, K, &[1, 2], true).same, Some(true));
    assert_eq!(
        t.put(2, K, &[2, 1], true).same,
        Some(false),
        "z-order matters"
    );
    assert_eq!(t.put(2, K, &[2, 1, 3], true).same, Some(false));
    assert_eq!(
        t.put(3, K, &[9], true).same,
        None,
        "another stamp: nothing to compare"
    );
}

#[test]
fn a_busy_table_asks_the_server() {
    let t = Table::new();
    assert!(t.put(1, K, &[1], false).stored);
    t.lock.store(1, Ordering::Relaxed);
    let mut out = [0u32; 8];
    assert_eq!(t.get(1, K, &mut out), None);
    assert!(!t.put(1, K, &[1], false).stored);
    t.lock.store(0, Ordering::Relaxed);
    assert_eq!(t.get(1, K, &mut out), Some(1));
}

#[test]
fn readers_never_see_a_torn_list() {
    let t = Arc::new(Table::new());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..2u32)
        .map(|w| {
            let (t, stop) = (t.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut s = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    let n = (s % MAXH as u64) as u32 + 1;
                    let list: Vec<u32> = (0..n).map(|i| (s as u32) << 8 | i).collect();
                    t.put(s, Key { x: w as i32, ..K }, &list, false);
                    s += 1;
                }
            })
        })
        .collect();
    let mut out = [0u32; MAXH];
    for i in 0..100_000u64 {
        let w = (i % 2) as i32;
        for s in [i % 5000 + 1, i % 97 + 1] {
            if let Some(n) = t.get(s, Key { x: w, ..K }, &mut out) {
                assert_eq!(n as u64, s % MAXH as u64 + 1);
                for (k, h) in out[..n].iter().enumerate() {
                    assert_eq!(*h, (s as u32) << 8 | k as u32);
                }
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
}

/// A server object over its own shared anonymous mapping (the shm object's stand-in).
struct Obj(*mut srv::MsgqSrv, *mut u8);
// SAFETY: the object is only used by the thread that owns this value; the registry is locked.
unsafe impl Send for Obj {}
impl Obj {
    fn new() -> Obj {
        // SAFETY: a fresh shared anonymous mapping stands in for the shm object.
        let map = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                srv::SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANON,
                -1,
                0,
            )
        } as *mut u8;
        assert_ne!(map as *mut libc::c_void, libc::MAP_FAILED);
        // SAFETY: the mapping above.
        let s = unsafe { srv::vmm_msgq_srv_new(map) };
        assert!(!s.is_null());
        Obj(s, map)
    }
    fn stamp(&self) -> u64 {
        // SAFETY: the live mapping's header line, aligned 8.
        unsafe { AtomicU64::from_ptr(self.1.add(STAMP_OFF) as *mut u64) }.load(Ordering::Acquire)
    }
}
impl Drop for Obj {
    fn drop(&mut self) {
        // SAFETY: from vmm_msgq_srv_new, unused after this.
        unsafe { srv::vmm_msgq_srv_free(self.0) };
    }
}

#[test]
fn a_window_change_reaches_every_live_object_and_freed_ones_leave_the_registry() {
    let a = Obj::new();
    let b = Obj::new();
    let s1 = srv::wtree_bump();
    assert!(a.stamp() >= s1 && b.stamp() >= s1);
    drop(b);
    let c = Obj::new();
    let s2 = srv::wtree_bump();
    assert!(s2 > s1);
    assert!(a.stamp() >= s2 && c.stamp() >= s2);
    let objs: Vec<Obj> = (0..16).map(|_| Obj::new()).collect();
    let s3 = srv::wtree_bump();
    assert!(objs.iter().all(|o| o.stamp() >= s3));
    drop(objs);
    assert!(srv::wtree_bump() > s3);
    assert!(a.stamp() > s3);
}

#[test]
fn the_switch_is_on_by_default_so_a_new_object_gets_the_current_stamp() {
    assert!(srv::hit_on());
    srv::vmm_msgq_srv_wtree();
    let s = srv::wtree_bump();
    assert!(Obj::new().stamp() >= s);
}

#[test]
fn concurrent_objects_and_bumps_keep_the_registry_whole() {
    let threads: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..50 {
                    let o = Obj::new();
                    let s = srv::wtree_bump();
                    assert!(o.stamp() >= s);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

#[test]
fn a_stamp_read_before_a_change_never_serves_after_it() {
    // the protocol in one thread: read the stamp, ask (the server answers), a window changes
    // before the answer is kept, keep it under the old stamp: the next lookup must miss
    let o = Obj::new();
    let t = Table::new();
    let mut out = [0u32; 8];
    srv::wtree_bump();
    let before = o.stamp();
    let answer = [0x50u32];
    srv::wtree_bump();
    assert!(t.put(before, K, &answer, false).stored);
    assert_eq!(t.get(o.stamp(), K, &mut out), None);
}
