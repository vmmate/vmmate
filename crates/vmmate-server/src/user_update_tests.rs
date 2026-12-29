// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Update regions predicted in the client (patch 0061, `user_update.rs`) on hand-computed
//! cases: BeginPaint's `get_update_region` with its validation, `redraw_window`'s invalidation,
//! a kept move's repaint of the window and its parent, the overlay against later server
//! changes, and the hash the server checks. The Wine user32 / win32u suites in verify modes 1
//! and 2 are the oracle for the rest (`docs/perf/hotspots.md`).

use crate::layout::View;
use crate::tests::casemap;
use crate::user::*;
use crate::user_reader::overlay::{
    OP_PREDICT_REDRAW, OP_PREDICT_SWP, OP_PREDICT_UPDATE, OVERLAY_SIZE,
};
use crate::user_reader::update::upd_hash;
use crate::user_reader::*;
use crate::user_writer::*;

struct Mapping(*mut u8, usize);
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: mapped in `mapping`.
        unsafe { libc::munmap(self.0.cast(), self.1) };
    }
}
fn mapping(len: usize) -> Mapping {
    // SAFETY: anonymous zeroed mapping.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    Mapping(p.cast(), len)
}

const TID: u32 = 0x40;
const PID: u32 = 0x3c;
const D: u32 = 0x1_0020;
const T: u32 = 0x1_0022;
const C: u32 = 0x1_0024;
const WS_CHILD: u32 = 0x4000_0000;
// UPDATE_* and RDW_*
const U_NONCLIENT: u32 = 1;
const U_ERASE: u32 = 2;
const U_PAINT: u32 = 4;
const U_INTERNALPAINT: u32 = 8;
const U_NOCHILDREN: u32 = 0x20;
const U_NOREGION: u32 = 0x40;
const RDW_INVALIDATE: u32 = 1;
const RDW_ERASE: u32 = 4;

fn win(
    w: &mut Writer,
    h: u32,
    parent: u32,
    tid: u32,
    style: u32,
    window: [i32; 4],
    client: [i32; 4],
) {
    let extra = [0u8; 0];
    let win = WinIn {
        id: 0,
        instance: 0,
        user_data: 0,
        extra: extra.as_ptr(),
        rects: core::ptr::null(),
        handle: h,
        parent,
        owner: 0,
        flags: WF_LINKED,
        tid,
        style,
        ex_style: 0,
        last_active: h,
        priv_off: 0,
        priv_len: 0,
        nextra: 0,
        nrects: 0,
        visible: window,
        window,
        client,
        surface: window,
        paint: 0,
        pid: if tid != 0 { PID } else { 0 },
    };
    // SAFETY: valid pointers.
    assert!(unsafe { w.publish_win(&win) });
}

struct Env {
    _m: (Mapping, Mapping),
    w: Writer,
    r: Reader,
    ov: Vec<u64>,
    reply: Vec<u8>,
}

/// Desktop D (another thread's) > top-level T > child C (this thread's).
fn env() -> Env {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let cm = casemap();
    // SAFETY: fresh mappings.
    let mut w = unsafe { Writer::init(map.0, TOTAL_SIZE, rw.0, RW_SIZE, 7, &cm, 1) }.unwrap();
    let view = View {
        base: map.0,
        size: TOTAL_SIZE,
    };
    let rwv = View {
        base: rw.0,
        size: RW_SIZE,
    };
    let r = Reader::new(view, rwv, 7).unwrap();
    win(
        &mut w,
        D,
        0,
        0x10,
        WS_VISIBLE | WS_CLIPCHILDREN,
        [0, 0, 1000, 800],
        [0, 0, 1000, 800],
    );
    win(
        &mut w,
        T,
        D,
        TID,
        WS_VISIBLE | WS_CLIPCHILDREN,
        [100, 100, 500, 400],
        [104, 124, 496, 396],
    );
    win(
        &mut w,
        C,
        T,
        TID,
        WS_VISIBLE | WS_CHILD,
        [10, 10, 110, 60],
        [10, 10, 110, 60],
    );
    w.publish_children(D, &[[T, TID]]);
    w.publish_children(T, &[[C, TID]]);
    w.publish_children(C, &[]);
    for h in [D, T, C] {
        w.publish_update(h, 0, 96, 96, 0, &[]);
    }
    Env {
        _m: (map, rw),
        w,
        r,
        ov: vec![0u64; OVERLAY_SIZE / 8],
        reply: vec![0u8; 4096],
    }
}

impl Env {
    /// (predicted, flags, child, the region's rectangles)
    fn update(&mut self, h: u32, flags: u32) -> (bool, u32, u32, Vec<[i32; 4]>) {
        let mut c = UserCall::new(OP_PREDICT_UPDATE);
        c.tid = TID;
        c.pid = PID;
        c.overlay = self.ov.as_mut_ptr().cast();
        c.handle = h;
        c.flags = flags;
        c.reply = self.reply.as_mut_ptr();
        c.reply_max = self.reply.len() as u32;
        if !self.r.predict(&mut c) {
            return (false, 0, 0, vec![]);
        }
        assert_eq!(c.r_size, c.reply_size);
        let rects: Vec<[i32; 4]> = self.reply[..c.reply_size as usize]
            .chunks(16)
            .map(|b| {
                let v = |i: usize| i32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
                [v(0), v(1), v(2), v(3)]
            })
            .collect();
        // the hash the server checks
        let mut head = Vec::new();
        for v in [c.r_flags, c.r_handle, c.r_size] {
            head.extend_from_slice(&v.to_le_bytes());
        }
        let h0 = upd_hash(&head, 0);
        let want = if c.reply_size != 0 {
            upd_hash(&self.reply[..c.reply_size as usize], h0)
        } else {
            h0
        };
        assert_eq!(c.r_data, want);
        (true, c.r_flags, c.r_handle, rects)
    }

    fn redraw(&mut self, h: u32, flags: u32, rects: &[[i32; 4]]) -> bool {
        let data: Vec<u8> = rects
            .iter()
            .flatten()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut c = UserCall::new(OP_PREDICT_REDRAW);
        c.tid = TID;
        c.pid = PID;
        c.overlay = self.ov.as_mut_ptr().cast();
        c.handle = h;
        c.flags = flags;
        c.name = data.as_ptr();
        c.namelen = data.len() as u32;
        self.r.predict(&mut c)
    }

    /// The batch is sent: the overlay is emptied (ntdll: overlay[0], caret, update header).
    fn sent(&mut self) {
        self.ov[0] = 0;
        self.ov[7112 / 8] = 0;
        self.ov[7152 / 8] = 0;
    }
}

const BEGINPAINT: u32 = U_NONCLIENT | U_ERASE | U_PAINT | U_INTERNALPAINT | U_NOCHILDREN;

#[test]
fn update_region_validated_in_overlay() {
    let mut e = env();
    // C needs a full repaint with erase and frame (window coordinates)
    e.w.publish_update(
        C,
        PAINT_ERASE | PAINT_NONCLIENT,
        96,
        96,
        UF_REGION,
        &[[0, 0, 100, 50]],
    );
    let (ok, flags, child, rects) = e.update(C, BEGINPAINT);
    assert!(ok);
    assert_eq!((flags, child), (U_NONCLIENT | U_ERASE | U_PAINT, C));
    // screen: C at (10,10) in T's client, T's client at (104,124)
    assert_eq!(rects, vec![[114, 134, 214, 184]]);
    // validated: nothing left
    let (ok, flags, child, rects) = e.update(C, BEGINPAINT);
    assert!(ok);
    assert_eq!((flags, child, rects.len()), (0, C, 0));
    // the flags alone, too
    let (ok, flags, _, _) = e.update(C, U_PAINT | U_NOREGION);
    assert!(ok && flags == 0);
    // the server changes C (another thread invalidates it): the overlay's entry is stale
    e.w.publish_update(C, PAINT_ERASE, 96, 96, UF_REGION, &[[0, 0, 5, 5]]);
    assert!(!e.update(C, BEGINPAINT).0);
    e.sent();
    let (ok, flags, _, rects) = e.update(C, BEGINPAINT);
    assert!(ok);
    assert_eq!(
        (flags, rects),
        (U_ERASE | U_PAINT, vec![[114, 134, 119, 139]])
    );
}

#[test]
fn redraw_invalidates_in_overlay() {
    let mut e = env();
    assert!(e.redraw(C, RDW_INVALIDATE | RDW_ERASE, &[]));
    let (ok, flags, child, rects) = e.update(C, BEGINPAINT);
    assert!(ok);
    assert_eq!((flags, child), (U_ERASE | U_PAINT, C));
    assert_eq!(rects, vec![[114, 134, 214, 184]]);
    // part of the client area (client coordinates), cropped to the window
    assert!(e.redraw(C, RDW_INVALIDATE, &[[90, 40, 200, 70]]));
    let (ok, flags, _, rects) = e.update(C, BEGINPAINT);
    assert!(ok);
    assert_eq!((flags, rects), (U_PAINT, vec![[204, 174, 214, 184]]));
    // T clips its children: T's own repaint is T's
    assert!(e.redraw(T, RDW_INVALIDATE | RDW_ERASE, &[[0, 0, 10, 10]]));
    let (ok, flags, child, _) = e.update(C, BEGINPAINT);
    assert!(ok && flags == 0 && child == C);
    let (ok, flags, child, rects) = e.update(T, BEGINPAINT);
    assert!(ok);
    assert_eq!(
        (flags, child, rects),
        (U_ERASE | U_PAINT, T, vec![[104, 124, 114, 134]])
    );
    // an update state the overlay does not hold: unknown until the batch is sent
    e.w.invalidate(key_of(KIND_UPDATE, handle_index(C).unwrap()));
    assert!(!e.redraw(C, RDW_INVALIDATE, &[]));
}

#[test]
fn kept_move_repaints() {
    let mut e = env();
    // C moves right by 20 inside T, its client area valid (copied with it): only the part of T
    // that C left is repainted, on T (expose_window's parent part; T's client coordinates
    // 10..30 x 10..60)
    let new = [30, 10, 130, 60];
    // the request's extra rectangles: visible, surface, valid
    let data: Vec<u8> = [new, new, new]
        .iter()
        .flatten()
        .flat_map(|v: &i32| v.to_le_bytes())
        .collect();
    let mut c = UserCall::new(OP_PREDICT_SWP);
    c.tid = TID;
    c.pid = PID;
    c.overlay = e.ov.as_mut_ptr().cast();
    c.handle = C;
    c.flags = 0x0004 | 0x0010; // SWP_NOZORDER | SWP_NOACTIVATE
    c.in_rects[..4].copy_from_slice(&new);
    c.in_rects[4..8].copy_from_slice(&new);
    c.in_rects[8..12].copy_from_slice(&new);
    c.in_rects[12..16].copy_from_slice(&new);
    c.in_len = 3;
    c.name = data.as_ptr();
    c.namelen = data.len() as u32;
    c.reply_max = 96; // monitor DPI
    assert!(e.r.predict(&mut c));
    let (ok, flags, child, rects) = e.update(T, BEGINPAINT);
    assert!(ok);
    assert_eq!((flags, child), (U_ERASE | U_PAINT, T));
    assert_eq!(rects, vec![[114, 134, 134, 184]]);
    // C itself kept its bits: nothing to paint
    let (ok, flags, _, _) = e.update(C, BEGINPAINT);
    assert!(ok && flags == 0);
}

/// Verify mode's race accounting (patch 0061): the records the server drops while it runs a
/// thread's requests count for that thread, the others' only in the total.
#[test]
fn drops_count_per_thread() {
    let mut e = env();
    let (all0, own0) = e.r.drops(TID);
    e.w.set_thread(TID);
    e.w.invalidate(key_of(KIND_UPDATE, handle_index(C).unwrap()));
    e.w.invalidate(key_of(KIND_UPDATE, handle_index(C).unwrap())); // gone already: no drop
    e.w.set_thread(0x50);
    e.w.invalidate(key_of(KIND_UPDATE, handle_index(T).unwrap()));
    e.w.set_thread(0);
    e.w.invalidate(key_of(KIND_UPDATE, handle_index(D).unwrap()));
    let (all1, own1) = e.r.drops(TID);
    assert_eq!((all1 - all0, own1 - own0), (3, 1));
    assert_eq!(e.w.drops(TID), (all1, own1));
    assert_eq!(e.r.drops(0x50).1, 1);
}
