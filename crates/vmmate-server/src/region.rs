// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Window-manager regions: the wineserver's `server/region.c` (itself the X11 region code,
//! Copyright 1987, 1988 X Consortium and Digital Equipment Corporation; 1993-2004 Alexandre
//! Julliard and others, LGPL-2.1-or-later), ported so that clients compute the regions the server
//! would reply with: the same y-x banded rectangle lists, band for band and rectangle for
//! rectangle (window manager phase 4).
//!
//! `no_std` and allocation-free: a [`Region`] holds at most [`CAP`] rectangles; an operation whose
//! result would not fit reports [`Overflow`] and the caller leaves the request to the server.
//! The extents follow the C code exactly (a union keeps the min/max of its sources' extents,
//! an empty intersection is all zero), because later operations' fast paths read them.

/// A rectangle, `server/protocol.def` `struct rectangle`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const EMPTY: Rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };

    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// `is_rect_empty`
    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    /// `offset_rect` (C int arithmetic; wraps instead of being undefined)
    pub fn offset(&mut self, x: i32, y: i32) {
        self.left = self.left.wrapping_add(x);
        self.top = self.top.wrapping_add(y);
        self.right = self.right.wrapping_add(x);
        self.bottom = self.bottom.wrapping_add(y);
    }

    /// `intersect_rect`: the overlap, not normalized (an empty result keeps its coordinates)
    pub fn intersect(&self, o: &Rect) -> Rect {
        Rect {
            left: self.left.max(o.left),
            top: self.top.max(o.top),
            right: self.right.min(o.right),
            bottom: self.bottom.min(o.bottom),
        }
    }

    /// `point_in_rect`
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    /// `mirror_rect`: relative to a window's client area
    pub fn mirror(&mut self, client: &Rect) {
        let width = client.right.wrapping_sub(client.left);
        let tmp = self.left;
        self.left = width.wrapping_sub(self.right);
        self.right = width.wrapping_sub(tmp);
    }
}

/// Rectangles a [`Region`] holds at most.
pub const CAP: usize = 256;

/// The result did not fit in [`CAP`] rectangles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overflow;

/// `struct region`: y-x banded rectangles and their extents.
#[derive(Clone)]
pub struct Region {
    n: usize,
    pub extents: Rect,
    rects: [Rect; CAP],
}

impl Default for Region {
    fn default() -> Self {
        Region::new()
    }
}

impl core::fmt::Debug for Region {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Region")
            .field("extents", &self.extents)
            .field("rects", &self.rects())
            .finish()
    }
}

#[inline]
fn extent_check(a: &Rect, b: &Rect) -> bool {
    a.right > b.left && a.left < b.right && a.bottom > b.top && a.top < b.bottom
}

type Overlap = fn(&mut Region, &[Rect], &[Rect], i32, i32) -> Result<(), Overflow>;
type NonOverlap = fn(&mut Region, &[Rect], i32, i32) -> Result<(), Overflow>;

impl Region {
    /// `create_empty_region`
    pub const fn new() -> Region {
        Region {
            n: 0,
            extents: Rect::EMPTY,
            rects: [Rect::EMPTY; CAP],
        }
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.n]
    }

    pub fn len(&self) -> usize {
        self.n
    }

    /// `is_region_empty`
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// A region from y-x banded rectangles (a window region as the server stores it); `None`
    /// when they do not fit. The extents are recomputed (`create_region_from_req_data`).
    pub fn from_rects(rects: &[Rect]) -> Option<Region> {
        if rects.len() > CAP {
            return None;
        }
        let mut r = Region::new();
        r.rects[..rects.len()].copy_from_slice(rects);
        r.n = rects.len();
        r.set_extents();
        Some(r)
    }

    /// `set_region_rect`
    pub fn set_rect(&mut self, rect: &Rect) {
        if !rect.is_empty() {
            self.n = 1;
            self.rects[0] = *rect;
            self.extents = *rect;
        } else {
            self.n = 0;
            self.extents = Rect::EMPTY;
        }
    }

    fn add(&mut self, r: Rect) -> Result<(), Overflow> {
        if self.n >= CAP {
            return Err(Overflow);
        }
        self.rects[self.n] = r;
        self.n += 1;
        Ok(())
    }

    /// `set_region_extents`
    fn set_extents(&mut self) {
        if self.n == 0 {
            self.extents = Rect::EMPTY;
            return;
        }
        let first = self.rects[0];
        let last = self.rects[self.n - 1];
        let mut e = Rect::new(first.left, first.top, last.right, last.bottom);
        for r in &self.rects[..self.n] {
            if r.left < e.left {
                e.left = r.left;
            }
            if r.right > e.right {
                e.right = r.right;
            }
        }
        self.extents = e;
    }

    /// `offset_region`
    pub fn offset(&mut self, x: i32, y: i32) {
        if self.n == 0 {
            return;
        }
        for r in &mut self.rects[..self.n] {
            r.offset(x, y);
        }
        self.extents.offset(x, y);
    }

    /// `mirror_region`
    pub fn mirror(&mut self, client: &Rect) {
        let n = self.n;
        let mut start = 0;
        while start < n {
            let mut end = start;
            while end < n - 1 {
                if self.rects[end + 1].top != self.rects[end].top {
                    break;
                }
                end += 1;
            }
            let (mut i, mut j) = (start, end);
            while i < j {
                let rect = self.rects[j];
                self.rects[i] = self.rects[j];
                self.rects[j] = rect;
                self.rects[j].mirror(client);
                self.rects[i].mirror(client);
                i += 1;
                j -= 1;
            }
            if i == j {
                self.rects[i].mirror(client);
            }
            start = end + 1;
        }
        self.extents.mirror(client);
    }

    /// `point_in_region`
    pub fn contains(&self, x: i32, y: i32) -> bool {
        for r in self.rects() {
            if r.top > y {
                return false;
            }
            if r.bottom <= y {
                continue;
            }
            if r.left > x {
                return false;
            }
            if r.right <= x {
                continue;
            }
            return true;
        }
        false
    }

    /// `coalesce_region`: merge the current band with the previous one when they match.
    fn coalesce(&mut self, prev_start: usize, cur_start: usize) -> usize {
        let mut cur_start = cur_start;
        let reg_end = self.n;
        let mut prev = prev_start;
        let mut cur = cur_start;
        let mut prev_num = cur_start - prev_start;
        let band_top = self.rects[cur].top;
        let mut cur_num = 0;
        while cur != reg_end && self.rects[cur].top == band_top {
            cur += 1;
            cur_num += 1;
        }
        if cur != reg_end {
            let mut e = reg_end - 1;
            while e > 0 && self.rects[e - 1].top == self.rects[e].top {
                e -= 1;
            }
            cur_start = e;
        }
        if cur_num == prev_num && cur_num != 0 {
            cur -= cur_num;
            if self.rects[prev].bottom == self.rects[cur].top {
                loop {
                    if self.rects[prev].left != self.rects[cur].left
                        || self.rects[prev].right != self.rects[cur].right
                    {
                        return cur_start;
                    }
                    prev += 1;
                    cur += 1;
                    prev_num -= 1;
                    if prev_num == 0 {
                        break;
                    }
                }
                self.n -= cur_num;
                cur -= cur_num;
                prev -= cur_num;
                let mut k = cur_num;
                loop {
                    self.rects[prev].bottom = self.rects[cur].bottom;
                    prev += 1;
                    cur += 1;
                    k -= 1;
                    if k == 0 {
                        break;
                    }
                }
                if cur == reg_end {
                    cur_start = prev_start;
                } else {
                    while cur != reg_end {
                        self.rects[prev] = self.rects[cur];
                        prev += 1;
                        cur += 1;
                    }
                }
            }
        }
        cur_start
    }

    /// `region_op`: the result replaces `self`'s rectangles (its extents are the caller's).
    fn op(
        a: &Region,
        b: &Region,
        overlap: Overlap,
        non1: Option<NonOverlap>,
        non2: Option<NonOverlap>,
    ) -> Result<Region, Overflow> {
        let mut out = Region::new();
        let (r1all, r2all) = (a.rects(), b.rects());
        let (mut r1, mut r2) = (0usize, 0usize);
        let (r1end, r2end) = (r1all.len(), r2all.len());
        let mut ybot = a.extents.top.min(b.extents.top);
        let mut prev_band = 0usize;
        loop {
            let mut cur_band = out.n;
            let mut r1band_end = r1;
            while r1band_end != r1end && r1all[r1band_end].top == r1all[r1].top {
                r1band_end += 1;
            }
            let mut r2band_end = r2;
            while r2band_end != r2end && r2all[r2band_end].top == r2all[r2].top {
                r2band_end += 1;
            }
            let ytop = if r1all[r1].top < r2all[r2].top {
                let top = r1all[r1].top.max(ybot);
                let bot = r1all[r1].bottom.min(r2all[r2].top);
                if top != bot
                    && let Some(f) = non1
                {
                    f(&mut out, &r1all[r1..r1band_end], top, bot)?;
                }
                r2all[r2].top
            } else if r2all[r2].top < r1all[r1].top {
                let top = r2all[r2].top.max(ybot);
                let bot = r2all[r2].bottom.min(r1all[r1].top);
                if top != bot
                    && let Some(f) = non2
                {
                    f(&mut out, &r2all[r2..r2band_end], top, bot)?;
                }
                r1all[r1].top
            } else {
                r1all[r1].top
            };
            if out.n != cur_band {
                prev_band = out.coalesce(prev_band, cur_band);
            }
            ybot = r1all[r1].bottom.min(r2all[r2].bottom);
            cur_band = out.n;
            if ybot > ytop {
                overlap(
                    &mut out,
                    &r1all[r1..r1band_end],
                    &r2all[r2..r2band_end],
                    ytop,
                    ybot,
                )?;
            }
            if out.n != cur_band {
                prev_band = out.coalesce(prev_band, cur_band);
            }
            if r1all[r1].bottom == ybot {
                r1 = r1band_end;
            }
            if r2all[r2].bottom == ybot {
                r2 = r2band_end;
            }
            if r1 == r1end || r2 == r2end {
                break;
            }
        }
        let cur_band = out.n;
        if r1 != r1end {
            if let Some(f) = non1 {
                loop {
                    let mut be = r1;
                    while be < r1end && r1all[be].top == r1all[r1].top {
                        be += 1;
                    }
                    f(
                        &mut out,
                        &r1all[r1..be],
                        r1all[r1].top.max(ybot),
                        r1all[r1].bottom,
                    )?;
                    r1 = be;
                    if r1 == r1end {
                        break;
                    }
                }
            }
        } else if r2 != r2end
            && let Some(f) = non2
        {
            loop {
                let mut be = r2;
                while be < r2end && r2all[be].top == r2all[r2].top {
                    be += 1;
                }
                f(
                    &mut out,
                    &r2all[r2..be],
                    r2all[r2].top.max(ybot),
                    r2all[r2].bottom,
                )?;
                r2 = be;
                if r2 == r2end {
                    break;
                }
            }
        }
        if out.n != cur_band {
            out.coalesce(prev_band, cur_band);
        }
        Ok(out)
    }

    /// `intersect_region`
    pub fn intersect(&self, o: &Region) -> Result<Region, Overflow> {
        if self.n == 0 || o.n == 0 || !extent_check(&self.extents, &o.extents) {
            return Ok(Region::new());
        }
        let mut r = Region::op(self, o, intersect_overlapping, None, None)?;
        r.set_extents();
        Ok(r)
    }

    /// `subtract_region`
    pub fn subtract(&self, o: &Region) -> Result<Region, Overflow> {
        if self.n == 0 || o.n == 0 || !extent_check(&self.extents, &o.extents) {
            return Ok(self.clone());
        }
        let mut r = Region::op(self, o, subtract_overlapping, Some(non_overlapping), None)?;
        r.set_extents();
        Ok(r)
    }

    /// `union_region`
    pub fn union(&self, o: &Region) -> Result<Region, Overflow> {
        if self.n == 0 {
            return Ok(o.clone());
        }
        if o.n == 0 {
            return Ok(self.clone());
        }
        let (e1, e2) = (&self.extents, &o.extents);
        if self.n == 1
            && e1.left <= e2.left
            && e1.top <= e2.top
            && e1.right >= e2.right
            && e1.bottom >= e2.bottom
        {
            return Ok(self.clone());
        }
        if o.n == 1
            && e2.left <= e1.left
            && e2.top <= e1.top
            && e2.right >= e1.right
            && e2.bottom >= e1.bottom
        {
            return Ok(o.clone());
        }
        let mut r = Region::op(
            self,
            o,
            union_overlapping,
            Some(non_overlapping),
            Some(non_overlapping),
        )?;
        r.extents = Rect::new(
            e1.left.min(e2.left),
            e1.top.min(e2.top),
            e1.right.max(e2.right),
            e1.bottom.max(e2.bottom),
        );
        Ok(r)
    }

    /// The reply data of `get_region_data`: the rectangles, or one empty rectangle for an empty
    /// region.
    pub fn reply_rects(&self) -> &[Rect] {
        const EMPTY: [Rect; 1] = [Rect::EMPTY];
        if self.n == 0 { &EMPTY } else { self.rects() }
    }
}

/// `intersect_overlapping`
fn intersect_overlapping(
    reg: &mut Region,
    r1: &[Rect],
    r2: &[Rect],
    top: i32,
    bottom: i32,
) -> Result<(), Overflow> {
    let (mut i, mut j) = (0, 0);
    while i < r1.len() && j < r2.len() {
        let left = r1[i].left.max(r2[j].left);
        let right = r1[i].right.min(r2[j].right);
        if left < right {
            reg.add(Rect::new(left, top, right, bottom))?;
        }
        if r1[i].right < r2[j].right {
            i += 1;
        } else if r2[j].right < r1[i].right {
            j += 1;
        } else {
            i += 1;
            j += 1;
        }
    }
    Ok(())
}

/// `subtract_non_overlapping` / `union_non_overlapping` (the same code)
fn non_overlapping(reg: &mut Region, r: &[Rect], top: i32, bottom: i32) -> Result<(), Overflow> {
    for x in r {
        reg.add(Rect::new(x.left, top, x.right, bottom))?;
    }
    Ok(())
}

/// `subtract_overlapping`
fn subtract_overlapping(
    reg: &mut Region,
    r1: &[Rect],
    r2: &[Rect],
    top: i32,
    bottom: i32,
) -> Result<(), Overflow> {
    let (mut i, mut j) = (0, 0);
    let mut left = r1[0].left;
    while i < r1.len() && j < r2.len() {
        if r2[j].right <= left {
            j += 1;
        } else if r2[j].left <= left {
            left = r2[j].right;
            if left >= r1[i].right {
                i += 1;
                if i < r1.len() {
                    left = r1[i].left;
                }
            } else {
                j += 1;
            }
        } else if r2[j].left < r1[i].right {
            reg.add(Rect::new(left, top, r2[j].left, bottom))?;
            left = r2[j].right;
            if left >= r1[i].right {
                i += 1;
                if i < r1.len() {
                    left = r1[i].left;
                }
            } else {
                j += 1;
            }
        } else {
            if r1[i].right > left {
                reg.add(Rect::new(left, top, r1[i].right, bottom))?;
            }
            i += 1;
            if i < r1.len() {
                left = r1[i].left;
            }
        }
    }
    while i < r1.len() {
        reg.add(Rect::new(left, top, r1[i].right, bottom))?;
        i += 1;
        if i < r1.len() {
            left = r1[i].left;
        }
    }
    Ok(())
}

/// `union_overlapping`
fn union_overlapping(
    reg: &mut Region,
    r1: &[Rect],
    r2: &[Rect],
    top: i32,
    bottom: i32,
) -> Result<(), Overflow> {
    fn merge(reg: &mut Region, r: &Rect, top: i32, bottom: i32) -> Result<(), Overflow> {
        if reg.n != 0 {
            let last = &mut reg.rects[reg.n - 1];
            if last.top == top && last.bottom == bottom && last.right >= r.left {
                if last.right < r.right {
                    last.right = r.right;
                }
                return Ok(());
            }
        }
        reg.add(Rect::new(r.left, top, r.right, bottom))
    }
    let (mut i, mut j) = (0, 0);
    while i < r1.len() && j < r2.len() {
        if r1[i].left < r2[j].left {
            merge(reg, &r1[i], top, bottom)?;
            i += 1;
        } else {
            merge(reg, &r2[j], top, bottom)?;
            j += 1;
        }
    }
    if i < r1.len() {
        while i < r1.len() {
            merge(reg, &r1[i], top, bottom)?;
            i += 1;
        }
    } else {
        while j < r2.len() {
            merge(reg, &r2[j], top, bottom)?;
            j += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "region_tests.rs"]
mod tests;
