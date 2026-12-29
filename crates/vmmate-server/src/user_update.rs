// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Update regions computed in the client (window manager phase 4c, patch 0061).
//!
//! A thread's `get_update_region` on its own window (BeginPaint, GetUpdateRect, the erase and
//! non-client paint of `RedrawWindow` / `UpdateWindow`) is answered here from the windows' update
//! records (`KIND_UPDATE`: the update region, the update bits of the paint flags, the DPI) and
//! kept in patch 0050's batch; its validation, and the repaint that the thread's kept
//! `redraw_window` and `set_window_pos` cause on the server, are applied to the thread's overlay
//! ([`super::overlay::OvUpd`]) so that its next calls see them. Ported from `server/window.c`:
//! `redraw_window`, `crop_region_to_win_rect`, `get_window_visible_rect`, `set_update_region`,
//! `add_update_region`, `crop_children_update_region`, `validate_non_client`,
//! `validate_whole_window`, `validate_children`, `validate_parents`, `get_update_flags`,
//! `get_child_update_flags`, `get_window_update_flags`, `expose_window`, the update part of
//! `set_window_pos` and `DECL_HANDLER(get_update_region)` / `(redraw_window)`, region by region
//! with the server's own region code ([`crate::region`]), so that the results are the server's.
//!
//! The server checks every kept call: its request carries a hash of the reply this module
//! returned, and the server applies the call's validation only when its own reply has the same
//! hash (`server/window.c` `vmm_upd_kept_matches`), so a change from another thread since the
//! prediction leaves the window invalid (painted again) instead of losing an invalidation.
//!
//! Not modelled (the request goes to the server, or the thread's update state is unknown until
//! its batch is sent): windows of other threads painted from this one, mirrored (right to left)
//! windows, composited parents, layered windows, children whose DPI differs from their
//! parent's, a monitor DPI change, regions over [`OV_UPD_RECTS`] rectangles, more than
//! [`OV_UPDS`] windows changed in one batch.

use super::overlay::{OV_UPD_RECTS, OV_UPDS, OvUpd, Overlay};
use super::regions::{Geo, Seen};
use super::{Reader, UserCall};
use crate::region::{Rect, Region};
use crate::user::*;

// RDW_* (winuser.h)
const RDW_INVALIDATE: u32 = 0x0001;
const RDW_INTERNALPAINT: u32 = 0x0002;
const RDW_ERASE: u32 = 0x0004;
const RDW_VALIDATE: u32 = 0x0008;
const RDW_NOINTERNALPAINT: u32 = 0x0010;
const RDW_NOERASE: u32 = 0x0020;
const RDW_NOCHILDREN: u32 = 0x0040;
const RDW_ALLCHILDREN: u32 = 0x0080;
const RDW_FRAME: u32 = 0x0400;
const RDW_NOFRAME: u32 = 0x0800;
// UPDATE_* (protocol.def)
const UPDATE_NONCLIENT: u32 = 0x001;
const UPDATE_ERASE: u32 = 0x002;
const UPDATE_PAINT: u32 = 0x004;
const UPDATE_INTERNALPAINT: u32 = 0x008;
const UPDATE_ALLCHILDREN: u32 = 0x010;
const UPDATE_NOCHILDREN: u32 = 0x020;
const UPDATE_NOREGION: u32 = 0x040;
const UPDATE_DELAYED_ERASE: u32 = 0x080;
const UPDATE_CLIPCHILDREN: u32 = 0x100;
// SWP_* (winuser.h)
const SWP_NOREDRAW: u32 = 0x0008;
const SWP_FRAMECHANGED: u32 = 0x0020;
const SWP_SHOWWINDOW: u32 = 0x0040;
const SWP_NOCOPYBITS: u32 = 0x0100;
const WS_EX_LAYERED: u32 = 0x0008_0000;
const WS_EX_COMPOSITED: u32 = 0x0200_0000;

/// Recursion depth this module follows (each level holds a few regions on the stack).
const MAX_DEPTH: u32 = 8;

/// The FNV-1a hash of a kept `get_update_region` reply (flags, child, total size, then the
/// region data), as `server/window.c` `vmm_upd_kept_matches` computes it with `vmm_user_hash`.
pub fn upd_hash(bytes: &[u8], seed: u64) -> u64 {
    let mut h = if seed == 0 {
        0xcbf2_9ce4_8422_2325
    } else {
        seed
    };
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// A window's update state (record or overlay), being changed.
#[derive(Clone)]
pub(super) struct Upd {
    handle: u32,
    paint: u32,
    region: Option<Region>,
    dpi: u32,
    mdpi: u32,
    base: (u32, u32),
    changed: bool,
}

impl Upd {
    /// `set_update_region`
    fn set_region(&mut self, region: Option<Region>) {
        match region {
            Some(r) if !r.is_empty() => {
                self.region = Some(r);
                self.changed = true;
            }
            _ => {
                let p = self.paint & !(PAINT_ERASE | PAINT_DELAYED_ERASE | PAINT_NONCLIENT);
                if self.region.is_some() || p != self.paint {
                    self.changed = true;
                }
                self.paint = p;
                self.region = None;
            }
        }
    }
    fn set_paint(&mut self, p: u32) {
        if p != self.paint {
            self.paint = p;
            self.changed = true;
        }
    }
    /// `win_needs_repaint`
    fn needs_repaint(&self) -> bool {
        self.region.is_some() || self.paint & PAINT_INTERNAL != 0
    }
}

/// One computation: the records it reads (checked unchanged by its caller) and the caller's
/// overlay.
pub(super) struct Cx<'a> {
    r: &'a Reader,
    epoch: u64,
    seen: &'a mut Seen,
    ov: *mut Overlay,
    /// why the computation failed (for the request log): an update state read: 1 the state is
    /// unknown, 2 no record, 3 another window's, 4 the overlay's entry is stale, 5 its region;
    /// 6 a child's DPI differs, 7 a children record is missing, 8 the overlay is full, 9 a
    /// window record is missing
    miss: u32,
    /// the window whose record was missing
    miss_h: u32,
    /// get_update_region: the calling thread (children of other threads are not searched)
    tid: u32,
}

fn rect_in_region(region: &Region, rect: &Rect) -> bool {
    for p in region.rects() {
        if p.top >= rect.bottom {
            return false;
        }
        if p.bottom <= rect.top || p.left >= rect.right || p.right <= rect.left {
            continue;
        }
        return true;
    }
    false
}

fn rect_region(r: &Rect) -> Region {
    let mut x = Region::new();
    x.set_rect(r);
    x
}

impl<'a> Cx<'a> {
    pub(super) fn new(r: &'a Reader, epoch: u64, ov: *mut Overlay, seen: &'a mut Seen) -> Cx<'a> {
        Cx {
            r,
            epoch,
            seen,
            ov,
            miss: 0,
            miss_h: 0,
            tid: 0,
        }
    }

    fn ov(&self) -> Option<&Overlay> {
        // SAFETY: the caller's per-thread overlay (UserCall contract) or null; no reference
        // to it outlives a call of this module.
        unsafe { self.ov.as_ref() }
    }

    fn geo(&mut self, h: u32) -> Option<Geo> {
        let g = self.r.geo(h, self.epoch, self.seen);
        if g.is_none() {
            self.miss = 9;
            self.miss_h = h;
        }
        g
    }

    fn kids(&mut self, h: u32) -> Option<super::Kids> {
        let k = self.r.kids_ov(h, self.epoch, self.seen.ov_ptr());
        if k.is_none() {
            self.miss = 7;
            self.miss_h = h;
        }
        let k = k?;
        self.seen.add(k.rec)?;
        Some(k)
    }

    fn is_visible(&mut self, g: &Geo) -> Option<bool> {
        self.r.is_visible(g, self.epoch, self.seen)
    }

    /// The update state of window `h` (a full handle): the overlay's when it holds the window
    /// (and the record is the one it was computed from), else the record's.
    fn ld(&mut self, h: u32) -> Option<Upd> {
        if self.ov().is_some_and(|o| o.upd_unknown != 0) {
            self.miss = 1;
            return None;
        }
        let r = self.r;
        self.miss = 2;
        let rec = r.record(
            key_of(KIND_UPDATE, handle_index(h)?),
            self.epoch,
            KIND_UPDATE,
        )?;
        self.seen.add(rec)?;
        self.miss = 3;
        if r.f32(&rec, U_HANDLE)? != h {
            return None;
        }
        self.miss = 5;
        let base = (rec.slot as u32, rec.seq);
        let dpi = r.f32(&rec, U_DPI)?;
        let mdpi = r.f32(&rec, U_MDPI)?;
        if let Some(e) = self.ov().and_then(|o| o.find_upd(h)) {
            if (e.base_slot, e.base_seq) != base {
                self.miss = 4;
                return None; // the server changed it since: ask it
            }
            let region = if e.has != 0 {
                let n = (e.n as usize).min(OV_UPD_RECTS);
                let mut rects = [Rect::EMPTY; OV_UPD_RECTS];
                for (i, slot) in rects.iter_mut().enumerate().take(n) {
                    *slot = Rect::new(e.rects[i][0], e.rects[i][1], e.rects[i][2], e.rects[i][3]);
                }
                Some(Region::from_rects(&rects[..n])?)
            } else {
                None
            };
            return Some(Upd {
                handle: h,
                paint: e.paint,
                region,
                dpi,
                mdpi,
                base,
                changed: false,
            });
        }
        let flags = r.f32(&rec, U_FLAGS)?;
        let region = if flags & UF_REGION != 0 {
            let n = r.f32(&rec, U_NRECTS)? as usize;
            if n > crate::region::CAP {
                return None;
            }
            let mut rects = [Rect::EMPTY; crate::region::CAP];
            for (i, slot) in rects.iter_mut().enumerate().take(n) {
                let at = U_RECTS + 16 * i;
                *slot = Rect::new(
                    r.f32(&rec, at)? as i32,
                    r.f32(&rec, at + 4)? as i32,
                    r.f32(&rec, at + 8)? as i32,
                    r.f32(&rec, at + 12)? as i32,
                );
            }
            // get_region_data publishes an empty region as one empty rectangle
            if n == 1 && rects[0].is_empty() {
                Some(Region::new())
            } else {
                Some(Region::from_rects(&rects[..n])?)
            }
        } else {
            None
        };
        Some(Upd {
            handle: h,
            paint: r.f32(&rec, U_PAINT)? & PAINT_UPDATE_FLAGS,
            region,
            dpi,
            mdpi,
            base,
            changed: false,
        })
    }

    /// Record a changed update state in the overlay.
    fn st(&mut self, u: &Upd) -> Option<()> {
        if !u.changed {
            return Some(());
        }
        self.miss = 8;
        // SAFETY: as in `ov`; this is the only reference while it lives.
        let ov = unsafe { self.ov.as_mut() }?;
        let e = ov.upd_entry(u.handle)?;
        let rects = u.region.as_ref().map(|r| r.rects()).unwrap_or(&[]);
        if rects.len() > OV_UPD_RECTS {
            return None;
        }
        e.paint = u.paint;
        e.has = u.region.is_some() as u32;
        e.n = rects.len() as u32;
        for (i, r) in rects.iter().enumerate() {
            e.rects[i] = [r.left, r.top, r.right, r.bottom];
        }
        e.base_slot = u.base.0;
        e.base_seq = u.base.1;
        Some(())
    }

    /// `get_window_visible_rect`: (not empty, the rectangle in window coordinates)
    fn visible_rect(&mut self, win: &Geo, frame: bool) -> Option<(bool, Rect)> {
        let (mut ox, mut oy) = (win.window.left, win.window.top);
        let mut rect = if frame { win.window } else { win.client };
        if win.style & WS_VISIBLE == 0 {
            return Some((false, rect));
        }
        if win.parent == 0 {
            return Some((true, rect));
        }
        let mut w = *win;
        loop {
            let p = self.geo(w.parent)?;
            if p.parent == 0 {
                break;
            }
            w = p;
            if w.style & WS_VISIBLE == 0 || w.style & WS_MINIMIZE != 0 {
                return Some((false, rect));
            }
            ox = ox.wrapping_add(w.client.left);
            oy = oy.wrapping_add(w.client.top);
            rect.offset(w.client.left, w.client.top);
            rect = rect.intersect(&w.client);
            if rect.is_empty() {
                return Some((false, rect));
            }
            rect = rect.intersect(&w.window);
            if rect.is_empty() {
                return Some((false, rect));
            }
        }
        rect.offset(ox.wrapping_neg(), oy.wrapping_neg());
        Some((true, rect))
    }

    /// `crop_region_to_win_rect`: Some(None) is the C NULL (nothing left)
    fn crop(&mut self, win: &Geo, region: Option<&Region>, frame: bool) -> Option<Option<Region>> {
        let (ok, rect) = self.visible_rect(win, frame)?;
        if !ok {
            return Some(None);
        }
        let mut tmp = rect_region(&rect);
        if let Some(region) = region {
            tmp.offset(
                win.window.left.wrapping_sub(win.client.left),
                win.window.top.wrapping_sub(win.client.top),
            );
            tmp = region.intersect(&tmp).ok()?;
            if tmp.is_empty() {
                return Some(None);
            }
            tmp.offset(
                win.client.left.wrapping_sub(win.window.left),
                win.client.top.wrapping_sub(win.window.top),
            );
        }
        Some(Some(tmp))
    }

    /// `map_dpi_region` from `parent`'s DPI to `child`'s: only the identity is modelled
    fn same_dpi(&mut self, parent: &Upd, child: &Upd) -> bool {
        let from = if parent.dpi != 0 {
            parent.dpi
        } else {
            child.mdpi
        };
        let to = if child.dpi != 0 {
            child.dpi
        } else {
            child.mdpi
        };
        from == to
    }

    /// `validate_non_client`
    fn validate_non_client(&mut self, win: &Geo, u: &mut Upd) -> Option<()> {
        let Some(cur) = u.region.as_ref() else {
            return Some(());
        };
        let rect = Rect::new(
            win.client.left.wrapping_sub(win.window.left),
            win.client.top.wrapping_sub(win.window.top),
            win.client.right.wrapping_sub(win.window.left),
            win.client.bottom.wrapping_sub(win.window.top),
        );
        let tmp = cur.intersect(&rect_region(&rect)).ok()?;
        u.set_region(Some(tmp));
        u.set_paint(u.paint & !PAINT_NONCLIENT);
        Some(())
    }

    /// `validate_whole_window`
    fn validate_whole(u: &mut Upd) {
        u.set_region(None);
        u.set_paint(u.paint & !PAINT_INTERNAL);
    }

    /// `validate_children`
    fn validate_children(&mut self, win: &Geo, depth: u32) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let k = self.kids(win.handle)?;
        for i in 0..k.n {
            let (h, _) = self.r.kid(&k, i)?;
            let c = self.geo(h)?;
            if c.style & WS_VISIBLE == 0 {
                continue;
            }
            self.validate_children(&c, depth + 1)?;
            let mut u = self.ld(h)?;
            Self::validate_whole(&mut u);
            self.st(&u)?;
        }
        Some(())
    }

    /// `validate_parents`
    fn validate_parents(&mut self, child: &Geo) -> Option<()> {
        let cu = self.ld(child.handle)?;
        let Some(creg) = cu.region else {
            return Some(());
        };
        let (mut ox, mut oy) = (0i32, 0i32);
        let mut w = *child;
        let mut depth = 0;
        while w.parent != 0 {
            depth += 1;
            if depth > 64 {
                return None;
            }
            ox = ox.wrapping_add(w.window.left);
            oy = oy.wrapping_add(w.window.top);
            w = self.geo(w.parent)?;
            ox = ox.wrapping_add(w.client.left.wrapping_sub(w.window.left));
            oy = oy.wrapping_add(w.client.top.wrapping_sub(w.window.top));
            let mut u = self.ld(w.handle)?;
            if let Some(ureg) = u.region.as_ref()
                && w.style & WS_CLIPCHILDREN == 0
            {
                let mut c2 = creg.clone();
                c2.offset(ox, oy);
                let t = ureg.subtract(&c2).ok()?;
                u.set_region(Some(t));
                self.st(&u)?;
            }
        }
        Some(())
    }

    /// `redraw_window` (`region` in client coordinates; None: the whole window)
    fn redraw(
        &mut self,
        win: &Geo,
        region: Option<&Region>,
        flags: u32,
        nested: bool,
        depth: u32,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut u = self.ld(win.handle)?;
        if flags & RDW_INVALIDATE != 0 {
            let frame = flags & RDW_FRAME != 0;
            let Some(tmp) = self.crop(win, region, frame)? else {
                return Some(());
            };
            // add_update_region
            let tmp = match u.region.as_ref() {
                Some(cur) => cur.union(&tmp).ok()?,
                None => tmp,
            };
            u.set_region(Some(tmp));
            if flags & RDW_FRAME != 0 {
                u.set_paint(u.paint | PAINT_NONCLIENT);
            }
            if flags & RDW_ERASE != 0 {
                u.set_paint(u.paint | PAINT_ERASE);
            }
        } else if flags & RDW_VALIDATE != 0 {
            if region.is_none() && flags & RDW_NOFRAME != 0 {
                u.set_region(None);
            } else if u.region.is_some() {
                if let Some(tmp) = self.crop(win, region, nested)? {
                    let t = u.region.as_ref()?.subtract(&tmp).ok()?;
                    u.set_region(Some(t));
                }
                if flags & RDW_NOFRAME != 0 {
                    self.validate_non_client(win, &mut u)?;
                }
                if flags & RDW_NOERASE != 0 {
                    u.set_paint(u.paint & !(PAINT_ERASE | PAINT_DELAYED_ERASE));
                }
            }
        }
        if flags & RDW_INTERNALPAINT != 0 && u.paint & PAINT_INTERNAL == 0 {
            u.set_paint(u.paint | PAINT_INTERNAL);
        } else if flags & RDW_NOINTERNALPAINT != 0 && u.paint & PAINT_INTERNAL != 0 {
            u.set_paint(u.paint & !PAINT_INTERNAL);
        }
        self.st(&u)?;

        // now process children recursively
        if flags & RDW_NOCHILDREN != 0
            || win.style & WS_MINIMIZE != 0
            || (win.style & WS_CLIPCHILDREN != 0 && flags & RDW_ALLCHILDREN == 0)
        {
            return Some(());
        }
        let Some(mut tmp) = self.crop(win, region, false)? else {
            return Some(());
        };
        tmp.offset(
            win.window.left.wrapping_sub(win.client.left),
            win.window.top.wrapping_sub(win.client.top),
        );
        let flags = if flags & RDW_INVALIDATE != 0 {
            flags | RDW_FRAME | RDW_ERASE
        } else {
            flags
        };
        let k = self.kids(win.handle)?;
        for i in 0..k.n {
            let (h, _) = self.r.kid(&k, i)?;
            let child = self.geo(h)?;
            if child.style & WS_VISIBLE == 0 {
                continue;
            }
            let cu = self.ld(h)?;
            if !self.same_dpi(&u, &cu) {
                self.miss = 6;
                return None;
            }
            if rect_in_region(&tmp, &child.window) {
                let mut child_rgn = tmp.clone();
                child_rgn.offset(
                    child.client.left.wrapping_neg(),
                    child.client.top.wrapping_neg(),
                );
                self.redraw(&child, Some(&child_rgn), flags, true, depth + 1)?;
            }
        }
        Some(())
    }

    /// `crop_children_update_region` (`rect` in `win`'s client coordinates; None: everything)
    fn crop_children(&mut self, win: &Geo, rect: Option<&Rect>, depth: u32) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let k = self.kids(win.handle)?;
        for i in 0..k.n {
            let (h, _) = self.r.kid(&k, i)?;
            let child = self.geo(h)?;
            if child.style & WS_VISIBLE == 0 {
                continue;
            }
            let Some(rect) = rect else {
                self.crop_children(&child, None, depth + 1)?;
                let mut u = self.ld(h)?;
                u.set_region(None);
                self.st(&u)?;
                continue;
            };
            let cw = child.window;
            if cw.left >= rect.left
                && cw.top >= rect.top
                && cw.right <= rect.right
                && cw.bottom <= rect.bottom
            {
                continue;
            }
            let mut cr = *rect;
            cr.offset(
                child.client.left.wrapping_neg(),
                child.client.top.wrapping_neg(),
            );
            self.crop_children(&child, Some(&cr), depth + 1)?;
            let mut u = self.ld(h)?;
            let Some(cur) = u.region.as_ref() else {
                continue;
            };
            let mut tmp = rect_region(rect);
            tmp.offset(cw.left.wrapping_neg(), cw.top.wrapping_neg());
            let t = cur.intersect(&tmp).ok()?;
            u.set_region(Some(t));
            self.st(&u)?;
        }
        Some(())
    }

    /// `get_update_flags`
    fn update_flags(u: &Upd, flags: u32) -> u32 {
        let mut ret = 0;
        let has = u.region.is_some();
        if flags & UPDATE_NONCLIENT != 0 && u.paint & PAINT_NONCLIENT != 0 && has {
            ret |= UPDATE_NONCLIENT;
        }
        if flags & UPDATE_ERASE != 0 && u.paint & PAINT_ERASE != 0 && has {
            ret |= UPDATE_ERASE;
        }
        if flags & UPDATE_PAINT != 0 && has {
            if u.paint & PAINT_DELAYED_ERASE != 0 {
                ret |= UPDATE_DELAYED_ERASE;
            }
            ret |= UPDATE_PAINT;
        }
        if flags & UPDATE_INTERNALPAINT != 0 && u.paint & PAINT_INTERNAL != 0 {
            ret |= UPDATE_INTERNALPAINT;
            if u.paint & PAINT_DELAYED_ERASE != 0 {
                ret |= UPDATE_DELAYED_ERASE;
            }
        }
        ret
    }

    /// `get_child_update_flags`: (flags, the child found)
    fn child_update_flags(
        &mut self,
        win: &Geo,
        from_child: u32,
        flags: u32,
        depth: u32,
    ) -> Option<(u32, u32)> {
        if depth > 32 {
            return None;
        }
        if win.style & WS_MINIMIZE != 0 {
            return Some((0, 0));
        }
        if flags & UPDATE_ALLCHILDREN == 0 && win.style & WS_CLIPCHILDREN == 0 {
            return Some((0, 0));
        }
        let k = self.kids(win.handle)?;
        let mut from = from_child;
        for i in 0..k.n {
            let (h, _) = self.r.kid(&k, i)?;
            if from != 0 {
                if h == from {
                    from = 0;
                }
                continue;
            }
            let p = self.geo(h)?;
            if self.tid != 0 && p.tid != self.tid && p.style & WS_VISIBLE != 0 {
                return None; // another thread's child: its paints race with ours
            }
            if p.style & WS_VISIBLE == 0 {
                continue;
            }
            let u = self.ld(h)?;
            let ret = Self::update_flags(&u, flags);
            if ret != 0 {
                return Some((ret, h));
            }
            let (ret, c) = self.child_update_flags(&p, 0, flags, depth + 1)?;
            if ret != 0 {
                return Some((ret, c));
            }
        }
        Some((0, 0))
    }

    fn parent_geo(&mut self, g: &Geo) -> Option<Option<Geo>> {
        if g.parent == 0 {
            return Some(None);
        }
        Some(Some(self.geo(g.parent)?))
    }

    /// `get_window_update_flags`: (flags, the window they are for)
    fn window_update_flags(
        &mut self,
        win: &Geo,
        from_child: Option<Geo>,
        flags: u32,
    ) -> Option<(u32, u32)> {
        if !self.is_visible(win)? {
            return Some((0, win.handle));
        }
        let mut from_sibling: Option<Geo> = None;
        let mut ptr = from_child;
        while let Some(p) = ptr {
            if p.style & WS_VISIBLE == 0 || p.style & WS_MINIMIZE != 0 {
                from_sibling = Some(p);
            }
            if p.handle == win.handle {
                break;
            }
            ptr = self.parent_geo(&p)?;
        }
        if flags & UPDATE_NONCLIENT != 0 && flags & (UPDATE_PAINT | UPDATE_INTERNALPAINT) == 0 {
            let mut ptr = self.parent_geo(win)?;
            while let Some(p) = ptr {
                if p.style & WS_CLIPCHILDREN == 0 && self.ld(p.handle)?.needs_repaint() {
                    return Some((0, win.handle));
                }
                ptr = self.parent_geo(&p)?;
            }
            if from_child.is_some() && flags & UPDATE_ALLCHILDREN == 0 {
                let mut ptr = from_sibling.or(from_child);
                while let Some(p) = ptr {
                    if p.style & WS_CLIPCHILDREN == 0 && self.ld(p.handle)?.needs_repaint() {
                        from_sibling = Some(p);
                    }
                    if p.handle == win.handle {
                        break;
                    }
                    ptr = self.parent_geo(&p)?;
                }
            }
        }
        let from_child = match from_child {
            Some(fc) => fc,
            None => {
                let u = self.ld(win.handle)?;
                let ret = Self::update_flags(&u, flags);
                if ret != 0 {
                    return Some((ret, win.handle));
                }
                *win
            }
        };
        if flags & UPDATE_NOCHILDREN != 0 {
            return Some((0, win.handle));
        }
        let mut fs = match from_sibling {
            Some(s) => s,
            None => {
                let (ret, c) = self.child_update_flags(&from_child, 0, flags, 0)?;
                if ret != 0 {
                    return Some((ret, c));
                }
                from_child
            }
        };
        let mut guard = 0;
        while fs.parent != 0 && fs.handle != win.handle {
            guard += 1;
            if guard > 64 {
                return None;
            }
            let p = self.geo(fs.parent)?;
            let (ret, c) = self.child_update_flags(&p, fs.handle, flags, 0)?;
            if ret != 0 {
                return Some((ret, c));
            }
            fs = p;
        }
        Some((0, win.handle))
    }

    /// `expose_window` (`old_vis` in window coordinates of the old position): the region
    /// exposed on the window itself (client coordinates), after the parent's repaint
    fn expose(&mut self, win: &Geo, old_window: &Rect, old_vis: &Region) -> Option<Option<Region>> {
        let new_vis = self
            .r
            .visible_region(win, DCX_WINDOW, self.epoch, self.seen)?;
        let exposed = new_vis.subtract(old_vis).ok()?;
        let exposed = if !exposed.is_empty() {
            let mut e = exposed;
            e.offset(
                win.window.left.wrapping_sub(win.client.left),
                win.window.top.wrapping_sub(win.client.top),
            );
            Some(e)
        } else {
            None
        };
        if win.parent != 0 {
            let parent = self.geo(win.parent)?;
            if parent.parent != 0 {
                let mut nv = new_vis;
                nv.offset(
                    win.window.left.wrapping_sub(old_window.left),
                    win.window.top.wrapping_sub(old_window.top),
                );
                let nv = if old_vis.is_empty() {
                    nv
                } else {
                    old_vis.subtract(&nv).ok()?
                };
                if !nv.is_empty() {
                    let mut nv = nv;
                    nv.offset(old_window.left, old_window.top);
                    self.redraw(
                        &parent,
                        Some(&nv),
                        RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                        false,
                        0,
                    )?;
                }
            }
        }
        Some(exposed)
    }
}

/// What a kept `set_window_pos` changed, for its repaint ([`Reader::swp_repaint`]).
pub(super) struct SwpOld {
    /// the window's geometry before
    pub(super) g: Geo,
    /// visible before (or shown now) and its parent visible
    pub(super) visible: bool,
    /// its visible region before (DCX_WINDOW), when visible
    pub(super) vis: Option<Region>,
}

impl Reader {
    /// The state `set_window_pos`'s repaint needs from before the move, or None when the
    /// repaint is not modelled.
    pub(super) fn swp_old(
        &self,
        g: &Geo,
        swp_flags: u32,
        ov: *const Overlay,
        epoch: u64,
    ) -> Option<SwpOld> {
        let mut seen = Seen::new(ov);
        let seen = &mut seen;
        let mut visible = g.style & WS_VISIBLE != 0 || swp_flags & SWP_SHOWWINDOW != 0;
        if g.parent != 0 {
            let p = self.geo(g.parent, epoch, seen)?;
            if !self.is_visible(&p, epoch, seen)? {
                visible = false;
            }
            if p.ex_style & WS_EX_COMPOSITED != 0 {
                return None; // is_parent_composited (its class style is not in the records)
            }
        }
        if g.ex_style & WS_EX_LAYERED != 0 {
            return None; // SWP_NOREDRAW unless UpdateLayeredWindow was never used (is_layered)
        }
        let vis = if visible {
            Some(self.visible_region(g, DCX_WINDOW, epoch, seen)?)
        } else {
            None
        };
        if !self.all_still(seen, epoch) {
            return None;
        }
        Some(SwpOld {
            g: *g,
            visible,
            vis,
        })
    }

    /// The update part of `set_window_pos` (the window's new geometry is in the overlay):
    /// `c` is the predicted request (window, client, extra rectangles; monitor DPI in
    /// `reply_max`). False: the thread's update state is unknown now.
    pub(super) fn swp_repaint(&self, c: &mut UserCall, old: &SwpOld, epoch: u64) -> bool {
        let mut seen = Seen::new(c.overlay as *const Overlay);
        let mut stage = 0u32;
        let miss;
        let miss_h;
        let ok = {
            let mut cx = Cx::new(self, epoch, c.overlay as *mut Overlay, &mut seen);
            let c = &*c;
            let stage = &mut stage;
            let r = (|| -> Option<()> {
                let flags = c.flags;
                *stage = 1;
                let g2 = cx.geo(c.handle)?;
                // a top-level window's monitor DPI change re-scales its descendants' DPI
                *stage = 2;
                let u = cx.ld(g2.handle)?;
                *stage = 3;
                if g2.parent != 0 && cx.geo(g2.parent)?.parent == 0 && c.reply_max != u.mdpi {
                    return None;
                }
                if !old.visible {
                    return Some(());
                }
                *stage = 4;
                let old_vis = old.vis.as_ref()?;
                *stage = 5;
                let mut exposed = if flags & SWP_NOREDRAW == 0 {
                    cx.expose(&g2, &old.g.window, old_vis)?
                } else {
                    None
                };
                *stage = 6;
                if g2.style & WS_VISIBLE == 0 {
                    let mut u = cx.ld(g2.handle)?;
                    Cx::validate_whole(&mut u);
                    cx.st(&u)?;
                    return cx.validate_children(&g2, 0);
                }
                // crop the update region to the new window rect
                *stage = 7;
                let mut u = cx.ld(g2.handle)?;
                if let Some(cur) = u.region.as_ref() {
                    let (ok, rect) = cx.visible_rect(&g2, true)?;
                    if ok {
                        let t = cur.intersect(&rect_region(&rect)).ok()?;
                        u.set_region(Some(t));
                    } else {
                        u.set_region(None);
                    }
                    cx.st(&u)?;
                }
                // crop children regions to the new window rect
                *stage = 8;
                let (ok, mut rect) = cx.visible_rect(&g2, false)?;
                if ok {
                    rect.offset(
                        g2.window.left.wrapping_sub(g2.client.left),
                        g2.window.top.wrapping_sub(g2.client.top),
                    );
                    cx.crop_children(&g2, Some(&rect), 0)?;
                } else {
                    cx.crop_children(&g2, None, 0)?;
                }
                if flags & SWP_NOREDRAW != 0 {
                    return Some(());
                }
                let r = |i: usize| {
                    Rect::new(
                        c.in_rects[4 * i],
                        c.in_rects[4 * i + 1],
                        c.in_rects[4 * i + 2],
                        c.in_rects[4 * i + 3],
                    )
                };
                *stage = 9;
                let (window, client) = (r(0), r(1));
                let visible = if c.in_len >= 1 { r(2) } else { window };
                let valid = if c.in_len >= 3 {
                    let at = 2 * 16;
                    Reader::in_rect(c, at)?
                } else {
                    Rect::EMPTY
                };
                let (ow, ov, oc) = (old.g.window, old.g.visible, old.g.client);
                let (frame_changed, client_changed) = if flags & SWP_NOCOPYBITS != 0 {
                    (
                        flags & SWP_FRAMECHANGED != 0 || window != ow || visible != ov,
                        client != oc,
                    )
                } else {
                    let x = window.left.wrapping_sub(ow.left);
                    let y = window.top.wrapping_sub(ow.top);
                    (
                        flags & SWP_FRAMECHANGED != 0
                            || window.right.wrapping_sub(ow.right) != x
                            || window.bottom.wrapping_sub(ow.bottom) != y
                            || visible.left.wrapping_sub(ov.left) != x
                            || visible.right.wrapping_sub(ov.right) != x
                            || visible.top.wrapping_sub(ov.top) != y
                            || visible.bottom.wrapping_sub(ov.bottom) != y,
                        client.left.wrapping_sub(oc.left) != x
                            || client.right.wrapping_sub(oc.right) != x
                            || client.top.wrapping_sub(oc.top) != y
                            || client.bottom.wrapping_sub(oc.bottom) != y
                            || valid != client,
                    )
                };
                *stage = 10;
                if frame_changed || client_changed {
                    let mut win_rgn = rect_region(&window);
                    if !valid.is_empty() {
                        let mut tmp = rect_region(&valid);
                        let u = cx.ld(g2.handle)?;
                        if let Some(cur) = u.region.as_ref() {
                            tmp.offset(window.left.wrapping_neg(), window.top.wrapping_neg());
                            tmp = tmp.subtract(cur).ok()?;
                            tmp.offset(window.left, window.top);
                        }
                        win_rgn = win_rgn.subtract(&tmp).ok()?;
                    }
                    if g2.parent != 0 {
                        win_rgn.offset(client.left.wrapping_neg(), client.top.wrapping_neg());
                    }
                    exposed = Some(match exposed {
                        Some(e) => e.union(&win_rgn).ok()?,
                        None => win_rgn,
                    });
                }
                *stage = 11;
                if let Some(e) = exposed {
                    cx.redraw(
                        &g2,
                        Some(&e),
                        RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
                        false,
                        0,
                    )?;
                }
                Some(())
            })();
            miss = cx.miss;
            miss_h = cx.miss_h;
            r
        };
        if ok.is_none() || !self.all_still(&seen, epoch) {
            // why, for the request log: stage * 10 + the update read's miss
            c.r_tree[7] = stage * 10 + if ok.is_none() { miss } else { 9 };
            c.r_tree[6] = miss_h;
            set_unknown(c.overlay);
            return false;
        }
        true
    }

    /// `set_window_info(GWL_STYLE)` / `init_window_info` set PAINT_NONCLIENT. False: unknown now.
    pub(super) fn upd_nonclient(&self, c: &UserCall, epoch: u64) -> bool {
        let mut seen = Seen::new(c.overlay as *const Overlay);
        let ok = {
            let mut cx = Cx::new(self, epoch, c.overlay as *mut Overlay, &mut seen);
            (|| -> Option<()> {
                let h = cx.geo(c.handle)?.handle;
                let mut u = cx.ld(h)?;
                u.set_paint(u.paint | PAINT_NONCLIENT);
                cx.st(&u)
            })()
        };
        if ok.is_none() || !self.all_still(&seen, epoch) {
            set_unknown(c.overlay);
            return false;
        }
        true
    }

    /// A rectangle of the request data (`name`, `namelen` bytes) at byte `at`.
    fn in_rect(c: &UserCall, at: usize) -> Option<Rect> {
        if c.name.is_null() || at + 16 > c.namelen as usize {
            return None;
        }
        let mut v = [0i32; 4];
        for (i, x) in v.iter_mut().enumerate() {
            // SAFETY: the request data holds `namelen` bytes (UserCall contract).
            *x = unsafe { core::ptr::read_unaligned(c.name.add(at + 4 * i) as *const i32) };
        }
        Some(Rect::new(v[0], v[1], v[2], v[3]))
    }

    /// `DECL_HANDLER(redraw_window)` for the thread's kept call: its effect on the update
    /// regions, in the overlay. `handle`, `flags`, the rectangles in `name` / `namelen`.
    pub(super) fn predict_redraw(
        &self,
        c: &mut UserCall,
        epoch: u64,
        seen: &mut Seen,
    ) -> Option<()> {
        let mut cx = Cx::new(self, epoch, c.overlay as *mut Overlay, seen);
        let r = self.redraw_in(c, &mut cx);
        if r.is_none() {
            c.r_id = c.r_id * 10 + cx.miss as i32;
        }
        r
    }

    fn redraw_in(&self, c: &mut UserCall, cx: &mut Cx) -> Option<()> {
        c.r_id = 1;
        if c.handle == 0 {
            return None; // the desktop of the thread
        }
        let win = cx.geo(c.handle)?;
        let mut flags = c.flags;
        if win.parent == 0 {
            flags &= !RDW_ALLCHILDREN;
        }
        c.r_id = 2;
        if !cx.is_visible(&win)? {
            return Some(());
        }
        let mut region = None;
        if flags & (RDW_VALIDATE | RDW_INVALIDATE) != 0 && c.namelen != 0 {
            // create_region_from_req_data
            let n = c.namelen as usize / 16;
            if n > crate::region::CAP {
                return None;
            }
            let mut rects = [Rect::EMPTY; crate::region::CAP];
            for (i, slot) in rects.iter_mut().enumerate().take(n) {
                *slot = Reader::in_rect(c, 16 * i)?;
            }
            let n = if n == 1 && rects[0] == Rect::new(0, 0, 0, 0) {
                0
            } else {
                n
            };
            if !valid_rects(&rects[..n]) {
                return Some(()); // STATUS_INVALID_PARAMETER: nothing changes
            }
            if win.ex_style & WS_EX_LAYOUTRTL != 0 {
                return None; // mirrored
            }
            region = Some(Region::from_rects(&rects[..n])?);
        }
        c.r_id = 3;
        cx.redraw(&win, region.as_ref(), flags, false, 0)?;
        c.r_id = 0;
        Some(())
    }

    /// `DECL_HANDLER(get_update_region)`: `handle` window, `atom` from_child, `flags`; reply
    /// flags `r_flags`, child `r_handle`, total_size `r_size`, the region (screen
    /// coordinates) as reply data, the reply's hash in `r_data`.
    pub(super) fn predict_update(
        &self,
        c: &mut UserCall,
        epoch: u64,
        seen: &mut Seen,
    ) -> Option<()> {
        let mut cx = Cx::new(self, epoch, c.overlay as *mut Overlay, seen);
        let r = self.update_in(c, epoch, &mut cx);
        if r.is_none() {
            c.r_id = c.r_id * 10 + cx.miss as i32;
        }
        r
    }

    fn update_in(&self, c: &mut UserCall, epoch: u64, cx: &mut Cx) -> Option<()> {
        let flags = c.flags;
        c.r_id = 1;
        let win = cx.geo(c.handle)?;
        if win.tid != c.tid {
            return None;
        }
        // a window of a tree another thread also paints in (a parent of another thread): that
        // thread's paints race with this one's kept validation; the server answers
        cx.tid = c.tid;
        let mut a = win;
        let mut guard = 0;
        while a.parent != 0 {
            let p = cx.geo(a.parent)?;
            if p.parent == 0 {
                break; // the desktop
            }
            guard += 1;
            if p.tid != c.tid || guard > 64 {
                return None;
            }
            a = p;
        }
        c.r_id = 2;
        let from_child = if c.atom != 0 {
            let fc = cx.geo(c.atom)?;
            // make sure from_child is a child of win
            let mut p = Some(fc);
            let mut guard = 0;
            while let Some(x) = p {
                if x.handle == win.handle {
                    break;
                }
                guard += 1;
                if guard > 64 {
                    return None;
                }
                p = cx.parent_geo(&x)?;
            }
            p?; // not a child: STATUS_INVALID_PARAMETER, the server's
            Some(fc)
        } else {
            None
        };
        c.r_id = 3;
        if flags & UPDATE_DELAYED_ERASE != 0 {
            let h = from_child.map(|f| f.handle).unwrap_or(win.handle);
            let mut u = cx.ld(h)?;
            u.set_paint(u.paint | PAINT_DELAYED_ERASE);
            cx.st(&u)?;
        }
        c.r_id = 4;
        let (rflags, child) = cx.window_update_flags(&win, from_child, flags)?;
        c.r_flags = rflags;
        c.r_handle = child;
        c.r_size = 0;
        c.reply_size = 0;
        c.r_id = 5;
        if flags & UPDATE_NOREGION == 0 {
            let w = cx.geo(child)?;
            if w.tid != c.tid {
                return None; // another thread's window validated from here
            }
            let u = cx.ld(child)?;
            if let Some(cur) = u.region.as_ref() {
                let mut region = cur.clone();
                if flags & UPDATE_CLIPCHILDREN != 0 && w.style & WS_CLIPCHILDREN != 0 {
                    region = self.clip_children(
                        &w,
                        0,
                        region,
                        w.client.left.wrapping_sub(w.window.left),
                        w.client.top.wrapping_sub(w.window.top),
                        epoch,
                        cx.seen,
                    )?;
                }
                // map_win_region_to_screen
                if w.parent != 0 {
                    let (mut x, mut y) = (w.window.left, w.window.top);
                    self.to_screen(w.parent, &mut x, &mut y, epoch, cx.seen)?;
                    region.offset(x, y);
                }
                c.r_id = 6;
                let total = (region.reply_rects().len() * 16) as u32;
                if total > c.reply_max {
                    return None; // STATUS_BUFFER_OVERFLOW: the server's (it validates nothing)
                }
                if !Reader::region_reply(c, &region) {
                    return None;
                }
            }
            c.r_id = 7;
            let mut u = cx.ld(child)?;
            if rflags & (UPDATE_PAINT | UPDATE_INTERNALPAINT) != 0 {
                cx.validate_parents(&w)?;
                let mut u2 = cx.ld(child)?;
                Cx::validate_whole(&mut u2);
                cx.st(&u2)?;
            } else {
                if rflags & UPDATE_NONCLIENT != 0 {
                    cx.validate_non_client(&w, &mut u)?;
                    cx.st(&u)?;
                }
                if rflags & UPDATE_ERASE != 0 {
                    let mut u = cx.ld(child)?;
                    u.set_paint(u.paint & !(PAINT_ERASE | PAINT_DELAYED_ERASE));
                    if w.parent == 0 {
                        Cx::validate_whole(&mut u);
                    }
                    cx.st(&u)?;
                }
            }
        }
        // the hash the server checks the kept call against
        let mut head = [0u8; 12];
        head[0..4].copy_from_slice(&c.r_flags.to_le_bytes());
        head[4..8].copy_from_slice(&c.r_handle.to_le_bytes());
        head[8..12].copy_from_slice(&c.r_size.to_le_bytes());
        let mut h = upd_hash(&head, 0);
        if c.reply_size != 0 {
            // SAFETY: region_reply wrote reply_size bytes to the reply buffer.
            let data = unsafe { core::slice::from_raw_parts(c.reply, c.reply_size as usize) };
            h = upd_hash(data, h);
        }
        c.r_data = h;
        c.r_id = 0;
        Some(())
    }
}

/// The thread's update state can no longer be modelled until its batch is sent.
pub(super) fn set_unknown(ov: *mut u8) {
    // SAFETY: the caller's per-thread overlay (UserCall contract) or null.
    if let Some(ov) = unsafe { (ov as *mut Overlay).as_mut() } {
        ov.upd_unknown = 1;
    }
}

/// `validate_rectangles`
fn valid_rects(rects: &[Rect]) -> bool {
    for i in 0..rects.len() {
        let p = rects[i];
        if p.is_empty() {
            return false;
        }
        if i + 1 == rects.len() {
            break;
        }
        let q = rects[i + 1];
        if p.top == q.top {
            if p.bottom != q.bottom || p.right >= q.left {
                return false;
            }
        } else if p.bottom > q.top {
            return false;
        }
    }
    true
}

/// The overlay's update entries
impl Overlay {
    pub fn find_upd(&self, handle: u32) -> Option<&OvUpd> {
        let n = (self.upd_n as usize).min(OV_UPDS);
        self.upds[..n]
            .iter()
            .find(|u| u.handle == handle && handle != 0)
    }
    fn upd_entry(&mut self, handle: u32) -> Option<&mut OvUpd> {
        let n = (self.upd_n as usize).min(OV_UPDS);
        if let Some(i) = self.upds[..n].iter().position(|u| u.handle == handle) {
            return Some(&mut self.upds[i]);
        }
        if n >= OV_UPDS {
            return None;
        }
        self.upd_n = n as u32 + 1;
        let e = &mut self.upds[n];
        e.handle = handle;
        Some(e)
    }
}
