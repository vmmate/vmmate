//! DirectDraw 7 / Direct3D 7 -> Direct3D 9 rules (pure, host-tested).
//!
//! The ddraw COM layer in vmmate-d3d (`d3d9/ddraw.rs`) keeps DirectDraw surfaces in system memory
//! or as D3D9 resources and decides with these rules: pixel formats (DDPIXELFORMAT <-> D3DFORMAT),
//! surface pitches, what a surface description becomes, colour-keyed and palettised uploads, blit
//! rectangle clipping, and the D3D7 states that changed meaning in D3D9 (legacy render states,
//! filters, transform numbers). Behaviour follows the DirectX 7 documentation and Windows' answers
//! as d3d9-tables.md section U records them; the code is ours.

// ------------------------------------------------------------------ DDPIXELFORMAT

pub const DDPF_ALPHAPIXELS: u32 = 0x1;
pub const DDPF_ALPHA: u32 = 0x2;
pub const DDPF_FOURCC: u32 = 0x4;
pub const DDPF_PALETTEINDEXED8: u32 = 0x20;
pub const DDPF_RGB: u32 = 0x40;
pub const DDPF_ZBUFFER: u32 = 0x400;
pub const DDPF_STENCILBUFFER: u32 = 0x4000;
pub const DDPF_LUMINANCE: u32 = 0x20000;

/// DDPIXELFORMAT (32 bytes): size, flags, fourcc, bit count, then the four masks (whose
/// meaning depends on the flags: RGB+alpha, Z + stencil, luminance + alpha).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelFormat {
    pub size: u32,
    pub flags: u32,
    pub fourcc: u32,
    pub bits: u32,
    pub m1: u32,
    pub m2: u32,
    pub m3: u32,
    pub m4: u32,
}

/// The formats this layer stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fmt {
    X8R8G8B8,
    A8R8G8B8,
    R8G8B8,
    R5G6B5,
    X1R5G5B5,
    A1R5G5B5,
    A4R4G4B4,
    P8,
    L8,
    Dxt(u8),
    /// Depth formats: Z bits, stencil bits.
    Depth(u8, u8),
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

impl Fmt {
    /// Bytes per pixel (per 4x4 block for DXTn).
    pub fn bytes(self) -> u32 {
        match self {
            Fmt::X8R8G8B8 | Fmt::A8R8G8B8 => 4,
            Fmt::R8G8B8 => 3,
            Fmt::R5G6B5 | Fmt::X1R5G5B5 | Fmt::A1R5G5B5 | Fmt::A4R4G4B4 => 2,
            Fmt::P8 | Fmt::L8 => 1,
            Fmt::Dxt(1) => 8,
            Fmt::Dxt(_) => 16,
            Fmt::Depth(z, s) => (z as u32 + s as u32).div_ceil(8).max(2).next_power_of_two(),
        }
    }

    pub fn is_dxt(self) -> bool {
        matches!(self, Fmt::Dxt(_))
    }

    pub fn is_depth(self) -> bool {
        matches!(self, Fmt::Depth(..))
    }

    pub fn has_alpha(self) -> bool {
        matches!(
            self,
            Fmt::A8R8G8B8 | Fmt::A1R5G5B5 | Fmt::A4R4G4B4 | Fmt::Dxt(2..=5)
        )
    }

    /// The D3DFORMAT holding this format on the GPU unconverted (`None`: converted to
    /// A8R8G8B8 on upload, see [`convert_row`]).
    pub fn d3d9(self) -> Option<u32> {
        Some(match self {
            Fmt::X8R8G8B8 => 22,
            Fmt::A8R8G8B8 => 21,
            Fmt::R5G6B5 => 23,
            Fmt::X1R5G5B5 => 24,
            Fmt::A1R5G5B5 => 25,
            Fmt::A4R4G4B4 => 26,
            Fmt::L8 => 50,
            Fmt::Dxt(n) => fourcc(&[b'D', b'X', b'T', b'0' + n]),
            Fmt::Depth(16, 0) => 80,
            Fmt::Depth(24, 8) => 75,
            Fmt::Depth(24, 0) => 77,
            Fmt::Depth(32, 0) => 71,
            Fmt::Depth(..) => 75,
            Fmt::R8G8B8 | Fmt::P8 => return None,
        })
    }

    /// The DDPIXELFORMAT an app reads back for this format.
    pub fn pixel_format(self) -> PixelFormat {
        let rgb = |bits, r, g, b, a| PixelFormat {
            size: 32,
            flags: DDPF_RGB | if a != 0 { DDPF_ALPHAPIXELS } else { 0 },
            fourcc: 0,
            bits,
            m1: r,
            m2: g,
            m3: b,
            m4: a,
        };
        match self {
            Fmt::X8R8G8B8 => rgb(32, 0xff0000, 0xff00, 0xff, 0),
            Fmt::A8R8G8B8 => rgb(32, 0xff0000, 0xff00, 0xff, 0xff00_0000),
            Fmt::R8G8B8 => rgb(24, 0xff0000, 0xff00, 0xff, 0),
            Fmt::R5G6B5 => rgb(16, 0xf800, 0x7e0, 0x1f, 0),
            Fmt::X1R5G5B5 => rgb(16, 0x7c00, 0x3e0, 0x1f, 0),
            Fmt::A1R5G5B5 => rgb(16, 0x7c00, 0x3e0, 0x1f, 0x8000),
            Fmt::A4R4G4B4 => rgb(16, 0xf00, 0xf0, 0xf, 0xf000),
            Fmt::P8 => PixelFormat {
                size: 32,
                flags: DDPF_RGB | DDPF_PALETTEINDEXED8,
                bits: 8,
                ..Default::default()
            },
            Fmt::L8 => PixelFormat {
                size: 32,
                flags: DDPF_LUMINANCE,
                bits: 8,
                m1: 0xff,
                ..Default::default()
            },
            Fmt::Dxt(n) => PixelFormat {
                size: 32,
                flags: DDPF_FOURCC,
                fourcc: fourcc(&[b'D', b'X', b'T', b'0' + n]),
                ..Default::default()
            },
            Fmt::Depth(z, s) => {
                let zmask = if z >= 32 { u32::MAX } else { (1u32 << z) - 1 };
                PixelFormat {
                    size: 32,
                    flags: DDPF_ZBUFFER | if s > 0 { DDPF_STENCILBUFFER } else { 0 },
                    bits: z as u32 + s as u32,
                    m1: s as u32,
                    m2: if s > 0 { zmask << s } else { zmask },
                    m3: if s > 0 { (1u32 << s) - 1 } else { 0 },
                    m4: 0,
                    fourcc: 0,
                }
            }
        }
    }
}

/// The format a DDPIXELFORMAT describes (`None`: not supported here).
pub fn fmt_of(pf: &PixelFormat) -> Option<Fmt> {
    if pf.flags & DDPF_FOURCC != 0 {
        return (1..=5)
            .find(|&n| pf.fourcc == fourcc(&[b'D', b'X', b'T', b'0' + n]))
            .map(Fmt::Dxt);
    }
    if pf.flags & DDPF_ZBUFFER != 0 {
        // m1 = stencil bit depth, m2 = Z mask
        let s = if pf.flags & DDPF_STENCILBUFFER != 0 {
            pf.m1
        } else {
            0
        };
        let z = pf.bits.checked_sub(s)?;
        return match (z, s) {
            (16, 0) | (24, 0) | (24, 8) | (32, 0) => Some(Fmt::Depth(z as u8, s as u8)),
            _ => None,
        };
    }
    if pf.flags & DDPF_PALETTEINDEXED8 != 0 {
        return Some(Fmt::P8);
    }
    if pf.flags & DDPF_LUMINANCE != 0 && pf.bits == 8 && pf.flags & DDPF_ALPHAPIXELS == 0 {
        return Some(Fmt::L8);
    }
    if pf.flags & DDPF_RGB == 0 {
        return None;
    }
    let a = if pf.flags & DDPF_ALPHAPIXELS != 0 {
        pf.m4
    } else {
        0
    };
    Some(match (pf.bits, pf.m1, pf.m2, pf.m3, a) {
        (32, 0xff0000, 0xff00, 0xff, 0) => Fmt::X8R8G8B8,
        (32, 0xff0000, 0xff00, 0xff, 0xff00_0000) => Fmt::A8R8G8B8,
        (24, 0xff0000, 0xff00, 0xff, 0) => Fmt::R8G8B8,
        (16, 0xf800, 0x7e0, 0x1f, 0) => Fmt::R5G6B5,
        (16, 0x7c00, 0x3e0, 0x1f, 0) => Fmt::X1R5G5B5,
        (16, 0x7c00, 0x3e0, 0x1f, 0x8000) => Fmt::A1R5G5B5,
        (16, 0xf00, 0xf0, 0xf, 0xf000) => Fmt::A4R4G4B4,
        (16, 0xf00, 0xf0, 0xf, 0) => Fmt::A4R4G4B4,
        _ => return None,
    })
}

/// The display (primary) format of a mode's bit depth.
pub fn display_fmt(bpp: u32) -> Fmt {
    match bpp {
        8 => Fmt::P8,
        15 => Fmt::X1R5G5B5,
        16 => Fmt::R5G6B5,
        24 => Fmt::R8G8B8,
        _ => Fmt::X8R8G8B8,
    }
}

/// Pitch of a surface row (bytes; DXTn: one row of 4x4 blocks). DirectDraw pitches are 8-byte
/// aligned for uncompressed formats (Windows; d3d9-tables.md section U).
pub fn pitch(f: Fmt, width: u32) -> u32 {
    if f.is_dxt() {
        // saturating: callers cap surface edges at 16384 (review finding 4)
        width.div_ceil(4).max(1).saturating_mul(f.bytes())
    } else {
        width.saturating_mul(f.bytes()).saturating_add(7) & !7
    }
}

/// App-owned surface memory (CreateSurface with DDSD_LPSURFACE, SetSurfaceDesc): vmmate reads
/// and writes whole rows of it, so the pitch must be positive, DWORD-aligned, at least one row
/// of `w` pixels, and `pitch` x `h` must fit in an i32; block (DXTn) formats are refused (their
/// rows are 4x4 blocks the app's pitch does not describe).
pub fn client_ok(w: u32, h: u32, pitch: i64, f: Fmt) -> bool {
    !f.is_dxt()
        && w > 0
        && h > 0
        && pitch > 0
        && pitch % 4 == 0
        && pitch as u64 >= w as u64 * f.bytes() as u64
        && pitch as u64 * h as u64 <= i32::MAX as u64
}

/// Rows of storage (block rows for DXTn).
pub fn rows(f: Fmt, height: u32) -> u32 {
    if f.is_dxt() {
        height.div_ceil(4).max(1)
    } else {
        height
    }
}

/// Size of mip level `l` of a `w` x `h` surface.
pub fn mip_size(w: u32, h: u32, l: u32) -> (u32, u32) {
    ((w >> l).max(1), (h >> l).max(1))
}

/// Levels of a full mip chain.
pub fn full_chain(w: u32, h: u32) -> u32 {
    32 - w.max(h).max(1).leading_zeros()
}

// ------------------------------------------------------------------ pixels

/// One pixel of format `f` (little-endian bytes at `p`) as A8R8G8B8 (formats without
/// alpha read as opaque; palettised through `pal`, PALETTEENTRY order r,g,b,flags).
pub fn to_argb(f: Fmt, p: &[u8], pal: &[u32; 256]) -> u32 {
    let ex = |v: u32, bits: u32| -> u32 {
        // replicate the high bits into the low ones: 5 bits 0x1f -> 0xff
        let v = v << (8 - bits);
        v | (v >> bits)
    };
    match f {
        Fmt::X8R8G8B8 => 0xff00_0000 | u32::from_le_bytes([p[0], p[1], p[2], 0]),
        Fmt::A8R8G8B8 => u32::from_le_bytes([p[0], p[1], p[2], p[3]]),
        Fmt::R8G8B8 => 0xff00_0000 | u32::from_le_bytes([p[0], p[1], p[2], 0]),
        Fmt::R5G6B5 => {
            let v = u16::from_le_bytes([p[0], p[1]]) as u32;
            0xff00_0000 | ex(v >> 11, 5) << 16 | ex((v >> 5) & 0x3f, 6) << 8 | ex(v & 0x1f, 5)
        }
        Fmt::X1R5G5B5 | Fmt::A1R5G5B5 => {
            let v = u16::from_le_bytes([p[0], p[1]]) as u32;
            let a = if f == Fmt::X1R5G5B5 || v & 0x8000 != 0 {
                0xff
            } else {
                0
            };
            a << 24 | ex((v >> 10) & 0x1f, 5) << 16 | ex((v >> 5) & 0x1f, 5) << 8 | ex(v & 0x1f, 5)
        }
        Fmt::A4R4G4B4 => {
            let v = u16::from_le_bytes([p[0], p[1]]) as u32;
            ex(v >> 12, 4) << 24
                | ex((v >> 8) & 0xf, 4) << 16
                | ex((v >> 4) & 0xf, 4) << 8
                | ex(v & 0xf, 4)
        }
        Fmt::P8 => {
            let e = pal[p[0] as usize];
            // PALETTEENTRY: peRed, peGreen, peBlue, peFlags
            0xff00_0000 | (e & 0xff) << 16 | (e & 0xff00) | (e >> 16) & 0xff
        }
        Fmt::L8 => 0xff00_0000 | ((p[0] as u32) * 0x01_0101),
        Fmt::Dxt(_) | Fmt::Depth(..) => 0,
    }
}

/// The raw value of one pixel (what colour keys compare against).
pub fn raw(f: Fmt, p: &[u8]) -> u32 {
    match f.bytes() {
        1 => p[0] as u32,
        2 => u16::from_le_bytes([p[0], p[1]]) as u32,
        3 => u32::from_le_bytes([p[0], p[1], p[2], 0]),
        _ => u32::from_le_bytes([p[0], p[1], p[2], p[3]]),
    }
}

/// Write raw value `v` as one pixel of `bytes` bytes.
pub fn put_raw(bytes: u32, p: &mut [u8], v: u32) {
    let b = v.to_le_bytes();
    // (at most one 32-bit value; callers never pass block formats, whose "pixel" is 8/16 bytes)
    let n = (bytes as usize).min(4).min(p.len());
    p[..n].copy_from_slice(&b[..n]);
}

/// A colour key: raw values `lo..=hi` (DDCOLORKEY low/high space) are transparent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Key {
    pub lo: u32,
    pub hi: u32,
}

impl Key {
    /// The DDCOLORKEY range; DirectDraw compares only the format's bits.
    pub fn hit(self, f: Fmt, v: u32) -> bool {
        let m = match f.bytes() {
            1 => 0xff,
            2 => 0xffff,
            3 => 0xff_ffff,
            _ => match f {
                Fmt::X8R8G8B8 => 0xff_ffff,
                _ => u32::MAX,
            },
        };
        let (v, lo, hi) = (v & m, self.lo & m, self.hi & m);
        v >= lo && v <= hi.max(lo)
    }
}

/// Convert one row of `w` pixels of format `f` to A8R8G8B8 for the GPU copy: keyed pixels
/// keep their colour with alpha 0 (keyed blits draw with alpha test; unkeyed ones ignore
/// alpha), the rest are opaque (with a key) or keep their own alpha.
pub fn convert_row(
    f: Fmt,
    src: &[u8],
    dst: &mut [u8],
    w: usize,
    key: Option<Key>,
    pal: &[u32; 256],
) {
    let b = f.bytes() as usize;
    for x in 0..w {
        let p = &src[x * b..x * b + b];
        let v = match key {
            Some(k) if k.hit(f, raw(f, p)) => to_argb(f, p, pal) & 0x00ff_ffff,
            Some(_) => to_argb(f, p, pal) | 0xff00_0000,
            None => to_argb(f, p, pal),
        };
        dst[x * 4..x * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
}

/// A8R8G8B8 -> raw value of format `f` (colour fills given as D3DCOLOR by D3D paths,
/// GetDC readbacks); palettised and depth formats get 0.
pub fn from_argb(f: Fmt, c: u32) -> u32 {
    let (a, r, g, b) = (c >> 24, (c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
    match f {
        Fmt::X8R8G8B8 | Fmt::R8G8B8 => c & 0xff_ffff,
        Fmt::A8R8G8B8 => c,
        Fmt::R5G6B5 => (r >> 3) << 11 | (g >> 2) << 5 | b >> 3,
        Fmt::X1R5G5B5 => (r >> 3) << 10 | (g >> 3) << 5 | b >> 3,
        Fmt::A1R5G5B5 => (a >> 7) << 15 | (r >> 3) << 10 | (g >> 3) << 5 | b >> 3,
        Fmt::A4R4G4B4 => (a >> 4) << 12 | (r >> 4) << 8 | (g >> 4) << 4 | b >> 4,
        Fmt::L8 => (r * 77 + g * 151 + b * 28) >> 8,
        _ => 0,
    }
}

/// A raw fill value of format `f` as the D3DCOLOR a D3D9 ColorFill takes.
pub fn fill_argb(f: Fmt, v: u32, pal: &[u32; 256]) -> u32 {
    let b = v.to_le_bytes();
    to_argb(f, &b[..f.bytes().min(4) as usize], pal)
}

// ------------------------------------------------------------------ rectangles

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

impl Rect {
    pub fn wh(w: u32, h: u32) -> Rect {
        Rect {
            l: 0,
            t: 0,
            r: w as i32,
            b: h as i32,
        }
    }
    /// Width (saturating: an app's RECT may span more than i32::MAX).
    pub fn w(&self) -> i32 {
        self.r.saturating_sub(self.l)
    }
    /// Height (saturating, as `w`).
    pub fn h(&self) -> i32 {
        self.b.saturating_sub(self.t)
    }
    pub fn empty(&self) -> bool {
        self.r <= self.l || self.b <= self.t
    }
    /// Inside `0..w` x `0..h` and well-ordered (DirectDraw rejects anything else with
    /// DDERR_INVALIDRECT).
    pub fn inside(&self, w: u32, h: u32) -> bool {
        self.l >= 0
            && self.t >= 0
            && self.r <= w as i32
            && self.b <= h as i32
            && self.l <= self.r
            && self.t <= self.b
    }
    pub fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect {
            l: self.l.saturating_add(dx),
            t: self.t.saturating_add(dy),
            r: self.r.saturating_add(dx),
            b: self.b.saturating_add(dy),
        }
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        Rect {
            l: self.l.max(o.l),
            t: self.t.max(o.t),
            r: self.r.min(o.r),
            b: self.b.min(o.b),
        }
    }
}

/// Clip a blit's destination rect to `clip` and move the source rect by the same amount
/// (scaled when stretching). `None`: nothing left to draw.
pub fn clip_blit(src: Rect, dst: Rect, clip: Rect) -> Option<(Rect, Rect)> {
    let c = dst.intersect(&clip);
    if c.empty() || dst.empty() || src.empty() {
        return None;
    }
    if c == dst {
        return Some((src, dst));
    }
    // in f64: the app's rectangles may span more than i32::MAX (a Blt to the primary surface
    // is clipped, not validated)
    let d = |a: i32, b: i32| f64::from(a) - f64::from(b);
    let sx = d(src.r, src.l) / d(dst.r, dst.l);
    let sy = d(src.b, src.t) / d(dst.b, dst.t);
    let at = |from: i32, by: f64| (f64::from(from) + by.round()) as i32;
    let s = Rect {
        l: at(src.l, d(c.l, dst.l) * sx),
        t: at(src.t, d(c.t, dst.t) * sy),
        r: at(src.r, -(d(dst.r, c.r) * sx)),
        b: at(src.b, -(d(dst.b, c.b) * sy)),
    };
    if s.empty() { None } else { Some((s, c)) }
}

// ------------------------------------------------------------------ Direct3D 7 states

/// D3DTRANSFORMSTATETYPE (D3D7) -> D3D9: WORLD 1 and WORLD1-3 (4-6) moved to 256+.
pub fn transform(t: u32) -> Option<u32> {
    match t {
        1 => Some(256),
        2 | 3 => Some(t),
        4..=6 => Some(253 + t),
        16..=23 => Some(t),
        _ => None,
    }
}

/// What a D3D7 `SetRenderState` becomes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rs7 {
    /// The same D3D9 render state.
    Same(u32, u32),
    /// Sampler state(s) of stage 0: (sampler state, value), up to two.
    Sampler0([(u32, u32); 2], usize),
    /// D3D9 DEPTHBIAS with these float bits.
    DepthBias(u32),
    /// Remembered for GetRenderState only.
    Kept,
    /// Not a D3D7 render state: DDERR_INVALIDPARAMS.
    Invalid,
}

pub const RS_TEXTUREHANDLE: u32 = 1;
pub const RS_ANTIALIAS: u32 = 2;
pub const RS_TEXTUREADDRESS: u32 = 3;
pub const RS_TEXTUREMAG: u32 = 17;
pub const RS_TEXTUREMIN: u32 = 18;
pub const RS_TEXTUREMAPBLEND: u32 = 21;
pub const RS_COLORKEYENABLE: u32 = 41;
pub const RS_BORDERCOLOR: u32 = 43;
pub const RS_TEXTUREADDRESSU: u32 = 44;
pub const RS_TEXTUREADDRESSV: u32 = 45;
pub const RS_MIPMAPLODBIAS: u32 = 46;
pub const RS_ZBIAS: u32 = 47;
pub const RS_ANISOTROPY: u32 = 49;

/// D3DFILTER_* (legacy TEXTUREMIN/MAG) -> (D3D9 min/mag filter, mip filter).
pub fn legacy_filter(v: u32) -> (u32, u32) {
    match v {
        1 => (1, 0), // NEAREST
        2 => (2, 0), // LINEAR
        3 => (1, 1), // MIPNEAREST
        4 => (2, 1), // MIPLINEAR
        5 => (1, 2), // LINEARMIPNEAREST
        6 => (2, 2), // LINEARMIPLINEAR
        _ => (1, 0),
    }
}

pub fn render_state(state: u32, v: u32) -> Rs7 {
    match state {
        RS_TEXTUREMAG => Rs7::Sampler0([(5, legacy_filter(v).0), (0, 0)], 1),
        RS_TEXTUREMIN => {
            let (f, m) = legacy_filter(v);
            Rs7::Sampler0([(6, f), (7, m)], 2)
        }
        RS_TEXTUREADDRESS => Rs7::Sampler0([(1, v), (2, v)], 2),
        RS_TEXTUREADDRESSU => Rs7::Sampler0([(1, v), (0, 0)], 1),
        RS_TEXTUREADDRESSV => Rs7::Sampler0([(2, v), (0, 0)], 1),
        RS_BORDERCOLOR => Rs7::Sampler0([(4, v), (0, 0)], 1),
        RS_MIPMAPLODBIAS => Rs7::Sampler0([(8, v), (0, 0)], 1),
        RS_ANISOTROPY => Rs7::Sampler0([(10, v), (0, 0)], 1),
        RS_ZBIAS => Rs7::DepthBias((v as f32 * crate::d3d8::ZBIAS_SCALE).to_bits()),
        // TEXTUREHANDLE/MAPBLEND are D3D2/3 states; ANTIALIAS, TEXTUREPERSPECTIVE,
        // LINEPATTERN, MONOENABLE, ROP2, PLANEMASK, SUBPIXEL(X), STIPPLE*, EDGEANTIALIAS,
        // COLORKEYENABLE (no keyed textures here yet), FLUSHBATCH, TRANSLUCENTSORT,
        // EXTENTS, COLORKEYBLENDENABLE: accepted, no D3D9 state
        RS_TEXTUREHANDLE | RS_TEXTUREMAPBLEND => Rs7::Invalid,
        RS_ANTIALIAS
        | 4
        | 10..=13
        | 31..=33
        | 39
        | 40
        | RS_COLORKEYENABLE
        | 50
        | 51
        | 64..=95
        | 138
        | 144 => Rs7::Kept,
        // WRAPU/V (5, 6) are WRAP0's bits in D3D9
        5 | 6 => Rs7::Kept,
        0 | 256.. => Rs7::Invalid,
        _ => Rs7::Same(state, v),
    }
}

/// A D3D7 texture-stage state (1-24): stage state or stage sampler state, with D3D7's
/// filter values (D3DTFG_*/D3DTFN_*/D3DTFP_*) mapped to D3DTEXTUREFILTERTYPE.
pub fn stage_state(state: u32, v: u32) -> Option<(crate::d3d8::Tss, u32)> {
    use crate::d3d8::Tss;
    Some(match state {
        12 => (Tss::Sampler(1), v), // ADDRESS (U; the caller also sets V)
        16 => (
            Tss::Sampler(5),
            match v {
                1 => 1,
                2..=4 => 2,
                5 => 3,
                _ => 1,
            },
        ), // MAGFILTER: POINT LINEAR FLATCUBIC GAUSSIANCUBIC ANISOTROPIC
        17 => (Tss::Sampler(6), v.clamp(1, 3)), // MINFILTER: POINT LINEAR ANISOTROPIC
        18 => (Tss::Sampler(7), v.saturating_sub(1).min(2)), // MIPFILTER: NONE POINT LINEAR
        1..=11 | 13..=15 | 19..=24 => (crate::d3d8::texture_stage_state(state), v),
        _ => return None,
    })
}

/// D3D7 GetTextureStageState of a filter: D3D9 value back to D3D7's numbering.
pub fn stage_filter_back(state: u32, v9: u32) -> u32 {
    match state {
        16 => match v9 {
            3 => 5,
            0 => 1,
            v => v,
        },
        17 => v9.max(1),
        18 => v9 + 1,
        _ => v9,
    }
}

/// D3D7 FVFs are D3D9 FVFs: D3DFVF_RESERVED1 (0x20, D3DLVERTEX's reserved dword after the
/// position) sits exactly where D3D9's D3DFVF_PSIZE does, so the layout and stride match
/// (the value only matters for point sprites, which D3D7 has none of).
pub fn fvf_stride7(fvf: u32) -> u32 {
    crate::fvf::fvf_stride(fvf)
}

// ------------------------------------------------------------------ ProcessVertices

/// A D3D7 viewport as ProcessVertices maps clip space to screen space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport7 {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub min_z: f32,
    pub max_z: f32,
}

/// Transform one position (row vector times `m`, the world x view x projection product) to a
/// screen-space XYZRHW vertex. A degenerate or inverted depth range maps onto a 0.001 range from
/// min_z, as Windows' ProcessVertices does (Windows; d3d9-tables.md section U).
pub fn transform_vertex(p: [f32; 3], m: &[[f32; 4]; 4], vp: &Viewport7) -> [f32; 4] {
    let c: [f32; 4] =
        std::array::from_fn(|j| p[0] * m[0][j] + p[1] * m[1][j] + p[2] * m[2][j] + m[3][j]);
    let rhw = 1.0 / c[3];
    let range = if vp.max_z > vp.min_z {
        vp.max_z - vp.min_z
    } else {
        0.001
    };
    [
        vp.x + (1.0 + c[0] * rhw) * vp.w * 0.5,
        vp.y + (1.0 - c[1] * rhw) * vp.h * 0.5,
        vp.min_z + c[2] * rhw * range,
        rhw,
    ]
}

/// Row-vector matrix product `a` x `b`.
pub fn mat_mul(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum()))
}

/// The answer of [`fvf_parts7`].
pub type Parts7 = (u32, Option<u32>, Option<u32>, u32, u32);

/// Byte offsets inside a D3D7 FVF vertex: (position size, diffuse, specular, texture
/// coordinates start, texture coordinate bytes). Offsets are None when the FVF lacks the part.
/// D3D7 FVFs share D3D9's layout, so every part is read from [`crate::fvf::from_fvf`], the one
/// source of the stride as well (FV-1 to FV-3); the position size covers the position and its
/// betas. None when the bits 0xe name a position that D3D9's layout does not make: FV-3 item 1's
/// codes 0x4004 to 0x400E (OWN: a bound on ProcessVertices, which writes a position from those
/// bits and refuses them).
pub fn fvf_parts7(fvf: u32) -> Option<Parts7> {
    use crate::abi::usage;
    let d = crate::fvf::from_fvf(fvf);
    if fvf & 0xe != 0
        && !d
            .iter()
            .any(|e| matches!(e.usage, usage::POSITION | usage::POSITIONT))
    {
        return None;
    }
    let stride = fvf_stride7(fvf);
    let pos = d
        .iter()
        .find(|e| {
            !matches!(
                e.usage,
                usage::POSITION | usage::POSITIONT | usage::BLENDWEIGHT | usage::BLENDINDICES
            )
        })
        .map_or(stride, |e| u32::from(e.offset));
    let colour = |i: u8| {
        d.iter()
            .find(|e| e.usage == usage::COLOR && e.usage_index == i)
            .map(|e| u32::from(e.offset))
    };
    let tex = d
        .iter()
        .find(|e| e.usage == usage::TEXCOORD)
        .map_or(stride, |e| u32::from(e.offset));
    Some((pos, colour(0), colour(1), tex, stride - tex))
}

// ------------------------------------------------------------------ surface descriptions

pub const DDSD_CAPS: u32 = 0x1;
pub const DDSD_HEIGHT: u32 = 0x2;
pub const DDSD_WIDTH: u32 = 0x4;
pub const DDSD_PITCH: u32 = 0x8;
pub const DDSD_BACKBUFFERCOUNT: u32 = 0x20;
pub const DDSD_ZBUFFERBITDEPTH: u32 = 0x40;
pub const DDSD_LPSURFACE: u32 = 0x800;
pub const DDSD_PIXELFORMAT: u32 = 0x1000;
pub const DDSD_CKSRCBLT: u32 = 0x10000;
pub const DDSD_CKDESTBLT: u32 = 0x4000;
pub const DDSD_MIPMAPCOUNT: u32 = 0x20000;
pub const DDSD_LINEARSIZE: u32 = 0x80000;

pub const DDSCAPS_ALPHA: u32 = 0x2;
pub const DDSCAPS_BACKBUFFER: u32 = 0x4;
pub const DDSCAPS_COMPLEX: u32 = 0x8;
pub const DDSCAPS_FLIP: u32 = 0x10;
pub const DDSCAPS_FRONTBUFFER: u32 = 0x20;
pub const DDSCAPS_OFFSCREENPLAIN: u32 = 0x40;
pub const DDSCAPS_PALETTE: u32 = 0x100;
pub const DDSCAPS_PRIMARYSURFACE: u32 = 0x200;
pub const DDSCAPS_SYSTEMMEMORY: u32 = 0x800;
pub const DDSCAPS_TEXTURE: u32 = 0x1000;
pub const DDSCAPS_3DDEVICE: u32 = 0x2000;
pub const DDSCAPS_VIDEOMEMORY: u32 = 0x4000;
pub const DDSCAPS_VISIBLE: u32 = 0x8000;
pub const DDSCAPS_ZBUFFER: u32 = 0x20000;
pub const DDSCAPS_OWNDC: u32 = 0x40000;
pub const DDSCAPS_MIPMAP: u32 = 0x400000;
pub const DDSCAPS_ALLOCONLOAD: u32 = 0x400_0000;
pub const DDSCAPS_LOCALVIDMEM: u32 = 0x1000_0000;
pub const DDSCAPS2_TEXTUREMANAGE: u32 = 0x10;
pub const DDSCAPS2_CUBEMAP: u32 = 0x200;
pub const DDSCAPS2_CUBEMAP_POSITIVEX: u32 = 0x400;
pub const DDSCAPS2_CUBEMAP_NEGATIVEZ: u32 = 0x8000;
pub const DDSCAPS2_CUBEMAP_ALLFACES: u32 = 0xfc00;
pub const DDSCAPS2_MIPMAPSUBLEVEL: u32 = 0x10000;

/// The DDSCAPS2 bit of cube face `i` in D3DCUBEMAP_FACES order (+X, -X, +Y, -Y, +Z, -Z).
pub fn cube_face(i: u32) -> u32 {
    DDSCAPS2_CUBEMAP_POSITIVEX << i
}

/// The face a cube map request's CreateSurface returns: the first face `caps2` names in the
/// order +X, -X, +Y, -Y, +Z, -Z (docs/specs/d3d9-tables.md CU-2); 0 when it names none.
pub fn cube_first_face(caps2: u32) -> u32 {
    let faces = caps2 & DDSCAPS2_CUBEMAP_ALLFACES;
    faces & faces.wrapping_neg()
}

/// The D3DCUBEMAP_FACES index of the face `caps2` names (a created face names exactly one).
pub fn cube_face_index(caps2: u32) -> u32 {
    ((caps2 & DDSCAPS2_CUBEMAP_ALLFACES) >> 10)
        .trailing_zeros()
        .min(5)
}

/// Validate a cube map request (after the flip and back-buffer rules) in this process: Ok(true)
/// for a cube map the caller creates with exactly the faces `caps2` names (CU-2), Ok(false) for
/// a request that is not a cube map. Err = HRESULT. The process's pointer width is the one the
/// DLL is built for: a 32-bit ddraw creates cube maps, a 64-bit one (x86-64 and ARM64EC) refuses
/// them (CU-4). See [`cube_check_for`].
pub fn cube_check(caps: u32, caps2: u32, w: u32, h: u32) -> Result<bool, i32> {
    cube_check_for(cfg!(target_pointer_width = "64"), caps, caps2, w, h)
}

/// [`cube_check`] for a 64-bit (`wide`) or 32-bit process, docs/specs/d3d9-tables.md L.3.
/// `DDSCAPS2_CUBEMAP` without a face flag and a cube map whose width and height differ are
/// DDERR_INVALIDPARAMS, a face flag without `DDSCAPS2_CUBEMAP` is DDERR_INVALIDCAPS (CU-3). A
/// 64-bit process refuses every other cube map request with E_NOINTERFACE (CU-4). A 32-bit
/// process's cube map is a texture (DDERR_INVALIDCAPS otherwise; CU-2a, NEEDS-SOURCE, L.3 does not
/// cover it).
fn cube_check_for(wide: bool, caps: u32, caps2: u32, w: u32, h: u32) -> Result<bool, i32> {
    const INVALIDPARAMS: i32 = 0x8007_0057_u32 as i32;
    const INVALIDCAPS: i32 = 0x8876_0064_u32 as i32;
    const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
    let cube = caps2 & DDSCAPS2_CUBEMAP != 0;
    let faces = caps2 & DDSCAPS2_CUBEMAP_ALLFACES;
    if !cube {
        return if faces == 0 {
            Ok(false)
        } else {
            Err(INVALIDCAPS)
        };
    }
    if faces == 0 || w != h {
        return Err(INVALIDPARAMS);
    }
    if wide {
        return Err(E_NOINTERFACE);
    }
    if caps & DDSCAPS_TEXTURE == 0 {
        return Err(INVALIDCAPS);
    }
    Ok(true)
}
pub const DDSCAPS2_D3DTEXTUREMANAGE: u32 = 0x20000;

/// Video memory DirectDraw reports: 1 GiB total (well under 2 GiB, which apps that keep the counts
/// in a signed int read as negative), with 32 MiB held back for the primary chain and the driver.
/// Free memory drops by the bytes of the object's video-memory surfaces, but starts high enough for
/// D3D7 games that budget a few hundred MiB of textures (Windows; d3d9-tables.md section U).
pub const VIDMEM_TOTAL: u64 = 1 << 30;
pub const VIDMEM_RESERVED: u64 = 32 << 20;

/// (total, free) for GetAvailableVidMem and DDCAPS dwVidMemTotal/dwVidMemFree, given the bytes
/// in use.
pub fn vidmem_budget(used: u64) -> (u32, u32) {
    let free = (VIDMEM_TOTAL - VIDMEM_RESERVED).saturating_sub(used);
    (VIDMEM_TOTAL as u32, free as u32)
}

/// One pair of [`load_pairs`]: (destination index, source index, top level).
pub type LoadPair = (Option<usize>, Option<usize>, bool);

/// Which (destination, source) surfaces IDirect3DDevice7::Load copies, as indices into the two
/// roots' chains (None: the surface passed itself), and whether the pair is a top level (it
/// takes the app's rectangles; lower levels are copied whole). `full`: the whole source is
/// loaded onto the whole destination. Plain textures: the top levels, or every level when both
/// mip chains have the same length and `full`. Cube maps: both or neither (else None =
/// DDERR_INVALIDPARAMS), both roots; `dst_faces` and `src_faces` are the faces each cube map
/// has (its DDSCAPS2_CUBEMAP_* bits, 0 for a surface that is not a cube map; a cube map holds
/// only the faces its creation named, docs/specs/d3d9-tables.md CU-2), its chain face-major in
/// +X..-Z order over those faces. The faces whose bit is in `flags` and that both cube maps have
/// (a face either lacks is skipped: CU-5, NEEDS-SOURCE),
/// each by the same level rule; no such face loads nothing.
pub fn load_pairs(
    dst_faces: u32,
    src_faces: u32,
    dst_len: usize,
    src_len: usize,
    full: bool,
    flags: u32,
) -> Option<Vec<LoadPair>> {
    let (dst_faces, src_faces) = (
        dst_faces & DDSCAPS2_CUBEMAP_ALLFACES,
        src_faces & DDSCAPS2_CUBEMAP_ALLFACES,
    );
    if (dst_faces == 0) != (src_faces == 0) {
        return None;
    }
    if dst_faces == 0 {
        return Some(if dst_len > 1 && dst_len == src_len && full {
            (0..dst_len).map(|i| (Some(i), Some(i), i == 0)).collect()
        } else {
            vec![(None, None, true)]
        });
    }
    let (dn, sn) = (
        dst_faces.count_ones() as usize,
        src_faces.count_ones() as usize,
    );
    if dst_len < dn || src_len < sn || !dst_len.is_multiple_of(dn) || !src_len.is_multiple_of(sn) {
        return None;
    }
    let (dl, sl) = (dst_len / dn, src_len / sn);
    let levels = if dl == sl && full { dl } else { 1 };
    let mut v = Vec::new();
    for f in 0..6 {
        let bit = cube_face(f);
        if flags & dst_faces & src_faces & bit == 0 {
            continue;
        }
        let (df, sf) = (
            (dst_faces & (bit - 1)).count_ones() as usize,
            (src_faces & (bit - 1)).count_ones() as usize,
        );
        for l in 0..levels {
            v.push((Some(df * dl + l), Some(sf * sl + l), l == 0));
        }
    }
    Some(v)
}

/// What kind of storage a requested surface gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The primary surface: the window (windowed) or the display (exclusive), no storage of
    /// its own beyond a CPU shadow when locked.
    Primary,
    /// Rendered to by Direct3D (3DDEVICE, or a flip chain's back buffer): a D3D9 render target.
    Target,
    /// A Z buffer: a D3D9 depth stencil.
    Depth,
    /// Everything else: system-memory pixels with a GPU copy made on demand (textures,
    /// offscreen plain surfaces, system-memory surfaces).
    Plain,
}

/// The storage kind of a surface with caps `caps` (DDSCAPS dword 1).
pub fn kind(caps: u32) -> Kind {
    if caps & DDSCAPS_PRIMARYSURFACE != 0 {
        Kind::Primary
    } else if caps & DDSCAPS_ZBUFFER != 0 {
        Kind::Depth
    } else if caps & DDSCAPS_3DDEVICE != 0 && caps & DDSCAPS_SYSTEMMEMORY == 0 {
        Kind::Target
    } else {
        Kind::Plain
    }
}

/// The memory caps a created surface reports: system memory when asked, else video memory
/// (local), as a hardware driver does.
pub fn mem_caps(caps: u32) -> u32 {
    if caps & DDSCAPS_SYSTEMMEMORY != 0 {
        caps
    } else {
        caps | DDSCAPS_VIDEOMEMORY | DDSCAPS_LOCALVIDMEM
    }
}

/// Mip levels of a texture request: DDSD_MIPMAPCOUNT, else a full chain for COMPLEX|MIPMAP,
/// else 1.
pub fn mip_levels(flags: u32, caps: u32, count: u32, w: u32, h: u32) -> Option<u32> {
    let full = full_chain(w, h);
    if caps & DDSCAPS_MIPMAP == 0 || caps & DDSCAPS_COMPLEX == 0 {
        return Some(1);
    }
    if flags & DDSD_MIPMAPCOUNT != 0 {
        if count == 0 || count > full {
            return None;
        }
        return Some(count);
    }
    Some(full)
}

// ------------------------------------------------------------------ cooperative levels

pub const DDSCL_FULLSCREEN: u32 = 0x1;
pub const DDSCL_ALLOWREBOOT: u32 = 0x2;
pub const DDSCL_NOWINDOWCHANGES: u32 = 0x4;
pub const DDSCL_NORMAL: u32 = 0x8;
pub const DDSCL_EXCLUSIVE: u32 = 0x10;
pub const DDSCL_ALLOWMODEX: u32 = 0x40;
pub const DDSCL_SETFOCUSWINDOW: u32 = 0x80;
pub const DDSCL_SETDEVICEWINDOW: u32 = 0x100;
pub const DDSCL_CREATEDEVICEWINDOW: u32 = 0x200;
pub const DDSCL_MULTITHREADED: u32 = 0x400;
pub const DDSCL_FPUSETUP: u32 = 0x800;
pub const DDSCL_FPUPRESERVE: u32 = 0x1000;

/// Whether a SetCooperativeLevel flag combination is valid (DDERR_INVALIDPARAMS otherwise):
/// exactly one of NORMAL or EXCLUSIVE|FULLSCREEN (focus/device-window forms aside).
pub fn coop_ok(flags: u32) -> bool {
    // SETFOCUSWINDOW goes alone (NOWINDOWCHANGES aside); SETDEVICEWINDOW and CREATEDEVICEWINDOW
    // need a valid NORMAL / EXCLUSIVE|FULLSCREEN level next to them (Windows; d3d9-tables.md
    // section U).
    if flags & DDSCL_SETFOCUSWINDOW != 0 {
        return flags & !(DDSCL_SETFOCUSWINDOW | DDSCL_NOWINDOWCHANGES) == 0;
    }
    let normal = flags & DDSCL_NORMAL != 0;
    let excl = flags & DDSCL_EXCLUSIVE != 0;
    let full = flags & DDSCL_FULLSCREEN != 0;
    if flags & DDSCL_FPUSETUP != 0 && flags & DDSCL_FPUPRESERVE != 0 {
        return false;
    }
    (normal && !excl) || (excl && full)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// App RECTs spanning more than i32::MAX (a Blt to the primary surface is clipped, not
    /// validated) clip without overflowing (ddraw_surface found the
    /// subtraction in Rect::w).
    #[test]
    fn huge_blit_rects_clip() {
        let huge = Rect {
            l: i32::MIN + 1,
            t: i32::MIN,
            r: i32::MAX,
            b: i32::MAX,
        };
        assert_eq!(huge.w(), i32::MAX);
        assert_eq!(huge.offset(-10, 10).r, i32::MAX - 10);
        assert_eq!(huge.offset(i32::MAX, 0).r, i32::MAX);
        // 1:1: the clip rect of the source too
        let clip = Rect::wh(640, 480);
        assert_eq!(clip_blit(huge, huge, clip), Some((clip, clip)));
        // a 64x64 source stretched over 2^32 pixels: the visible part is under a texel
        assert_eq!(clip_blit(Rect::wh(64, 64), huge, clip), None);
        // ordinary clipping is unchanged: the right half of a 2x stretch
        let (s, d) = clip_blit(
            Rect::wh(10, 10),
            Rect::wh(20, 20),
            Rect {
                l: 10,
                t: 0,
                r: 20,
                b: 20,
            },
        )
        .unwrap();
        assert_eq!(
            (s, d),
            (
                Rect {
                    l: 5,
                    t: 0,
                    r: 10,
                    b: 10
                },
                Rect {
                    l: 10,
                    t: 0,
                    r: 20,
                    b: 20
                }
            )
        );
    }

    #[test]
    fn vidmem_budget_realistic() {
        let (t, f) = vidmem_budget(0);
        assert_eq!(t, 1 << 30);
        assert_eq!(f, (1 << 30) - (32 << 20));
        // a D3D7 game with ~240 MiB of textures still sees plenty free
        let (_, f2) = vidmem_budget(240 << 20);
        assert!(f2 > 700 << 20);
        assert!(f2 < f, "free must drop with use (d3d9-tables.md section U)");
        // saturates, and never reaches 2 GiB (signed-int apps)
        assert_eq!(vidmem_budget(u64::MAX).1, 0);
        assert!((t as i32) > 0 && (f as i32) > 0);
    }

    #[test]
    fn load_pairs_plain_and_cube() {
        // plain: top only unless equal chains and full
        assert_eq!(
            load_pairs(0, 0, 0, 0, true, 0),
            Some(vec![(None, None, true)])
        );
        assert_eq!(
            load_pairs(0, 0, 3, 2, true, 0),
            Some(vec![(None, None, true)])
        );
        assert_eq!(
            load_pairs(0, 0, 3, 3, false, 0),
            Some(vec![(None, None, true)])
        );
        let p = load_pairs(0, 0, 3, 3, true, 0).unwrap();
        assert_eq!(
            p,
            vec![
                (Some(0), Some(0), true),
                (Some(1), Some(1), false),
                (Some(2), Some(2), false)
            ]
        );
        // cube with plain either way: INVALIDPARAMS
        assert_eq!(
            load_pairs(
                DDSCAPS2_CUBEMAP_ALLFACES,
                0,
                6,
                1,
                true,
                DDSCAPS2_CUBEMAP_ALLFACES
            ),
            None
        );
        assert_eq!(
            load_pairs(
                0,
                DDSCAPS2_CUBEMAP_ALLFACES,
                1,
                6,
                true,
                DDSCAPS2_CUBEMAP_ALLFACES
            ),
            None
        );
        // a face that is not the root (empty chain)
        assert_eq!(
            load_pairs(
                DDSCAPS2_CUBEMAP_ALLFACES,
                DDSCAPS2_CUBEMAP_ALLFACES,
                0,
                6,
                true,
                DDSCAPS2_CUBEMAP_ALLFACES
            ),
            None
        );
        // no face flag: nothing
        assert_eq!(
            load_pairs(
                DDSCAPS2_CUBEMAP_ALLFACES,
                DDSCAPS2_CUBEMAP_ALLFACES,
                6,
                6,
                true,
                0
            ),
            Some(vec![])
        );
        // -X and -Z, two levels each
        let p = load_pairs(
            DDSCAPS2_CUBEMAP_ALLFACES,
            DDSCAPS2_CUBEMAP_ALLFACES,
            12,
            12,
            true,
            cube_face(1) | cube_face(5),
        )
        .unwrap();
        assert_eq!(
            p,
            vec![
                (Some(2), Some(2), true),
                (Some(3), Some(3), false),
                (Some(10), Some(10), true),
                (Some(11), Some(11), false),
            ]
        );
        // all faces, different level counts: top of each face
        let p = load_pairs(
            DDSCAPS2_CUBEMAP_ALLFACES,
            DDSCAPS2_CUBEMAP_ALLFACES,
            6,
            18,
            true,
            DDSCAPS2_CUBEMAP_ALLFACES,
        )
        .unwrap();
        assert_eq!(p.len(), 6);
        assert_eq!(p[2], (Some(2), Some(6), true));
    }

    const PAL0: [u32; 256] = [0; 256];

    #[test]
    fn pixel_formats_round_trip() {
        for f in [
            Fmt::X8R8G8B8,
            Fmt::A8R8G8B8,
            Fmt::R8G8B8,
            Fmt::R5G6B5,
            Fmt::X1R5G5B5,
            Fmt::A1R5G5B5,
            Fmt::A4R4G4B4,
            Fmt::P8,
            Fmt::L8,
            Fmt::Dxt(1),
            Fmt::Dxt(5),
            Fmt::Depth(16, 0),
            Fmt::Depth(24, 8),
            Fmt::Depth(32, 0),
        ] {
            assert_eq!(fmt_of(&f.pixel_format()), Some(f), "{f:?}");
        }
        assert_eq!(Fmt::Depth(24, 8).pixel_format().m2, 0xffff_ff00);
        assert_eq!(Fmt::Depth(16, 0).bytes(), 2);
        assert_eq!(Fmt::Depth(24, 8).bytes(), 4);
        assert_eq!(Fmt::Dxt(1).d3d9(), Some(0x3154_5844));
    }

    /// The XYZW family (position field 0x4002, bit 0 either way) takes D3D9's
    /// 16-byte FLOAT4 position, the colours and the texture sets after it, for every 16-bit code
    /// of the family and four texture size patterns.
    #[test]
    fn xyzw_family_parts_follow_the_d3d9_layout() {
        for code in (0..0x1_0000u32).filter(|c| c & 0x400e == 0x4002) {
            for sizes in [0u32, 0x5555, 0xaaaa, 0xffff] {
                let fvf = code | sizes << 16;
                let mut o =
                    16 + if fvf & 0x10 != 0 { 12 } else { 0 } + if fvf & 0x20 != 0 { 4 } else { 0 };
                let mut colour = |bit: u32| {
                    (fvf & bit != 0).then(|| {
                        o += 4;
                        o - 4
                    })
                };
                let (diffuse, specular) = (colour(0x40), colour(0x80));
                if fvf & 0x2000 != 0 {
                    o += 4;
                }
                let tex_bytes: u32 = (0..(fvf >> 8) & 0xf)
                    .map(|n| {
                        if n < 8 {
                            [8, 12, 16, 4][(sizes >> (2 * n) & 3) as usize]
                        } else {
                            8
                        }
                    })
                    .sum();
                assert_eq!(
                    fvf_parts7(fvf),
                    Some((16, diffuse, specular, o, tex_bytes)),
                    "{fvf:#x}"
                );
                assert_eq!(fvf_stride7(fvf), o + tex_bytes, "{fvf:#x}");
            }
        }
    }

    #[test]
    fn process_vertices_matches_windows() {
        let id: [[f32; 4]; 4] =
            std::array::from_fn(|i| std::array::from_fn(|j| (i == j) as u8 as f32));
        let vp = Viewport7 {
            x: 64.0,
            y: 64.0,
            w: 128.0,
            h: 128.0,
            min_z: 0.0,
            max_z: 1.0,
        };
        assert_eq!(
            transform_vertex([1.0, 1.0, 1.0], &id, &vp),
            [192.0, 64.0, 1.0, 1.0]
        );
        assert_eq!(
            transform_vertex([-1.0, -1.0, 0.5], &id, &vp),
            [64.0, 192.0, 0.5, 1.0]
        );
        // degenerate depth ranges: 0.001 from min_z
        let v = transform_vertex(
            [1.0, 1.0, 1.0],
            &id,
            &Viewport7 {
                min_z: 1.0,
                max_z: 0.0,
                ..vp
            },
        );
        assert!((v[2] - 1.001).abs() < 1e-6, "{v:?}");
        let vp2 = Viewport7 {
            x: 10.0,
            y: 5.0,
            w: 246.0,
            h: 130.0,
            min_z: -2.0,
            max_z: 4.0,
        };
        assert_eq!(
            transform_vertex([0.5, -0.5, 0.25], &id, &vp2),
            [194.5, 102.5, -0.5, 1.0]
        );
        // the test's world x view x proj: vertex 0 -> (256, 70, -2, 1/3)
        let world = [
            [0.0, 1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 1.0, 1.0],
        ];
        let view = [
            [2.0, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 3.0],
        ];
        let proj = [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 1.0, 0.0],
            [0.0, 1.0, 1.0, 0.0],
            [1.0, 0.0, 0.0, 1.0],
        ];
        let m = mat_mul(&mat_mul(&world, &view), &proj);
        let v = transform_vertex([0.0, 0.0, 0.0], &m, &vp2);
        assert!(
            (v[0] - 256.0).abs() < 1e-3 && (v[1] - 70.0).abs() < 1e-3 && (v[2] + 2.0).abs() < 1e-3
        );
        assert!((v[3] - 1.0 / 3.0).abs() < 1e-5, "{v:?}");
        // FVF parts: XYZ | DIFFUSE | TEX1 and XYZRHW | DIFFUSE | SPECULAR | TEX2
        assert_eq!(
            fvf_parts7(0x2 | 0x40 | 0x100),
            Some((12, Some(12), None, 16, 8))
        );
        assert_eq!(
            fvf_parts7(0x4 | 0x40 | 0x80 | 0x200),
            Some((16, Some(16), Some(20), 24, 16))
        );
        // FV-3 item 1's codes: no position in D3D9's layout, so no D3D7 layout (0x4014: a
        // normal alone, stride 12; 0x4044: a diffuse alone, stride 4)
        assert_eq!(fvf_parts7(0x4014), None);
        assert_eq!(fvf_parts7(0x4044), None);
        assert_eq!(fvf_parts7(0x4004 | 0x10 | 0x40), None);
        assert_eq!(fvf_parts7(0x400e | 0x40 | 0x100), None);
        assert_eq!(fvf_parts7(0x4000 | 0x40), Some((0, Some(0), None, 4, 0)));
        // XYZB1 | DIFFUSE: the beta belongs to the position
        assert_eq!(fvf_parts7(0x6 | 0x40), Some((16, Some(16), None, 20, 0)));
        // the 0x2000 bit's FOG dword (FV-3 item 2) sits before the texture sets, outside them
        assert_eq!(
            fvf_parts7(0x2 | 0x40 | 0x2000 | 0x100),
            Some((12, Some(12), None, 20, 8))
        );
    }

    /// docs/specs/d3d9-tables.md CU-2 to CU-4 (L-T): the CreateSurface cases +X, -Z, +X -X +Z,
    /// -Y +Y, all faces, no face, a face without DDSCAPS2_CUBEMAP and 64 x 32, in a 32-bit and a
    /// 64-bit process; this build's `cube_check` takes its own pointer width.
    #[test]
    fn cube_rules() {
        const INVALIDPARAMS: i32 = 0x8007_0057_u32 as i32;
        const INVALIDCAPS: i32 = 0x8876_0064_u32 as i32;
        const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
        let caps = DDSCAPS_TEXTURE | DDSCAPS_COMPLEX;
        let (px, nx, py, ny, pz, nz) = (
            cube_face(0),
            cube_face(1),
            cube_face(2),
            cube_face(3),
            cube_face(4),
            cube_face(5),
        );
        // CU-2: each named set is created with its first face (+X..-Z order) as the root
        for (faces, root) in [
            (px, px),
            (nz, nz),
            (px | nx | pz, px),
            (ny | py, py),
            (DDSCAPS2_CUBEMAP_ALLFACES, px),
        ] {
            let caps2 = DDSCAPS2_CUBEMAP | faces;
            assert_eq!(cube_check_for(false, caps, caps2, 32, 32), Ok(true));
            assert_eq!(cube_first_face(caps2), root, "{faces:#x}");
            // CU-4: a 64-bit process refuses every request that passes CU-3
            assert_eq!(
                cube_check_for(true, caps, caps2, 32, 32),
                Err(E_NOINTERFACE)
            );
        }
        for wide in [false, true] {
            // CU-3, the same in both processes
            assert_eq!(
                cube_check_for(wide, caps, DDSCAPS2_CUBEMAP, 32, 32),
                Err(INVALIDPARAMS)
            );
            assert_eq!(
                cube_check_for(wide, caps, DDSCAPS2_CUBEMAP_ALLFACES, 32, 32),
                Err(INVALIDCAPS)
            );
            assert_eq!(cube_check_for(wide, caps, nz, 32, 32), Err(INVALIDCAPS));
            assert_eq!(
                cube_check_for(
                    wide,
                    caps,
                    DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_ALLFACES,
                    64,
                    32
                ),
                Err(INVALIDPARAMS)
            );
            // not a cube map request
            assert_eq!(cube_check_for(wide, caps, 0, 32, 16), Ok(false));
        }
        // CU-2a: a 32-bit cube map is a texture
        assert_eq!(
            cube_check_for(false, DDSCAPS_COMPLEX, DDSCAPS2_CUBEMAP | px, 32, 32),
            Err(INVALIDCAPS)
        );
        let all = DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_ALLFACES;
        assert_eq!(
            cube_check(caps, all, 32, 32),
            cube_check_for(cfg!(target_pointer_width = "64"), caps, all, 32, 32)
        );
        assert_eq!(cube_face(5), DDSCAPS2_CUBEMAP_NEGATIVEZ);
        for i in 0..6 {
            let caps2 = DDSCAPS2_CUBEMAP | cube_face(i) | DDSCAPS2_MIPMAPSUBLEVEL;
            assert_eq!(cube_face_index(caps2), i);
        }
    }

    /// Load between cube maps that hold only the faces their creation named (CU-2): faces
    /// index their own chains, and a face one of them lacks is not loaded (CU-5).
    #[test]
    fn load_pairs_named_faces() {
        let (px, nx, pz, nz) = (cube_face(0), cube_face(1), cube_face(4), cube_face(5));
        // destination +X -X +Z, source -X -Z, one level each: only -X is in both
        let p = load_pairs(px | nx | pz, nx | nz, 3, 2, true, DDSCAPS2_CUBEMAP_ALLFACES).unwrap();
        assert_eq!(p, vec![(Some(1), Some(0), true)]);
        // two levels each, both +X +Z
        let p = load_pairs(px | pz, px | pz, 4, 4, true, pz).unwrap();
        assert_eq!(p, vec![(Some(2), Some(2), true), (Some(3), Some(3), false)]);
        // a chain that is not a whole number of levels per face
        assert_eq!(load_pairs(px | pz, px | pz, 3, 4, true, pz), None);
    }

    #[test]
    fn client_memory_rules() {
        assert!(client_ok(640, 480, 2560, Fmt::X8R8G8B8));
        assert!(client_ok(3, 1, 8, Fmt::R5G6B5));
        assert!(!client_ok(640, 480, 2556, Fmt::X8R8G8B8)); // shorter than a row
        assert!(!client_ok(4, 4, 10, Fmt::R5G6B5)); // not DWORD-aligned
        assert!(!client_ok(4, 4, -16, Fmt::R5G6B5));
        assert!(!client_ok(4, 4, 0, Fmt::R5G6B5));
        assert!(!client_ok(8, 8, 32, Fmt::Dxt(1))); // block formats never
        assert!(!client_ok(8, 8, 64, Fmt::Dxt(5)));
        assert!(client_ok(16384, 16384, 65536, Fmt::X8R8G8B8)); // 1 GiB fits
        assert!(!client_ok(16384, 16384, 131072, Fmt::X8R8G8B8)); // pitch x rows > i32
        assert!(!client_ok(0, 4, 16, Fmt::X8R8G8B8));
    }

    #[test]
    fn pitches_are_8_aligned() {
        assert_eq!(pitch(Fmt::R5G6B5, 3), 8);
        // huge widths saturate instead of overflowing (callers cap edges at 16384)
        assert_eq!(pitch(Fmt::X8R8G8B8, u32::MAX), !7u32);
        assert_eq!(pitch(Fmt::X8R8G8B8, 640), 2560);
        assert_eq!(pitch(Fmt::R8G8B8, 5), 16);
        assert_eq!(pitch(Fmt::Dxt(1), 8), 16);
        assert_eq!(rows(Fmt::Dxt(5), 6), 2);
        assert_eq!(full_chain(256, 64), 9);
        assert_eq!(mip_size(256, 64, 7), (2, 1));
    }

    #[test]
    fn colors_convert() {
        assert_eq!(
            to_argb(Fmt::R5G6B5, &0xf800u16.to_le_bytes(), &PAL0),
            0xffff_0000
        );
        assert_eq!(
            to_argb(Fmt::A1R5G5B5, &0x001fu16.to_le_bytes(), &PAL0),
            0x0000_00ff
        );
        assert_eq!(
            to_argb(Fmt::A4R4G4B4, &0x8f00u16.to_le_bytes(), &PAL0),
            0x88ff_0000
        );
        let mut pal = [0u32; 256];
        pal[3] = 0x00_30_20_10; // r=0x10 g=0x20 b=0x30
        assert_eq!(to_argb(Fmt::P8, &[3], &pal), 0xff10_2030);
        assert_eq!(from_argb(Fmt::R5G6B5, 0xffff_ffff), 0xffff);
        assert_eq!(from_argb(Fmt::X1R5G5B5, 0x00ff_0000), 0x7c00);
        assert_eq!(fill_argb(Fmt::R5G6B5, 0x07e0, &PAL0), 0xff00_ff00);
    }

    #[test]
    fn keyed_rows_become_transparent() {
        let src: Vec<u8> = [0xf81fu16, 0x07e0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut dst = [0u8; 8];
        convert_row(
            Fmt::R5G6B5,
            &src,
            &mut dst,
            2,
            Some(Key {
                lo: 0xf81f,
                hi: 0xf81f,
            }),
            &PAL0,
        );
        assert_eq!(
            u32::from_le_bytes(dst[0..4].try_into().unwrap()),
            0x00ff_00ff
        );
        assert_eq!(
            u32::from_le_bytes(dst[4..8].try_into().unwrap()),
            0xff00_ff00
        );
        // X8R8G8B8 keys ignore the undefined top byte
        assert!(
            Key {
                lo: 0x00ff_00ff,
                hi: 0
            }
            .hit(Fmt::X8R8G8B8, 0xabff_00ff)
        );
    }

    #[test]
    fn blits_clip_and_scale() {
        let s = Rect::wh(100, 100);
        let d = Rect {
            l: -50,
            t: 0,
            r: 150,
            b: 200,
        };
        let (s2, d2) = clip_blit(s, d, Rect::wh(100, 100)).unwrap();
        assert_eq!(d2, Rect::wh(100, 100));
        assert_eq!(
            s2,
            Rect {
                l: 25,
                t: 0,
                r: 75,
                b: 50
            }
        );
        assert!(
            clip_blit(
                s,
                Rect {
                    l: 200,
                    t: 0,
                    r: 300,
                    b: 10
                },
                Rect::wh(100, 100)
            )
            .is_none()
        );
        assert!(
            Rect {
                l: 0,
                t: 0,
                r: 10,
                b: 10
            }
            .inside(10, 10)
        );
        assert!(
            !Rect {
                l: 5,
                t: 0,
                r: 4,
                b: 10
            }
            .inside(10, 10)
        );
    }

    #[test]
    fn d3d7_states_map() {
        assert_eq!(transform(1), Some(256));
        assert_eq!(transform(5), Some(258));
        assert_eq!(transform(17), Some(17));
        assert_eq!(transform(7), None);
        assert_eq!(
            render_state(RS_TEXTUREMIN, 6),
            Rs7::Sampler0([(6, 2), (7, 2)], 2)
        );
        assert_eq!(
            render_state(RS_TEXTUREADDRESS, 3),
            Rs7::Sampler0([(1, 3), (2, 3)], 2)
        );
        assert_eq!(render_state(7, 1), Rs7::Same(7, 1)); // ZENABLE
        assert_eq!(render_state(RS_TEXTUREHANDLE, 1), Rs7::Invalid);
        assert_eq!(render_state(41, 1), Rs7::Kept);
        use crate::d3d8::Tss;
        assert_eq!(stage_state(18, 3), Some((Tss::Sampler(7), 2))); // D3DTFP_LINEAR
        assert_eq!(stage_state(16, 5), Some((Tss::Sampler(5), 3))); // D3DTFG_ANISOTROPIC
        assert_eq!(stage_state(1, 4), Some((Tss::Stage(1), 4)));
        assert_eq!(stage_state(25, 0), None);
        assert_eq!(stage_filter_back(18, 2), 3);
        assert_eq!(fvf_stride7(0x1c2 | 0x20), 32); // D3DFVF_LVERTEX: 8 dwords
    }

    #[test]
    fn surface_kinds_and_levels() {
        assert_eq!(kind(DDSCAPS_PRIMARYSURFACE), Kind::Primary);
        assert_eq!(
            kind(DDSCAPS_OFFSCREENPLAIN | DDSCAPS_3DDEVICE),
            Kind::Target
        );
        assert_eq!(kind(DDSCAPS_3DDEVICE | DDSCAPS_SYSTEMMEMORY), Kind::Plain);
        assert_eq!(kind(DDSCAPS_ZBUFFER), Kind::Depth);
        assert_eq!(kind(DDSCAPS_TEXTURE), Kind::Plain);
        let mc = DDSCAPS_TEXTURE | DDSCAPS_MIPMAP | DDSCAPS_COMPLEX;
        assert_eq!(mip_levels(0, mc, 0, 64, 16), Some(7));
        assert_eq!(mip_levels(DDSD_MIPMAPCOUNT, mc, 3, 64, 16), Some(3));
        assert_eq!(mip_levels(DDSD_MIPMAPCOUNT, mc, 8, 64, 16), None);
        assert_eq!(mip_levels(0, DDSCAPS_TEXTURE, 0, 64, 16), Some(1));
        assert!(coop_ok(DDSCL_NORMAL));
        assert!(coop_ok(
            DDSCL_EXCLUSIVE | DDSCL_FULLSCREEN | DDSCL_ALLOWREBOOT
        ));
        assert!(!coop_ok(DDSCL_EXCLUSIVE));
        assert!(!coop_ok(0));
    }
}
