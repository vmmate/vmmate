//! A guest program's icon, re-encoded once by the controller as vmmate's own 256x256 RGBA PNG
//! (security review of ui-v1, finding 1): the menu-bar app and the launchers then only ever
//! load PNGs this code wrote, never the guest's `.ico` bytes (ImageIO parser bugs and
//! decompression bombs stay out of the app).
//!
//! The decoder is bounded and small: an `.ico` directory (at most 64 entries), each image a
//! PNG (8-bit gray/RGB/RGBA/gray+alpha, palette 1/2/4/8-bit, 16-bit RGB/RGBA; no interlace) or
//! a DIB (1/4/8/16/24/32 bpp, BI_RGB or for 16/32 bpp BI_BITFIELDS, with its AND mask; alpha
//! is straight, as Windows draws it). Images are at most 1024x1024; a PNG's
//! compressed data at most 8 MiB, inflated by zlib's `uncompress` into a buffer of exactly the
//! size the header implies (a bomb fails, it never grows). Anything else is `None`.

/// Side of the output PNG (the `ic08` size of a launcher's `.icns`, and plenty for the menu).
pub const OUT: u32 = 256;
/// Largest side of an image read.
const MAX_SIDE: u32 = 1024;
/// Largest compressed PNG data read.
const MAX_IDAT: usize = 8 << 20;
/// Entries of an `.ico` directory looked at.
const MAX_ENTRIES: usize = 64;
/// Decode work of one install's icons (ui-v1c): once this much image data was inflated or
/// read, at most [`FAILS_AFTER`] more images that fail are tried (64 entries of 4 MiB images
/// that each fail late would otherwise be 256 MiB of work per app).
const BUDGET_BYTES: usize = 8 << 20;
const FAILS_AFTER: u32 = 2;

/// The icon decode work spent so far (one per install, across its apps).
#[derive(Debug, Default)]
pub struct Budget {
    bytes: usize,
    fails_after: u32,
    /// Images tried.
    pub tried: u32,
}

impl Budget {
    fn spent(&self) -> bool {
        self.bytes >= BUDGET_BYTES && self.fails_after >= FAILS_AFTER
    }
}

#[link(name = "z")]
unsafe extern "C" {
    fn uncompress(
        dest: *mut u8,
        dest_len: *mut libc::c_ulong,
        source: *const u8,
        source_len: libc::c_ulong,
    ) -> libc::c_int;
}

/// RGBA pixels, row-major, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgba {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

fn be32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn le16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

/// The images of an `.ico`, best first (largest, then deepest), each decoded until one works.
pub fn decode_ico(ico: &[u8]) -> Option<Rgba> {
    decode_ico_within(ico, &mut Budget::default())
}

/// Every size of an `.ico`, one image per width (the deepest that decodes), largest first,
/// within `budget` (dock icons, docs/designs/dock-names.md: each icon size is drawn from the
/// artist's own image for it).
pub fn decode_ico_all_within(ico: &[u8], budget: &mut Budget) -> Vec<Rgba> {
    let mut out: Vec<Rgba> = Vec::new();
    if ico.len() < 6 || ico[0..4] != [0, 0, 1, 0] {
        return out;
    }
    let Some(n) = le16(ico, 4) else { return out };
    // (directory width, directory height, bpp, image)
    let mut cands: Vec<(u32, u32, u16, &[u8])> = Vec::new();
    for i in 0..(n as usize).min(MAX_ENTRIES) {
        let Some(e) = ico.get(6 + 16 * i..6 + 16 * i + 16) else {
            break;
        };
        let side = |b: u8| if b == 0 { 256 } else { b as u32 };
        let bpp = u16::from_le_bytes([e[6], e[7]]);
        let (Some(len), Some(off)) = (le32(e, 8), le32(e, 12)) else {
            continue;
        };
        if let Some(img) = (off as usize)
            .checked_add(len as usize)
            .and_then(|end| ico.get(off as usize..end))
        {
            cands.push((side(e[0]), side(e[1]), bpp, img));
        }
    }
    cands.sort_by_key(|a| std::cmp::Reverse((a.0, a.2)));
    // (review of dock-names M1) the work is bounded on success too: at most ALL_MAX_IMAGES
    // images and ALL_MAX_PIXELS decoded pixels in all, each the size its directory entry says
    // (a 0 byte means 256 or more), one per directory width
    let mut widths: Vec<u32> = Vec::new();
    let mut pixels: u64 = 0;
    let fits = |dir: u32, got: u32| if dir >= 256 { got >= 256 } else { got == dir };
    for (w, h, _, img) in cands {
        if out.len() >= ALL_MAX_IMAGES {
            break;
        }
        if widths.contains(&w) {
            continue;
        }
        // the size the image itself declares, before any decode work
        let Some((dw, dh)) = declared_size(img) else {
            continue;
        };
        let area = dw as u64 * dh as u64;
        if !fits(w, dw) || !fits(h, dh) || pixels + area > ALL_MAX_PIXELS {
            continue;
        }
        if budget.spent() {
            break;
        }
        let over = budget.bytes >= BUDGET_BYTES;
        budget.tried += 1;
        let mut bytes = img.len();
        let r = if img.starts_with(b"\x89PNG\r\n\x1a\n") {
            decode_png_counted(img, &mut bytes)
        } else {
            decode_dib(img)
        };
        budget.bytes = budget.bytes.saturating_add(bytes);
        match r {
            Some(r) if r.w == dw && r.h == dh && !out.iter().any(|o| o.w == r.w && o.h == r.h) => {
                widths.push(w);
                pixels += area;
                out.push(r);
            }
            Some(_) => {}
            None if over => budget.fails_after += 1,
            None => {}
        }
    }
    out
}

/// Images [`decode_ico_all_within`] keeps.
const ALL_MAX_IMAGES: usize = 12;
/// Pixels it decodes in all (8 MiB of RGBA).
const ALL_MAX_PIXELS: u64 = 2 << 20;

/// The width and height an icon image's own header declares (a PNG's IHDR, a DIB's
/// BITMAPINFOHEADER, whose height counts the AND mask too), within [`MAX_SIDE`].
fn declared_size(img: &[u8]) -> Option<(u32, u32)> {
    let (w, h) = if img.starts_with(b"\x89PNG\r\n\x1a\n") {
        if img.get(12..16)? != b"IHDR" {
            return None;
        }
        (be32(img, 16)?, be32(img, 20)?)
    } else {
        let w = le32(img, 4)? as i32;
        let h2 = le32(img, 8)? as i32;
        (u32::try_from(w).ok()?, h2.unsigned_abs() / 2)
    };
    (w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE).then_some((w, h))
}

/// [`decode_ico`] within an install's [`Budget`].
pub fn decode_ico_within(ico: &[u8], budget: &mut Budget) -> Option<Rgba> {
    if ico.len() < 6 || ico[0..4] != [0, 0, 1, 0] {
        return None;
    }
    let n = (le16(ico, 4)? as usize).min(MAX_ENTRIES);
    let mut cands: Vec<(u32, u16, &[u8])> = Vec::new();
    for i in 0..n {
        let Some(e) = ico.get(6 + 16 * i..6 + 16 * i + 16) else {
            break;
        };
        let w = if e[0] == 0 { 256 } else { e[0] as u32 };
        let bpp = u16::from_le_bytes([e[6], e[7]]);
        let len = le32(e, 8)? as usize;
        let off = le32(e, 12)? as usize;
        if let Some(img) = off.checked_add(len).and_then(|end| ico.get(off..end)) {
            cands.push((w, bpp, img));
        }
    }
    cands.sort_by_key(|a| std::cmp::Reverse((a.0, a.1)));
    for (_, _, img) in cands {
        if budget.spent() {
            return None;
        }
        let over = budget.bytes >= BUDGET_BYTES;
        budget.tried += 1;
        let mut bytes = img.len();
        let r = if img.starts_with(b"\x89PNG\r\n\x1a\n") {
            decode_png_counted(img, &mut bytes)
        } else {
            decode_dib(img)
        };
        budget.bytes = budget.bytes.saturating_add(bytes);
        if r.is_some() {
            return r;
        }
        if over {
            budget.fails_after += 1;
        }
    }
    None
}

/// One icon image: a PNG or a DIB.
pub fn decode_image(img: &[u8]) -> Option<Rgba> {
    if img.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(img)
    } else {
        decode_dib(img)
    }
}

/// A PNG (see the module docs for what is read).
pub fn decode_png(b: &[u8]) -> Option<Rgba> {
    decode_png_counted(b, &mut 0)
}

/// [`decode_png`], adding the size of the buffer it inflates into to `work`.
fn decode_png_counted(b: &[u8], work: &mut usize) -> Option<Rgba> {
    if !b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut off = 8;
    let mut ihdr: Option<&[u8]> = None;
    let mut plte: &[u8] = &[];
    let mut trns: &[u8] = &[];
    let mut idat: Vec<u8> = Vec::new();
    loop {
        let len = be32(b, off)? as usize;
        let kind = b.get(off + 4..off + 8)?;
        let data = b.get(off + 8..(off + 8).checked_add(len)?)?;
        match kind {
            b"IHDR" => ihdr = Some(data),
            b"PLTE" => plte = data,
            b"tRNS" => trns = data,
            b"IDAT" => {
                if idat.len() + data.len() > MAX_IDAT {
                    return None;
                }
                idat.extend_from_slice(data);
            }
            b"IEND" => break,
            _ => {}
        }
        off = off + 12 + len;
    }
    let h = ihdr?;
    let (w, hh) = (be32(h, 0)?, be32(h, 4)?);
    let (depth, ctype) = (*h.get(8)?, *h.get(9)?);
    if w == 0 || hh == 0 || w > MAX_SIDE || hh > MAX_SIDE {
        return None;
    }
    if h.get(10..13)? != [0, 0, 0] {
        return None; // other compression, filter method, or interlaced
    }
    let channels: u32 = match (ctype, depth) {
        (0, 8) => 1,
        (2, 8 | 16) => 3,
        (3, 1 | 2 | 4 | 8) => 1,
        (4, 8) => 2,
        (6, 8 | 16) => 4,
        _ => return None,
    };
    let bits = channels * depth as u32;
    let row = (w as usize * bits as usize).div_ceil(8);
    let raw_len = hh as usize * (row + 1);
    *work = work.saturating_add(raw_len);
    let mut raw = vec![0u8; raw_len];
    let mut got = raw_len as libc::c_ulong;
    // SAFETY: raw has `got` writable bytes; idat is valid for its length. zlib never writes
    // past `got` (it fails with Z_BUF_ERROR instead).
    let rc = unsafe {
        uncompress(
            raw.as_mut_ptr(),
            &mut got,
            idat.as_ptr(),
            idat.len() as libc::c_ulong,
        )
    };
    if rc != 0 || got as usize != raw_len {
        return None;
    }
    let bpp = (bits as usize).div_ceil(8).max(1);
    let mut prev = vec![0u8; row];
    let mut cur = vec![0u8; row];
    let mut px = Vec::with_capacity(w as usize * hh as usize * 4);
    for y in 0..hh as usize {
        let line = &raw[y * (row + 1)..(y + 1) * (row + 1)];
        unfilter(line[0], &line[1..], &prev, &mut cur, bpp)?;
        for x in 0..w as usize {
            let p = match (ctype, depth) {
                (0, _) => [cur[x], cur[x], cur[x], 255],
                (2, 8) => [cur[3 * x], cur[3 * x + 1], cur[3 * x + 2], 255],
                (2, _) => [cur[6 * x], cur[6 * x + 2], cur[6 * x + 4], 255],
                (4, _) => [cur[2 * x], cur[2 * x], cur[2 * x], cur[2 * x + 1]],
                (6, 8) => [cur[4 * x], cur[4 * x + 1], cur[4 * x + 2], cur[4 * x + 3]],
                (6, _) => [cur[8 * x], cur[8 * x + 2], cur[8 * x + 4], cur[8 * x + 6]],
                (3, d) => {
                    let per = 8 / d as usize;
                    let byte = cur[x / per];
                    let shift = 8 - d as usize * (x % per + 1);
                    let i = ((byte >> shift) & ((1u16 << d) - 1) as u8) as usize;
                    let c = plte.get(3 * i..3 * i + 3)?;
                    [c[0], c[1], c[2], trns.get(i).copied().unwrap_or(255)]
                }
                _ => return None,
            };
            px.extend_from_slice(&p);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    Some(Rgba { w, h: hh, px })
}

fn unfilter(kind: u8, src: &[u8], prev: &[u8], out: &mut [u8], bpp: usize) -> Option<()> {
    for i in 0..src.len() {
        let a = if i >= bpp { out[i - bpp] } else { 0 };
        let b = prev[i];
        let c = if i >= bpp { prev[i - bpp] } else { 0 };
        out[i] = match kind {
            0 => src[i],
            1 => src[i].wrapping_add(a),
            2 => src[i].wrapping_add(b),
            3 => src[i].wrapping_add(((a as u16 + b as u16) / 2) as u8),
            4 => {
                let p = a as i16 + b as i16 - c as i16;
                let (pa, pb, pc) = (
                    (p - a as i16).abs(),
                    (p - b as i16).abs(),
                    (p - c as i16).abs(),
                );
                let pred = if pa <= pb && pa <= pc {
                    a
                } else if pb <= pc {
                    b
                } else {
                    c
                };
                src[i].wrapping_add(pred)
            }
            _ => return None,
        };
    }
    Some(())
}

/// An icon DIB: BITMAPINFOHEADER (or a later version), the colour (XOR) bitmap twice as tall
/// as the icon counted with its 1-bit AND mask, rows bottom-up.
pub fn decode_dib(b: &[u8]) -> Option<Rgba> {
    let hsize = le32(b, 0)? as usize;
    if !(40..=124).contains(&hsize) {
        return None;
    }
    let w = le32(b, 4)? as i32;
    let h2 = le32(b, 8)? as i32;
    let bpp = le16(b, 14)? as u32;
    let compression = le32(b, 16)?;
    // BI_RGB, or BI_BITFIELDS for 16 and 32 bpp (its three masks follow a 40-byte header and
    // are inside a larger one)
    let fields = match (compression, bpp) {
        (0, _) => None,
        (3, 16 | 32) => Some([le32(b, 40)?, le32(b, 44)?, le32(b, 48)?]),
        _ => return None,
    };
    if w <= 0 || h2 <= 0 {
        return None;
    }
    let (w, h) = (w as u32, (h2 as u32) / 2);
    if h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    let colors = match bpp {
        1 | 4 | 8 => {
            let used = le32(b, 32)?;
            if used == 0 || used > 1 << bpp {
                1usize << bpp
            } else {
                used as usize
            }
        }
        16 | 24 | 32 => 0,
        _ => return None,
    };
    let masks_after = if fields.is_some() && hsize == 40 {
        12
    } else {
        0
    };
    let pal = b.get(hsize + masks_after..(hsize + masks_after).checked_add(colors * 4)?)?;
    let xor_off = hsize + masks_after + colors * 4;
    // a channel of a packed pixel through its mask, scaled to 8 bits
    let chan = |v: u32, m: u32| -> u8 {
        if m == 0 {
            return 0;
        }
        let x = ((v & m) >> m.trailing_zeros()) as u64;
        let max = (m >> m.trailing_zeros()) as u64;
        ((x * 255 + max / 2) / max) as u8
    };
    let [rm, gm, bm] = fields.unwrap_or(if bpp == 16 {
        [0x7c00, 0x03e0, 0x001f]
    } else {
        [0x00ff_0000, 0x0000_ff00, 0x0000_00ff]
    });
    // the alpha mask: a V3+ header's own (offset 52), else the bits the colour masks leave
    let am = match (bpp, fields.is_some() && hsize >= 56) {
        (32, true) => le32(b, 52)?,
        (32, false) => !(rm | gm | bm),
        _ => 0,
    };
    let stride = (w as usize * bpp as usize).div_ceil(32) * 4;
    let xor = b.get(xor_off..xor_off.checked_add(stride * h as usize)?)?;
    let mstride = (w as usize).div_ceil(32) * 4;
    let mask_off = xor_off + stride * h as usize;
    let mask = b.get(mask_off..mask_off + mstride * h as usize);
    let mut px = vec![0u8; w as usize * h as usize * 4];
    let mut any_alpha = false;
    for y in 0..h as usize {
        let src = &xor[(h as usize - 1 - y) * stride..][..stride];
        for x in 0..w as usize {
            let p = match bpp {
                32 if fields.is_none() => {
                    let s = &src[4 * x..4 * x + 4];
                    any_alpha |= s[3] != 0;
                    [s[2], s[1], s[0], s[3]]
                }
                32 => {
                    let v = u32::from_le_bytes(src[4 * x..4 * x + 4].try_into().ok()?);
                    let a = chan(v, am);
                    any_alpha |= a != 0;
                    [chan(v, rm), chan(v, gm), chan(v, bm), a]
                }
                16 => {
                    let v = u16::from_le_bytes([src[2 * x], src[2 * x + 1]]) as u32;
                    [chan(v, rm), chan(v, gm), chan(v, bm), 255]
                }
                24 => {
                    let s = &src[3 * x..3 * x + 3];
                    [s[2], s[1], s[0], 255]
                }
                d => {
                    let per = 8 / d as usize;
                    let byte = src[x / per];
                    let shift = 8 - d as usize * (x % per + 1);
                    let i = ((byte >> shift) & ((1u16 << d) - 1) as u8) as usize;
                    let c = pal.get(4 * i..4 * i + 4)?;
                    [c[2], c[1], c[0], 255]
                }
            };
            px[(y * w as usize + x) * 4..][..4].copy_from_slice(&p);
        }
    }
    // 32-bit with real alpha: that alpha. Otherwise the AND mask says what is transparent.
    if !(bpp == 32 && any_alpha) {
        if let Some(mask) = mask {
            for y in 0..h as usize {
                let m = &mask[(h as usize - 1 - y) * mstride..][..mstride];
                for x in 0..w as usize {
                    let transparent = m[x / 8] & (0x80 >> (x % 8)) != 0;
                    px[(y * w as usize + x) * 4 + 3] = if transparent { 0 } else { 255 };
                }
            }
        } else if bpp == 32 {
            for a in px.iter_mut().skip(3).step_by(4) {
                *a = 255;
            }
        }
    }
    Some(Rgba { w, h, px })
}

/// Scale to `n`x`n` (premultiplied: box average when shrinking, bilinear when growing).
pub fn scale(src: &Rgba, n: u32) -> Rgba {
    let (sw, sh) = (src.w as usize, src.h as usize);
    let get = |x: usize, y: usize| -> [f32; 4] {
        let p = &src.px[(y * sw + x) * 4..][..4];
        let a = p[3] as f32 / 255.0;
        [
            p[0] as f32 * a,
            p[1] as f32 * a,
            p[2] as f32 * a,
            p[3] as f32,
        ]
    };
    let n_us = n as usize;
    let mut px = Vec::with_capacity(n_us * n_us * 4);
    let (fx, fy) = (sw as f32 / n as f32, sh as f32 / n as f32);
    for y in 0..n_us {
        for x in 0..n_us {
            let mut acc = [0f32; 4];
            if fx >= 1.0 && fy >= 1.0 {
                let (x0, x1) = (
                    (x as f32 * fx) as usize,
                    (((x + 1) as f32 * fx) as usize).max(1),
                );
                let (y0, y1) = (
                    (y as f32 * fy) as usize,
                    (((y + 1) as f32 * fy) as usize).max(1),
                );
                let (x1, y1) = (x1.clamp(x0 + 1, sw), y1.clamp(y0 + 1, sh));
                let mut k = 0f32;
                for yy in y0..y1 {
                    for xx in x0..x1 {
                        let p = get(xx, yy);
                        for c in 0..4 {
                            acc[c] += p[c];
                        }
                        k += 1.0;
                    }
                }
                for v in &mut acc {
                    *v /= k;
                }
            } else {
                let sx = ((x as f32 + 0.5) * fx - 0.5).clamp(0.0, (sw - 1) as f32);
                let sy = ((y as f32 + 0.5) * fy - 0.5).clamp(0.0, (sh - 1) as f32);
                let (x0, y0) = (sx as usize, sy as usize);
                let (x1, y1) = ((x0 + 1).min(sw - 1), (y0 + 1).min(sh - 1));
                let (tx, ty) = (sx - x0 as f32, sy - y0 as f32);
                let (p00, p10, p01, p11) = (get(x0, y0), get(x1, y0), get(x0, y1), get(x1, y1));
                for c in 0..4 {
                    let top = p00[c] * (1.0 - tx) + p10[c] * tx;
                    let bot = p01[c] * (1.0 - tx) + p11[c] * tx;
                    acc[c] = top * (1.0 - ty) + bot * ty;
                }
            }
            let a = acc[3];
            let un = |v: f32| {
                if a <= 0.0 {
                    0
                } else {
                    (v * 255.0 / a).round().clamp(0.0, 255.0) as u8
                }
            };
            px.extend_from_slice(&[
                un(acc[0]),
                un(acc[1]),
                un(acc[2]),
                a.round().clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    Rgba { w: n, h: n, px }
}

/// Encode as an 8-bit RGBA PNG.
pub fn encode_png(img: &Rgba) -> Option<Vec<u8>> {
    let (w, h) = (img.w as usize, img.h as usize);
    if img.px.len() != w * h * 4 {
        return None;
    }
    let mut raw = Vec::with_capacity(h * (1 + w * 4));
    for row in img.px.chunks(w * 4) {
        raw.push(0u8);
        raw.extend_from_slice(row);
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&img.w.to_be_bytes());
    ihdr.extend_from_slice(&img.h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    crate::util::png_chunk(&mut out, b"IHDR", &ihdr);
    crate::util::png_chunk(&mut out, b"IDAT", &crate::util::zlib(&raw).ok()?);
    crate::util::png_chunk(&mut out, b"IEND", &[]);
    Some(out)
}

/// The icon of an `.ico` as vmmate's PNG ([`OUT`] px square), or None.
pub fn png_from_ico(ico: &[u8]) -> Option<Vec<u8>> {
    png_from_ico_within(ico, &mut Budget::default())
}

/// [`png_from_ico`] within an install's [`Budget`].
pub fn png_from_ico_within(ico: &[u8], budget: &mut Budget) -> Option<Vec<u8>> {
    let img = decode_ico_within(ico, budget)?;
    let img = if img.w == OUT && img.h == OUT {
        img
    } else {
        scale(&img, OUT)
    };
    encode_png(&img)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ico_of(images: &[(u8, u16, Vec<u8>)]) -> Vec<u8> {
        let mut ico = vec![0, 0, 1, 0];
        ico.extend_from_slice(&(images.len() as u16).to_le_bytes());
        let mut off = 6 + 16 * images.len();
        for (w, bpp, b) in images {
            ico.extend_from_slice(&[*w, *w, 0, 0, 1, 0]);
            ico.extend_from_slice(&bpp.to_le_bytes());
            ico.extend_from_slice(&(b.len() as u32).to_le_bytes());
            ico.extend_from_slice(&(off as u32).to_le_bytes());
            off += b.len();
        }
        for (_, _, b) in images {
            ico.extend_from_slice(b);
        }
        ico
    }

    /// A 2x2 32-bit DIB (red, green / blue, transparent) with an AND mask.
    fn dib32() -> Vec<u8> {
        let mut d = vec![0u8; 40];
        d[0..4].copy_from_slice(&40u32.to_le_bytes());
        d[4..8].copy_from_slice(&2u32.to_le_bytes());
        d[8..12].copy_from_slice(&4u32.to_le_bytes());
        d[12..14].copy_from_slice(&1u16.to_le_bytes());
        d[14..16].copy_from_slice(&32u16.to_le_bytes());
        // bottom row first: blue, transparent
        d.extend_from_slice(&[255, 0, 0, 255, 0, 0, 0, 0]);
        // top row: red, green
        d.extend_from_slice(&[0, 0, 255, 255, 0, 255, 0, 255]);
        d.extend_from_slice(&[0; 8]); // AND mask, 2 rows of 4 bytes
        d
    }

    #[test]
    fn a_dib_and_a_png_decode_and_round_trip() {
        let img = decode_dib(&dib32()).unwrap();
        assert_eq!((img.w, img.h), (2, 2));
        assert_eq!(&img.px[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.px[4..8], &[0, 255, 0, 255]);
        assert_eq!(&img.px[8..12], &[0, 0, 255, 255]);
        assert_eq!(img.px[15], 0);
        // our PNG decodes to the same pixels
        let png = encode_png(&img).unwrap();
        assert_eq!(decode_png(&png).unwrap(), img);
        // an .ico of both: the larger PNG wins and comes out 256x256
        let big = scale(&img, 32);
        let ico = ico_of(&[(2, 32, dib32()), (32, 32, encode_png(&big).unwrap())]);
        let out = png_from_ico(&ico).unwrap();
        let back = decode_png(&out).unwrap();
        assert_eq!((back.w, back.h), (OUT, OUT));
        // top-left is red, bottom-right transparent
        assert_eq!(&back.px[0..4], &[255, 0, 0, 255]);
        assert_eq!(back.px[back.px.len() - 1], 0);
    }

    #[test]
    fn paletted_dib_uses_the_and_mask() {
        // 8x1 1-bpp icon: palette black/white, pixels alternate, mask makes x=7 transparent
        let mut d = vec![0u8; 40];
        d[0..4].copy_from_slice(&40u32.to_le_bytes());
        d[4..8].copy_from_slice(&8u32.to_le_bytes());
        d[8..12].copy_from_slice(&2u32.to_le_bytes());
        d[14..16].copy_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0]);
        d.extend_from_slice(&[0b1010_1010, 0, 0, 0]);
        d.extend_from_slice(&[0b0000_0001, 0, 0, 0]);
        let img = decode_dib(&d).unwrap();
        assert_eq!(&img.px[0..4], &[255, 255, 255, 255]);
        assert_eq!(&img.px[4..8], &[0, 0, 0, 255]);
        assert_eq!(img.px[7 * 4 + 3], 0);
    }

    #[test]
    fn hostile_images_are_refused_not_decoded() {
        assert!(decode_ico(b"junk").is_none());
        assert!(decode_png(b"\x89PNG\r\n\x1a\n").is_none());
        // a PNG that claims 1024x1024 RGBA but whose data inflates to more than that: refused
        let img = Rgba {
            w: 4,
            h: 4,
            px: vec![7; 64],
        };
        let mut png = encode_png(&img).unwrap();
        png[16..20].copy_from_slice(&2u32.to_be_bytes()); // IHDR width now 2: size mismatch
        assert!(decode_png(&png).is_none());
        // too large a side
        let mut png = encode_png(&img).unwrap();
        png[16..20].copy_from_slice(&5000u32.to_be_bytes());
        assert!(decode_png(&png).is_none());
        // interlaced: refused
        let mut png = encode_png(&img).unwrap();
        png[28] = 1;
        assert!(decode_png(&png).is_none());
        // a DIB whose rows run past its bytes
        let mut d = dib32();
        d.truncate(50);
        assert!(decode_dib(&d).is_none());
        // a directory entry pointing past the file: skipped, the next one used
        let ico = ico_of(&[(2, 32, dib32())]);
        assert!(decode_ico(&ico).is_some());
        let mut bad = ico.clone();
        bad[18..22].copy_from_slice(&u32::MAX.to_le_bytes()); // offset past the end
        assert!(decode_ico(&bad).is_none());
        let mut many = ico.clone();
        many[4..6].copy_from_slice(&u16::MAX.to_le_bytes()); // entries past the bytes: no panic
        let _ = decode_ico(&many);
        // a zlib bomb: 8 MiB of zeros compressed, header says 1x1
        let zeros = vec![0u8; 8 << 20];
        let z = crate::util::zlib(&zeros).unwrap();
        let mut bomb = b"\x89PNG\r\n\x1a\n".to_vec();
        crate::util::png_chunk(&mut bomb, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
        crate::util::png_chunk(&mut bomb, b"IDAT", &z);
        crate::util::png_chunk(&mut bomb, b"IEND", &[]);
        assert!(decode_png(&bomb).is_none());
    }

    #[test]
    fn an_installs_icon_work_is_capped() {
        // 1024x1024 RGBA images whose data fails to inflate: ~4 MiB of work each
        let mut big = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = 1024u32.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&1024u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        crate::util::png_chunk(&mut big, b"IHDR", &ihdr);
        crate::util::png_chunk(&mut big, b"IDAT", b"not zlib");
        crate::util::png_chunk(&mut big, b"IEND", &[]);
        let ico = ico_of(&vec![(0, 32, big); 40]);
        let mut b = Budget::default();
        assert!(decode_ico_within(&ico, &mut b).is_none());
        // two images reach 8 MiB, then two more failures: four tried, not forty
        assert_eq!(b.tried, 4, "{b:?}");
        // the next app of the same install tries nothing more
        assert!(decode_ico_within(&ico, &mut b).is_none());
        assert_eq!(b.tried, 4);
        // but a good small icon of a new install still decodes
        let good = ico_of(&[(2, 32, dib32())]);
        assert!(decode_ico_within(&good, &mut Budget::default()).is_some());
    }

    /// Review of dock-names M1: a hostile .ico (64 entries of tiny PNGs that each declare
    /// 1024x1024, every directory width different) costs no decode at all; real images are kept
    /// only at their directory size, at most 12, one 256+ px image per directory width, and
    /// within 2 Mi decoded pixels.
    #[test]
    fn every_size_decode_is_bounded_on_success() {
        let big = |side: u32| {
            let mut p = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
            p.extend_from_slice(&side.to_be_bytes());
            p.extend_from_slice(&side.to_be_bytes());
            p.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
            p
        };
        let liars: Vec<(u8, u16, Vec<u8>)> = (1..=64u8).map(|w| (w, 32, big(1024))).collect();
        let mut b = Budget::default();
        assert!(decode_ico_all_within(&ico_of(&liars), &mut b).is_empty());
        assert_eq!(b.tried, 0, "nothing decoded");
        let png = |side: u32| {
            encode_png(&Rgba {
                w: side,
                h: side,
                px: vec![200; (side * side * 4) as usize],
            })
            .unwrap()
        };
        // 20 honest small sizes: 12 kept
        let many: Vec<(u8, u16, Vec<u8>)> =
            (1..=20u8).map(|i| (i * 8, 32, png(i as u32 * 8))).collect();
        let got = decode_ico_all_within(&ico_of(&many), &mut Budget::default());
        assert_eq!(got.len(), 12);
        assert_eq!(got[0].w, 160, "largest first");
        // two 1024 px images under the one 256+ directory width: only the first is kept; the
        // 48 px one has a width of its own and fits the pixel cap
        let huge = vec![(0u8, 32, png(1024)), (0, 32, png(1024)), (48, 32, png(48))];
        let got = decode_ico_all_within(&ico_of(&huge), &mut Budget::default());
        assert_eq!(got.iter().map(|r| r.w).collect::<Vec<_>>(), vec![1024, 48]);
        // a directory entry that disagrees with its image is skipped
        let wrong = vec![(32u8, 32, png(16))];
        assert!(decode_ico_all_within(&ico_of(&wrong), &mut Budget::default()).is_empty());
    }

    /// A 2x1 DIB header for `bpp` bits with `compression` (and its three masks after a 40-byte header).
    fn dib_head(bpp: u16, compression: u32, masks: Option<[u32; 3]>) -> Vec<u8> {
        let mut d = vec![0u8; 40];
        d[0..4].copy_from_slice(&40u32.to_le_bytes());
        d[4..8].copy_from_slice(&2u32.to_le_bytes());
        d[8..12].copy_from_slice(&2u32.to_le_bytes());
        d[12..14].copy_from_slice(&1u16.to_le_bytes());
        d[14..16].copy_from_slice(&bpp.to_le_bytes());
        d[16..20].copy_from_slice(&compression.to_le_bytes());
        for m in masks.into_iter().flatten() {
            d.extend_from_slice(&m.to_le_bytes());
        }
        d
    }

    #[test]
    fn bitfields_and_16_bit_dibs_decode() {
        // 32 bpp BI_BITFIELDS, standard masks, the top byte alpha: red opaque, blue half
        let mut d = dib_head(32, 3, Some([0x00ff_0000, 0x0000_ff00, 0x0000_00ff]));
        d.extend_from_slice(&0x8000_00ff_u32.to_le_bytes());
        d.extend_from_slice(&0xff_ff_00_00u32.to_le_bytes());
        d.extend_from_slice(&[0; 4]);
        let img = decode_dib(&d).unwrap();
        assert_eq!(&img.px[..8], &[0, 0, 255, 128, 255, 0, 0, 255]);
        // 16 bpp BI_RGB (5-5-5): white, pure green; the AND mask makes the second transparent
        let mut d = dib_head(16, 0, None);
        d.extend_from_slice(&0x7fffu16.to_le_bytes());
        d.extend_from_slice(&0x03e0u16.to_le_bytes());
        d.extend_from_slice(&[0x40, 0, 0, 0]);
        let img = decode_dib(&d).unwrap();
        assert_eq!(&img.px[..8], &[255, 255, 255, 255, 0, 255, 0, 0]);
        // 16 bpp BI_BITFIELDS 5-6-5
        let mut d = dib_head(16, 3, Some([0xf800, 0x07e0, 0x001f]));
        d.extend_from_slice(&0xf800u16.to_le_bytes());
        d.extend_from_slice(&0x001fu16.to_le_bytes());
        d.extend_from_slice(&[0; 4]);
        let img = decode_dib(&d).unwrap();
        assert_eq!(&img.px[..8], &[255, 0, 0, 255, 0, 0, 255, 255]);
        // a V3 header (56 bytes) names its own alpha mask: alpha in the low byte, RGB above
        let mut d = dib_head(32, 3, None);
        d[0..4].copy_from_slice(&56u32.to_le_bytes());
        for m in [0xff00_0000u32, 0x00ff_0000, 0x0000_ff00, 0x0000_00ff] {
            d.extend_from_slice(&m.to_le_bytes());
        }
        d.extend_from_slice(&0x1122_3380u32.to_le_bytes());
        d.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        d.extend_from_slice(&[0; 4]);
        let img = decode_dib(&d).unwrap();
        assert_eq!(&img.px[..8], &[0x11, 0x22, 0x33, 0x80, 255, 255, 255, 255]);
        // bitfields on 8 bpp, RLE, a mask table cut short: refused, never a panic
        assert!(decode_dib(&dib_head(8, 3, Some([1, 2, 3]))).is_none());
        assert!(decode_dib(&dib_head(8, 1, None)).is_none());
        assert!(decode_dib(&dib_head(32, 3, None)).is_none());
        let full = {
            let mut d = dib_head(32, 3, Some([0xff, 0xff00, 0xff_0000]));
            d.extend_from_slice(&[0; 12]);
            d
        };
        for n in 0..full.len() {
            let _ = decode_dib(&full[..n]);
        }
    }
}
