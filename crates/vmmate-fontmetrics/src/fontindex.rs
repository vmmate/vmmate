// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/win32u/freetype.c
//   Copyright 2001 Huw D M Davies for CodeWeavers.
//   Copyright 2006 Dmitry Timoshkov for CodeWeavers.
// - dlls/win32u/font.c
//   Copyright 1993 Alexandre Julliard
//   Copyright 2002,2003 Shachar Shemesh
// - dlls/win32u/mapping.c
//   Copyright 1993 Alexandre Julliard
// - dlls/win32u/ntgdi_private.h
//   Copyright 1993 Alexandre Julliard
//! The per-face metrics and FreeType-branch fields of the font metrics helper
//! (docs/specs/font-metrics-helper.md sections 4 and 5), moved unchanged from the controller's
//! font index (crates/vmmate/src/fontindex.rs at 04ce0999c) when the licence
//! audit put this code under the LGPL (November 2026; GPL-3.0-or-later since 2026-12-23).
//!
//! For each face of a file this computes what win32u's `AddFontToList` would add for it, and per
//! face the `NEWTEXTMETRICW` win32u's `get_face_enum_data` would compute (the FreeType scaling
//! arithmetic reproduced bit for bit: `FT_MulDiv`, `FT_MulFix`, Wine's `muldiv`). sfnt faces
//! win32u's own OpenType reader takes are type 1 (the index side builds their blob). Faces that
//! reader refuses and FreeType loads (embedded bitmaps: Tahoma, Courier New; Apple's
//! `bhed`/`bloc` bitmap fonts: GB18030 Bitmap) carry the fields `unix_face_create`'s FreeType
//! branch computes, and their name records, which win32u picks by locale with its own
//! functions; Wine's data `.fon` faces carry the fields FreeType's Windows FNT driver gives;
//! files FreeType refuses (no OS/2) add nothing. Metrics follow FreeType's view where it differs
//! from the reader's (`sbix` faces such as Apple Color Emoji are bitmap faces to FreeType: their
//! metrics are the first strike's; an empty code page signature gets FreeType's charmap bits on
//! realization). Anything this module is not sure of is left to win32u: a file it cannot parse
//! exactly is "in-process", a face whose metrics need anything not reproduced here (a `VDMX`
//! table at small sizes, `CFF2`, color bitmaps, a damaged or duplicated table directory, a cmap
//! format whose validation is not reproduced) carries no metrics and is realized as before. The
//! probe (`tests/engine/fontenum.c`, engine probe `fontindex`) diffs every enumeration and
//! metrics answer.
//!
//! Changes from 04ce0999c: the index file itself (build, check, fingerprint, cache) stays with the
//! controller and is not here; `ft_names` stops at 64 KiB of name bytes (such a face's payload
//! could not be answered anyway, section 4, and the copies were unbounded); visibility.

use crate::hostfaces;

pub(crate) const METRICS_SIZE: usize = 80;
/// Faces per file this index lists at most (as `hostfaces`).
pub(crate) const MAX_FACES: u32 = 256;
/// Name bytes of one face kept at most (a larger payload is never answered, section 4).
const MAX_NAME_BYTES: usize = 65536;
/// Largest payload of a type 2 or 3 face the helper answers (font-metrics-helper.md section 4).
pub(crate) const PAYLOAD_LIMIT: usize = 65536;
/// Bytes of a Windows FNT face name looked at for its NUL (a longer name could not be answered).
const MAX_FNT_NAME: usize = 65536;

thread_local! {
    static DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Makes the parses of this thread give up (as if uncertain) once `at` has passed.
pub(crate) fn set_deadline(at: std::time::Instant) {
    DEADLINE.with(|d| d.set(Some(at)));
}

pub(crate) fn expired() -> bool {
    DEADLINE.with(|d| d.get().is_some_and(|at| std::time::Instant::now() >= at))
}

/// Metrics flags: tmLastChar depends on the process's locale (symbol fonts), the face is
/// an sfnt (win32u adds TMPF_TRUETYPE or TMPF_DEVICE from the face's NTM_PS_OPENTYPE),
/// the face is scalable.
pub const M_SYMBOL: u32 = 1;
pub const M_SFNT: u32 = 2;
pub const M_SCALABLE: u32 = 4;
/// The face's empty code page signature becomes `fs0` when realized (see `Metrics::fs0`).
pub const M_FS0: u32 = 8;

fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        d.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        d.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn le16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        d.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn le32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        d.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// FreeType's `FT_MulDiv` (64-bit `FT_Long`): magnitudes, rounded, sign restored.
fn ft_muldiv(a: i64, b: i64, c: i64) -> i64 {
    let s = (a < 0) ^ (b < 0) ^ (c < 0);
    let (a, b, c) = (a.unsigned_abs(), b.unsigned_abs(), c.unsigned_abs());
    let d = a
        .wrapping_mul(b)
        .wrapping_add(c >> 1)
        .checked_div(c)
        .unwrap_or(0x7FFF_FFFF) as i64;
    if s { d.wrapping_neg() } else { d }
}

/// FreeType's `FT_MulFix`: (a * b + 0x8000 - (a * b < 0)) >> 16, arithmetic shift.
fn ft_mulfix(a: i64, b: i64) -> i64 {
    let ab = a.wrapping_mul(b);
    (ab + 0x8000 - i64::from(ab < 0)) >> 16
}

/// Wine's `muldiv` (win32u/mapping.c, from kernelbase).
fn muldiv(a: i32, b: i32, c: i32) -> i32 {
    if c == 0 {
        return -1;
    }
    let (mut a, mut c) = (a as i64, c as i64);
    let b = b as i64;
    if c < 0 {
        a = -a;
        c = -c;
    }
    let ret = if (a < 0 && b < 0) || (a >= 0 && b >= 0) {
        (a * b + c / 2) / c
    } else {
        (a * b - c / 2) / c
    };
    if !(-2147483647..=2147483647).contains(&ret) {
        return -1;
    }
    ret as i32
}

/// What win32u's `get_face_enum_data` puts in a face's `NEWTEXTMETRICW` (the font
/// signature and NTM flags come from the face itself in win32u).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Metrics {
    pub height: i32,
    pub ascent: i32,
    pub descent: i32,
    pub internal_leading: i32,
    pub external_leading: i32,
    pub ave_char_width: i32,
    pub max_char_width: i32,
    pub weight: i32,
    pub overhang: i32,
    pub aspect_x: i32,
    pub aspect_y: i32,
    pub first_char: u16,
    pub last_char: u16,
    pub default_char: u16,
    pub break_char: u16,
    pub italic: u8,
    pub underlined: u8,
    pub struck_out: u8,
    pub pitch_and_family: u8,
    pub charset: u8,
    pub size_em: u32,
    pub cell_height: u32,
    pub avg_width: u32,
    pub flags: u32,
    /// fsCsb[0] FreeType gives a face whose own is empty (with `M_FS0`).
    pub fs0: u32,
}

impl Metrics {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        for v in [
            self.height,
            self.ascent,
            self.descent,
            self.internal_leading,
            self.external_leading,
            self.ave_char_width,
            self.max_char_width,
            self.weight,
            self.overhang,
            self.aspect_x,
            self.aspect_y,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in [
            self.first_char,
            self.last_char,
            self.default_char,
            self.break_char,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&[
            self.italic,
            self.underlined,
            self.struck_out,
            self.pitch_and_family,
            self.charset,
            0,
            0,
            0,
        ]);
        for v in [
            self.size_em,
            self.cell_height,
            self.avg_width,
            self.flags,
            self.fs0,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        debug_assert_eq!(out.len() - start, METRICS_SIZE);
    }
}

/// A face's table directory as FreeType would use it, accepted only when FreeType's view
/// and win32u's are certainly the same: every record inside the file, no duplicate tags,
/// no empty tables (FreeType treats those as missing, win32u's reader as present).
struct Tables<'a> {
    d: &'a [u8],
    recs: Vec<([u8; 4], usize, usize)>,
}

impl<'a> Tables<'a> {
    fn new(d: &'a [u8], sfnt: usize) -> Option<Self> {
        let n = be16(d, sfnt + 4)? as usize;
        let dir = sfnt.checked_add(12)?;
        if dir + n * 16 > d.len() {
            return None;
        }
        let mut recs: Vec<([u8; 4], usize, usize)> = Vec::with_capacity(n);
        for i in 0..n {
            if i % 1024 == 0 && expired() {
                return None;
            }
            let r = dir + i * 16;
            let tag: [u8; 4] = d[r..r + 4].try_into().ok()?;
            let off = be32(d, r + 8)? as usize;
            let len = be32(d, r + 12)? as usize;
            if len == 0 || off > d.len() || len > d.len() - off {
                return None;
            }
            recs.push((tag, off, len));
        }
        let mut tags: Vec<[u8; 4]> = recs.iter().map(|&(t, _, _)| t).collect();
        tags.sort_unstable();
        if tags.windows(2).any(|w| w[0] == w[1]) {
            return None;
        }
        Some(Self { d, recs })
    }

    fn get(&self, tag: &[u8; 4]) -> Option<&'a [u8]> {
        self.recs
            .iter()
            .find(|(t, _, _)| t == tag)
            .map(|&(_, off, len)| &self.d[off..off + len])
    }

    fn has(&self, tag: &[u8; 4]) -> bool {
        self.get(tag).is_some()
    }
}

/// Whether FreeType's validation (`FT_VALIDATE_DEFAULT`, `tt_face_build_cmaps`) keeps a cmap
/// subtable: `Some` for the formats reproduced here (0, 4, 6, 12), `None` for the others
/// FreeType supports (2, 8, 10, 13, 14); formats it does not support are dropped (`Some(false)`).
/// `t` = the subtable, running to the end of the `cmap` table (FreeType's validator limit).
fn cmap_subtable_valid(t: &[u8]) -> Option<bool> {
    let ok = |c: bool| Some(c);
    let Some(format) = be16(t, 0) else {
        return ok(false);
    };
    match format {
        0 => {
            let Some(length) = be16(t, 2) else {
                return ok(false);
            };
            ok(length as usize <= t.len() && length >= 262)
        }
        4 => {
            // tt_cmap4_validate: the length is corrected to the table's end at this level
            let length = t.len();
            if be16(t, 2).is_none() || length < 16 {
                return ok(false);
            }
            let segs = be16(t, 6)? as usize / 2;
            if length < 16 + segs * 8 {
                return ok(false);
            }
            let (ends, starts) = (14, 16 + segs * 2);
            let offsets = starts + segs * 4;
            let glyph_ids = offsets + segs * 2;
            for n in 0..segs {
                let start = be16(t, starts + n * 2)?;
                let end = be16(t, ends + n * 2)?;
                let off_at = offsets + n * 2;
                let offset = be16(t, off_at)? as usize;
                if start > end {
                    return ok(false);
                }
                let last_full = n == segs - 1 && start == 0xffff && end == 0xffff;
                if offset != 0 && offset != 0xffff {
                    let p = off_at + offset;
                    if !last_full
                        && (p < glyph_ids || p + (end as usize - start as usize + 1) * 2 > length)
                    {
                        return ok(false);
                    }
                } else if offset == 0xffff && !last_full {
                    return ok(false);
                }
            }
            ok(true)
        }
        6 => {
            if t.len() < 10 {
                return ok(false);
            }
            let length = be16(t, 2)? as usize;
            let count = be16(t, 8)? as usize;
            ok(length <= t.len() && length >= 10 + count * 2)
        }
        12 => {
            if t.len() < 16 {
                return ok(false);
            }
            let length = be32(t, 4)? as usize;
            let groups = be32(t, 12)? as usize;
            if length > t.len() || length < 16 || (length - 16) / 12 < groups {
                return ok(false);
            }
            let mut last = 0u32;
            for n in 0..groups {
                let g = 16 + n * 12;
                let (start, end) = (be32(t, g)?, be32(t, g + 4)?);
                if start > end || (n > 0 && start <= last) {
                    return ok(false);
                }
                last = end;
            }
            ok(true)
        }
        2 | 8 | 10 | 13 | 14 => None,
        _ => ok(false),
    }
}

/// The charmaps FreeType lists for a face, as far as GDI looks at them: whether one is
/// Unicode or Apple Roman (`get_fontsig`'s fallback: FS_LATIN1) and whether one is Microsoft
/// Symbol (`face_has_symbol_charmap`, and FS_SYMBOL). `None` where it cannot be decided here
/// (a subtable format whose validation is not reproduced; no Unicode charmap at all, where
/// FreeType may synthesize one from glyph names).
fn charmaps(cmap: &[u8]) -> (Option<bool>, Option<bool>) {
    let (mut uni, mut uni_unknown, mut sym, mut sym_unknown) = (false, false, false, false);
    if cmap.len() >= 4 {
        let mut n = be16(cmap, 2).unwrap_or(0) as usize;
        let mut p = 4usize;
        while n > 0 && p + 8 <= cmap.len() {
            if expired() {
                return (None, None);
            }
            let (platform, encoding) = (be16(cmap, p).unwrap_or(0), be16(cmap, p + 2).unwrap_or(0));
            let offset = be32(cmap, p + 4).unwrap_or(0) as usize;
            p += 8;
            n -= 1;
            if offset == 0 || offset > cmap.len() - 2 {
                continue;
            }
            // sfnt_find_encoding
            let (is_uni, is_sym) = match (platform, encoding) {
                (0, _) | (2, _) | (1, 0) | (3, 10) | (3, 1) => (true, false),
                (3, 0) => (false, true),
                _ => (false, false),
            };
            if !is_uni && !is_sym {
                continue;
            }
            match cmap_subtable_valid(&cmap[offset..]) {
                Some(true) => {
                    uni |= is_uni;
                    sym |= is_sym;
                }
                Some(false) => {}
                None => {
                    uni_unknown |= is_uni;
                    sym_unknown |= is_sym;
                }
            }
        }
    }
    let sym = if sym {
        Some(true)
    } else if sym_unknown {
        None
    } else {
        Some(false)
    };
    let uni = if uni {
        Some(true)
    } else if uni_unknown || sym != Some(true) {
        None
    } else {
        Some(false)
    };
    (uni, sym)
}

/// The face's tables when FreeType certainly loads it as a scalable sfnt face with an OS/2
/// table (what `new_ft_face` and `freetype_load_font` need), else None.
fn freetype_tables(d: &[u8], sfnt: usize) -> Option<Tables<'_>> {
    freetype_tables_sbix(d, sfnt, false)
}

/// `freetype_tables`, or with `sbix` true the same checks for a face with outlines and an
/// `sbix` table (FreeType then loads it as a bitmap face, `sbix_metrics`).
fn freetype_tables_sbix(d: &[u8], sfnt: usize, sbix: bool) -> Option<Tables<'_>> {
    let t = Tables::new(d, sfnt)?;
    // Apple's `bloc`/`bdat` bitmaps next to outlines change nothing here; `sbix` and color
    // bitmaps make FreeType treat the face as a bitmap face
    if t.has(b"CFF2") || t.has(b"sbix") != sbix || t.has(b"CBLC") || t.has(b"CBDT") {
        return None;
    }
    // FreeType takes EBLC/bloc strikes before sbix ones
    if sbix && (t.has(b"EBLC") || t.has(b"bloc")) {
        return None;
    }
    let outlines = (t.has(b"glyf") && t.has(b"loca")) || t.has(b"CFF ");
    if !outlines || !t.has(b"hmtx") || t.get(b"maxp")?.len() < 6 || !t.has(b"cmap") {
        return None;
    }
    if let Some(vhea) = t.get(b"vhea")
        && vhea.len() < 36
    {
        return None;
    }
    let head = t.get(b"head")?;
    let hhea = t.get(b"hhea")?;
    let os2 = t.get(b"OS/2")?;
    if head.len() < 54 || hhea.len() < 36 || os2.len() < 78 {
        return None;
    }
    if !(16..=16384).contains(&be16(head, 18)?) {
        return None;
    }
    let need = match be16(os2, 0)? {
        0 => 78,
        1 => 86,
        2..=4 => 96,
        _ => 100,
    };
    if os2.len() < need {
        return None;
    }
    if let Some(post) = t.get(b"post")
        && post.len() < 32
    {
        return None;
    }
    Some(t)
}

/// The metrics `get_face_enum_data` computes for a scalable sfnt face (with
/// `freetype_load_font` and `freetype_set_outline_text_metrics`), or None when the face is
/// left to win32u.
pub(crate) fn sfnt_metrics(d: &[u8], sfnt: usize) -> Option<Metrics> {
    let t = freetype_tables(d, sfnt)?;
    let head = t.get(b"head")?;
    let hhea = t.get(b"hhea")?;
    let os2 = t.get(b"OS/2")?;
    let em = be16(head, 18)? as i64;
    let os2_version = be16(os2, 0)?;
    let fixed_pitch = match t.get(b"post") {
        Some(post) if post.len() >= 32 => be32(post, 12)? != 0,
        Some(_) => return None,
        None => false,
    };
    let (unicode_cmap, symbol_cmap) = charmaps(t.get(b"cmap")?);
    let symbol_cmap = symbol_cmap?;
    // win32u's reader leaves an empty code page signature for OS/2 v1+ fonts with no code
    // page bit; freetype_load_font then takes one from the charmaps (get_fontsig)
    let empty_signature = os2_version >= 1 && be32(os2, 78)? == 0;
    let fs0 = match (empty_signature, unicode_cmap) {
        (true, Some(u)) => Some(u32::from(u) | if symbol_cmap { 0x8000_0000 } else { 0 }),
        _ => None,
    };

    let s16 = |b: &[u8], at: usize| be16(b, at).map(|v| v as i16 as i64);
    let x_min = s16(head, 36)?;
    let x_max = s16(head, 40)?;
    let mac_style = be16(head, 44)?;
    let h_ascender = s16(hhea, 4)?;
    let h_descender = s16(hhea, 6)?;
    let h_line_gap = s16(hhea, 8)?;
    let x_avg = s16(os2, 2)?;
    let weight = be16(os2, 4)? as i32;
    let panose: [u8; 10] = os2[32..42].try_into().ok()?;
    let selection = be16(os2, 62)?;
    let first = be16(os2, 64)?;
    let last = be16(os2, 66)?;
    let win_ascent = be16(os2, 74)? as i64;
    let win_descent = (be16(os2, 76)? as i16 as i32).abs() as i64;

    // lfHeight -4096, or -EM when 4096 is not a multiple of it (the reload)
    let req = if 4096 % em == 0 { 4096 } else { em };
    // load_VDMX finds no group for ppem > 255 (its endsz is a byte); below, leave it
    if req <= 255 && t.has(b"VDMX") {
        return None;
    }
    let ppem = req;
    let em_scale = ft_muldiv(ppem, 1 << 16, em);
    let scale = |v: i64| ft_mulfix(v, em_scale);

    let (ascent, descent) = if win_ascent + win_descent == 0 {
        (h_ascender, -h_descender)
    } else {
        (win_ascent, win_descent)
    };
    let tm_ascent = scale(ascent) as i32;
    let tm_descent = scale(descent) as i32;
    let tm_internal = scale(ascent + descent - em) as i32;
    let tm_height = tm_ascent.wrapping_add(tm_descent);
    let tm_external = 0i64.max(scale(
        h_line_gap - ((ascent + descent) - (h_ascender - h_descender)),
    )) as i32;
    let mut tm_ave = scale(x_avg) as i32;
    if tm_ave == 0 {
        tm_ave = 1;
    }
    let tm_max = scale(x_max - x_min) as i32;

    let mut flags = M_SFNT | M_SCALABLE;
    if fs0.is_some() {
        flags |= M_FS0;
    }
    let (first_char, last_char, break_char, default_char) =
        if symbol_cmap || (0xf000..0xf100).contains(&first) {
            flags |= M_SYMBOL;
            (0, 0xf0ff, 0x20, 0x1f)
        } else {
            let brk = if first <= 1 {
                first.wrapping_add(2)
            } else if first > 0xff {
                0x20
            } else {
                first
            };
            (first, last, brk, brk.wrapping_sub(1))
        };
    // FreeType's style flags: OS/2 is present (FreeType loads it as win32u does)
    let italic = selection & 512 != 0 || selection & 1 != 0;
    let _ = mac_style;

    // TMPF_FIXED_PITCH (inverted meaning) unless FreeType calls it fixed width or PANOSE
    // says monospaced; then the family from PANOSE
    let mut pitch: u8 = if !fixed_pitch && panose[3] != 9 { 1 } else { 0 };
    match panose[0] {
        3 => pitch |= 0x40,
        4 => pitch |= 0x50,
        _ => {
            if pitch == 0 || panose[3] == 9 {
                pitch = 0x30;
            } else {
                match panose[1] {
                    2..=10 => pitch |= 0x10,
                    11..=15 => pitch |= 0x20,
                    _ => {}
                }
            }
        }
    }
    pitch |= 2; // TMPF_VECTOR

    // get_face_enum_data: scale to 32 ppem (win32u divides by the unsigned EM square:
    // only positive heights are reproduced here)
    if tm_height <= 0 {
        return None;
    }
    let divisor = (req / em) as i32;
    let cell_height = tm_height / divisor;
    let em32 = em as i32;
    let ntm_height = muldiv(32, cell_height, em32);
    let scale_ntm = |v: i32| muldiv(ntm_height, v, tm_height);
    let ntm_ascent = scale_ntm(tm_ascent);
    Some(Metrics {
        height: ntm_height,
        ascent: ntm_ascent,
        descent: ntm_height.wrapping_sub(ntm_ascent),
        internal_leading: scale_ntm(tm_internal),
        external_leading: scale_ntm(tm_external),
        ave_char_width: scale_ntm(tm_ave),
        max_char_width: scale_ntm(tm_max),
        weight,
        overhang: 0,
        aspect_x: 96,
        aspect_y: 96,
        first_char,
        last_char,
        default_char,
        break_char,
        italic: if italic { 255 } else { 0 },
        underlined: 0,
        struck_out: 0,
        pitch_and_family: pitch,
        charset: 0,
        size_em: em as u32,
        cell_height: cell_height as u32,
        avg_width: x_avg as i32 as u32,
        flags,
        fs0: fs0.unwrap_or(0),
    })
}

/// FreeType's `FT_DivFix`.
fn ft_divfix(a: i64, b: i64) -> i64 {
    let s = (a < 0) ^ (b < 0);
    let (a, b) = (a.unsigned_abs(), b.unsigned_abs());
    let q = (a << 16)
        .wrapping_add(b >> 1)
        .checked_div(b)
        .unwrap_or(0x7FFF_FFFF) as i64;
    if s { q.wrapping_neg() } else { q }
}

/// The metrics `get_face_enum_data` computes for a face win32u's reader takes as scalable
/// but FreeType loads as a bitmap face because of its `sbix` table (Apple Color Emoji):
/// `freetype_load_font` selects the first strike (FT_Set_Pixel_Sizes of its ppem) and
/// `freetype_set_bitmap_text_metrics` reads FreeType's size metrics of that strike
/// (`tt_face_load_strike_metrics`: hhea values scaled to the strike's ppem).
pub(crate) fn sbix_metrics(d: &[u8], sfnt: usize) -> Option<Metrics> {
    let t = freetype_tables_sbix(d, sfnt, true)?;
    let head = t.get(b"head")?;
    let hhea = t.get(b"hhea")?;
    let os2 = t.get(b"OS/2")?;
    let sbix = t.get(b"sbix")?;
    let em = be16(head, 18)? as i64;
    let (version, flags, num) = (be16(sbix, 0)?, be16(sbix, 2)?, be32(sbix, 4)? as usize);
    if version < 1 || !(flags == 1 || flags == 3) || num >= 0x10000 {
        return None;
    }
    let count = num.min((sbix.len() - 8) / 4);
    let mut strike = None;
    for i in 0..count {
        let offset = be32(sbix, 8 + i * 4)? as usize;
        if offset + 4 > sbix.len() {
            // FreeType skips a strike it cannot read: leave the face to win32u
            return None;
        }
        let ppem = be16(sbix, offset)? as i64;
        if ppem != 0 {
            strike = Some(ppem);
            break;
        }
    }
    let ppem = strike?;
    let s16 = |b: &[u8], at: usize| be16(b, at).map(|v| v as i16 as i64);
    let (asc, desc, gap) = (s16(hhea, 4)?, s16(hhea, 6)?, s16(hhea, 8)?);
    let advance_max = be16(hhea, 10)? as i64;
    let scale = ft_divfix(ppem * 64, em);
    let ascender = ft_mulfix(asc, scale);
    let descender = ft_mulfix(desc, scale);
    let height = ft_mulfix(asc - desc + gap, scale);
    let max_advance = ft_mulfix(advance_max, scale);
    let fixed = match t.get(b"post") {
        Some(post) => be32(post, 12)? != 0,
        None => false,
    };
    let selection = be16(os2, 62)?;
    let tm_ascent = (ascender >> 6) as i32;
    let tm_descent = (-descender >> 6) as i32;
    let tm_height = tm_ascent + tm_descent;
    let tm_max = (max_advance >> 6) as i32;
    let internal = tm_height - ppem as i32;
    Some(Metrics {
        height: tm_height,
        ascent: tm_ascent,
        descent: tm_descent,
        internal_leading: internal,
        external_leading: (height >> 6) as i32 - tm_height,
        ave_char_width: tm_max * 2 / 3,
        max_char_width: tm_max,
        weight: if selection & 0x20 != 0 { 700 } else { 400 },
        overhang: 0,
        aspect_x: 96,
        aspect_y: 96,
        first_char: 1,
        last_char: 255,
        default_char: 32,
        break_char: 32,
        italic: u8::from(selection & 0x201 != 0),
        underlined: 0,
        struck_out: 0,
        pitch_and_family: if fixed { 0 } else { 1 },
        charset: 0,
        size_em: (tm_height - internal) as u32,
        cell_height: tm_height as u32,
        avg_width: (tm_max * 2 / 3) as u32,
        // the face as win32u created it (its reader) is scalable; no TrueType bits: the
        // metrics are FreeType's bitmap ones
        flags: M_SCALABLE,
        fs0: 0,
    })
}

/// A name record as FreeType's `FT_Get_Sfnt_Name` returns it (for the ids win32u asks for).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NameRecord {
    pub platform: u16,
    pub encoding: u16,
    pub language: u16,
    pub id: u16,
    pub bytes: Vec<u8>,
}

/// An sfnt face win32u's OpenType reader refuses (embedded bitmaps, ...) and
/// `unix_face_create` takes from FreeType: the fields of that branch computed here, the
/// names as FreeType's records (win32u picks them by locale with its own code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FtFace {
    pub num_faces: u32,
    pub ntm_flags: u32,
    pub weight: u32,
    pub version: u32,
    pub fs: [u32; 6],
    /// Not scalable: the first bitmap strike as `struct bitmap_font_size` (width, height,
    /// size, x_ppem, y_ppem, internal_leading).
    pub bitmap: Option<[i32; 6]>,
    pub names: Vec<NameRecord>,
    pub metrics: Option<Metrics>,
}

/// The face's sfnt offset and the file's face count as FreeType's sfnt driver sees them.
pub(crate) fn ft_sfnt_offset(d: &[u8], index: u32) -> Option<(usize, u32)> {
    match d.get(0..4)? {
        b"ttcf" => {
            let count = be32(d, 8)?;
            if index >= count || count > 0xffff {
                return None;
            }
            Some((be32(d, 12 + index as usize * 4)? as usize, count))
        }
        [0, 1, 0, 0] | b"OTTO" | b"true" if index == 0 => Some((0, 1)),
        _ => None,
    }
}

/// FreeType's valid name records (`tt_face_load_name`) with ids 1, 2 and 4, in file order;
/// None for a format-1 table (language tags), a table FreeType refuses, or more than
/// `MAX_NAME_BYTES` of such names.
fn ft_names(name: &[u8]) -> Option<Vec<NameRecord>> {
    if be16(name, 0)? != 0 {
        return None;
    }
    let n = be16(name, 2)? as usize;
    let storage = be16(name, 4)? as usize;
    let storage_start = 6 + 12 * n;
    if storage_start > name.len() {
        return None;
    }
    let mut out = Vec::new();
    let mut total = 0usize;
    for i in 0..n {
        let r = 6 + i * 12;
        let f = |k: usize| be16(name, r + k * 2);
        let (platform, encoding, language, id, len, off) =
            (f(0)?, f(1)?, f(2)?, f(3)?, f(4)? as usize, f(5)? as usize);
        let start = storage + off;
        if len == 0 || start < storage_start || start + len > name.len() {
            continue;
        }
        if matches!(id, 1 | 2 | 4) {
            total += len;
            if total > MAX_NAME_BYTES {
                return None;
            }
            out.push(NameRecord {
                platform,
                encoding,
                language,
                id,
                bytes: name[start..start + len].to_vec(),
            });
        }
    }
    Some(out)
}

/// `unix_face_create`'s FreeType branch for sfnt face `index`, or None when anything is not
/// certain here (the file is then left to win32u).
/// Whether `new_ft_face` certainly refuses sfnt face `index`: a clean table directory
/// without an `OS/2` table (FreeType's face then has none). `AddFontToList` stops there.
fn ft_refuses(d: &[u8], index: u32) -> bool {
    ft_sfnt_offset(d, index)
        .and_then(|(sfnt, _)| Tables::new(d, sfnt))
        .is_some_and(|t| !t.has(b"OS/2"))
}

/// The face's name records when win32u's name search always finds a Microsoft record for its
/// family and style names (never FreeType's own fallback strings, which then exist too).
fn ft_face_names(t: &Tables<'_>) -> Option<Vec<NameRecord>> {
    let names = ft_names(t.get(b"name")?)?;
    let ms = |id: u16| {
        names
            .iter()
            .any(|r| r.id == id && r.platform == 3 && r.encoding <= 1)
    };
    (ms(1) && ms(2)).then_some(names)
}

/// A bitmap strike as FreeType's size metrics (`tt_face_load_strike_metrics`, 26.6 values)
/// and as win32u's `struct bitmap_font_size` of `available_sizes`.
struct Strike {
    size: [i32; 6],
    ascender: i64,
    descender: i64,
    height: i64,
    max_advance: i64,
    y_ppem: i64,
}

/// FreeType's first usable bitmap strike of an `EBLC`/`bloc` table as `available_sizes[0]`
/// (`tt_face_load_strike_metrics`, `sfnt_load_face`; `avgwidth` and `em` as FreeType has
/// them), then win32u's `get_bitmap_size` (no Windows FNT header: no internal leading).
fn first_strike(bloc: &[u8], avgwidth: i64, em: i64) -> Option<Strike> {
    let version = be32(bloc, 0)?;
    if version & 0xffff_0000 != 0x0002_0000
        && version & 0xffff != 0x0200
        && version & 0xffff_0000 != 0x0003_0000
        && version & 0xffff != 0x0300
    {
        return None;
    }
    let num = be32(bloc, 4)? as usize;
    if num >= 0x10000 {
        return None;
    }
    let count = num.min((bloc.len() - 8) / 48);
    for i in 0..count {
        let st = &bloc[8 + i * 48..8 + i * 48 + 48];
        let (x_ppem, y_ppem) = (st[44] as i64, st[45] as i64);
        let c = |k: usize| st[k] as i8 as i64;
        let (mut asc, mut desc) = (c(16) * 64, c(17) * 64);
        let (max_before_bl, min_after_bl) = (c(24), c(25));
        if desc > 0 {
            if min_after_bl < 0 {
                desc = -desc;
            }
        } else if desc == 0 && asc == 0 {
            if max_before_bl != 0 || min_after_bl != 0 {
                asc = max_before_bl * 64;
                desc = min_after_bl * 64;
            } else {
                asc = y_ppem * 64;
                desc = 0;
            }
        }
        let mut height = asc - desc;
        if height == 0 {
            height = y_ppem * 64;
            desc = asc - height;
        }
        if x_ppem == 0 || y_ppem == 0 {
            continue;
        }
        let width = (avgwidth * x_ppem + em / 2) / em;
        return Some(Strike {
            size: [
                width as i16 as i32,
                (height >> 6) as i16 as i32,
                (y_ppem << 6) as i32,
                (x_ppem << 6) as i32,
                (y_ppem << 6) as i32,
                0,
            ],
            ascender: asc,
            descender: desc,
            height,
            max_advance: (c(22) + st[18] as i64 + c(23)) * 64,
            y_ppem,
        });
    }
    None
}

/// An Apple bitmap-only sfnt (`bhed` + `bloc`, no outlines: "GB18030 Bitmap") as FreeType
/// loads it: no `hhea`/`OS/2` read (FreeType's OS/2 stays zeroed but present for
/// `FT_Get_Sfnt_Table`), the header from `bhed`, the first strike as its size.
fn apple_sbit_face(d: &[u8], index: u32) -> Option<FtFace> {
    let (sfnt, num_faces) = ft_sfnt_offset(d, index)?;
    let t = Tables::new(d, sfnt)?;
    if t.has(b"glyf")
        || t.has(b"CFF ")
        || t.has(b"CFF2")
        || t.has(b"head")
        || t.has(b"sbix")
        || t.has(b"CBLC")
        || t.has(b"CBDT")
        || t.has(b"EBLC")
        || t.get(b"maxp")?.len() < 6
    {
        return None;
    }
    let bhed = t.get(b"bhed")?;
    if bhed.len() < 54 {
        return None;
    }
    let em = be16(bhed, 18)? as i64;
    if !(16..=16384).contains(&em) {
        return None;
    }
    let names = ft_face_names(&t)?;
    let strike = first_strike(t.get(b"bloc")?, 0, em)?;
    let mac_style = be16(bhed, 44)?;
    let (bold, italic) = (mac_style & 1 != 0, mac_style & 2 != 0);
    let mut ntm_flags = 0;
    if italic {
        ntm_flags |= NTM_ITALIC;
    }
    if bold {
        ntm_flags |= NTM_BOLD;
    }
    if ntm_flags == 0 {
        ntm_flags = NTM_REGULAR;
    }
    let fixed = match t.get(b"post") {
        Some(post) if post.len() >= 32 => be32(post, 12)? != 0,
        Some(_) => return None,
        None => false,
    };
    // get_face_enum_data's bitmap branch: freetype_load_font selects the first strike
    // (FT_Set_Pixel_Sizes of its ppem), freetype_set_bitmap_text_metrics without a Windows FNT
    // header reads FreeType's size metrics
    let tm_ascent = (strike.ascender >> 6) as i32;
    let tm_descent = (-strike.descender >> 6) as i32;
    let tm_height = tm_ascent + tm_descent;
    let tm_max = (strike.max_advance >> 6) as i32;
    let metrics = Metrics {
        height: tm_height,
        ascent: tm_ascent,
        descent: tm_descent,
        internal_leading: tm_height - strike.y_ppem as i32,
        external_leading: (strike.height >> 6) as i32 - tm_height,
        ave_char_width: tm_max * 2 / 3,
        max_char_width: tm_max,
        weight: if bold { 700 } else { 400 },
        overhang: 0,
        aspect_x: 96,
        aspect_y: 96,
        first_char: 1,
        last_char: 255,
        default_char: 32,
        break_char: 32,
        italic: u8::from(italic),
        underlined: 0,
        struck_out: 0,
        pitch_and_family: if fixed { 0 } else { 1 },
        charset: 0,
        size_em: (tm_height - (tm_height - strike.y_ppem as i32)) as u32,
        cell_height: tm_height as u32,
        avg_width: (tm_max * 2 / 3) as u32,
        flags: 0,
        fs0: 0,
    };
    Some(FtFace {
        num_faces,
        ntm_flags,
        // the zeroed OS/2: weight 0, version 0 -> FS_LATIN1 (first char 0)
        weight: 0,
        version: be32(bhed, 4)?,
        fs: [0, 0, 0, 0, 1, 0],
        bitmap: Some(strike.size),
        names,
        metrics: Some(metrics),
    })
}

pub(crate) fn ft_sfnt_face(d: &[u8], index: u32) -> Option<FtFace> {
    let (sfnt, num_faces) = ft_sfnt_offset(d, index)?;
    let Some(t) = freetype_tables(d, sfnt) else {
        return apple_sbit_face(d, index);
    };
    let head = t.get(b"head")?;
    let os2 = t.get(b"OS/2")?;
    // new_ft_face skips Wine's bitmap-only TrueType fonts
    if &os2[58..62] == b"Wine" && t.has(b"EBSC") {
        return None;
    }
    let names = ft_face_names(&t)?;
    let version = be16(os2, 0)?;
    let mut fs = [0u32; 6];
    for (i, v) in fs.iter_mut().take(4).enumerate() {
        *v = be32(os2, 42 + i * 4)?;
    }
    if version == 0 {
        fs[4] = if (0xf000..0xf100).contains(&be16(os2, 64)?) {
            0x8000_0000
        } else {
            1
        };
    } else {
        fs[4] = be32(os2, 78)?;
        fs[5] = be32(os2, 82)?;
    }
    if fs[4] == 0 {
        let (uni, sym) = charmaps(t.get(b"cmap")?);
        fs[4] = u32::from(uni?) | if sym? { 0x8000_0000 } else { 0 };
    }
    // get_ntm_flags: FreeType's style flags (OS/2 fsSelection), NTM_PS_OPENTYPE for CFF
    let selection = be16(os2, 62)?;
    let mut ntm_flags = 0;
    if selection & 0x201 != 0 {
        ntm_flags |= NTM_ITALIC;
    }
    if selection & 0x20 != 0 {
        ntm_flags |= NTM_BOLD;
    }
    if ntm_flags == 0 {
        ntm_flags = NTM_REGULAR;
    }
    if t.has(b"CFF ") {
        ntm_flags |= 0x20000;
    }
    Some(FtFace {
        num_faces,
        ntm_flags,
        weight: be16(os2, 4)? as u32,
        version: be32(head, 4)?,
        fs,
        bitmap: None,
        names,
        metrics: sfnt_metrics(d, sfnt),
    })
}

/// One Windows FNT font of a `.fon` file, as FreeType's Windows FNT driver reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BitmapFace {
    pub num_faces: u32,
    pub family: String,
    pub style: &'static str,
    pub ntm_flags: u32,
    pub weight: u32,
    /// fsUsb[4], fsCsb[2]
    pub fs: [u32; 6],
    /// width, height, size, x_ppem, y_ppem, internal_leading (`struct bitmap_font_size`)
    pub size: [i32; 6],
    pub metrics: Metrics,
}

const NTM_ITALIC: u32 = 0x1;
const NTM_BOLD: u32 = 0x20;
const NTM_REGULAR: u32 = 0x40;

/// `get_fontsig` for a FNT face: the charset's code page bit, else the charmap's
/// (Apple Roman for MAC_CHARSET, none otherwise).
fn fnt_fontsig(charset: u8) -> [u32; 6] {
    let csb = match charset {
        0 => 0x1,
        238 => 0x2,
        204 => 0x4,
        161 => 0x8,
        162 => 0x10,
        177 => 0x20,
        178 => 0x40,
        186 => 0x80,
        163 => 0x100,
        222 => 0x10000,
        128 => 0x20000,
        134 => 0x40000,
        129 => 0x80000,
        136 => 0x100000,
        130 => 0x200000,
        2 => 0x8000_0000,
        77 => 0x1, // FT_ENCODING_APPLE_ROMAN charmap -> FS_LATIN1
        _ => 0,
    };
    [0, 0, 0, 0, csb, 0]
}

/// FT_PIX_ROUND
fn pix_round(x: i64) -> i64 {
    (x + 32) & !63
}

/// The FNT fonts of an NE `.fon` file as FreeType's driver and win32u's FreeType branch of
/// `unix_face_create` see them; None when anything is unusual (left to win32u).
pub(crate) fn fon_faces(d: &[u8]) -> Option<Vec<BitmapFace>> {
    if le16(d, 0)? != 0x5A4D || d.len() < 64 {
        return None;
    }
    let lfanew = le32(d, 60)? as usize;
    if lfanew.checked_add(40)? > d.len() || le16(d, lfanew)? != 0x454E {
        return None;
    }
    let res = lfanew + le16(d, lfanew + 36)? as usize;
    let rname = lfanew + le16(d, lfanew + 38)? as usize;
    if rname <= res || rname > d.len() {
        return None;
    }
    let frame = &d[res..rname];
    let shift = le16(frame, 0)? as u32;
    if shift > 16 {
        return None;
    }
    let mut at = 2usize;
    let (mut count, mut entries) = (0usize, 0usize);
    loop {
        let type_id = le16(frame, at)?;
        if type_id == 0 {
            break;
        }
        let n = le16(frame, at + 2)? as usize;
        if type_id == 0x8008 {
            count = n;
            entries = res + at + 4 + 4;
            break;
        }
        at += 4 + 4 + n * 12;
        if at > frame.len() {
            return None;
        }
    }
    if count == 0 || count as u64 * 118 > d.len() as u64 || count > MAX_FACES as usize {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let e = entries + i * 12;
        let off = (le16(d, e)? as usize) << shift;
        if e + 12 > d.len() {
            return None;
        }
        out.push(fnt_face(d, off, count as u32)?);
    }
    Some(out)
}

fn fnt_face(d: &[u8], off: usize, num_faces: u32) -> Option<BitmapFace> {
    let h = d.get(off..off.checked_add(148)?)?;
    let version = le16(h, 0)?;
    let file_size = le32(h, 2)? as usize;
    if version != 0x200 && version != 0x300 {
        return None;
    }
    if file_size < if version == 0x300 { 148 } else { 118 } {
        return None;
    }
    let file_type = le16(h, 66)?;
    if file_type & 1 != 0 {
        return None;
    }
    let frame = d.get(off..off.checked_add(file_size)?)?;
    let nominal_point_size = le16(h, 68)? as i64;
    let v_res = le16(h, 70)?;
    let h_res = le16(h, 72)?;
    let ascent = le16(h, 74)? as i32;
    let internal_leading = le16(h, 76)? as i32;
    let external_leading = le16(h, 78)? as i32;
    let italic = h[80];
    let weight = le16(h, 83)? as i32;
    let charset = h[85];
    let pixel_height = le16(h, 88)? as i32;
    let pitch_and_family = h[90];
    let avg_width = le16(h, 91)? as i32;
    let max_width = le16(h, 93)? as i32;
    let first_char = h[95];
    let last_char = h[96];
    let default_char = h[97];
    let break_char = h[98];
    let face_name_offset = le32(h, 105)? as usize;
    if pixel_height == 0 || last_char < first_char || face_name_offset >= file_size {
        return None;
    }
    let name = &frame[face_name_offset..file_size.min(face_name_offset + MAX_FNT_NAME)];
    let name = &name[..name.iter().position(|&b| b == 0)?];
    // win32u converts FreeType's family name with the Unix code page: ASCII only here
    if name.is_empty() || !name.iter().all(|&b| (0x20..0x7f).contains(&b)) || name[0] == b'.' {
        return None;
    }
    let family = String::from_utf8(name.to_vec()).ok()?;
    let bold = weight >= 800;
    let style = match (bold, italic != 0) {
        (true, true) => "Bold Italic",
        (true, false) => "Bold",
        (false, true) => "Italic",
        (false, false) => "Regular",
    };
    let mut ntm_flags = 0;
    if italic != 0 {
        ntm_flags |= NTM_ITALIC;
    }
    if bold || weight > 400 {
        ntm_flags |= NTM_BOLD;
    }
    if ntm_flags == 0 {
        ntm_flags = NTM_REGULAR;
    }
    // FreeType's available_sizes[0]
    let x_res = if h_res == 0 { 72 } else { h_res as i64 };
    let y_res = if v_res == 0 { 72 } else { v_res as i64 };
    let mut size = nominal_point_size << 6;
    let mut y_ppem = pix_round(ft_muldiv(size, y_res, 72));
    if y_ppem > (pixel_height as i64) << 6 {
        y_ppem = (pixel_height as i64) << 6;
        size = ft_muldiv(y_ppem, 72, y_res);
    }
    let x_ppem = pix_round(ft_muldiv(size, x_res, 72));
    let mut height = (pixel_height + external_leading) as i16 as i32;
    if external_leading > 0 && height == pixel_height + external_leading {
        height = pixel_height;
    }
    let metrics = Metrics {
        height: pixel_height,
        ascent,
        descent: pixel_height - ascent,
        internal_leading,
        external_leading,
        ave_char_width: avg_width,
        max_char_width: max_width,
        weight,
        overhang: 0,
        aspect_x: h_res as i32,
        aspect_y: v_res as i32,
        first_char: first_char as u16,
        last_char: last_char as u16,
        default_char: (default_char as u16).wrapping_add(first_char as u16),
        break_char: (break_char as u16).wrapping_add(first_char as u16),
        italic,
        underlined: 0,
        struck_out: 0,
        pitch_and_family,
        charset,
        size_em: (pixel_height - internal_leading) as u32,
        cell_height: pixel_height as u32,
        avg_width: avg_width as u32,
        flags: 0,
        fs0: 0,
    };
    Some(BitmapFace {
        num_faces,
        family,
        style,
        ntm_flags,
        weight: if ntm_flags & NTM_BOLD != 0 { 700 } else { 400 },
        fs: fnt_fontsig(charset),
        size: [
            avg_width as i16 as i32,
            height,
            size as i32,
            x_ppem as i32,
            y_ppem as i32,
            internal_leading,
        ],
        metrics,
    })
}

/// One face of a file as the index holds it.
pub(crate) enum IndexFace {
    /// win32u's OpenType reader takes it (type 1: the index side builds its blob), and the
    /// metrics.
    Sfnt(hostfaces::Face, Option<Metrics>),
    /// The reader refuses it, FreeType loads it (`unix_face_create`'s FreeType branch).
    Ft(FtFace),
    /// A Windows FNT font of a `.fon` file.
    Bitmap(BitmapFace),
}

impl IndexFace {
    pub(crate) fn num_faces(&self) -> u32 {
        match self {
            IndexFace::Sfnt(f, _) => f.num_faces,
            IndexFace::Ft(f) => f.num_faces,
            IndexFace::Bitmap(f) => f.num_faces,
        }
    }
}

/// What the index holds for one file: the faces `AddFontToList` would add (faces 0, 1, ...
/// while the file reports more), or None = in-process (win32u's own code for the file).
pub(crate) type FileFaces = Option<Vec<IndexFace>>;

pub(crate) fn parse_bytes(d: &[u8]) -> FileFaces {
    if d.starts_with(b"MZ") {
        return fon_faces(d).map(|f| f.into_iter().map(IndexFace::Bitmap).collect());
    }
    let mut faces = Vec::new();
    let mut index = 0u32;
    loop {
        if expired() {
            return None;
        }
        let face = match hostfaces::face(d, index) {
            Err(()) => return None,
            Ok(Some(f)) => {
                let m = sfnt_metrics(d, f.sfnt).or_else(|| sbix_metrics(d, f.sfnt));
                IndexFace::Sfnt(f, m)
            }
            Ok(None) if ft_refuses(d, index) => return Some(faces),
            Ok(None) => IndexFace::Ft(ft_sfnt_face(d, index)?),
        };
        let n = face.num_faces();
        faces.push(face);
        index += 1;
        if index >= n {
            return Some(faces);
        }
        if index >= MAX_FACES {
            return None;
        }
    }
}

fn pad4(v: &mut Vec<u8>) {
    while !v.len().is_multiple_of(4) {
        v.push(0);
    }
}

fn utf16z(s: &str, out: &mut Vec<u8>) {
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&[0, 0]);
}

/// FreeType-branch face payload: u32 ntm_flags, u32 weight, u32 version, u32 fs[6],
/// u32 bitmap (1: not scalable), i32 size[6] (`struct bitmap_font_size`, zeros when
/// scalable), u32 name count; per name: u16 platform, encoding, language, id, length, 0,
/// then the bytes, padded to 4.
pub(crate) fn ft_payload(f: &FtFace) -> Vec<u8> {
    let mut p = Vec::with_capacity(256);
    for v in [f.ntm_flags, f.weight, f.version] {
        p.extend_from_slice(&v.to_le_bytes());
    }
    for v in f.fs {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p.extend_from_slice(&u32::from(f.bitmap.is_some()).to_le_bytes());
    for v in f.bitmap.unwrap_or_default() {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p.extend_from_slice(&(f.names.len() as u32).to_le_bytes());
    for r in &f.names {
        for v in [
            r.platform,
            r.encoding,
            r.language,
            r.id,
            r.bytes.len() as u16,
            0,
        ] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        p.extend_from_slice(&r.bytes);
        pad4(&mut p);
    }
    p
}

/// Bitmap face payload: u32 ntm_flags, u32 weight, u32 version (0), u32 fs[6],
/// i32 size[6], u16 family/style/full lengths (UTF-16 units without the NUL), u16 0,
/// then the three NUL-terminated UTF-16LE strings. None when it would exceed `PAYLOAD_LIMIT`
/// (checked before anything is built).
pub(crate) fn bitmap_payload(b: &BitmapFace) -> Option<Vec<u8>> {
    let (family, style) = (
        b.family.encode_utf16().count(),
        b.style.encode_utf16().count(),
    );
    if 68 + 2 * (family + 1 + style + 1 + family + 1 + style + 1) > PAYLOAD_LIMIT {
        return None;
    }
    let mut p = Vec::with_capacity(128);
    p.extend_from_slice(&b.ntm_flags.to_le_bytes());
    p.extend_from_slice(&b.weight.to_le_bytes());
    p.extend_from_slice(&0u32.to_le_bytes());
    for v in b.fs {
        p.extend_from_slice(&v.to_le_bytes());
    }
    for v in b.size {
        p.extend_from_slice(&v.to_le_bytes());
    }
    let full = format!("{} {}", b.family, b.style);
    for s in [b.family.as_str(), b.style, full.as_str()] {
        p.extend_from_slice(&(s.encode_utf16().count() as u16).to_le_bytes());
    }
    p.extend_from_slice(&[0, 0]);
    for s in [b.family.as_str(), b.style, full.as_str()] {
        utf16z(s, &mut p);
    }
    Some(p)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn freetype_arithmetic() {
        // FT_MulDiv rounds magnitudes
        assert_eq!(ft_muldiv(4096, 1 << 16, 2048), 131072);
        assert_eq!(ft_muldiv(1000, 1 << 16, 1000), 65536);
        assert_eq!(ft_muldiv(7, 3, 2), 11);
        assert_eq!(ft_muldiv(-7, 3, 2), -11);
        assert_eq!(ft_muldiv(1, 1, 0), 0x7FFF_FFFF);
        // FT_MulFix rounds half away from zero
        assert_eq!(ft_mulfix(3, 0x8000), 2);
        assert_eq!(ft_mulfix(-3, 0x8000), -2);
        assert_eq!(ft_mulfix(1, 0x8000), 1);
        assert_eq!(ft_mulfix(-1, 0x8000), -1);
        // Wine's muldiv
        assert_eq!(muldiv(32, 2048, 2048), 32);
        assert_eq!(muldiv(5, 3, 2), 8);
        assert_eq!(muldiv(-5, 3, 2), -8);
        assert_eq!(muldiv(1, 1, 0), -1);
    }

    fn sfnt(tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let n = tables.len();
        let mut out = vec![0, 1, 0, 0];
        out.extend_from_slice(&(n as u16).to_be_bytes());
        out.extend_from_slice(&[0; 6]);
        let mut off = (12 + n * 16) as u32;
        for (tag, b) in tables {
            out.extend_from_slice(*tag);
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&off.to_be_bytes());
            out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            off += b.len() as u32;
        }
        for (_, b) in tables {
            out.extend_from_slice(b);
        }
        out
    }

    pub(crate) fn font(em: u16, extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut head = vec![0u8; 54];
        head[18..20].copy_from_slice(&em.to_be_bytes());
        head[36..38].copy_from_slice(&(-100i16).to_be_bytes());
        head[40..42].copy_from_slice(&(1900i16).to_be_bytes());
        let mut hhea = vec![0u8; 36];
        hhea[4..6].copy_from_slice(&(1800i16).to_be_bytes());
        hhea[6..8].copy_from_slice(&(-400i16).to_be_bytes());
        hhea[8..10].copy_from_slice(&(100i16).to_be_bytes());
        let mut os2 = vec![0u8; 96];
        os2[0..2].copy_from_slice(&2u16.to_be_bytes());
        os2[2..4].copy_from_slice(&(1000i16).to_be_bytes());
        os2[4..6].copy_from_slice(&400u16.to_be_bytes());
        os2[32] = 2; // text and display
        os2[33] = 11; // normal sans
        os2[35] = 3; // modern proportion
        os2[64..66].copy_from_slice(&0x20u16.to_be_bytes());
        os2[66..68].copy_from_slice(&0xfffcu16.to_be_bytes());
        os2[74..76].copy_from_slice(&1900u16.to_be_bytes());
        os2[76..78].copy_from_slice(&500u16.to_be_bytes());
        let mut cmap = vec![0, 0, 0, 1, 0, 3, 0, 1, 0, 0, 0, 12];
        let mut sub = vec![0u8; 24];
        sub[0..2].copy_from_slice(&4u16.to_be_bytes());
        sub[2..4].copy_from_slice(&24u16.to_be_bytes());
        sub[6..8].copy_from_slice(&2u16.to_be_bytes());
        cmap.extend_from_slice(&sub);
        let mut t: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"head", head),
            (b"hhea", hhea),
            (b"OS/2", os2),
            (b"cmap", cmap),
            (b"hmtx", vec![0; 4]),
            (b"maxp", vec![0, 0, 0x50, 0, 0, 1]),
            (b"glyf", vec![0; 4]),
            (b"loca", vec![0; 4]),
        ];
        t.extend(extra.iter().cloned());
        sfnt(&t)
    }

    #[test]
    fn sfnt_metrics_like_win32u() {
        // EM 2048: lfHeight -4096 (ppem 4096, em_scale 2.0), cell = tmHeight / 2
        let m = sfnt_metrics(&font(2048, &[]), 0).expect("metrics");
        // win ascent/descent 1900/500 -> 3800/1000 at 4096 ppem; cell 2400; ntm 32 ppem
        assert_eq!(m.cell_height, 2400);
        assert_eq!(m.height, muldiv(32, 2400, 2048));
        assert_eq!(m.ascent, muldiv(m.height, 3800, 4800));
        assert_eq!(m.descent, m.height - m.ascent);
        assert_eq!(m.size_em, 2048);
        assert_eq!(m.avg_width, 1000);
        assert_eq!(m.weight, 400);
        // proportional sans: TMPF_FIXED_PITCH | FF_SWISS | TMPF_VECTOR
        assert_eq!(m.pitch_and_family, 0x1 | 0x20 | 0x2);
        assert_eq!(
            (m.first_char, m.last_char, m.break_char, m.default_char),
            (0x20, 0xfffc, 0x20, 0x1f)
        );
        // no code page bit in OS/2: realizing takes FS_LATIN1 from the Unicode charmap
        assert_eq!(m.flags, M_SFNT | M_SCALABLE | M_FS0);
        assert_eq!(m.fs0, 1);
        // EM 1000: reload at -EM, divisor 1
        let m = sfnt_metrics(&font(1000, &[]), 0).expect("metrics");
        assert_eq!(m.cell_height, 2400);
        // fixed pitch from post
        let mut post = vec![0u8; 32];
        post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
        post[12..16].copy_from_slice(&1u32.to_be_bytes());
        let m = sfnt_metrics(&font(2048, &[(b"post", post)]), 0).unwrap();
        assert_eq!(m.pitch_and_family, 0x30 | 0x2);
        // left to win32u: VDMX at small EM, CFF2, short post, duplicate tables, bad EM
        assert!(sfnt_metrics(&font(200, &[(b"VDMX", vec![0; 6])]), 0).is_none());
        assert!(sfnt_metrics(&font(2048, &[(b"CFF2", vec![0; 4])]), 0).is_none());
        assert!(sfnt_metrics(&font(2048, &[(b"post", vec![0; 8])]), 0).is_none());
        assert!(sfnt_metrics(&font(2048, &[(b"glyf", vec![0; 4])]), 0).is_none());
        assert!(sfnt_metrics(&font(8, &[]), 0).is_none());
    }

    #[test]
    fn symbol_cmap_and_bad_cmaps() {
        let mut cmap = vec![0, 0, 0, 1, 0, 3, 0, 0, 0, 0, 0, 12];
        let mut sub = vec![0u8; 24];
        sub[0..2].copy_from_slice(&4u16.to_be_bytes());
        sub[2..4].copy_from_slice(&24u16.to_be_bytes());
        sub[6..8].copy_from_slice(&2u16.to_be_bytes());
        cmap.extend_from_slice(&sub);
        // a valid Microsoft Symbol subtable and no Unicode one
        assert_eq!(charmaps(&cmap), (Some(false), Some(true)));
        // a format FreeType validates in ways not reproduced here: undecided
        let mut other = cmap.clone();
        other[12..14].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(charmaps(&other).1, None);
        // too short for format 4: FreeType drops it; with no charmap left it may synthesize
        // a Unicode one from glyph names
        assert_eq!(charmaps(&cmap[..20]), (None, Some(false)));
        // the same subtable as Unicode (platform 0)
        let mut uni = cmap.clone();
        uni[4..6].copy_from_slice(&0u16.to_be_bytes());
        uni[6..8].copy_from_slice(&3u16.to_be_bytes());
        assert_eq!(charmaps(&uni), (Some(true), Some(false)));
        // a segment whose glyph id range runs past the table
        let mut past = uni.clone();
        past[12 + 14..12 + 16].copy_from_slice(&0x10u16.to_be_bytes()); // end 0x10
        past[12 + 22..12 + 24].copy_from_slice(&2u16.to_be_bytes()); // id range offset
        assert_eq!(charmaps(&past), (None, Some(false)));
    }

    /// A one-font NE .fon file like Wine's (sfnt2fon).
    pub(crate) fn fon(name: &[u8], weight: u16, italic: u8, charset: u8) -> Vec<u8> {
        let mut d = vec![0u8; 64];
        d[0..2].copy_from_slice(&0x5A4Du16.to_le_bytes());
        d[60..64].copy_from_slice(&64u32.to_le_bytes());
        // NE header (40 bytes) at 64; resource table right after it
        let mut ne = vec![0u8; 40];
        ne[0..2].copy_from_slice(&0x454Eu16.to_le_bytes());
        ne[36..38].copy_from_slice(&40u16.to_le_bytes());
        // resource table: shift, RT_FONT type (1 font), terminator
        let mut rt = Vec::new();
        rt.extend_from_slice(&4u16.to_le_bytes());
        rt.extend_from_slice(&0x8008u16.to_le_bytes());
        rt.extend_from_slice(&1u16.to_le_bytes());
        rt.extend_from_slice(&[0; 4]);
        let font_at = 256usize;
        rt.extend_from_slice(&((font_at >> 4) as u16).to_le_bytes());
        rt.extend_from_slice(&(20u16).to_le_bytes());
        rt.extend_from_slice(&[0; 8]);
        rt.extend_from_slice(&0u16.to_le_bytes());
        ne[38..40].copy_from_slice(&((40 + rt.len()) as u16).to_le_bytes());
        d.extend_from_slice(&ne);
        d.extend_from_slice(&rt);
        d.resize(font_at, 0);
        let mut h = vec![0u8; 160];
        h[0..2].copy_from_slice(&0x300u16.to_le_bytes());
        h[2..6].copy_from_slice(&(160u32 + name.len() as u32 + 1).to_le_bytes());
        h[68..70].copy_from_slice(&10u16.to_le_bytes());
        h[70..72].copy_from_slice(&96u16.to_le_bytes());
        h[72..74].copy_from_slice(&96u16.to_le_bytes());
        h[74..76].copy_from_slice(&11u16.to_le_bytes());
        h[76..78].copy_from_slice(&2u16.to_le_bytes());
        h[80] = italic;
        h[83..85].copy_from_slice(&weight.to_le_bytes());
        h[85] = charset;
        h[88..90].copy_from_slice(&13u16.to_le_bytes());
        h[90] = 0x21;
        h[91..93].copy_from_slice(&6u16.to_le_bytes());
        h[93..95].copy_from_slice(&9u16.to_le_bytes());
        h[95] = 0x20;
        h[96] = 0xff;
        h[97] = 0x60;
        h[98] = 0;
        h[105..109].copy_from_slice(&160u32.to_le_bytes());
        d.extend_from_slice(&h);
        d.extend_from_slice(name);
        d.push(0);
        d
    }

    #[test]
    fn fon_faces_like_freetype() {
        let f = fon_faces(&fon(b"MS Sans Serif", 700, 0, 0)).expect("fon");
        assert_eq!(f.len(), 1);
        let b = &f[0];
        assert_eq!(b.family, "MS Sans Serif");
        assert_eq!(b.style, "Regular"); // FreeType's bold needs weight >= 800
        assert_eq!(b.ntm_flags, NTM_BOLD); // win32u's fake-bold fixup: weight > 400
        assert_eq!(b.weight, 700);
        assert_eq!(b.fs, [0, 0, 0, 0, 1, 0]);
        // 10 pt at 96 dpi: 13.33 px -> 832 (26.6) rounded to 832; below pixel height 13<<6
        assert_eq!(b.size[4], 832);
        assert_eq!(b.size[1], 13);
        assert_eq!(b.metrics.height, 13);
        assert_eq!(b.metrics.size_em, 11);
        assert_eq!(b.metrics.default_char, 0x80);
        let f = fon_faces(&fon(b"Bold", 800, 1, 255)).unwrap();
        assert_eq!(f[0].style, "Bold Italic");
        assert_eq!(f[0].ntm_flags, NTM_BOLD | NTM_ITALIC);
        assert_eq!(f[0].fs[4], 0); // OEM: no code page bit, no charmap bit
        // a dot name or a vector font is left to win32u
        assert!(fon_faces(&fon(b".hidden", 400, 0, 0)).is_none());
        let mut v = fon(b"V", 400, 0, 0);
        v[256 + 66] = 1;
        assert!(fon_faces(&v).is_none());
        assert!(fon_faces(b"MZ").is_none());
    }

    /// Damaged fonts (every truncation, byte flips everywhere) never make the parsers panic.
    #[test]
    fn damaged_fonts_do_not_panic() {
        let mut post = vec![0u8; 32];
        post[12..16].copy_from_slice(&1u32.to_be_bytes());
        let samples = [
            font(2048, &[(b"post", post)]),
            font(
                1000,
                &[(
                    b"sbix",
                    vec![0, 1, 0, 1, 0, 0, 0, 1, 0, 0, 0, 12, 0, 16, 0, 72],
                )],
            ),
            fon(b"MS Sans Serif", 700, 1, 0),
        ];
        for s in &samples {
            for cut in 0..s.len() {
                let _ = parse_bytes(&s[..cut]);
            }
            for i in 0..s.len() {
                for x in [0x01u8, 0x80, 0xff] {
                    let mut d = s.clone();
                    d[i] ^= x;
                    let _ = parse_bytes(&d);
                    let _ = sfnt_metrics(&d, 0);
                    let _ = sbix_metrics(&d, 0);
                    let _ = ft_sfnt_face(&d, 0);
                }
            }
        }
    }
}
