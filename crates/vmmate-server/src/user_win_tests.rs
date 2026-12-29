// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The user mirror's window records against a model of the server's window tree (a second port
//! of `get_window_info`, `get_window_tree`, `get_window_list` and `get_window_region` from
//! `server/window.c`, written separately from the reader): random trees, links, unlinks,
//! reparenting, destruction with handle reuse, field changes, last-active links, threads
//! detached, with patch 0049's invalidation rules, and reads with random reply sizes, offsets,
//! thread filters and truncated handles. Every read the mirror serves must equal the model's.

use crate::layout::View;
use crate::region::{Rect, Region};
use crate::tests::{Rng, casemap};
use crate::user::*;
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

const INSTANCE: u64 = 0x40_0000;

/// A window of the model (`struct window`, the fields the records hold).
#[derive(Clone)]
struct MWin {
    full: u32,
    parent: Option<usize>,
    owner: u32,
    linked: bool,
    unicode: bool,
    tid: u32,
    style: u32,
    ex_style: u32,
    last_active: u32,
    id: u64,
    user_data: u64,
    priv_off: i32,
    priv_len: i32,
    extra: Vec<u8>,
    region: Option<Vec<[i32; 4]>>,
    visible: [i32; 4],
    window: [i32; 4],
    client: [i32; 4],
    surface: [i32; 4],
    paint: u32,
    pid: u32,
    /// linked children in Z-order (indices into `wins`)
    children: Vec<usize>,
    alive: bool,
}

struct Model {
    wins: Vec<MWin>,
    /// user handle table: index -> (generation, window)
    handles: Vec<(u16, Option<usize>)>,
    w: Writer,
    r: Reader,
    rng: Rng,
    /// phase 4b: the reading thread's overlay (null: none) and the windows its kept writes touched
    ov: *mut u8,
    kept: Vec<usize>,
    toplevel_served: u64,
}

impl Model {
    fn by_handle(&self, h: u32) -> Option<usize> {
        let i = handle_index(h)? as usize;
        let (g, o) = self.handles.get(i)?;
        let w = (*o)?;
        let hg = (h >> 16) as u16;
        (hg == 0 || hg == 0xffff || hg == *g).then_some(w)
    }
    fn pick(&mut self) -> Option<usize> {
        let a: Vec<usize> = (0..self.wins.len())
            .filter(|&i| self.wins[i].alive)
            .collect();
        (!a.is_empty()).then(|| a[self.rng.below(a.len())])
    }
    fn changed(&mut self, i: usize) {
        let h = self.wins[i].full;
        self.w
            .invalidate(key_of(KIND_WIN, handle_index(h).unwrap()));
    }
    fn kids_changed(&mut self, p: Option<usize>) {
        if let Some(p) = p {
            let h = self.wins[p].full;
            self.w
                .invalidate(key_of(KIND_CHILDREN, handle_index(h).unwrap()));
        }
    }
    fn create(&mut self, parent: Option<usize>) -> usize {
        let wi = self.wins.len();
        let free = self.handles.iter().position(|(_, o)| o.is_none());
        let i = match free {
            Some(i) if self.rng.below(2) == 0 => {
                let g = self.handles[i].0.wrapping_add(1);
                self.handles[i] = (if g == 0 || g == 0xffff { 1 } else { g }, Some(wi));
                i
            }
            _ => {
                self.handles.push((1, Some(wi)));
                self.handles.len() - 1
            }
        };
        let full = ((i as u32) << 1) + 0x20 + ((self.handles[i].0 as u32) << 16);
        let n = self.rng.below(3) * 8;
        let extra: Vec<u8> = (0..n).map(|_| self.rng.next() as u8).collect();
        let tid = [0x30, 0x34, 0x38][self.rng.below(3)];
        let (style, ex_style, id) = (
            self.rng.next() as u32,
            self.rng.next() as u32 & !WS_EX_LAYOUTRTL,
            self.rng.below(100) as u64,
        );
        self.wins.push(MWin {
            full,
            parent,
            owner: 0,
            linked: false,
            unicode: true,
            tid,
            style,
            ex_style,
            last_active: full,
            id,
            user_data: 0,
            priv_off: 0,
            priv_len: 0,
            extra,
            region: None,
            visible: [0, 0, 10, 10],
            window: [0, 0, 10, 10],
            client: [1, 1, 9, 9],
            surface: [0, 0, 10, 10],
            paint: PAINT_HAS_SURFACE,
            pid: 0x20,
            children: vec![],
            alive: true,
        });
        wi
    }
    fn link(&mut self, wi: usize) {
        let Some(p) = self.wins[wi].parent else {
            return;
        };
        self.changed(wi);
        self.kids_changed(Some(p));
        self.wins[p].children.retain(|&c| c != wi);
        let pos = self.rng.below(self.wins[p].children.len() + 1);
        self.wins[p].children.insert(pos, wi);
        self.wins[wi].linked = true;
    }
    fn unlink(&mut self, wi: usize) {
        let p = self.wins[wi].parent;
        self.changed(wi);
        self.kids_changed(p);
        if let Some(p) = p {
            self.wins[p].children.retain(|&c| c != wi);
        }
        self.wins[wi].linked = false;
    }
    fn reparent(&mut self, wi: usize, np: usize) {
        let mut a = Some(np);
        while let Some(x) = a {
            if x == wi {
                return; // no cycles (the server's STATUS_INVALID_PARAMETER)
            }
            a = self.wins[x].parent;
        }
        if self.wins[wi].parent.is_none() {
            return;
        }
        self.unlink(wi);
        self.wins[wi].parent = Some(np);
        self.link(wi);
    }
    fn destroy(&mut self, wi: usize) {
        if self.wins[wi].parent.is_none() || !self.wins[wi].alive {
            return;
        }
        for c in self.wins[wi].children.clone() {
            self.destroy(c);
        }
        self.unlink(wi);
        let h = self.wins[wi].full;
        self.w.handle_changed(h); // free_user_entry
        self.wins[wi].alive = false;
        let i = handle_index(h).unwrap() as usize;
        self.handles[i].1 = None;
    }
    fn mutate(&mut self, wi: usize) {
        self.changed(wi);
        let k = self.rng.below(8);
        let (b, v) = (self.rng.below(32), self.rng.next());
        let w = &mut self.wins[wi];
        match k {
            0 => w.style ^= 1 << b,
            1 => w.ex_style ^= (1 << b) & !WS_EX_LAYOUTRTL,
            2 => w.user_data = v,
            3 if !w.extra.is_empty() => {
                let i = (v as usize) % w.extra.len();
                w.extra[i] = v as u8;
            }
            4 => {
                w.region =
                    [None, Some(vec![]), Some(vec![[0, 0, 5, 5], [0, 5, 9, 9]])][b % 3].clone()
            }
            5 => (w.priv_off, w.priv_len) = [(0, 0), (4, 4), (8, 8)][b % 3],
            6 => w.visible = [b as i32, 0, 60, 70],
            7 if b % 2 == 0 => {
                // patch 0053: geometry, paint flags and the owning process
                let g = rand_geom(&mut self.rng);
                let w = &mut self.wins[wi];
                (w.window, w.client, w.visible, w.surface) = g;
                w.paint = [
                    0,
                    PAINT_HAS_SURFACE,
                    PAINT_HAS_PIXEL_FORMAT,
                    PAINT_PIXEL_FORMAT_CHILD,
                    0x103,
                ][b % 5];
                w.pid = [0x20, 0x24][(v % 2) as usize];
                w.style ^= [WS_VISIBLE, WS_CLIPSIBLINGS, WS_CLIPCHILDREN, WS_MINIMIZE]
                    [(v as usize >> 3) % 4];
                w.ex_style ^= [0, WS_EX_TRANSPARENT][(v as usize >> 5) % 2];
            }
            _ => w.unicode = !w.unicode,
        }
    }

    // ---- the server's publishing after a read it answered itself
    fn publish_win(&mut self, wi: usize) {
        let m = &self.wins[wi];
        if !m.alive {
            return;
        }
        let rects: Vec<i32> = match &m.region {
            Some(r) if r.is_empty() => vec![0; 4], // get_region_data: one empty rectangle
            Some(r) => r.iter().flatten().copied().collect(),
            None => vec![],
        };
        let win = WinIn {
            id: m.id,
            instance: INSTANCE,
            user_data: m.user_data,
            extra: m.extra.as_ptr(),
            rects: rects.as_ptr(),
            handle: m.full,
            parent: m.parent.map_or(0, |p| self.wins[p].full),
            owner: m.owner,
            flags: (m.linked as u32) * WF_LINKED
                + (m.unicode as u32) * WF_UNICODE
                + (m.region.is_some() as u32) * WF_REGION,
            tid: m.tid,
            style: m.style,
            ex_style: m.ex_style,
            last_active: m.last_active,
            priv_off: m.priv_off,
            priv_len: m.priv_len,
            nextra: m.extra.len() as u32,
            nrects: (rects.len() / 4) as u32,
            visible: m.visible,
            window: m.window,
            client: m.client,
            surface: m.surface,
            paint: m.paint,
            pid: m.pid,
        };
        // SAFETY: valid pointers.
        unsafe { self.w.publish_win(&win) };
    }
    fn publish_kids(&mut self, wi: usize) {
        if !self.wins[wi].alive {
            return;
        }
        let pairs: Vec<[u32; 2]> = self.wins[wi]
            .children
            .iter()
            .map(|&c| [self.wins[c].full, self.wins[c].tid])
            .collect();
        self.w.publish_children(self.wins[wi].full, &pairs);
    }

    // ---- the model's answers
    fn info(&self, h: u32, off: i32, size: u32) -> Option<(u32, i32, u64)> {
        let w = &self.wins[self.by_handle(h)?];
        let la = match self.by_handle(w.last_active) {
            Some(x) if self.wins[x].full == w.last_active => w.last_active,
            _ => w.full,
        };
        let v = match off {
            -16 => w.style as u64,
            -20 => w.ex_style as u64,
            -12 => w.id,
            -6 => INSTANCE,
            -4 => w.unicode as u64,
            -21 => w.user_data,
            _ => {
                let n = w.extra.len() as i32;
                if size > 8
                    || off < 0
                    || off > n - size as i32
                    || (off < w.priv_off + w.priv_len && off + size as i32 >= w.priv_off)
                {
                    return None; // ERROR_INVALID_INDEX
                }
                let mut b = [0u8; 8];
                b[..size as usize]
                    .copy_from_slice(&w.extra[off as usize..off as usize + size as usize]);
                u64::from_le_bytes(b)
            }
        };
        Some((la, w.unicode as i32, v))
    }
    fn tree(&self, h: u32) -> Option<[u32; 8]> {
        let wi = self.by_handle(h)?;
        let w = &self.wins[wi];
        let full = |i: usize| self.wins[i].full;
        let mut t = [0u32; 8];
        if let Some(p) = w.parent {
            t[0] = full(p);
            t[1] = w.owner;
            let sib = &self.wins[p].children;
            if w.linked {
                let i = sib.iter().position(|&c| c == wi).unwrap();
                t[2] = sib.get(i + 1).map_or(0, |&c| full(c));
                t[3] = if i > 0 { full(sib[i - 1]) } else { 0 };
            }
            t[4] = sib.first().map_or(0, |&c| full(c));
            t[5] = sib.last().map_or(0, |&c| full(c));
        }
        t[6] = w.children.first().map_or(0, |&c| full(c));
        t[7] = w.children.last().map_or(0, |&c| full(c));
        Some(t)
    }
    fn list(&self, h: u32, tid: u32, children: bool) -> Option<Vec<u32>> {
        fn rec(m: &Model, p: usize, tid: u32, out: &mut Vec<u32>) {
            for &c in &m.wins[p].children {
                if tid == 0 || m.wins[c].tid == tid {
                    out.push(m.wins[c].full);
                }
                rec(m, c, tid, out);
            }
        }
        let wi = self.by_handle(h)?;
        let mut out = vec![];
        if children {
            rec(self, wi, tid, &mut out);
        } else {
            let p = self.wins[wi].parent?;
            if !self.wins[wi].linked {
                return None;
            }
            let sib = &self.wins[p].children;
            let i = sib.iter().position(|&c| c == wi).unwrap();
            out.extend(
                sib[i..]
                    .iter()
                    .filter(|&&c| tid == 0 || self.wins[c].tid == tid)
                    .map(|&c| self.wins[c].full),
            );
        }
        Some(out)
    }

    // ---- phase 4b: kept writes (the server's handlers, a second port over the model)

    /// The batch reaches the server: the kept writes' records are dropped, the overlay emptied.
    fn flush(&mut self) {
        for wi in std::mem::take(&mut self.kept) {
            self.changed(wi);
            let p = self.wins[wi].parent;
            self.kids_changed(p);
        }
        if !self.ov.is_null() {
            // SAFETY: the test's overlay buffer.
            unsafe { core::ptr::write_bytes(self.ov, 0, 8) };
        }
    }
    /// link_window( win, WINPTR_TOP / WINPTR_BOTTOM )
    fn m_link_top(&mut self, wi: usize, bottom: bool) {
        let p = self.wins[wi].parent.unwrap();
        self.wins[p].children.retain(|&c| c != wi);
        let owner = self.wins[wi].owner;
        let mut ex = self.wins[wi].ex_style;
        let pos = if bottom {
            ex &= !0x8;
            self.wins[p].children.len()
        } else if ex & 0x8 == 0 {
            let mut pos = 0;
            for &c in &self.wins[p].children {
                if self.wins[c].ex_style & 0x8 == 0 {
                    break;
                }
                if self.wins[c].full == owner {
                    ex |= 0x8;
                    break;
                }
                pos += 1;
            }
            pos
        } else {
            0
        };
        self.wins[p].children.insert(pos, wi);
        self.wins[wi].linked = true;
        self.wins[wi].ex_style = ex;
    }
    /// One kept write on window `wi` by its own thread: predicted with the overlay, then (when
    /// predicted) applied to the model and its reply compared.
    fn kept_write(&mut self, wi: usize, predicted: &mut [u64; 3], asked: &mut [u64; 3]) {
        let m = self.wins[wi].clone();
        if !m.alive || m.parent.is_none() || m.tid == 0 {
            return;
        }
        let mut c = UserCall::new(0);
        c.handle = m.full;
        c.tid = m.tid;
        c.pid = m.pid;
        c.overlay = self.ov;
        let k = self.rng.below(3);
        asked[k] += 1;
        match k {
            0 => {
                c.op = crate::user_reader::overlay::OP_PREDICT_SWP;
                let (w, cl, v, sf) = rand_geom(&mut self.rng);
                c.in_rects[..4].copy_from_slice(&w);
                c.in_rects[4..8].copy_from_slice(&cl);
                c.in_rects[8..12].copy_from_slice(&v);
                c.in_rects[12..16].copy_from_slice(&sf);
                c.in_len = [0, 1, 2, 3][self.rng.below(4)];
                c.flags = [0x14, 0x15, 0x55, 0x95, 0x10, 0x18, 0x57][self.rng.below(7)];
                c.atom = [0, 0, 1, 0x1234][self.rng.below(4)];
                c.offset = [0, 1, 1, 2][self.rng.below(4)];
                if !self.r.predict(&mut c) {
                    return;
                }
                predicted[0] += 1;
                let (visible, surface) = match c.in_len {
                    0 => (w, w),
                    1 => (v, v),
                    _ => (v, sf),
                };
                if c.flags & 4 == 0 {
                    self.m_link_top(wi, c.atom == 1);
                }
                let x = &mut self.wins[wi];
                (x.window, x.client, x.visible, x.surface) = (w, cl, visible, surface);
                if c.flags & 0x40 != 0 {
                    x.style |= WS_VISIBLE;
                } else if c.flags & 0x80 != 0 {
                    x.style &= !WS_VISIBLE;
                }
                x.paint = (x.paint & !PAINT_CLIENT_FLAGS) | (c.offset as u32 & PAINT_CLIENT_FLAGS);
                // reply: get_top_clipping_window, is_visible
                let mut top = wi;
                loop {
                    let t = &self.wins[top];
                    let own = t.paint & PAINT_HAS_SURFACE != 0 && t.tid != 0 && t.pid == c.pid;
                    match t.parent {
                        Some(pp) if !own && !self.m_is_desktop(pp) => top = pp,
                        _ => break,
                    }
                }
                let sw =
                    if self.m_visible_chain(top) && self.wins[top].paint & PAINT_HAS_SURFACE != 0 {
                        self.wins[top].full
                    } else {
                        0
                    };
                assert_eq!(
                    (c.r_flags, c.r_size, c.r_handle),
                    (self.wins[wi].style, self.wins[wi].ex_style, sw),
                    "set_window_pos {:#x} flags {:#x}",
                    m.full,
                    c.flags
                );
            }
            1 => {
                c.op = crate::user_reader::overlay::OP_PREDICT_INFO;
                c.offset = [-16, -20, -12, -21, -4, 0, 4, 8][self.rng.below(8)];
                c.size = [4, 8, 2][self.rng.below(3)];
                c.in_value = self.rng.next();
                if !self.r.predict(&mut c) {
                    return;
                }
                predicted[1] += 1;
                let v = c.in_value;
                let x = &mut self.wins[wi];
                let old = match c.offset {
                    -16 => {
                        let o = x.style as u64;
                        x.style = v as u32;
                        let ex = x.ex_style;
                        x.ex_style = if ex & 1 != 0 {
                            ex | 0x100
                        } else if ex & 0x20000 != 0 {
                            ex & !0x100
                        } else if x.style & (0x40_0000 | 0x4_0000) != 0 {
                            ex | 0x100
                        } else {
                            ex & !0x100
                        };
                        o
                    }
                    -20 => {
                        let o = x.ex_style as u64;
                        x.ex_style = if x.linked {
                            (v as u32 & !0x8) | (x.ex_style & 0x8)
                        } else {
                            v as u32
                        };
                        o
                    }
                    -12 => std::mem::replace(&mut x.id, v),
                    -21 => std::mem::replace(&mut x.user_data, v),
                    -4 => {
                        let o = x.unicode as u64;
                        x.unicode = v != 0;
                        o
                    }
                    off => {
                        let (off, n) = (off as usize, c.size as usize);
                        let mut b = [0u8; 8];
                        b[..n].copy_from_slice(&x.extra[off..off + n]);
                        x.extra[off..off + n].copy_from_slice(&v.to_le_bytes()[..n]);
                        u64::from_le_bytes(b)
                    }
                };
                assert_eq!(c.r_data, old, "set_window_info {:#x} {}", m.full, c.offset);
            }
            _ => {
                c.op = crate::user_reader::overlay::OP_PREDICT_INIT;
                c.flags = self.rng.next() as u32;
                c.size = self.rng.next() as u32 & !WS_EX_LAYOUTRTL;
                c.in_value = self.rng.below(2) as u64;
                if !self.r.predict(&mut c) {
                    return;
                }
                predicted[2] += 1;
                let x = &mut self.wins[wi];
                x.style = c.flags;
                x.ex_style = c.size;
                x.unicode = c.in_value != 0;
            }
        }
        self.kept.push(wi);
    }

    // ---- phase 4a: the server's region computations, a second port over the model
    fn rect(a: [i32; 4]) -> Rect {
        Rect::new(a[0], a[1], a[2], a[3])
    }
    fn rgn(r: &Rect) -> Region {
        let mut x = Region::new();
        x.set_rect(r);
        x
    }
    /// intersect_window_region over the model's window region
    fn m_win_rgn(&self, wi: usize, r: Region) -> Region {
        let w = &self.wins[wi];
        let Some(rg) = &w.region else { return r };
        let rects: Vec<Rect> = rg.iter().map(|x| Self::rect(*x)).collect();
        let wr = Region::from_rects(&rects).unwrap();
        let mut r = r;
        r.offset(-w.window[0], -w.window[1]);
        let mut r = r.intersect(&wr).unwrap();
        r.offset(w.window[0], w.window[1]);
        r
    }
    fn m_visible_chain(&self, wi: usize) -> bool {
        let mut x = wi;
        loop {
            if self.wins[x].style & WS_VISIBLE == 0 {
                return false;
            }
            let Some(p) = self.wins[x].parent else {
                return true;
            };
            if self.wins[p].style & WS_MINIMIZE != 0 {
                return false;
            }
            x = p;
        }
    }
    fn m_is_desktop(&self, wi: usize) -> bool {
        self.wins[wi].parent.is_none()
    }
    fn m_client_region(&self, wi: usize) -> Region {
        let w = &self.wins[wi];
        Self::rgn(
            &Self::rect(w.window)
                .intersect(&Self::rect(w.client))
                .intersect(&Self::rect(w.surface)),
        )
    }
    fn m_clip_children(
        &self,
        p: usize,
        last: Option<usize>,
        mut region: Region,
        ox: i32,
        oy: i32,
    ) -> Region {
        for &c in &self.wins[p].children {
            if Some(c) == last {
                break;
            }
            let w = &self.wins[c];
            if w.style & WS_VISIBLE == 0 || w.ex_style & WS_EX_TRANSPARENT != 0 {
                continue;
            }
            let mut t = self.m_win_rgn(c, Self::rgn(&Self::rect(w.visible)));
            t.offset(ox, oy);
            region = region.subtract(&t).unwrap();
            if region.is_empty() {
                break;
            }
        }
        region
    }
    fn m_visible_region(&self, wi: usize, flags: u32) -> Region {
        if !self.m_visible_chain(wi) {
            return Region::new();
        }
        let w = &self.wins[wi];
        if self.m_is_desktop(wi) {
            return Self::rgn(&Self::rect(w.window));
        }
        let parent = w.parent.unwrap();
        let mut region = if flags & DCX_PARENTCLIP != 0 && !self.m_is_desktop(parent) {
            let mut r = self.m_client_region(parent);
            r.offset(-self.wins[parent].client[0], -self.wins[parent].client[1]);
            r
        } else if flags & DCX_WINDOW != 0 {
            self.m_win_rgn(
                wi,
                Self::rgn(&Self::rect(w.visible).intersect(&Self::rect(w.surface))),
            )
        } else {
            self.m_win_rgn(wi, self.m_client_region(wi))
        };
        if flags & DCX_CLIPCHILDREN != 0 {
            region = self.m_clip_children(wi, None, region, w.client[0], w.client[1]);
        }
        let (mut ox, mut oy) = (w.window[0], w.window[1]);
        let mut x = wi;
        while !self.m_is_desktop(self.wins[x].parent.unwrap()) {
            let p = self.wins[x].parent.unwrap();
            if self.wins[x].style & WS_CLIPSIBLINGS != 0 {
                region = self.m_clip_children(p, Some(x), region, 0, 0);
                if region.is_empty() {
                    break;
                }
            }
            x = p;
            let c = self.wins[x].client;
            ox += c[0];
            oy += c[1];
            region.offset(c[0], c[1]);
            let tmp = self.m_win_rgn(x, self.m_client_region(x));
            region = region.intersect(&tmp).unwrap();
            if region.is_empty() {
                break;
            }
        }
        region.offset(-ox, -oy);
        region
    }
    /// client_to_screen offset from window `from` up to (not through) the desktop
    fn m_to_screen(&self, from: Option<usize>) -> (i32, i32) {
        let (mut x, mut y) = (0, 0);
        let mut w = from;
        while let Some(i) = w {
            if self.m_is_desktop(i) {
                break;
            }
            x += self.wins[i].client[0];
            y += self.wins[i].client[1];
            w = self.wins[i].parent;
        }
        (x, y)
    }
    /// get_visible_region: (top_win, top_rect, win_rect, paint_flags, region in screen coordinates)
    fn m_vis(&self, wi: usize, flags: u32, pid: u32) -> (u32, [i32; 4], [i32; 4], u32, Region) {
        let mut top = wi;
        loop {
            let t = &self.wins[top];
            let own = t.paint & PAINT_HAS_SURFACE != 0 && t.tid != 0 && t.pid == pid;
            match t.parent {
                Some(p) if !own && !self.m_is_desktop(p) => top = p,
                _ => break,
            }
        }
        let mut region = self.m_visible_region(wi, flags);
        let w = &self.wins[wi];
        let mut top_rect = Self::rect(self.wins[top].surface);
        let win_rect = if !self.m_is_desktop(wi) {
            let (x, y) = self.m_to_screen(w.parent);
            region.offset(w.window[0] + x, w.window[1] + y);
            let (tx, ty) = self.m_to_screen(self.wins[top].parent);
            top_rect.offset(tx, ty);
            let mut wr = Self::rect(if flags & DCX_WINDOW != 0 {
                w.window
            } else {
                w.client
            });
            wr.offset(x, y);
            wr
        } else {
            Rect::new(0, 0, w.client[2] - w.client[0], w.client[3] - w.client[1])
        };
        let a = |r: Rect| [r.left, r.top, r.right, r.bottom];
        (
            self.wins[top].full,
            a(top_rect),
            a(win_rect),
            w.paint & PAINT_CLIENT_FLAGS,
            region,
        )
    }
    fn m_pf_children(
        &self,
        p: usize,
        clip0: &Region,
        mut region: Region,
        ox: i32,
        oy: i32,
    ) -> Region {
        for &c in self.wins[p].children.iter().rev() {
            let w = &self.wins[c];
            if w.style & WS_VISIBLE == 0 || w.ex_style & WS_EX_TRANSPARENT != 0 {
                continue;
            }
            let mut clip = self.m_win_rgn(c, Self::rgn(&Self::rect(w.visible)));
            clip.offset(ox, oy);
            clip = clip.intersect(clip0).unwrap();
            region = region.union(&clip).unwrap();
            if w.paint & (PAINT_HAS_PIXEL_FORMAT | PAINT_PIXEL_FORMAT_CHILD) == 0 {
                continue;
            }
            let mut clip = self.m_win_rgn(c, Self::rgn(&Self::rect(w.client)));
            clip.offset(ox, oy);
            clip = clip.intersect(clip0).unwrap();
            if w.paint & PAINT_HAS_PIXEL_FORMAT != 0 {
                region = region.subtract(&clip).unwrap();
            }
            region = self.m_pf_children(c, &clip, region, ox + w.client[0], oy + w.client[1]);
        }
        region
    }
    /// get_window_region with surface: None for a window that is not visible (no data)
    fn m_surface(&self, wi: usize) -> Option<Region> {
        if !self.m_visible_chain(wi) {
            return None;
        }
        let w = &self.wins[wi];
        let mut region = self.m_win_rgn(wi, Self::rgn(&Self::rect(w.visible)));
        let clip = self.m_win_rgn(wi, Self::rgn(&Self::rect(w.client)));
        if w.paint & PAINT_HAS_PIXEL_FORMAT != 0 {
            region = region.subtract(&clip).unwrap();
        }
        let (ox, oy) = if self.m_is_desktop(wi) {
            (0, 0)
        } else {
            (w.client[0], w.client[1])
        };
        Some(self.m_pf_children(wi, &clip, region, ox, oy))
    }
    /// the server's vmm_publish_geom
    fn publish_geom(&mut self, wi: usize, surface: bool) {
        let mut w = Some(wi);
        while let Some(x) = w {
            self.publish_win(x);
            if self.wins[x].parent.is_none() {
                break;
            }
            self.publish_kids(x);
            for c in self.wins[x].children.clone() {
                self.publish_win(c);
            }
            w = self.wins[x].parent;
        }
        if surface {
            let mut stack = vec![wi];
            while let Some(y) = stack.pop() {
                self.publish_kids(y);
                for c in self.wins[y].children.clone() {
                    self.publish_win(c);
                    if self.wins[c].paint & (PAINT_HAS_PIXEL_FORMAT | PAINT_PIXEL_FORMAT_CHILD) != 0
                    {
                        stack.push(c);
                    }
                }
            }
        }
    }
    fn region_bytes(r: &Region) -> Vec<u8> {
        r.reply_rects()
            .iter()
            .flat_map(|x| [x.left, x.top, x.right, x.bottom])
            .flat_map(|v| v.to_le_bytes())
            .collect()
    }
    fn check_region_read(
        &mut self,
        kind: usize,
        buf: &mut [u8],
        served: &mut [u64; 6],
        asked: &mut [u64; 6],
    ) {
        let Some(x) = self.pick() else { return };
        let h = self.wins[x].full;
        let surface = kind == 5;
        let mut c = UserCall::new(if surface {
            OP_WIN_REGION
        } else {
            OP_VIS_REGION
        });
        c.handle = h;
        c.reply = buf.as_mut_ptr();
        c.reply_max = [16u32, 64, 4096, 4096][self.rng.below(4)];
        c.flags = if surface {
            1
        } else {
            [
                0,
                DCX_WINDOW,
                DCX_CLIPCHILDREN,
                DCX_WINDOW | DCX_CLIPCHILDREN,
                DCX_PARENTCLIP,
            ][self.rng.below(5)]
        };
        c.pid = [0x20, 0x24][self.rng.below(2)];
        c.overlay = self.ov;
        asked[kind] += 1;
        if !self.r.serve(&mut c) {
            self.flush();
            self.publish_geom(x, surface);
            return;
        }
        served[kind] += 1;
        let (want_region, want_size) = if surface {
            assert_eq!(
                c.r_rect, self.wins[x].visible,
                "surface visible_rect {h:#x}"
            );
            match self.m_surface(x) {
                None => {
                    assert_eq!(
                        (c.r_size, c.reply_size, c.error),
                        (0, 0, 0),
                        "hidden {h:#x}"
                    );
                    return;
                }
                Some(r) => {
                    let b = Self::region_bytes(&r);
                    let n = b.len() as u32;
                    (b, n)
                }
            }
        } else {
            let (top, top_rect, win_rect, paint, r) = self.m_vis(x, c.flags, c.pid);
            assert_eq!(
                (c.r_handle, c.r_rect, c.r_rect2, c.r_flags),
                (top, top_rect, win_rect, paint),
                "vis {h:#x} {:#x}",
                c.flags
            );
            let b = Self::region_bytes(&r);
            let n = b.len() as u32;
            (b, n)
        };
        assert_eq!(c.r_size, want_size, "region size {h:#x}");
        if c.reply_max >= want_size {
            assert_eq!((c.reply_size, c.error), (want_size, 0));
            assert_eq!(
                &buf[..want_size as usize],
                want_region.as_slice(),
                "region {h:#x} surface {surface}"
            );
        } else {
            assert_eq!((c.reply_size, c.error), (0, STATUS_BUFFER_OVERFLOW));
        }
    }

    fn check_read(
        &mut self,
        kind: usize,
        buf: &mut [u8],
        served: &mut [u64; 4],
        asked: &mut [u64; 4],
    ) {
        let Some(x) = self.pick() else { return };
        let h = if self.rng.below(6) == 0 {
            self.wins[x].full & 0xffff
        } else {
            self.wins[x].full
        };
        let op = [OP_WIN_INFO, OP_WIN_TREE, OP_WIN_LIST, OP_WIN_REGION][kind];
        let mut c = UserCall::new(op);
        c.handle = h;
        c.reply = buf.as_mut_ptr();
        c.reply_max = [0u32, 8, 64, 4096][self.rng.below(4)];
        c.offset = [-16, -20, -12, -6, -4, -21, 0, 4, 8, 12, 16, -1][self.rng.below(12)];
        c.size = [4, 8, 2, 9][self.rng.below(4)];
        // a surface region read is check_region_read's
        c.flags = (self.rng.below(3) == 0 && op != OP_WIN_REGION) as u32;
        // patch 0054: the current desktop's top-level list (the request had no window)
        let toplevel = op == OP_WIN_LIST && self.rng.below(4) == 0;
        if toplevel {
            c.handle = self.wins[0].full;
            c.size = 1;
        }
        c.filter_tid = [0, 0, 0x30, 0x34, 0x99][self.rng.below(5)];
        c.overlay = self.ov;
        buf[..64].fill(0xcc);
        asked[kind] += 1;
        if !self.r.serve(&mut c) {
            // the server gets the kept writes, answers and publishes what the read used
            self.flush();
            if toplevel {
                self.publish_win(0);
                self.publish_kids(0);
                return;
            }
            let wi = self.by_handle(h).unwrap();
            self.publish_win(wi);
            self.publish_kids(wi);
            if let Some(p) = self.wins[wi].parent {
                self.publish_kids(p);
            }
            if let Some(l) = self.by_handle(self.wins[wi].last_active) {
                self.publish_win(l);
            }
            if op == OP_WIN_LIST && c.flags != 0 {
                let mut stack = vec![wi];
                while let Some(y) = stack.pop() {
                    self.publish_kids(y);
                    stack.extend(self.wins[y].children.clone());
                }
            }
            return;
        }
        served[kind] += 1;
        match op {
            OP_WIN_INFO => {
                let want = self
                    .info(h, c.offset, c.size)
                    .expect("served an error case");
                assert_eq!(
                    (c.r_handle, c.r_unicode, c.r_data),
                    want,
                    "info {h:#x} {} {}",
                    c.offset,
                    c.size
                );
            }
            OP_WIN_TREE => assert_eq!(Some(c.r_tree), self.tree(h), "tree {h:#x}"),
            OP_WIN_LIST => {
                if toplevel {
                    self.toplevel_served += 1;
                }
                let want = if toplevel {
                    let tid = c.filter_tid;
                    self.wins[0]
                        .children
                        .iter()
                        .filter(|&&x| tid == 0 || self.wins[x].tid == tid)
                        .map(|&x| self.wins[x].full)
                        .collect()
                } else {
                    self.list(h, c.filter_tid, c.flags != 0)
                        .expect("served an error case")
                };
                assert_eq!(c.r_total as usize, want.len(), "list count {h:#x}");
                if want.len() > (c.reply_max / 4) as usize {
                    assert_eq!(c.error, STATUS_BUFFER_TOO_SMALL);
                    // the server writes nothing then (Wine's win32u test checks it)
                    assert!(
                        buf[..64].iter().all(|&x| x == 0xcc),
                        "list {h:#x} wrote a list that does not fit"
                    );
                } else {
                    let got: Vec<u32> = (0..want.len())
                        .map(|i| u32::from_le_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap()))
                        .collect();
                    assert_eq!((got, c.error), (want, 0), "list {h:#x}");
                }
            }
            _ if c.flags != 0 => {} // the surface region: check_region_read
            _ => {
                let mw = &self.wins[self.by_handle(h).unwrap()];
                assert_eq!(c.r_rect, mw.visible);
                match &mw.region {
                    None => assert_eq!((c.r_size, c.reply_size, c.error), (0, 0, 0)),
                    Some(rg) => {
                        let n = rg.len().max(1) as u32 * 16;
                        assert_eq!(c.r_size, n);
                        if c.reply_max >= n {
                            assert_eq!((c.reply_size, c.error), (n, 0));
                            let first = i32::from_le_bytes(buf[8..12].try_into().unwrap());
                            assert_eq!(first, rg.first().map_or(0, |r| r[2]));
                        } else {
                            assert_eq!((c.reply_size, c.error), (0, STATUS_BUFFER_OVERFLOW));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn window_records_match_model() {
    for seed in [7u64, 8, 9, 0xabcdef] {
        let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
        let cm = casemap();
        // SAFETY: fresh mappings.
        let w = unsafe { Writer::init(map.0, TOTAL_SIZE, rw.0, RW_SIZE, 7, &cm, 1) }.unwrap();
        let view = View {
            base: map.0,
            size: TOTAL_SIZE,
        };
        let rwv = View {
            base: rw.0,
            size: RW_SIZE,
        };
        let r = Reader::new(view, rwv, 7).unwrap();
        let mut m = Model {
            wins: vec![],
            handles: vec![],
            w,
            r,
            rng: Rng(seed),
            ov: core::ptr::null_mut(),
            kept: vec![],
            toplevel_served: 0,
        };
        let desk = m.create(None);
        for _ in 0..10 {
            let p = if m.rng.below(3) == 0 {
                m.pick().unwrap()
            } else {
                desk
            };
            let c = m.create(Some(p));
            m.link(c);
        }
        let mut buf = vec![0u8; 4096];
        let (mut served, mut asked) = ([0u64; 6], [0u64; 6]);
        for _ in 0..12_000 {
            match m.rng.below(18) {
                0 => {
                    let p = m.pick().unwrap();
                    let c = m.create(Some(p));
                    if m.rng.below(4) != 0 {
                        m.link(c);
                    }
                }
                1 => {
                    if let Some(x) = m.pick() {
                        m.destroy(x);
                    }
                }
                2 => {
                    if let Some(x) = m.pick() {
                        if m.rng.below(3) == 0 {
                            m.unlink(x)
                        } else {
                            m.link(x)
                        }
                    }
                }
                3 => {
                    if let (Some(x), Some(y)) = (m.pick(), m.pick()) {
                        m.reparent(x, y);
                    }
                }
                4 | 5 => {
                    if let Some(x) = m.pick() {
                        m.mutate(x);
                    }
                }
                6 => {
                    if let (Some(x), Some(y)) = (m.pick(), m.pick()) {
                        m.changed(x);
                        m.wins[x].last_active = m.wins[y].full;
                    }
                }
                7 => {
                    if let Some(x) = m.pick() {
                        let p = m.wins[x].parent;
                        m.changed(x);
                        m.kids_changed(p);
                        m.wins[x].tid = 0; // detach_window_thread
                    }
                }
                16 | 17 => {
                    let k = k_region(&mut m.rng);
                    m.check_region_read(k, &mut buf, &mut served, &mut asked)
                }
                k => {
                    let (mut s4, mut a4) = ([0u64; 4], [0u64; 4]);
                    m.check_read(k % 4, &mut buf, &mut s4, &mut a4);
                    for i in 0..4 {
                        served[i] += s4[i];
                        asked[i] += a4[i];
                    }
                }
            }
        }
        assert!(
            m.toplevel_served > 20,
            "seed {seed}: top-level lists served {}",
            m.toplevel_served
        );
        for k in 0..6 {
            // lists miss more: unknown thread ids, unlinked windows, whole subtrees
            let need = if k == 2 {
                10
            } else if k >= 4 {
                12
            } else {
                6
            };
            assert!(
                served[k] * need > asked[k],
                "seed {seed}: op {k} served {} of {}",
                served[k],
                asked[k]
            );
        }
    }
}

#[test]
fn corrupt_window_records_are_misses() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let cm = casemap();
    // SAFETY: fresh mappings.
    let w = unsafe { Writer::init(map.0, TOTAL_SIZE, rw.0, RW_SIZE, 7, &cm, 1) }.unwrap();
    let view = View {
        base: map.0,
        size: TOTAL_SIZE,
    };
    let rwv = View {
        base: rw.0,
        size: RW_SIZE,
    };
    let r = Reader::new(view, rwv, 7).unwrap();
    let mut m = Model {
        wins: vec![],
        handles: vec![],
        w,
        r,
        rng: Rng(5),
        ov: core::ptr::null_mut(),
        kept: vec![],
        toplevel_served: 0,
    };
    let desk = m.create(None);
    for _ in 0..12 {
        let p = m.pick().unwrap();
        let c = m.create(Some(p));
        m.link(c);
        m.mutate(c);
    }
    for i in 0..m.wins.len() {
        m.publish_win(i);
        m.publish_kids(i);
    }
    let _ = desk;
    let used = m.w.view().ld32(W_BUMP) as usize;
    let mut rng = Rng(77);
    let mut buf = [0u8; 256];
    for _ in 0..30_000 {
        let at = HEAP_OFF + rng.below(used.max(1));
        // SAFETY: inside the mapping.
        unsafe { *map.0.add(at) = rng.next() as u8 };
        let op = [
            OP_WIN_INFO,
            OP_WIN_TREE,
            OP_WIN_LIST,
            OP_WIN_REGION,
            OP_VIS_REGION,
        ][rng.below(5)];
        let mut c = UserCall::new(op);
        c.handle = m.wins[rng.below(m.wins.len())].full;
        c.reply = buf.as_mut_ptr();
        c.reply_max = buf.len() as u32;
        c.offset = [-16, 0, 4, 8][rng.below(4)];
        c.size = 4;
        c.flags = match op {
            OP_WIN_LIST | OP_WIN_REGION => rng.below(2) as u32, // children / the surface region
            OP_VIS_REGION => [0, DCX_WINDOW, DCX_CLIPCHILDREN, DCX_PARENTCLIP][rng.below(4)],
            _ => 0,
        };
        c.pid = 0x20;
        if m.r.serve(&mut c) {
            assert!(c.reply_size <= c.reply_max);
        }
    }
}

/// A window's random geometry: (window, client, visible, surface).
fn rand_geom(rng: &mut Rng) -> ([i32; 4], [i32; 4], [i32; 4], [i32; 4]) {
    let l = rng.below(60) as i32 - 20;
    let t = rng.below(60) as i32 - 20;
    let w = [l, t, l + rng.below(50) as i32, t + rng.below(50) as i32];
    let c = [
        w[0] + rng.below(4) as i32,
        w[1] + rng.below(6) as i32,
        w[2] - rng.below(4) as i32,
        w[3] - rng.below(4) as i32,
    ];
    let v = if rng.below(3) == 0 {
        [w[0] + 1, w[1], w[2], w[3] - 1]
    } else {
        w
    };
    let s = if rng.below(3) == 0 {
        [v[0] - 5, v[1] - 5, v[2] + 5, v[3] + 5]
    } else {
        v
    };
    (w, c, v, s)
}

/// kind 4 (visible region) or 5 (surface region)
fn k_region(rng: &mut Rng) -> usize {
    4 + rng.below(2)
}

/// Kept window writes (patch 0054): every predicted reply equals the server handlers' (a
/// second port over the model), and every read served while they are kept (records stale,
/// the overlay applied: window info, tree, lists, regions) equals the model after them.
#[test]
fn kept_writes_match_model() {
    for seed in [21u64, 22, 23, 0xfeed] {
        let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
        let cm = casemap();
        // SAFETY: fresh mappings.
        let w = unsafe { Writer::init(map.0, TOTAL_SIZE, rw.0, RW_SIZE, 7, &cm, 1) }.unwrap();
        let view = View {
            base: map.0,
            size: TOTAL_SIZE,
        };
        let rwv = View {
            base: rw.0,
            size: RW_SIZE,
        };
        let r = Reader::new(view, rwv, 7).unwrap();
        let mut ovbuf = vec![0u64; crate::user_reader::overlay::OVERLAY_SIZE / 8];
        let mut m = Model {
            wins: vec![],
            handles: vec![],
            w,
            r,
            rng: Rng(seed),
            ov: ovbuf.as_mut_ptr().cast(),
            kept: vec![],
            toplevel_served: 0,
        };
        let desk = m.create(None);
        for _ in 0..14 {
            let p = if m.rng.below(3) == 0 {
                m.pick().unwrap()
            } else {
                desk
            };
            let c = m.create(Some(p));
            m.link(c);
            m.mutate(c);
        }
        for i in 0..m.wins.len() {
            m.publish_win(i);
            m.publish_kids(i);
        }
        let mut buf = vec![0u8; 4096];
        let (mut served, mut asked) = ([0u64; 6], [0u64; 6]);
        let (mut predicted, mut tried) = ([0u64; 3], [0u64; 3]);
        for _ in 0..8000 {
            match m.rng.below(10) {
                0..=3 => {
                    if let Some(x) = m.pick() {
                        m.kept_write(x, &mut predicted, &mut tried);
                    }
                }
                4 => m.flush(),
                5 | 6 => {
                    let k = k_region(&mut m.rng);
                    m.check_region_read(k, &mut buf, &mut served, &mut asked)
                }
                _ => {
                    let (mut s4, mut a4) = ([0u64; 4], [0u64; 4]);
                    let k = m.rng.below(4);
                    m.check_read(k, &mut buf, &mut s4, &mut a4);
                    for i in 0..4 {
                        served[i] += s4[i];
                        asked[i] += a4[i];
                    }
                }
            }
        }
        if std::env::var_os("VMM_TEST_VERBOSE").is_some() {
            eprintln!(
                "seed {seed}: predicted {predicted:?} of {tried:?}, served {served:?} of {asked:?}"
            );
        }
        for k in 0..3 {
            assert!(
                predicted[k] * 4 > tried[k],
                "seed {seed}: prediction {k} {} of {}",
                predicted[k],
                tried[k]
            );
        }
        for k in [0usize, 1, 4] {
            assert!(
                served[k] * 8 > asked[k],
                "seed {seed}: read {k} served {} of {}",
                served[k],
                asked[k]
            );
        }
        drop(ovbuf);
    }
}

/// Kept set_caret_info (patch 0060): every predicted reply equals the server handler's (a
/// second port: `DECL_HANDLER(set_caret_info)`), the overlay carries the caret across kept
/// changes, a change the server made since (the record republished) is a miss, and a window
/// that is not the caret's gets STATUS_ACCESS_DENIED with nothing changed.
#[test]
fn caret_predictions_match_model() {
    use crate::user_reader::overlay::{OP_PREDICT_CARET, OVERLAY_SIZE};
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
    let mut ov = vec![0u64; OVERLAY_SIZE / 8];
    let mut rng = Rng(0xca7e7);
    const TID: u32 = 0x30;
    // the server's caret state
    let (mut caret, mut rect, mut hide, mut state) = (0x1_0020u32, [5i32, 6, 7, 18], 1i32, 0i32);
    w.publish_caret(TID, caret, rect, hide, state);
    let (mut predicted, mut tried) = (0, 0);
    for _ in 0..20_000 {
        match rng.below(12) {
            0 => {
                // the batch is sent: the server has the kept changes; the overlay is emptied
                ov[0] = 0;
                ov[7112 / 8] = 0;
                // the kept changes' handlers drop the record and publish the result
                w.invalidate(key_of(KIND_CARET, TID));
                if rng.below(2) == 0 {
                    w.publish_caret(TID, caret, rect, hide, state);
                }
            }
            1 => {
                // the server changes the caret itself (set_caret_window by the thread, sent)
                ov[0] = 0;
                ov[7112 / 8] = 0;
                caret = [0x1_0020, 0x2_0024, 0][rng.below(3)];
                rect = [0, 0, rng.below(4) as i32, 12];
                hide = 1;
                state = 0;
                w.invalidate(key_of(KIND_CARET, TID));
                if rng.below(3) != 0 {
                    w.publish_caret(TID, caret, rect, hide, state);
                }
            }
            _ => {
                let mut c = UserCall::new(OP_PREDICT_CARET);
                c.tid = TID;
                c.overlay = ov.as_mut_ptr().cast();
                c.handle = [0, 0, caret, caret & 0xffff, 0x3_0028][rng.below(5)];
                c.flags = rng.below(8) as u32;
                c.in_rects[0] = rng.below(40) as i32;
                c.in_rects[1] = rng.below(40) as i32;
                c.in_rects[2] = [-1, 1, 0, -2][rng.below(4)];
                c.size = rng.below(5) as u32;
                tried += 1;
                if !r.predict(&mut c) {
                    // sent: the server answers (and publishes)
                    ov[0] = 0;
                    ov[7112 / 8] = 0;
                    if c.handle == 0 || handle_matches(c.handle, caret) {
                        // the handler, applied by the server (the reply is not checked here)
                        apply_caret(&mut rect, &mut hide, &mut state, &c);
                    }
                    w.publish_caret(TID, caret, rect, hide, state);
                    continue;
                }
                predicted += 1;
                let want = (caret, rect, hide as u32, state as u32);
                assert_eq!(
                    (c.r_handle, c.r_rect, c.r_tree[0], c.r_tree[1]),
                    want,
                    "caret reply {:#x}",
                    c.flags
                );
                if c.handle != 0 && !handle_matches(c.handle, caret) {
                    assert_eq!(c.error, 0xc000_0022);
                } else {
                    assert_eq!(c.error, 0);
                    apply_caret(&mut rect, &mut hide, &mut state, &c);
                }
            }
        }
    }
    assert!(predicted * 2 > tried, "predicted {predicted} of {tried}");
}

/// The state changes of `DECL_HANDLER(set_caret_info)`.
fn apply_caret(rect: &mut [i32; 4], hide: &mut i32, state: &mut i32, c: &UserCall) {
    let (x, y) = (c.in_rects[0], c.in_rects[1]);
    let old = *rect;
    if c.flags & 1 != 0 {
        rect[2] += x - rect[0];
        rect[3] += y - rect[1];
        rect[0] = x;
        rect[1] = y;
    }
    if c.flags & 2 != 0 {
        *hide += c.in_rects[2];
        if *hide < 0 {
            *hide = 0;
        }
    }
    if c.flags & 4 != 0 {
        match c.size {
            0 => *state = 0,
            1 => *state = 1,
            2 => *state = (*state == 0) as i32,
            3 if x != old[0] || y != old[1] => *state = 1,
            _ => {}
        }
    }
}
