// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/shell32/systray.c
//   Copyright 1999 Kai Morich <kai.morich@bigfoot.de>
//   Copyright 2004 Mike Hearn, for CodeWeavers
//   Copyright 2005 Robert Shearman
// - programs/explorer/systray.c
//   Copyright (C) 2004 Mike Hearn, for CodeWeavers
//   Copyright (C) 2005 Robert Shearman
//   Copyright (C) 2008 Alexandre Julliard
//! The notification area ("system tray"): what `Shell_NotifyIcon` sends and the icon table.
//!
//! Wine's shell32 finds the window of class `Shell_TrayWnd` on the caller's desktop and
//! sends it `WM_COPYDATA` (`dwData` = the NIM_* message) with a platform-independent copy
//! of the NOTIFYICONDATA (`struct notify_data` in `dlls/shell32/systray.c`, 976 bytes, no
//! pointers, the same from 32- and 64-bit callers) followed by the icon's mask and colour
//! bits (icon handles do not cross processes in Wine). Every byte of it comes from an
//! untrusted application: lengths are checked before anything is read, strings are
//! bounded by their fixed fields whether or not they are terminated, icon sizes are
//! capped, and the table holds at most [`MAX_ICONS`] icons.
//!
//! Clicks on a displayed icon go back to the owner window as its callback message, in the
//! format of the icon's NOTIFYICON version (`notifications`).

/// `struct notify_data` up to `icon_data`.
pub const HEADER: usize = 976;
/// Icons kept at once (every application of an environment together).
pub const MAX_ICONS: usize = 64;
/// Largest icon accepted, in pixels per side.
pub const MAX_SIDE: u32 = 256;
/// Title prefix marking per-icon tray windows in presented mode. Must equal
/// `vmmate-present`'s `tray::ITEM_TITLE`.
pub const ITEM_TITLE: &str = "VMMate tray icon|";
/// Maximum number of per-icon tray windows created in item mode.
pub const MAX_ITEMS: usize = 8;

/// Whether per-icon item mode is active: on in presented environments (`VMMATE_PRESENTED=1`)
/// unless disabled with `VMMATE_DESKTOP_TRAY=0`.
pub fn items_on(presented: Option<&str>, switch: Option<&str>) -> bool {
    presented == Some("1") && switch != Some("0")
}

/// Build the NUL-terminated UTF-16 title of a per-icon tray window: [`ITEM_TITLE`] followed
/// by `tip`, with control characters (including newlines) replaced by spaces.
pub fn item_title(tip: &[u16]) -> Vec<u16> {
    let mut out: Vec<u16> = ITEM_TITLE.encode_utf16().collect();
    out.reserve(tip.len() + 1);
    for &c in tip {
        let ctrl = c < 0x20 || c == 0x7f || (0x80..=0x9f).contains(&c);
        out.push(if ctrl { u16::from(b' ') } else { c });
    }
    out.push(0);
    out
}

pub const NIM_ADD: usize = 0;
pub const NIM_MODIFY: usize = 1;
pub const NIM_DELETE: usize = 2;
pub const NIM_SETFOCUS: usize = 3;
pub const NIM_SETVERSION: usize = 4;

pub const NIF_MESSAGE: u32 = 0x1;
pub const NIF_ICON: u32 = 0x2;
pub const NIF_TIP: u32 = 0x4;
pub const NIF_STATE: u32 = 0x8;
pub const NIS_HIDDEN: u32 = 0x1;

pub const WM_CONTEXTMENU: u32 = 0x007b;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const NIN_SELECT: u32 = 0x0400;
pub const NOTIFYICON_VERSION_4: u32 = 4;

const TIP: std::ops::Range<usize> = 32..288;
const OFF_STATE: usize = 288;
const OFF_STATE_MASK: usize = 292;
const OFF_VERSION: usize = 808;

/// Where an icon's bits are in the request (offsets into the WM_COPYDATA data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconBits {
    pub width: u32,
    pub height: u32,
    pub planes: u32,
    pub bpp: u32,
    pub mask: std::ops::Range<usize>,
    pub color: std::ops::Range<usize>,
}

/// One `Shell_NotifyIcon` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub msg: usize,
    /// The owner window (Wine sends its 32-bit handle value).
    pub owner: u32,
    pub id: u32,
    pub flags: u32,
    pub callback: u32,
    pub icon: Option<IconBits>,
    pub tip: Vec<u16>,
    pub state: u32,
    pub state_mask: u32,
    pub version: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    Short,
    BadIcon,
}

fn u32_at(d: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([d[off], d[off + 1], d[off + 2], d[off + 3]])
}

/// Sizes of the mask and colour bits in the request, the way shell32 and Wine's explorer
/// compute them: the pixel count rounded up to a 16-bit word, as if the rows were packed.
/// These are the protocol's lengths and offsets only: the bytes are what `GetBitmapBits`
/// returned, rows padded to 16 bits and cut at this length, so a width whose rows are not
/// whole words sends fewer bytes than the bitmap has (see [`IconBits::image`]).
///
/// A monochrome icon ([`monochrome`]) has no colour bitmap: shell32 sends its one mask
/// bitmap, `2 * height` rows (the AND mask above the XOR mask, as `GetIconInfo` returns it),
/// as the mask bits, and no colour bits.
fn bits_len(width: u32, height: u32, planes: u32, bpp: u32) -> Option<(usize, usize)> {
    let px = (width as u64).checked_mul(height as u64)?;
    if monochrome(planes, bpp) {
        let mask = px.checked_mul(2)?.checked_add(15)? / 16 * 2;
        return Some((usize::try_from(mask).ok()?, 0));
    }
    let mask = px.checked_add(15)? / 16 * 2;
    let color = px.checked_mul(planes as u64)?.checked_mul(bpp as u64)?;
    let color = color.checked_add(15)? / 16 * 2;
    Some((usize::try_from(mask).ok()?, usize::try_from(color).ok()?))
}

/// An icon whose request carries one stacked mask: 1 bpp (in one plane, the only count
/// [`parse`] accepts). `CreateIcon` with depth 1 makes a monochrome icon, one mask bitmap of
/// `2 * height` rows with the XOR mask under the AND mask and no colour bitmap, and
/// `CreateIconIndirect` keeps that layout for a colourless icon (Wine's user32
/// `CreateIcon` / `create_masked_bitmap`, as Windows); a colour bitmap it is given is
/// converted to the screen's depth. So `GetIconInfo` never returns a 1-bpp colour bitmap,
/// and shell32 sends 1 bpp only for a monochrome icon (`systray.c` `fill_icon_info`:
/// `hbmColor` NULL -> `height = bmMask.bmHeight / 2`, `planes = 1`, `bpp = 1`, mask bits
/// only).
fn monochrome(planes: u32, bpp: u32) -> bool {
    planes == 1 && bpp == 1
}

/// Bytes per row of a bitmap as `CreateBitmap` reads it: rows padded to 16 bits ("each scan
/// line must be word aligned"; Wine's `get_bitmap_stride` in win32u).
fn stride(width: u32, bpp: u32) -> usize {
    (width as usize * bpp as usize).div_ceil(16) * 2
}

/// An icon's bits laid out the way `CreateIcon` reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconImage {
    /// The AND mask: `height` rows of a 1-bpp bitmap.
    pub mask: Vec<u8>,
    /// The XOR (colour) bits: `height` rows of a `bpp` bitmap (a monochrome icon's XOR mask:
    /// the lower half of its stacked mask).
    pub color: Vec<u8>,
}

impl IconBits {
    /// The mask and colour bits copied from `data` into buffers of exactly the size
    /// `CreateIcon` reads (`height` rows padded to 16 bits each, for one plane), the part the
    /// request does not carry left zero. The request's own lengths are the packed ones of
    /// [`bits_len`], shorter than that for widths whose rows are not whole words (a 1-bpp
    /// mask whose width is not a multiple of 16, 24 bpp with an odd width): handing those
    /// bytes to `CreateIcon` directly would read past them. `None` when a range is not
    /// inside `data` or the icon is not one [`parse`] accepts (no panic either way).
    ///
    /// A monochrome icon's request carries one mask of `2 * height` rows ([`bits_len`]): it
    /// is laid out the same way, as one bitmap of that many rows, and split in the middle,
    /// the AND mask above and the XOR mask below, which `CreateIcon(width, height, 1, 1,
    /// and, xor)` stacks again into the same monochrome icon.
    pub fn image(&self, data: &[u8]) -> Option<IconImage> {
        if !(1..=MAX_SIDE).contains(&self.width)
            || !(1..=MAX_SIDE).contains(&self.height)
            || self.planes != 1
            || ![1, 4, 8, 16, 24, 32].contains(&self.bpp)
        {
            return None;
        }
        let rows = self.height as usize;
        let fill = |src: &[u8], bpp: u32| {
            let mut v = vec![0u8; stride(self.width, bpp) * rows];
            let n = src.len().min(v.len());
            v[..n].copy_from_slice(&src[..n]);
            v
        };
        let mask = data.get(self.mask.clone())?;
        let color = data.get(self.color.clone())?;
        if monochrome(self.planes, self.bpp) {
            let half = stride(self.width, 1) * rows;
            let mut and = vec![0u8; 2 * half];
            let n = mask.len().min(and.len());
            and[..n].copy_from_slice(&mask[..n]);
            let xor = and.split_off(half);
            return Some(IconImage {
                mask: and,
                color: xor,
            });
        }
        Some(IconImage {
            mask: fill(mask, 1),
            color: fill(color, self.bpp),
        })
    }

    /// Convert a monochrome (1 bpp) icon into a 32-bpp BGRA icon image (keeping its 1-bpp
    /// AND mask rows), because winemagic's glue only reports icons that carry a colour
    /// bitmap. Used only for `bpp == 1` in item mode: AND 0 / XOR 0 becomes opaque black,
    /// AND 0 / XOR 1 opaque white, and AND 1 transparent (alpha 0, including XOR 1). Returns
    /// `None` if the icon is not monochrome or [`Self::image`] rejects it.
    pub fn colour_32(&self, data: &[u8]) -> Option<IconImage> {
        if !monochrome(self.planes, self.bpp) {
            return None;
        }
        let mono = self.image(data)?;
        let w = self.width as usize;
        let h = self.height as usize;
        let mask_stride = stride(self.width, 1);
        let color_len = w.checked_mul(h)?.checked_mul(4)?;
        let mut color = vec![0u8; color_len];
        for y in 0..h {
            let row = y * mask_stride;
            for x in 0..w {
                let idx = row + (x >> 3);
                let bit = 0x80u8 >> (x & 7);
                let and_set = mono.mask[idx] & bit != 0;
                let xor_set = mono.color[idx] & bit != 0;
                let px = match (and_set, xor_set) {
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, _) => [0, 0, 0, 0],
                };
                let dst = (y * w + x) * 4;
                color[dst..dst + 4].copy_from_slice(&px);
            }
        }
        Some(IconImage {
            mask: mono.mask,
            color,
        })
    }
}

pub fn parse(msg: usize, data: &[u8]) -> Result<Request, ParseError> {
    if data.len() < HEADER {
        return Err(ParseError::Short);
    }
    let flags = u32_at(data, 8);
    let icon = if flags & NIF_ICON != 0 {
        let (width, height, planes, bpp) = (
            u32_at(data, 16),
            u32_at(data, 20),
            u32_at(data, 24),
            u32_at(data, 28),
        );
        if !(1..=MAX_SIDE).contains(&width)
            || !(1..=MAX_SIDE).contains(&height)
            || planes != 1
            || ![1, 4, 8, 16, 24, 32].contains(&bpp)
        {
            return Err(ParseError::BadIcon);
        }
        let (m, c) = bits_len(width, height, planes, bpp).ok_or(ParseError::BadIcon)?;
        let end = HEADER
            .checked_add(m)
            .and_then(|x| x.checked_add(c))
            .ok_or(ParseError::Short)?;
        if data.len() < end {
            return Err(ParseError::Short);
        }
        Some(IconBits {
            width,
            height,
            planes,
            bpp,
            mask: HEADER..HEADER + m,
            color: HEADER + m..end,
        })
    } else {
        None
    };
    let tip = if flags & NIF_TIP != 0 {
        data[TIP]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&c| c != 0)
            .take(127)
            .collect()
    } else {
        Vec::new()
    };
    Ok(Request {
        msg,
        owner: u32_at(data, 0),
        id: u32_at(data, 4),
        flags,
        callback: u32_at(data, 12),
        icon,
        tip,
        state: u32_at(data, OFF_STATE),
        state_mask: u32_at(data, OFF_STATE_MASK),
        version: u32_at(data, OFF_VERSION),
    })
}

/// One icon of the table. `I` is the platform's icon image (an HICON in the process).
#[derive(Debug)]
pub struct Icon<I> {
    pub owner: u32,
    pub id: u32,
    pub callback: u32,
    pub version: u32,
    pub state: u32,
    pub tip: Vec<u16>,
    pub image: Option<I>,
}

impl<I> Icon<I> {
    pub fn visible(&self) -> bool {
        self.state & NIS_HIDDEN == 0
    }
}

/// The icons of the notification area, in display order.
#[derive(Debug)]
pub struct Tray<I> {
    icons: Vec<Icon<I>>,
}

impl<I> Default for Tray<I> {
    fn default() -> Self {
        Self { icons: Vec::new() }
    }
}

impl<I> Tray<I> {
    fn find(&self, owner: u32, id: u32) -> Option<usize> {
        self.icons
            .iter()
            .position(|i| i.owner == owner && i.id == id)
    }

    /// Apply one request. `image` builds the icon image from the request's bits (`None`:
    /// it could not). Returns the result for the caller and every image no longer used,
    /// for the caller to destroy.
    pub fn apply(
        &mut self,
        req: &Request,
        image: impl FnOnce(&IconBits) -> Option<I>,
    ) -> (bool, Vec<I>) {
        let mut freed = Vec::new();
        let at = self.find(req.owner, req.id);
        let ok = match req.msg {
            NIM_ADD => {
                if at.is_some() || self.icons.len() >= MAX_ICONS {
                    false
                } else {
                    self.icons.push(Icon {
                        owner: req.owner,
                        id: req.id,
                        callback: 0,
                        version: 0,
                        state: 0,
                        tip: Vec::new(),
                        image: None,
                    });
                    let last = self.icons.len() - 1;
                    Self::modify(&mut self.icons[last], req, image, &mut freed);
                    true
                }
            }
            NIM_MODIFY => match at {
                Some(i) => {
                    Self::modify(&mut self.icons[i], req, image, &mut freed);
                    true
                }
                None => false,
            },
            NIM_DELETE => match at {
                Some(i) => {
                    freed.extend(self.icons.remove(i).image);
                    true
                }
                None => false,
            },
            NIM_SETVERSION => match at {
                Some(i) => {
                    self.icons[i].version = req.version;
                    true
                }
                None => false,
            },
            NIM_SETFOCUS => at.is_some(),
            _ => false,
        };
        (ok, freed)
    }

    fn modify(
        icon: &mut Icon<I>,
        req: &Request,
        image: impl FnOnce(&IconBits) -> Option<I>,
        freed: &mut Vec<I>,
    ) {
        if req.flags & NIF_STATE != 0 {
            icon.state = (icon.state & !req.state_mask) | (req.state & req.state_mask);
        }
        if let Some(bits) = &req.icon {
            let new = image(bits);
            freed.extend(std::mem::replace(&mut icon.image, new));
        }
        if req.flags & NIF_MESSAGE != 0 {
            icon.callback = req.callback;
        }
        if req.flags & NIF_TIP != 0 {
            icon.tip = req.tip.clone();
        }
    }

    /// Drop every icon of a window that is gone; returns their images.
    pub fn remove_owner(&mut self, owner: u32) -> Vec<I> {
        let mut freed = Vec::new();
        self.icons.retain_mut(|i| {
            if i.owner == owner {
                freed.extend(i.image.take());
                false
            } else {
                true
            }
        });
        freed
    }

    /// Drop one icon (its owner window was destroyed); returns its image.
    pub fn remove(&mut self, owner: u32, id: u32) -> Option<I> {
        let i = self.find(owner, id)?;
        self.icons.remove(i).image
    }

    /// The displayed icons, left to right.
    pub fn shown(&self) -> impl Iterator<Item = &Icon<I>> {
        self.icons.iter().filter(|i| i.visible())
    }

    pub fn shown_count(&self) -> usize {
        self.shown().count()
    }

    /// The displayed icon in slot `slot` (0 = leftmost).
    pub fn slot(&self, slot: usize) -> Option<&Icon<I>> {
        self.shown().nth(slot)
    }

    /// Look up one icon by its `(owner, id)` key.
    pub fn get(&self, owner: u32, id: u32) -> Option<&Icon<I>> {
        self.icons.get(self.find(owner, id)?)
    }

    /// Distinct owner window handles currently in the table.
    pub fn owners(&self) -> Vec<u32> {
        let mut out: Vec<u32> = self.icons.iter().map(|i| i.owner).collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Whether the table holds no icons (shown or hidden).
    pub fn is_empty(&self) -> bool {
        self.icons.is_empty()
    }
}

/// The (wParam, lParam) pairs an icon's owner receives for a mouse message `msg` at screen
/// position (`x`, `y`), in order, as the notification area sends them: the message itself
/// (version 4: position in wParam, message and id in lParam; older: id and message), then
/// for versions >= 3 the selection / context-menu notification after a button release.
pub fn notifications<I>(icon: &Icon<I>, msg: u32, x: i32, y: i32) -> Vec<(usize, isize)> {
    let pack = |v: u32| -> (usize, isize) {
        if icon.version >= NOTIFYICON_VERSION_4 {
            let wp = ((y as u16 as u32) << 16) | x as u16 as u32;
            let lp = (icon.id << 16) | (v & 0xffff);
            (wp as usize, lp as isize)
        } else {
            (icon.id as usize, v as isize)
        }
    };
    let mut out = vec![pack(msg)];
    if icon.version > 0 {
        match msg {
            WM_LBUTTONUP => out.push(pack(NIN_SELECT)),
            WM_RBUTTONUP => out.push(pack(WM_CONTEXTMENU)),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(msg: usize, owner: u32, id: u32, flags: u32) -> Vec<u8> {
        let mut d = vec![0u8; HEADER];
        d[0..4].copy_from_slice(&owner.to_le_bytes());
        d[4..8].copy_from_slice(&id.to_le_bytes());
        d[8..12].copy_from_slice(&flags.to_le_bytes());
        d[12..16].copy_from_slice(&0x8001u32.to_le_bytes());
        let _ = msg;
        d
    }

    fn with_icon(mut d: Vec<u8>, w: u32, h: u32, bpp: u32) -> Vec<u8> {
        for (i, v) in [w, h, 1, bpp].into_iter().enumerate() {
            d[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        let (m, c) = bits_len(w, h, 1, bpp).unwrap();
        d.extend(std::iter::repeat_n(0xa5, m + c));
        d
    }

    #[test]
    fn parses_shell32s_layout() {
        let mut d = with_icon(
            request(0, 0x1_0042, 7, NIF_ICON | NIF_TIP | NIF_MESSAGE),
            16,
            16,
            32,
        );
        for (i, c) in "VLC".encode_utf16().enumerate() {
            d[32 + 2 * i..34 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        let r = parse(NIM_ADD, &d).unwrap();
        assert_eq!((r.owner, r.id, r.callback), (0x1_0042, 7, 0x8001));
        assert_eq!(String::from_utf16_lossy(&r.tip), "VLC");
        let b = r.icon.unwrap();
        assert_eq!((b.width, b.height, b.bpp), (16, 16, 32));
        assert_eq!(b.mask, HEADER..HEADER + 32);
        assert_eq!(b.color, HEADER + 32..HEADER + 32 + 1024);
        // One byte short of the colour bits.
        assert_eq!(parse(NIM_ADD, &d[..d.len() - 1]), Err(ParseError::Short));
        assert_eq!(parse(NIM_ADD, &d[..HEADER - 1]), Err(ParseError::Short));
    }

    #[test]
    fn hostile_icons_and_tips_are_bounded() {
        for (w, h, bpp) in [
            (0, 16, 32),
            (16, 0, 32),
            (257, 16, 32),
            (16, 16, 7),
            (u32::MAX, u32::MAX, 32),
        ] {
            let mut d = request(0, 1, 1, NIF_ICON);
            for (i, v) in [w, h, 1, bpp].into_iter().enumerate() {
                d[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes());
            }
            d.extend(std::iter::repeat_n(0, 300_000));
            assert_eq!(
                parse(NIM_ADD, &d),
                Err(ParseError::BadIcon),
                "{w}x{h}x{bpp}"
            );
        }
        // planes other than 1
        let mut d = with_icon(request(0, 1, 1, NIF_ICON), 16, 16, 32);
        d[24..28].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(parse(NIM_ADD, &d), Err(ParseError::BadIcon));
        // An unterminated tip stops at the field's end (127 characters).
        let mut d = request(0, 1, 1, NIF_TIP);
        d[TIP].fill(0x41);
        assert_eq!(parse(NIM_ADD, &d).unwrap().tip.len(), 127);
        // Random requests never panic.
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..2000 {
            let len = (seed % 3000) as usize;
            let mut d = Vec::with_capacity(len);
            for _ in 0..len {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                d.push(seed as u8);
            }
            if let Ok(r) = parse((seed % 6) as usize, &d) {
                if let Some(b) = r.icon {
                    assert!(b.color.end <= d.len() && b.mask.end <= b.color.start);
                }
                assert!(r.tip.len() <= 127);
            }
        }
    }

    /// The bug this guards against (fixed 2026-10-26): CreateIcon reads `height` rows padded
    /// to 16 bits, more than the packed lengths the request carries for these widths, so the
    /// request's slices passed straight to CreateIcon were read past their end.
    #[test]
    fn icon_image_has_createbitmaps_row_padded_size() {
        for (w, h, bpp) in [
            (8, 8, 1),
            (1, 1, 1),
            (17, 3, 1),
            (15, 15, 24),
            (1, 1, 24),
            (3, 5, 4),
            (5, 2, 8),
            (16, 16, 32),
            (256, 256, 24),
            (255, 255, 1),
        ] {
            let d = with_icon(request(0, 1, 1, NIF_ICON), w, h, bpp);
            let b = parse(NIM_ADD, &d).unwrap().icon.unwrap();
            let img = b.image(&d).unwrap();
            // What CreateBitmap reads (Wine's get_bitmap_stride: ((w * bpp + 15) >> 3) & ~1).
            let read = |bpp: u32| (((w * bpp + 15) >> 3) & !1) as usize * h as usize;
            assert_eq!(img.mask.len(), read(1), "{w}x{h}x{bpp} mask");
            assert_eq!(img.color.len(), read(bpp), "{w}x{h}x{bpp} colour");
            // The bytes the request carries come first, the rest is zero (a monochrome
            // icon's one stacked mask: the AND rows, then the XOR rows).
            let stacked = [img.mask.as_slice(), img.color.as_slice()].concat();
            let parts: Vec<(&[u8], std::ops::Range<usize>)> = if bpp == 1 {
                assert!(b.color.is_empty(), "{w}x{h} monochrome: no colour bits");
                vec![(&stacked, b.mask.clone())]
            } else {
                vec![(&img.mask, b.mask.clone()), (&img.color, b.color.clone())]
            };
            for (got, sent) in parts {
                let n = sent.len().min(got.len());
                assert_eq!(got[..n], d[sent.start..sent.start + n], "{w}x{h}x{bpp}");
                assert!(got[n..].iter().all(|&x| x == 0), "{w}x{h}x{bpp}");
            }
        }
        // Proof of the old over-read: for these the packed lengths are short of what
        // CreateBitmap reads (a monochrome 8x8 icon: 16 rows of 8 pixels, 16 bytes sent,
        // 32 read).
        assert_eq!(bits_len(8, 8, 1, 1).unwrap(), (16, 0));
        assert_eq!(stride(8, 1) * 16, 32);
        assert_eq!(bits_len(15, 15, 1, 24).unwrap().1, 676);
        assert_eq!(stride(15, 24) * 15, 690);
        // A range outside the data or an icon parse would refuse gives None, not a panic.
        let d = with_icon(request(0, 1, 1, NIF_ICON), 8, 8, 1);
        let mut b = parse(NIM_ADD, &d).unwrap().icon.unwrap();
        assert!(b.image(&d[..d.len() - 1]).is_none());
        b.bpp = 7;
        assert!(b.image(&d).is_none());
    }

    /// What `GetBitmapBits` gives shell32 for a bitmap of `rows` (each `width` pixels at `bpp`):
    /// rows padded to 16 bits, cut at shell32's packed length.
    fn get_bitmap_bits(rows: &[Vec<u8>], width: u32, bpp: u32) -> Vec<u8> {
        let s = stride(width, bpp);
        let mut v: Vec<u8> = rows
            .iter()
            .flat_map(|r| {
                let mut r = r.clone();
                r.resize(s, 0);
                r
            })
            .collect();
        let packed = (width as usize * rows.len() * bpp as usize).div_ceil(16) * 2;
        v.truncate(packed);
        v
    }

    /// A monochrome icon (shell32: no colour bitmap, the 2h-row mask, bpp 1) is taken apart
    /// the way CreateIcon puts it together: AND rows above, XOR rows below, each `height`
    /// rows of the 1-bpp stride. It used to be refused for sizes whose packed stacked mask is
    /// shorter than two packed masks (1x1: 2 bytes sent, 4 expected) and split at the packed
    /// half otherwise (8x8: rows 4-7 of the AND mask taken for the XOR mask).
    #[test]
    fn monochrome_icons_are_one_stacked_mask() {
        for (w, h) in [
            (16, 16),
            (32, 32),
            (8, 8),
            (1, 1),
            (17, 3),
            (24, 5),
            (3, 7),
            (255, 255),
        ] {
            let s = stride(w, 1);
            // distinct AND and XOR bytes per row and column, whole padded rows
            let and: Vec<Vec<u8>> = (0..h)
                .map(|r| {
                    (0..s)
                        .map(|i| (r as u8).wrapping_add(0x10) ^ i as u8)
                        .collect()
                })
                .collect();
            let xor: Vec<Vec<u8>> = (0..h)
                .map(|r| (0..s).map(|i| !(r as u8) ^ (i as u8) << 1).collect())
                .collect();
            let stacked = [and.clone(), xor.clone()].concat();
            let bits = get_bitmap_bits(&stacked, w, 1);
            let mut d = request(0, 1, 1, NIF_ICON);
            for (i, v) in [w, h, 1, 1].into_iter().enumerate() {
                d[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes());
            }
            d.extend_from_slice(&bits);
            let b = parse(NIM_ADD, &d)
                .unwrap_or_else(|e| panic!("{w}x{h}: {e:?}"))
                .icon
                .unwrap();
            assert_eq!(b.mask, HEADER..d.len(), "{w}x{h}: the whole stacked mask");
            assert!(b.color.is_empty());
            let img = b.image(&d).unwrap();
            assert_eq!(img.mask.len(), s * h as usize);
            assert_eq!(img.color.len(), s * h as usize);
            // what CreateIcon(w, h, 1, 1, and, xor) reads: the stacked bitmap's rows, as far
            // as shell32 sent them, zero after that
            let full: Vec<u8> = stacked.concat();
            let got = [img.mask.as_slice(), img.color.as_slice()].concat();
            assert_eq!(got.len(), full.len());
            for (i, (&g, &f)) in got.iter().zip(&full).enumerate() {
                assert_eq!(g, if i < bits.len() { f } else { 0 }, "{w}x{h} byte {i}");
            }
            if s * 2 * h as usize == bits.len() {
                // whole words per row: nothing cut, both masks exactly
                assert_eq!(img.mask, and.concat(), "{w}x{h} AND");
                assert_eq!(img.color, xor.concat(), "{w}x{h} XOR");
            }
        }
        // One byte short of the stacked mask: refused; a request may carry more (ignored).
        let mut d = request(0, 1, 1, NIF_ICON);
        for (i, v) in [16u32, 16, 1, 1].into_iter().enumerate() {
            d[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        d.extend(std::iter::repeat_n(0xff, 64));
        assert_eq!(parse(NIM_ADD, &d[..d.len() - 1]), Err(ParseError::Short));
        d.push(0);
        let b = parse(NIM_ADD, &d).unwrap().icon.unwrap();
        assert_eq!(b.mask, HEADER..HEADER + 64);
    }

    #[test]
    fn random_tray_payloads_never_panic_or_overread() {
        let mut seed = 0x0bad_cafe_dead_beefu64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut images, mut monochrome) = (0, 0);
        for round in 0..20_000u32 {
            // Half the rounds start from a valid icon request so the icon path is reached.
            let mut d = if round % 2 == 0 {
                let w = (next() % 40 + 1) as u32;
                let h = (next() % 40 + 1) as u32;
                let bpp = [1, 4, 8, 16, 24, 32][(next() % 6) as usize];
                with_icon(request(0, 1, 1, NIF_ICON | NIF_TIP), w, h, bpp)
            } else {
                vec![0u8; (next() % 3000) as usize]
            };
            let flips = next() % 16;
            for _ in 0..flips {
                if d.is_empty() {
                    break;
                }
                let at = (next() % d.len() as u64) as usize;
                d[at] = next() as u8;
            }
            if next() % 4 == 0 {
                let cut = (next() % (d.len() as u64 + 1)) as usize;
                d.truncate(cut);
            }
            if let Ok(r) = parse((next() % 6) as usize, &d)
                && let Some(b) = &r.icon
            {
                assert!(b.mask.end <= b.color.start && b.color.end <= d.len());
                let img = b.image(&d).unwrap();
                assert_eq!(img.mask.len(), stride(b.width, 1) * b.height as usize);
                assert_eq!(img.color.len(), stride(b.width, b.bpp) * b.height as usize);
                if b.bpp == 1 {
                    // one stacked mask, split as CreateIcon reads it
                    assert!(b.color.is_empty());
                    let px = b.width as usize * b.height as usize;
                    assert_eq!(b.mask.len(), (2 * px).div_ceil(16) * 2);
                    let n = b.mask.len().min(2 * img.mask.len());
                    let got = [img.mask.as_slice(), img.color.as_slice()].concat();
                    assert_eq!(got[..n], d[b.mask.start..b.mask.start + n]);
                    monochrome += 1;
                }
                images += 1;
            }
        }
        assert!(images > 1000, "icon path reached {images} times");
        assert!(
            monochrome > 200,
            "monochrome path reached {monochrome} times"
        );
    }

    #[test]
    fn table_follows_the_shell_rules() {
        let mut t: Tray<u32> = Tray::default();
        let mut n = 0;
        let mut img = |_: &IconBits| {
            n += 1;
            Some(n)
        };
        let add = parse(
            NIM_ADD,
            &with_icon(request(0, 5, 1, NIF_ICON | NIF_MESSAGE), 16, 16, 32),
        )
        .unwrap();
        assert_eq!(t.apply(&add, &mut img), (true, vec![]));
        // Duplicate add fails, the image built for it is not kept.
        assert!(!t.apply(&add, |_| None).0);
        assert_eq!(t.shown_count(), 1);
        assert_eq!(t.slot(0).unwrap().callback, 0x8001);
        // Modify replaces the image (the old one is handed back) and hides.
        let mut m = parse(
            NIM_MODIFY,
            &with_icon(request(1, 5, 1, NIF_ICON | NIF_STATE), 16, 16, 32),
        )
        .unwrap();
        m.state = NIS_HIDDEN;
        m.state_mask = NIS_HIDDEN;
        assert_eq!(t.apply(&m, &mut img), (true, vec![1]));
        assert_eq!(t.shown_count(), 0);
        // Modify / delete / set-version of an unknown icon fail.
        let other = parse(NIM_MODIFY, &request(1, 6, 1, 0)).unwrap();
        assert!(!t.apply(&other, |_| None).0);
        let mut v = parse(NIM_SETVERSION, &request(4, 5, 1, 0)).unwrap();
        v.version = 4;
        assert!(t.apply(&v, |_| None).0);
        let del = parse(NIM_DELETE, &request(2, 5, 1, 0)).unwrap();
        assert_eq!(t.apply(&del, |_| None), (true, vec![2]));
        assert!(!t.apply(&del, |_| None).0);
        assert!(
            !t.apply(&parse(9, &request(9, 5, 1, 0)).unwrap(), |_| None)
                .0
        );
        // Capacity.
        for id in 0..MAX_ICONS as u32 + 5 {
            let r = parse(NIM_ADD, &request(0, 9, id, 0)).unwrap();
            assert_eq!(t.apply(&r, |_| None).0, (id as usize) < MAX_ICONS);
        }
        assert_eq!(t.remove_owner(9).len(), 0);
        assert_eq!(t.shown_count(), 0);
    }

    #[test]
    fn clicks_reach_the_owner_in_its_version() {
        let mut icon = Icon::<u32> {
            owner: 1,
            id: 3,
            callback: 0x8001,
            version: 0,
            state: 0,
            tip: vec![],
            image: None,
        };
        assert_eq!(notifications(&icon, WM_LBUTTONUP, 10, 20), vec![(3, 0x202)]);
        icon.version = 3;
        assert_eq!(
            notifications(&icon, WM_RBUTTONUP, 10, 20),
            vec![(3, 0x205), (3, 0x7b)]
        );
        icon.version = 4;
        assert_eq!(
            notifications(&icon, WM_LBUTTONUP, -2, 20),
            vec![
                ((20 << 16) | 0xfffe, (3 << 16) | 0x202),
                ((20 << 16) | 0xfffe, (3 << 16) | 0x400)
            ]
        );
    }

    #[test]
    fn item_mode_switch_and_titles() {
        assert!(items_on(Some("1"), None));
        assert!(items_on(Some("1"), Some("1")));
        assert!(items_on(Some("1"), Some("")));
        assert!(!items_on(Some("1"), Some("0")));
        assert!(!items_on(None, None));
        assert!(!items_on(Some("0"), None));
        assert!(!items_on(Some("0"), Some("1")));

        let empty = item_title(&[]);
        assert_eq!(empty.last(), Some(&0));
        assert_eq!(
            String::from_utf16_lossy(&empty[..empty.len() - 1]),
            ITEM_TITLE
        );

        let raw: Vec<u16> = "Line1\r\nLine2\t\x00\x7f\u{0085}OK"
            .encode_utf16()
            .collect();
        let titled = item_title(&raw);
        assert_eq!(titled.last(), Some(&0));
        assert_eq!(
            String::from_utf16_lossy(&titled[..titled.len() - 1]),
            format!("{ITEM_TITLE}Line1  Line2    OK")
        );
    }

    #[test]
    fn colour_32_converts_monochrome_icons() {
        // 16x1 (whole words per row, so nothing is cut) with all four (AND, XOR) combinations:
        // x=0: AND=0, XOR=0 -> opaque black
        // x=1: AND=0, XOR=1 -> opaque white
        // x=2: AND=1, XOR=0 -> transparent
        // x=3: AND=1, XOR=1 -> transparent
        let and = vec![vec![0b0011_0000u8, 0xff]];
        let xor = vec![vec![0b0101_0000u8, 0]];
        let bits = get_bitmap_bits(&[and, xor].concat(), 16, 1);
        let mut d = request(0, 1, 1, NIF_ICON);
        for (i, v) in [16u32, 1, 1, 1].into_iter().enumerate() {
            d[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&bits);
        let b = parse(NIM_ADD, &d).unwrap().icon.unwrap();
        let img = b.colour_32(&d).unwrap();
        assert_eq!(img.mask.len(), stride(16, 1));
        assert_eq!(img.mask[0] & 0xf0, 0b0011_0000);
        assert_eq!(img.color.len(), 16 * 4);
        assert_eq!(
            img.color[..16],
            [
                0, 0, 0, 255, // x=0: opaque black
                255, 255, 255, 255, // x=1: opaque white
                0, 0, 0, 0, // x=2: transparent
                0, 0, 0, 0, // x=3: transparent (AND=1, XOR=1)
            ]
        );

        // Non-monochrome icons return None.
        let d32 = with_icon(request(0, 1, 1, NIF_ICON), 16, 16, 32);
        let b32 = parse(NIM_ADD, &d32).unwrap().icon.unwrap();
        assert!(b32.colour_32(&d32).is_none());

        // Truncated data returns None without panicking.
        assert!(b.colour_32(&d[..d.len() - 1]).is_none());
    }

    #[test]
    fn tray_owners_is_empty_and_get() {
        let mut t: Tray<u32> = Tray::default();
        assert!(t.is_empty());
        assert!(t.owners().is_empty());

        let r1 = parse(NIM_ADD, &with_icon(request(0, 20, 1, NIF_ICON), 16, 16, 32)).unwrap();
        let r2 = parse(NIM_ADD, &with_icon(request(0, 10, 2, NIF_ICON), 16, 16, 32)).unwrap();
        let r3 = parse(NIM_ADD, &with_icon(request(0, 20, 3, NIF_ICON), 16, 16, 32)).unwrap();
        assert!(t.apply(&r1, |_| Some(1)).0);
        assert!(t.apply(&r2, |_| Some(2)).0);
        assert!(t.apply(&r3, |_| Some(3)).0);
        assert!(!t.is_empty());
        assert_eq!(t.owners(), vec![10, 20]);
        assert_eq!(t.get(20, 3).and_then(|i| i.image), Some(3));
        assert!(t.get(99, 1).is_none());

        assert_eq!(t.remove_owner(20), vec![1, 3]);
        assert_eq!(t.owners(), vec![10]);
        assert!(!t.is_empty());
        assert_eq!(t.remove_owner(10), vec![2]);
        assert!(t.is_empty());
        assert!(t.owners().is_empty());
    }
}
