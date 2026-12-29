// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Window regions computed in the client (window manager phase 4a, patch 0053):
//! `get_visible_region` and the surface region of `get_window_region`, ported from
//! `server/window.c` (`get_visible_region`, `clip_children`, `get_surface_region`,
//! `clip_pixel_format_children`, `get_top_clipping_window`, `map_win_region_to_screen`) over
//! the window records (geometry, styles, paint flags, window regions, Z-ordered children) with
//! the server's own region code ([`crate::region`]).
//!
//! Served only when every record the computation reads is present and unchanged at the end
//! (each record's sequence and the mirror epoch), and every region fits [`crate::region::CAP`]
//! rectangles; anything else is a miss and the server answers (and publishes the records).

use super::overlay::{Overlay, apply_geo};
use super::{Reader, Rec, STATUS_BUFFER_OVERFLOW, UserCall};
use crate::region::{Rect, Region};
use crate::user::*;
use core::sync::atomic::{Ordering, fence};

/// Records one computation may read.
const MAX_RECS: usize = 384;

/// The records a computation read, checked unchanged at its end, and the calling thread's
/// overlay of kept window writes (patch 0054; null: none).
pub(super) struct Seen {
    recs: [Option<Rec>; MAX_RECS],
    n: usize,
    ov: *const Overlay,
}

impl Seen {
    pub(super) fn new(ov: *const Overlay) -> Seen {
        Seen {
            recs: [None; MAX_RECS],
            n: 0,
            ov,
        }
    }
    pub(super) fn ov_ptr(&self) -> *const Overlay {
        self.ov
    }
    pub(super) fn ov(&self) -> Option<&Overlay> {
        // SAFETY: the caller's per-thread overlay (UserCall contract) or null.
        unsafe { self.ov.as_ref() }
    }
    pub(super) fn add(&mut self, r: Rec) -> Option<()> {
        if self.n >= MAX_RECS {
            return None;
        }
        self.recs[self.n] = Some(r);
        self.n += 1;
        Some(())
    }
}

/// A window's geometry, read from its record.
#[derive(Clone, Copy)]
pub(super) struct Geo {
    pub(super) rec: Rec,
    pub(super) handle: u32,
    pub(super) parent: u32,
    pub(super) tid: u32,
    pub(super) pid: u32,
    pub(super) style: u32,
    pub(super) ex_style: u32,
    pub(super) paint: u32,
    pub(super) visible: Rect,
    pub(super) window: Rect,
    pub(super) client: Rect,
    pub(super) surface: Rect,
    /// has a window region (its rectangles at `rects_at`, `nrects` of them)
    pub(super) region: bool,
    pub(super) rects_at: usize,
    pub(super) nrects: u32,
}

impl Reader {
    fn rect_at(&self, r: &Rec, at: usize) -> Option<Rect> {
        Some(Rect::new(
            self.f32(r, at)? as i32,
            self.f32(r, at + 4)? as i32,
            self.f32(r, at + 8)? as i32,
            self.f32(r, at + 12)? as i32,
        ))
    }

    /// The geometry of window `handle` (a full handle from a record, or the request's), with
    /// the calling thread's kept writes applied.
    pub(super) fn geo(&self, handle: u32, epoch: u64, seen: &mut Seen) -> Option<Geo> {
        let w = self.win(handle, epoch)?;
        let r = w.rec;
        seen.add(r)?;
        let nextra = self.f32(&r, W_NEXTRA)? as usize;
        let mut g = Geo {
            rec: r,
            handle: w.handle,
            parent: w.parent,
            tid: self.f32(&r, W_TID)?,
            pid: self.f32(&r, W_PID)?,
            style: self.f32(&r, W_STYLE)?,
            ex_style: self.f32(&r, W_EXSTYLE)?,
            paint: self.f32(&r, W_PAINT)?,
            visible: self.rect_at(&r, W_VISIBLE)?,
            window: self.rect_at(&r, W_WINDOW)?,
            client: self.rect_at(&r, W_CLIENT)?,
            surface: self.rect_at(&r, W_SURFACE)?,
            region: w.flags & WF_REGION != 0,
            rects_at: (W_EXTRA + nextra + 3) & !3,
            nrects: self.f32(&r, W_NRECTS)?,
        };
        if let Some(o) = seen.ov().and_then(|o| o.find(g.handle)) {
            let mut rects = [g.window, g.client, g.visible, g.surface];
            apply_geo(o, &mut g.style, &mut g.ex_style, &mut g.paint, &mut rects);
            [g.window, g.client, g.visible, g.surface] = rects;
        }
        Some(g)
    }

    /// The window region (`win->win_region`), relative to the window rect.
    fn win_rgn(&self, g: &Geo) -> Option<Region> {
        let n = g.nrects as usize;
        if n > crate::region::CAP {
            return None;
        }
        let mut rects = [Rect::EMPTY; crate::region::CAP];
        for (i, slot) in rects.iter_mut().enumerate().take(n) {
            *slot = self.rect_at(&g.rec, g.rects_at + 16 * i)?;
        }
        // get_region_data publishes an empty region as one empty rectangle
        if n == 1 && rects[0].is_empty() {
            return Some(Region::new());
        }
        Region::from_rects(&rects[..n])
    }

    /// `intersect_window_region`
    fn intersect_win_rgn(&self, region: &Region, g: &Geo) -> Option<Region> {
        let mut r = region.clone();
        r.offset(g.window.left.wrapping_neg(), g.window.top.wrapping_neg());
        let mut r = r.intersect(&self.win_rgn(g)?).ok()?;
        r.offset(g.window.left, g.window.top);
        Some(r)
    }

    /// Is window `g` a desktop window (no parent)?
    fn is_desktop(g: &Geo) -> bool {
        g.parent == 0
    }

    /// `is_visible`
    pub(super) fn is_visible(&self, g: &Geo, epoch: u64, seen: &mut Seen) -> Option<bool> {
        let mut w = *g;
        loop {
            if w.style & WS_VISIBLE == 0 {
                return Some(false);
            }
            if w.parent == 0 {
                return Some(true);
            }
            w = self.geo(w.parent, epoch, seen)?;
            if w.style & WS_MINIMIZE != 0 {
                return Some(false);
            }
        }
    }

    /// The parent of `g` (not for desktop windows).
    fn parent_of(&self, g: &Geo, epoch: u64, seen: &mut Seen) -> Option<Geo> {
        self.geo(g.parent, epoch, seen)
    }

    /// `set_region_client_rect`
    fn client_region(g: &Geo) -> Region {
        let r = g.window.intersect(&g.client).intersect(&g.surface);
        let mut x = Region::new();
        x.set_rect(&r);
        x
    }

    /// `clip_children`: subtract the visible children above `last` (all with `last` = 0).
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the wineserver function of the same name and its arguments"
    )]
    pub(super) fn clip_children(
        &self,
        parent: &Geo,
        last: u32,
        region: Region,
        ox: i32,
        oy: i32,
        epoch: u64,
        seen: &mut Seen,
    ) -> Option<Region> {
        let k = self.kids_ov(parent.handle, epoch, seen.ov_ptr())?;
        seen.add(k.rec)?;
        let mut region = region;
        for i in 0..k.n {
            let (h, _) = self.kid(&k, i)?;
            if h == last {
                break;
            }
            let c = self.geo(h, epoch, seen)?;
            if c.style & WS_VISIBLE == 0 || c.ex_style & WS_EX_TRANSPARENT != 0 {
                continue;
            }
            let mut tmp = Region::new();
            tmp.set_rect(&c.visible);
            if c.region {
                tmp = self.intersect_win_rgn(&tmp, &c)?;
            }
            tmp.offset(ox, oy);
            region = region.subtract(&tmp).ok()?;
            if region.is_empty() {
                break;
            }
        }
        Some(region)
    }

    /// `get_visible_region` (window coordinates)
    pub(super) fn visible_region(
        &self,
        g: &Geo,
        flags: u32,
        epoch: u64,
        seen: &mut Seen,
    ) -> Option<Region> {
        let mut region = Region::new();
        if !self.is_visible(g, epoch, seen)? {
            return Some(region);
        }
        if Self::is_desktop(g) {
            region.set_rect(&g.window);
            return Some(region);
        }
        let parent = self.parent_of(g, epoch, seen)?;
        if flags & DCX_PARENTCLIP != 0 && !Self::is_desktop(&parent) {
            region = Self::client_region(&parent);
            region.offset(
                parent.client.left.wrapping_neg(),
                parent.client.top.wrapping_neg(),
            );
        } else if flags & DCX_WINDOW != 0 {
            region.set_rect(&g.visible.intersect(&g.surface));
            if g.region {
                region = self.intersect_win_rgn(&region, g)?;
            }
        } else {
            region = Self::client_region(g);
            if g.region {
                region = self.intersect_win_rgn(&region, g)?;
            }
        }
        if flags & DCX_CLIPCHILDREN != 0 {
            region = self.clip_children(g, 0, region, g.client.left, g.client.top, epoch, seen)?;
        }
        let mut ox = g.window.left;
        let mut oy = g.window.top;
        let mut w = *g;
        let mut p = parent;
        while !Self::is_desktop(&p) {
            if w.style & WS_CLIPSIBLINGS != 0 {
                region = self.clip_children(&p, w.handle, region, 0, 0, epoch, seen)?;
                if region.is_empty() {
                    break;
                }
            }
            w = p;
            ox = ox.wrapping_add(w.client.left);
            oy = oy.wrapping_add(w.client.top);
            region.offset(w.client.left, w.client.top);
            let mut tmp = Self::client_region(&w);
            if w.region {
                tmp = self.intersect_win_rgn(&tmp, &w)?;
            }
            region = region.intersect(&tmp).ok()?;
            if region.is_empty() {
                break;
            }
            p = self.parent_of(&w, epoch, seen)?;
        }
        region.offset(ox.wrapping_neg(), oy.wrapping_neg());
        Some(region)
    }

    /// `client_to_screen` from window `w` up (not through the desktop)
    pub(super) fn to_screen(
        &self,
        from: u32,
        x: &mut i32,
        y: &mut i32,
        epoch: u64,
        seen: &mut Seen,
    ) -> Option<()> {
        let mut h = from;
        while h != 0 {
            let w = self.geo(h, epoch, seen)?;
            if Self::is_desktop(&w) {
                break;
            }
            *x = x.wrapping_add(w.client.left);
            *y = y.wrapping_add(w.client.top);
            h = w.parent;
        }
        Some(())
    }

    /// `get_top_clipping_window`
    pub(super) fn top_clipping(
        &self,
        g: &Geo,
        pid: u32,
        epoch: u64,
        seen: &mut Seen,
    ) -> Option<Geo> {
        let mut w = *g;
        loop {
            let own_surface = w.paint & PAINT_HAS_SURFACE != 0 && w.tid != 0 && w.pid == pid;
            if own_surface || w.parent == 0 {
                return Some(w);
            }
            let p = self.geo(w.parent, epoch, seen)?;
            if Self::is_desktop(&p) {
                return Some(w);
            }
            w = p;
        }
    }

    /// Write a region as reply data (`get_region_data_and_free`): its size in `r_size`, the data
    /// when it fits, STATUS_BUFFER_OVERFLOW otherwise.
    pub(super) fn region_reply(c: &mut UserCall, region: &Region) -> bool {
        let rects = region.reply_rects();
        let total = (rects.len() * 16) as u32;
        c.r_size = total;
        if c.reply_max >= total {
            let mut buf = [0u8; 16];
            for (i, r) in rects.iter().enumerate() {
                buf[0..4].copy_from_slice(&r.left.to_le_bytes());
                buf[4..8].copy_from_slice(&r.top.to_le_bytes());
                buf[8..12].copy_from_slice(&r.right.to_le_bytes());
                buf[12..16].copy_from_slice(&r.bottom.to_le_bytes());
                if !Reader::out_bytes(c, (i * 16) as u32, &buf) {
                    return false;
                }
            }
            c.reply_size = total;
        } else {
            c.error = STATUS_BUFFER_OVERFLOW;
        }
        true
    }

    pub(super) fn all_still(&self, seen: &Seen, epoch: u64) -> bool {
        fence(Ordering::Acquire);
        seen.recs[..seen.n]
            .iter()
            .all(|r| r.is_some_and(|r| self.still(&r)))
            && self.epoch() == epoch
    }

    /// `DECL_HANDLER(get_visible_region)`: reply top_win (r_handle), top_rect (r_rect), win_rect
    /// (r_rect2), paint_flags (r_flags), total_size (r_size) and the region's rectangles.
    pub(super) fn vis_region(&self, c: &mut UserCall) -> bool {
        let epoch = self.epoch();
        let mut seen = Seen::new(c.overlay as *const Overlay);
        let r = (|| -> Option<()> {
            let g = self.geo(c.handle, epoch, &mut seen)?;
            let top = self.top_clipping(&g, c.pid, epoch, &mut seen)?;
            let mut region = self.visible_region(&g, c.flags, epoch, &mut seen)?;
            // map_win_region_to_screen
            if !Self::is_desktop(&g) {
                let (mut x, mut y) = (g.window.left, g.window.top);
                self.to_screen(g.parent, &mut x, &mut y, epoch, &mut seen)?;
                region.offset(x, y);
            }
            let mut top_rect = top.surface;
            let win_rect = if !Self::is_desktop(&g) {
                let mut wr = if c.flags & DCX_WINDOW != 0 {
                    g.window
                } else {
                    g.client
                };
                let (mut x, mut y) = (0, 0);
                self.to_screen(top.parent, &mut x, &mut y, epoch, &mut seen)?;
                top_rect.offset(x, y);
                let (mut x, mut y) = (0, 0);
                self.to_screen(g.parent, &mut x, &mut y, epoch, &mut seen)?;
                wr.offset(x, y);
                wr
            } else {
                Rect::new(
                    0,
                    0,
                    g.client.right.wrapping_sub(g.client.left),
                    g.client.bottom.wrapping_sub(g.client.top),
                )
            };
            if !Self::region_reply(c, &region) {
                return None;
            }
            c.r_handle = top.handle;
            c.r_rect = [top_rect.left, top_rect.top, top_rect.right, top_rect.bottom];
            c.r_rect2 = [win_rect.left, win_rect.top, win_rect.right, win_rect.bottom];
            c.r_flags = g.paint & PAINT_CLIENT_FLAGS;
            Some(())
        })();
        r.is_some() && self.all_still(&seen, epoch)
    }

    /// `clip_pixel_format_children`
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the wineserver function of the same name and its arguments"
    )]
    fn clip_pixel_format_children(
        &self,
        parent: &Geo,
        parent_clip: &Region,
        region: Region,
        ox: i32,
        oy: i32,
        epoch: u64,
        seen: &mut Seen,
        depth: u32,
    ) -> Option<Region> {
        if depth > 8 {
            // deeper pixel-format nesting: the server (each level holds regions on the stack)
            return None;
        }
        let k = self.kids_ov(parent.handle, epoch, seen.ov_ptr())?;
        seen.add(k.rec)?;
        let mut region = region;
        for i in (0..k.n).rev() {
            let (h, _) = self.kid(&k, i)?;
            let p = self.geo(h, epoch, seen)?;
            if p.style & WS_VISIBLE == 0 || p.ex_style & WS_EX_TRANSPARENT != 0 {
                continue;
            }
            let mut clip = Region::new();
            clip.set_rect(&p.visible);
            if p.region {
                clip = self.intersect_win_rgn(&clip, &p)?;
            }
            clip.offset(ox, oy);
            clip = clip.intersect(parent_clip).ok()?;
            region = region.union(&clip).ok()?;
            if p.paint & (PAINT_HAS_PIXEL_FORMAT | PAINT_PIXEL_FORMAT_CHILD) == 0 {
                continue;
            }
            clip.set_rect(&p.client);
            if p.region {
                clip = self.intersect_win_rgn(&clip, &p)?;
            }
            clip.offset(ox, oy);
            clip = clip.intersect(parent_clip).ok()?;
            if p.paint & PAINT_HAS_PIXEL_FORMAT != 0 {
                region = region.subtract(&clip).ok()?;
            }
            region = self.clip_pixel_format_children(
                &p,
                &clip,
                region,
                ox.wrapping_add(p.client.left),
                oy.wrapping_add(p.client.top),
                epoch,
                seen,
                depth + 1,
            )?;
        }
        Some(region)
    }

    /// `get_window_region` with `surface`: reply visible_rect (r_rect), total_size (r_size) and
    /// the surface region's rectangles (`get_surface_region`; nothing for a hidden window).
    pub(super) fn surface_region(&self, c: &mut UserCall) -> bool {
        let epoch = self.epoch();
        let mut seen = Seen::new(c.overlay as *const Overlay);
        let r = (|| -> Option<()> {
            let g = self.geo(c.handle, epoch, &mut seen)?;
            c.r_rect = [
                g.visible.left,
                g.visible.top,
                g.visible.right,
                g.visible.bottom,
            ];
            if !self.is_visible(&g, epoch, &mut seen)? {
                return Some(());
            }
            let mut region = Region::new();
            region.set_rect(&g.visible);
            if g.region {
                region = self.intersect_win_rgn(&region, &g)?;
            }
            let mut clip = Region::new();
            clip.set_rect(&g.client);
            if g.region {
                clip = self.intersect_win_rgn(&clip, &g)?;
            }
            if g.paint & PAINT_HAS_PIXEL_FORMAT != 0 {
                region = region.subtract(&clip).ok()?;
            }
            let (ox, oy) = if !Self::is_desktop(&g) {
                (g.client.left, g.client.top)
            } else {
                (0, 0)
            };
            region =
                self.clip_pixel_format_children(&g, &clip, region, ox, oy, epoch, &mut seen, 0)?;
            if !Self::region_reply(c, &region) {
                return None;
            }
            Some(())
        })();
        r.is_some() && self.all_still(&seen, epoch)
    }
}
