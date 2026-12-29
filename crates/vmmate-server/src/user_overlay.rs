// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Window writes applied in the client (window manager phase 4b, patch 0054).
//!
//! A thread's `set_window_pos` (without a Z-order change), `set_window_info` and
//! `init_window_info` on its own windows are kept by ntdll (patch 0050's batch) with the reply
//! the server would send, computed here from the window records (ports of the server handlers'
//! state changes and replies), and their effect is recorded in the thread's [`Overlay`]. Until
//! the batch reaches the server, this thread's reads of those windows (window info, regions)
//! apply the overlay over the records, so a read after a kept write is still answered in
//! process; the overlay is emptied when the batch is sent (the server then has the writes and
//! drops or republishes the records).
//!
//! Anything the port does not model goes to the server unchanged: a Z-order change, a parent
//! mirrored right to left, a custom pixel format or layered window, a missing record, an error
//! case, a full overlay.

use super::regions::Seen;
use super::{Reader, UserCall};
use crate::region::Rect;
use crate::user::*;

pub const OV_WINS: usize = 16;
/// Extra bytes an overlay entry can hold (the window's first `OV_EXTRA`).
pub const OV_EXTRA: usize = 64;

pub const OVF_STYLE: u32 = 1;
pub const OVF_EXSTYLE: u32 = 2;
pub const OVF_PAINT: u32 = 4;
pub const OVF_UNICODE: u32 = 8;
pub const OVF_ID: u32 = 0x10;
pub const OVF_INSTANCE: u32 = 0x20;
pub const OVF_USERDATA: u32 = 0x40;
pub const OVF_RECTS: u32 = 0x80;
pub const OVF_LINKED: u32 = 0x100;

/// Parents whose children order an overlay can hold, and children each.
pub const OV_KIDS: usize = 4;
pub const OV_KID_MAX: usize = 128;

/// A parent's children in Z-order after kept writes (full handle, thread id), and the children
/// record they were computed from (its slot and sequence: a later server change misses).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OvKids {
    pub parent: u32,
    pub n: u32,
    pub base_slot: u32,
    pub base_seq: u32,
    pub pairs: [[u32; 2]; OV_KID_MAX],
}

/// One window's kept changes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OvWin {
    /// the full handle; 0: a free entry
    pub handle: u32,
    /// OVF_*: the fields set
    pub set: u32,
    pub style: u32,
    pub ex_style: u32,
    pub paint: u32,
    pub unicode: u32,
    pub id: u64,
    pub instance: u64,
    pub user_data: u64,
    pub window: [i32; 4],
    pub client: [i32; 4],
    pub visible: [i32; 4],
    pub surface: [i32; 4],
    /// bit i: extra byte i is `extra[i]`
    pub extra_mask: u64,
    pub extra: [u8; OV_EXTRA],
}

/// The thread's caret after kept set_caret_info requests (patch 0060), and the caret record
/// it was computed from.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OvCaret {
    /// 1: the fields hold the caret
    pub set: u32,
    pub caret: u32,
    pub rect: [i32; 4],
    pub hide: i32,
    pub state: i32,
    pub base_slot: u32,
    pub base_seq: u32,
}

/// Windows whose update state an overlay can hold, and rectangles of each update region.
pub const OV_UPDS: usize = 12;
pub const OV_UPD_RECTS: usize = 16;

/// A window's update state after kept requests (patch 0061, `user_update.rs`), and the update
/// record it was computed from.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OvUpd {
    pub handle: u32,
    /// update paint flags
    pub paint: u32,
    /// 1: has an update region (`n` rectangles, window coordinates)
    pub has: u32,
    pub n: u32,
    pub base_slot: u32,
    pub base_seq: u32,
    pub rects: [[i32; 4]; OV_UPD_RECTS],
}

/// A thread's overlay (C: `char[VMM_OVERLAY_SIZE]` in ntdll's per-thread batch, 8-aligned).
#[repr(C)]
pub struct Overlay {
    pub n: u32,
    pub nkids: u32,
    pub wins: [OvWin; OV_WINS],
    pub kids: [OvKids; OV_KIDS],
    pub caret: OvCaret,
    /// patch 0061: update entries in use (ntdll empties `upd_n` and `upd_unknown` together when
    /// the batch is sent)
    pub upd_n: u32,
    /// 1: a kept request changed update regions in a way not modelled; no prediction until the
    /// batch is sent
    pub upd_unknown: u32,
    pub upds: [OvUpd; OV_UPDS],
}

pub const OVERLAY_SIZE: usize = core::mem::size_of::<Overlay>();
const _: () = assert!(
    core::mem::size_of::<OvWin>() == 184
        && core::mem::size_of::<OvKids>() == 16 + 8 * OV_KID_MAX
        && core::mem::size_of::<OvCaret>() == 40
        && core::mem::size_of::<OvUpd>() == 24 + 16 * OV_UPD_RECTS
        && OVERLAY_SIZE
            == 8 + 16 * 184
                + OV_KIDS * (16 + 8 * OV_KID_MAX)
                + 40
                + 8
                + OV_UPDS * (24 + 16 * OV_UPD_RECTS)
        && core::mem::offset_of!(Overlay, caret) == 7112
        && core::mem::offset_of!(Overlay, upd_n) == 7152
        && OVERLAY_SIZE == 10520
);

fn r4(a: [i32; 4]) -> Rect {
    Rect::new(a[0], a[1], a[2], a[3])
}
fn a4(r: Rect) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

impl Overlay {
    pub fn find(&self, handle: u32) -> Option<&OvWin> {
        let n = (self.n as usize).min(OV_WINS);
        self.wins[..n]
            .iter()
            .find(|w| w.handle == handle && handle != 0)
    }
    pub fn find_kids(&self, parent: u32) -> Option<&OvKids> {
        let n = (self.nkids as usize).min(OV_KIDS);
        self.kids[..n]
            .iter()
            .find(|k| k.parent == parent && parent != 0)
    }
    fn kids_entry(&mut self, parent: u32) -> Option<&mut OvKids> {
        let n = (self.nkids as usize).min(OV_KIDS);
        if let Some(i) = self.kids[..n].iter().position(|k| k.parent == parent) {
            return Some(&mut self.kids[i]);
        }
        if n >= OV_KIDS {
            return None;
        }
        self.nkids = n as u32 + 1;
        let k = &mut self.kids[n];
        k.parent = parent;
        k.n = 0;
        Some(k)
    }
    fn entry(&mut self, handle: u32) -> Option<&mut OvWin> {
        let n = (self.n as usize).min(OV_WINS);
        if let Some(i) = self.wins[..n].iter().position(|w| w.handle == handle) {
            return Some(&mut self.wins[i]);
        }
        if n >= OV_WINS {
            return None;
        }
        self.n = n as u32 + 1;
        let w = &mut self.wins[n];
        // SAFETY: OvWin is plain data; all-zero is a valid empty entry.
        *w = unsafe { core::mem::zeroed() };
        w.handle = handle;
        Some(w)
    }
}

/// Apply a window's overlay entry to its geometry.
pub(super) fn apply_geo(
    o: &OvWin,
    style: &mut u32,
    ex_style: &mut u32,
    paint: &mut u32,
    rects: &mut [Rect; 4],
) {
    if o.set & OVF_STYLE != 0 {
        *style = o.style;
    }
    if o.set & OVF_EXSTYLE != 0 {
        *ex_style = o.ex_style;
    }
    if o.set & OVF_PAINT != 0 {
        *paint = o.paint;
    }
    if o.set & OVF_RECTS != 0 {
        *rects = [r4(o.window), r4(o.client), r4(o.visible), r4(o.surface)];
    }
}

// set_window_info offsets (winuser.h)
const GWL_STYLE: i32 = -16;
const GWL_EXSTYLE: i32 = -20;
const GWLP_ID: i32 = -12;
const GWLP_HINSTANCE: i32 = -6;
const GWLP_WNDPROC: i32 = -4;
const GWLP_USERDATA: i32 = -21;
const WS_EX_DLGMODALFRAME: u32 = 0x0001;
const WS_EX_WINDOWEDGE: u32 = 0x0100;
const WS_EX_STATICEDGE: u32 = 0x0002_0000;
const WS_EX_TOPMOST: u32 = 0x0008;
const WS_DLGFRAME: u32 = 0x0040_0000;
const WS_THICKFRAME: u32 = 0x0004_0000;
const SWP_NOZORDER: u32 = 0x0004;
/// the window's owner, from its record
fn owner_of(r: &Reader, g: &super::regions::Geo) -> Option<u32> {
    r.f32(&g.rec, W_OWNER)
}
const SWP_SHOWWINDOW: u32 = 0x0040;
const SWP_HIDEWINDOW: u32 = 0x0080;

/// `fix_window_ex_style`
fn fix_ex_style(style: u32, ex: u32) -> u32 {
    if ex & WS_EX_DLGMODALFRAME != 0 {
        ex | WS_EX_WINDOWEDGE
    } else if ex & WS_EX_STATICEDGE != 0 {
        ex & !WS_EX_WINDOWEDGE
    } else if style & (WS_DLGFRAME | WS_THICKFRAME) != 0 {
        ex | WS_EX_WINDOWEDGE
    } else {
        ex & !WS_EX_WINDOWEDGE
    }
}

pub const OP_PREDICT_SWP: u32 = 20;
pub const OP_PREDICT_INFO: u32 = 21;
pub const OP_PREDICT_INIT: u32 = 22;
pub const OP_PREDICT_CARET: u32 = 23;
/// patch 0061: get_update_region (predicted) and redraw_window (its repaint in the overlay)
pub const OP_PREDICT_UPDATE: u32 = 24;
pub const OP_PREDICT_REDRAW: u32 = 25;

// set_caret_info flags and states (protocol.def)
const SET_CARET_POS: u32 = 0x01;
const SET_CARET_HIDE: u32 = 0x02;
const SET_CARET_STATE: u32 = 0x04;
const CARET_STATE_OFF: i32 = 0;
const CARET_STATE_ON: i32 = 1;
const CARET_STATE_TOGGLE: i32 = 2;
const CARET_STATE_ON_IF_MOVED: i32 = 3;

impl Reader {
    /// The caller's overlay (`UserCall::overlay`), or None.
    fn overlay_mut<'a>(p: *mut u8) -> Option<&'a mut Overlay> {
        // SAFETY: the caller's per-thread overlay (UserCall contract), 8-aligned, OVERLAY_SIZE
        // bytes, used by this call only.
        unsafe { (p as *mut Overlay).as_mut() }
    }

    /// Predict a kept request's reply and record its effect in the caller's overlay. True: the
    /// reply is in `c` (r_flags = new_style, r_size = new_ex_style, r_handle = surface_win for
    /// set_window_pos; r_data = old_info for set_window_info).
    pub fn predict(&self, c: &mut UserCall) -> bool {
        c.clear_reply();
        if Self::overlay_mut(c.overlay).is_none() {
            return false;
        }
        // a prediction that fails leaves the overlay as it was (it may have written to it)
        let mut saved = [0u64; OVERLAY_SIZE / 8];
        // SAFETY: the overlay holds OVERLAY_SIZE bytes (UserCall contract); `saved` as many.
        unsafe {
            core::ptr::copy_nonoverlapping(
                c.overlay as *const u64,
                saved.as_mut_ptr(),
                OVERLAY_SIZE / 8,
            )
        };
        let epoch = self.epoch();
        let mut seen = Seen::new(c.overlay as *const Overlay);
        let ok = match c.op {
            OP_PREDICT_SWP => self.predict_swp(c, epoch, &mut seen),
            OP_PREDICT_INFO => self.predict_info(c, epoch, &mut seen),
            OP_PREDICT_INIT => self.predict_init(c, epoch, &mut seen),
            OP_PREDICT_CARET => self.predict_caret(c, epoch, &mut seen),
            OP_PREDICT_UPDATE => self.predict_update(c, epoch, &mut seen),
            OP_PREDICT_REDRAW => self.predict_redraw(c, epoch, &mut seen),
            _ => None,
        };
        let ok = ok.is_some() && self.all_still(&seen, epoch);
        if !ok {
            // SAFETY: as above.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    saved.as_ptr(),
                    c.overlay as *mut u64,
                    OVERLAY_SIZE / 8,
                )
            };
        }
        ok
    }

    /// `DECL_HANDLER(set_window_pos)` without a Z-order change: in_rects = window, client and
    /// the request's extra rectangles (`in_len` of them: visible, surface, valid); `flags` =
    /// swp_flags, `offset` = paint_flags.
    fn predict_swp(&self, c: &mut UserCall, epoch: u64, seen: &mut Seen) -> Option<()> {
        let flags = c.flags;
        // r_id: how far the prediction got (a miss's reason, for traces)
        c.r_id = 1;
        let g = self.geo(c.handle, epoch, seen)?;
        c.r_id = 2;
        // a Z-order change: HWND_TOP or HWND_BOTTOM only (link_window's WINPTR_TOP / _BOTTOM),
        // `atom` = previous
        if g.tid != c.tid || g.parent == 0 || (flags & SWP_NOZORDER == 0 && c.atom > 1) {
            return None;
        }
        c.r_id = 3;
        let parent = self.geo(g.parent, epoch, seen)?;
        c.r_id = 4;
        if parent.ex_style & WS_EX_LAYOUTRTL != 0 {
            return None; // the server mirrors the rectangles
        }
        let r = |i: usize| {
            Rect::new(
                c.in_rects[4 * i],
                c.in_rects[4 * i + 1],
                c.in_rects[4 * i + 2],
                c.in_rects[4 * i + 3],
            )
        };
        let (window, client) = (r(0), r(1));
        if window.right < window.left || window.bottom < window.top {
            return None; // STATUS_INVALID_PARAMETER
        }
        let visible = if c.in_len >= 1 { r(2) } else { window };
        let surface = if c.in_len >= 2 { r(3) } else { visible };
        let req_paint = c.offset as u32;
        c.r_id = 5;
        if req_paint & (PAINT_HAS_PIXEL_FORMAT | PAINT_HAS_LAYERED_SURFACE) != 0 {
            return None; // pixel format parents, layered validation: the server's
        }
        // the RTL children shift
        if g.ex_style & WS_EX_LAYOUTRTL != 0
            && client.right.wrapping_sub(client.left) != g.client.right.wrapping_sub(g.client.left)
        {
            return None;
        }
        let paint = (g.paint & !PAINT_CLIENT_FLAGS) | (req_paint & PAINT_CLIENT_FLAGS);
        // patch 0061: what the repaint needs from before the move (None: not modelled)
        let old = self.swp_old(&g, flags, c.overlay as *const Overlay, epoch);
        // link_window( win, WINPTR_TOP ): the new sibling order and WS_EX_TOPMOST
        let mut ex_style = g.ex_style;
        let mut order = [[0u32; 2]; OV_KID_MAX];
        let mut norder = 0usize;
        let mut base = (0u32, 0u32);
        let zorder = flags & SWP_NOZORDER == 0;
        if zorder {
            c.r_id = 10;
            let k = self.kids_ov(g.parent, epoch, seen.ov_ptr())?;
            seen.add(k.rec)?;
            if k.n > OV_KID_MAX - 1 {
                return None;
            }
            base = (k.rec.slot as u32, k.rec.seq);
            let owner = owner_of(self, &g)?;
            let mut sibs = [[0u32; 2]; OV_KID_MAX];
            let mut ns = 0;
            for i in 0..k.n {
                let (h, t) = self.kid(&k, i)?;
                if h != g.handle {
                    sibs[ns] = [h, t];
                    ns += 1;
                }
            }
            let mut pos = 0;
            if c.atom == 1 {
                // WINPTR_BOTTOM: last, not topmost
                pos = ns;
                ex_style &= !WS_EX_TOPMOST;
            } else if ex_style & WS_EX_TOPMOST == 0 {
                while pos < ns {
                    let s = self.geo(sibs[pos][0], epoch, seen)?;
                    if s.ex_style & WS_EX_TOPMOST == 0 {
                        break;
                    }
                    if s.handle == owner {
                        ex_style |= WS_EX_TOPMOST;
                        break;
                    }
                    pos += 1;
                }
            }
            order[..pos].copy_from_slice(&sibs[..pos]);
            order[pos] = [g.handle, g.tid];
            order[pos + 1..ns + 1].copy_from_slice(&sibs[pos..ns]);
            norder = ns + 1;
        }
        let mut style = g.style;
        if flags & SWP_SHOWWINDOW != 0 {
            style |= WS_VISIBLE;
        } else if flags & SWP_HIDEWINDOW != 0 {
            style &= !WS_VISIBLE;
        }
        c.r_id = 6; // the overlay is full
        let ov = Self::overlay_mut(c.overlay)?;
        let e = ov.entry(g.handle)?;
        e.set |= OVF_STYLE | OVF_PAINT | OVF_RECTS;
        e.style = style;
        e.paint = paint;
        e.window = a4(window);
        e.client = a4(client);
        e.visible = a4(visible);
        e.surface = a4(surface);
        if zorder {
            e.set |= OVF_EXSTYLE | OVF_LINKED;
            e.ex_style = ex_style;
            let k = ov.kids_entry(g.parent)?;
            k.base_slot = base.0;
            k.base_seq = base.1;
            k.n = norder as u32;
            k.pairs[..norder].copy_from_slice(&order[..norder]);
        } else if e.set & OVF_EXSTYLE == 0 {
            e.ex_style = g.ex_style;
        }
        // reply: the new styles and the surface window (get_top_clipping_window, is_visible),
        // over the records with the overlay applied
        c.r_id = 7;
        let g2 = self.geo(c.handle, epoch, seen)?;
        c.r_id = 8;
        let top = self.top_clipping(&g2, c.pid, epoch, seen)?;
        c.r_id = 9;
        let surface_win =
            if self.is_visible(&top, epoch, seen)? && top.paint & PAINT_HAS_SURFACE != 0 {
                top.handle
            } else {
                0
            };
        c.r_flags = style;
        c.r_size = g2.ex_style;
        c.r_handle = surface_win;
        // patch 0061: the repaint (update regions) the server does, or the update state unknown
        match old {
            Some(o) => {
                self.swp_repaint(c, &o, epoch);
            }
            None => {
                c.r_tree[7] = 1; // the state before the move: not modelled
                super::update::set_unknown(c.overlay);
            }
        }
        c.r_id = 0;
        Some(())
    }

    /// `DECL_HANDLER(set_window_info)`: `offset`, `size`, `in_value` = new_info.
    fn predict_info(&self, c: &mut UserCall, epoch: u64, seen: &mut Seen) -> Option<()> {
        let w = self.win(c.handle, epoch)?;
        seen.add(w.rec)?;
        let g = self.geo(c.handle, epoch, seen)?;
        if g.tid != c.tid || g.parent == 0 {
            return None;
        }
        let o = seen.ov().and_then(|o| o.find(w.handle)).copied();
        let rec = w.rec;
        let val = |set: u32, off: usize, ov: Option<u64>| -> Option<u64> {
            match (o, ov) {
                (Some(e), Some(v)) if e.set & set != 0 => Some(v),
                _ => self.f64(&rec, off),
            }
        };
        let new = c.in_value;
        let ov = Self::overlay_mut(c.overlay)?;
        let old;
        match c.offset {
            GWL_STYLE => {
                old = g.style as u64;
                let e = ov.entry(w.handle)?;
                e.set |= OVF_STYLE | OVF_EXSTYLE;
                e.style = new as u32;
                e.ex_style = fix_ex_style(new as u32, g.ex_style);
                // patch 0061: a style change triggers a non-client paint
                self.upd_nonclient(c, epoch);
            }
            GWL_EXSTYLE => {
                old = g.ex_style as u64;
                let ex = if w.flags & WF_LINKED == 0 {
                    new as u32
                } else {
                    (new as u32 & !WS_EX_TOPMOST) | (g.ex_style & WS_EX_TOPMOST)
                };
                let e = ov.entry(w.handle)?;
                e.set |= OVF_EXSTYLE;
                e.ex_style = ex;
            }
            GWLP_ID => {
                old = val(OVF_ID, W_ID, o.map(|e| e.id))?;
                let e = ov.entry(w.handle)?;
                e.set |= OVF_ID;
                e.id = new;
            }
            GWLP_HINSTANCE => {
                old = val(OVF_INSTANCE, W_INSTANCE, o.map(|e| e.instance))?;
                let e = ov.entry(w.handle)?;
                e.set |= OVF_INSTANCE;
                e.instance = new;
            }
            GWLP_USERDATA => {
                old = val(OVF_USERDATA, W_USERDATA, o.map(|e| e.user_data))?;
                let e = ov.entry(w.handle)?;
                e.set |= OVF_USERDATA;
                e.user_data = new;
            }
            GWLP_WNDPROC => {
                old = match o {
                    Some(e) if e.set & OVF_UNICODE != 0 => e.unicode as u64,
                    _ => (w.flags & WF_UNICODE != 0) as u64,
                };
                let e = ov.entry(w.handle)?;
                e.set |= OVF_UNICODE;
                e.unicode = (new != 0) as u32;
            }
            off => {
                // extra bytes: the server's checks (errors are its to answer)
                let nextra = self.f32(&rec, W_NEXTRA)? as i64;
                let size = c.size as i64;
                if c.size > 8
                    || off < 0
                    || off as i64 > nextra - size
                    || off as usize + c.size as usize > OV_EXTRA
                {
                    return None;
                }
                let mut b = [0u8; 8];
                for (i, slot) in b.iter_mut().enumerate().take(c.size as usize) {
                    let at = off as usize + i;
                    *slot = match o {
                        Some(e) if e.extra_mask >> at & 1 != 0 => e.extra[at],
                        _ => {
                            let src = self.span(&rec, (W_EXTRA + at) as u32, 1)?;
                            self.v.rd8(src)?
                        }
                    };
                }
                old = u64::from_le_bytes(b);
                let nb = new.to_le_bytes();
                let e = ov.entry(w.handle)?;
                for (i, byte) in nb.iter().enumerate().take(c.size as usize) {
                    let at = off as usize + i;
                    e.extra[at] = *byte;
                    e.extra_mask |= 1 << at;
                }
            }
        }
        c.r_data = old;
        Some(())
    }

    /// `DECL_HANDLER(set_caret_info)` for the calling thread (its thread input not shared):
    /// `handle`, `flags`, x = in_rects[0], y = in_rects[1], hide = in_rects[2], state = `size`.
    /// Reply: full_handle `r_handle`, old_rect `r_rect`, old_hide `r_tree[0]`, old_state
    /// `r_tree[1]`.
    fn predict_caret(&self, c: &mut UserCall, epoch: u64, seen: &mut Seen) -> Option<()> {
        c.r_id = 1; // no caret record
        let rec = self.record(key_of(KIND_CARET, c.tid), epoch, KIND_CARET)?;
        seen.add(rec)?;
        c.r_id = 2;
        if self.f32(&rec, CR_TID)? != c.tid {
            return None;
        }
        c.r_id = 3;
        let ov = Self::overlay_mut(c.overlay)?;
        let (mut caret, mut rect, mut hide, mut state) = if ov.caret.set != 0 {
            if ov.caret.base_slot as usize != rec.slot || ov.caret.base_seq != rec.seq {
                return None; // the server changed the caret since: ask it
            }
            (ov.caret.caret, ov.caret.rect, ov.caret.hide, ov.caret.state)
        } else {
            let r = |i: usize| self.f32(&rec, CR_RECT + 4 * i).map(|v| v as i32);
            (
                self.f32(&rec, CR_CARET)?,
                [r(0)?, r(1)?, r(2)?, r(3)?],
                self.f32(&rec, CR_HIDE)? as i32,
                self.f32(&rec, CR_STATE)? as i32,
            )
        };
        let (old_rect, old_hide, old_state) = (rect, hide, state);
        c.r_id = 4;
        if c.handle != 0 && !handle_matches(c.handle, caret) {
            // not the caret's window: STATUS_ACCESS_DENIED with the current caret, nothing changed
            c.error = 0xc000_0022;
            c.r_handle = caret;
            c.r_rect = old_rect;
            c.r_tree[0] = old_hide as u32;
            c.r_tree[1] = old_state as u32;
            c.r_id = 0;
            return Some(());
        }
        let (x, y) = (c.in_rects[0], c.in_rects[1]);
        if c.flags & SET_CARET_POS != 0 {
            rect[2] = rect[2].wrapping_add(x.wrapping_sub(rect[0]));
            rect[3] = rect[3].wrapping_add(y.wrapping_sub(rect[1]));
            rect[0] = x;
            rect[1] = y;
        }
        if c.flags & SET_CARET_HIDE != 0 {
            hide = hide.wrapping_add(c.in_rects[2]);
            if hide < 0 {
                hide = 0;
            }
        }
        if c.flags & SET_CARET_STATE != 0 {
            match c.size as i32 {
                CARET_STATE_OFF => state = 0,
                CARET_STATE_ON => state = 1,
                CARET_STATE_TOGGLE => state = (state == 0) as i32,
                CARET_STATE_ON_IF_MOVED if x != old_rect[0] || y != old_rect[1] => state = 1,
                _ => {}
            }
        }
        let _ = &mut caret;
        ov.caret = OvCaret {
            set: 1,
            caret,
            rect,
            hide,
            state,
            base_slot: rec.slot as u32,
            base_seq: rec.seq,
        };
        c.r_handle = caret;
        c.r_rect = old_rect;
        c.r_tree[0] = old_hide as u32;
        c.r_tree[1] = old_state as u32;
        c.r_id = 0;
        Some(())
    }

    /// `DECL_HANDLER(init_window_info)`: `flags` = style, `size` = ex_style, `in_value` = is_unicode.
    fn predict_init(&self, c: &mut UserCall, epoch: u64, seen: &mut Seen) -> Option<()> {
        let g = self.geo(c.handle, epoch, seen)?;
        if g.tid != c.tid {
            return None;
        }
        let ov = Self::overlay_mut(c.overlay)?;
        let e = ov.entry(g.handle)?;
        e.set |= OVF_STYLE | OVF_EXSTYLE | OVF_UNICODE;
        e.style = c.flags;
        e.ex_style = c.size;
        e.unicode = (c.in_value != 0) as u32;
        self.upd_nonclient(c, epoch); // patch 0061: the non-client paint it triggers
        Some(())
    }
}
