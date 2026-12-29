// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/usp10.c
//   Copyright 2005 Steven Edwards for CodeWeavers
//   Copyright 2006 Hans Leidekker
//   Copyright 2010 CodeWeavers, Aric Stewart
// - dlls/gdi32/uniscribe/usp10_internal.h
//   Copyright 2010 CodeWeavers, Aric Stewart
//! The Uniscribe API layer (Wine's usp10.c): script caches, ScriptShape/Place/GetCMap/TextOut,
//! the caret and width helpers, and script-string analysis. Semantics are Wine's (same results,
//! same HRESULTs, same quirks); the data structures are not:
//! - a script cache's OpenType tables are compiled once per font face and shared by every cache
//!   and thread ([`face_for`]): Wine re-reads GSUB/GPOS/GDEF through GetFontData for every new
//!   cache (the edit controls make a new one per keystroke);
//! - glyph and width caches are lock-free blocks.
//!
//! Faces pass a [`TextDc`] for the HDC of each call (None for a NULL HDC).

#![allow(clippy::too_many_arguments, reason = "Uniscribe's entry points")]

use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex, OnceLock};

use crate::font::{Dc, GGI_MARK_NONEXISTING_GLYPHS};
use crate::ot::OtFace;
use crate::script::{self, SCRIPT_HANGUL};
use crate::shape::{self, FontCtx};
use crate::types::*;

pub const SSA_PASSWORD: u32 = 0x1;
pub const SSA_TAB: u32 = 0x2;
pub const SSA_FALLBACK: u32 = 0x20;
pub const SSA_BREAK: u32 = 0x40;
pub const SSA_GLYPHS: u32 = 0x80;
pub const SSA_LINK: u32 = 0x1000;
pub const SGCM_RTL: u32 = 1;
pub const ETO_OPAQUE: u32 = 0x2;
pub const ETO_CLIPPED: u32 = 0x4;
pub const ETO_GLYPH_INDEX: u32 = 0x10;
pub const ETO_IGNORELANGUAGE: u32 = 0x1000;
pub const ETO_PDY: u32 = 0x2000;
pub const TMPF_TRUETYPE: u8 = 0x4;
pub const OPAQUE: i32 = 2;
pub const COLOR_HIGHLIGHT: i32 = 13;
pub const COLOR_HIGHLIGHTTEXT: i32 = 14;
const ZWSP: u16 = 0x200B;
const ZWNJ: u16 = 0x200C;
const ZWJ: u16 = 0x200D;
const SCRIPT_JUSTIFY_CHARACTER: u16 = 2;
const SCRIPT_JUSTIFY_BLANK: u16 = 4;

/// The rest of what Uniscribe does with an HDC: drawing, fallback fonts, colours.
pub trait TextDc: Dc {
    /// `ExtTextOutW(hdc, x, y, options, rect, glyphs, n, dx)`.
    fn ext_text_out(
        &self,
        x: i32,
        y: i32,
        options: u32,
        rect: Option<&RECT>,
        glyphs: &[u16],
        dx: Option<&[i32]>,
    ) -> bool;
    /// `GetCharWidth32W(hdc, c, c, &w)`.
    fn char_width32_w(&self, c: u32) -> Option<i32>;
    /// `CreateFontIndirectW` (0 on failure).
    fn create_font(&self, lf: &LOGFONTW) -> usize;
    /// `SelectObject(hdc, h)`: the previous object.
    fn select_object(&self, h: usize) -> usize;
    /// `DeleteObject(h)`.
    fn delete_object(&self, h: usize);
    /// Wine's find_fallback_font: HKCU\Software\Wine\Uniscribe\Fallback\<tag hex>, else the
    /// script's default face. NUL-terminated.
    fn fallback_face(&self, script: u16) -> [u16; 32];
    fn bk_mode(&self) -> i32;
    fn set_bk_mode(&self, m: i32) -> i32;
    fn bk_color(&self) -> u32;
    fn set_bk_color(&self, c: u32) -> u32;
    fn text_color(&self) -> u32;
    fn set_text_color(&self, c: u32) -> u32;
    /// `NtUserGetSysColor`.
    fn sys_color(&self, idx: i32) -> u32;
}

// ------------------------------------------------------------------ script caches

/// The first word of every [`ScriptCache`]: tells ours from Wine's `ScriptCache` (whose first word
/// is a list pointer; this value is no user-space address).
pub const CACHE_MAGIC: u64 = 0x5643_4d4d_5553_5031; // "VCMMUSP1"

const BLOCK: usize = 256;

/// Glyph index per character, lazily allocated in 256-entry blocks (0: unknown, as in Wine).
type GlyphBlock = OnceLock<Box<[AtomicU16; BLOCK]>>;

struct GlyphMap {
    planes: [OnceLock<Box<[GlyphBlock]>>; 17],
}

impl GlyphMap {
    fn new() -> Self {
        Self {
            planes: std::array::from_fn(|_| OnceLock::new()),
        }
    }
    fn get(&self, c: u32) -> u16 {
        let Some(p) = self.planes.get((c >> 16) as usize).and_then(OnceLock::get) else {
            return 0;
        };
        p[((c & 0xffff) >> 8) as usize]
            .get()
            .map_or(0, |b| b[(c & 0xff) as usize].load(Ordering::Relaxed))
    }
    fn set(&self, c: u32, g: u16) -> u16 {
        let Some(p) = self.planes.get((c >> 16) as usize) else {
            return 0;
        };
        let p = p.get_or_init(|| (0..256).map(|_| OnceLock::new()).collect());
        let b = p[((c & 0xffff) >> 8) as usize]
            .get_or_init(|| Box::new(std::array::from_fn(|_| AtomicU16::new(0))));
        b[(c & 0xff) as usize].store(g, Ordering::Relaxed);
        g
    }
}

/// ABC widths per glyph; an all-zero entry is "unknown" (Wine's rule).
struct WidthMap {
    blocks: [OnceLock<Box<[[AtomicI32; 3]; BLOCK]>>; 256],
}

impl WidthMap {
    fn new() -> Self {
        Self {
            blocks: std::array::from_fn(|_| OnceLock::new()),
        }
    }
    fn get(&self, g: u16) -> Option<ABC> {
        let b = self.blocks[usize::from(g >> 8)].get()?;
        let e = &b[usize::from(g & 0xff)];
        let abc = ABC {
            abcA: e[0].load(Ordering::Relaxed),
            abcB: e[1].load(Ordering::Relaxed) as u32,
            abcC: e[2].load(Ordering::Relaxed),
        };
        (abc != ABC::default()).then_some(abc)
    }
    fn set(&self, g: u16, abc: &ABC) {
        let b = self.blocks[usize::from(g >> 8)].get_or_init(|| {
            Box::new(std::array::from_fn(|_| {
                std::array::from_fn(|_| AtomicI32::new(0))
            }))
        });
        let e = &b[usize::from(g & 0xff)];
        e[0].store(abc.abcA, Ordering::Relaxed);
        e[1].store(abc.abcB as i32, Ordering::Relaxed);
        e[2].store(abc.abcC, Ordering::Relaxed);
    }
}

/// The characters (or glyphs) one script cache has learned, as Wine's per-cache glyph and width
/// maps would hold them: the instance's maps outlive the cache, so without this a call with no
/// DC on a fresh cache would answer from what an earlier cache learned, where Wine and Windows
/// return E_PENDING (Wine's usp10 tests, test_ScriptPlace). 17 planes of 256 blocks of 256 bits,
/// made on first use.
struct Seen {
    planes: [OnceLock<Box<[SeenBlock]>>; 17],
}

/// 256 keys' bits, made on first use.
type SeenBlock = OnceLock<Box<[AtomicU64; 4]>>;

impl Seen {
    fn new() -> Self {
        Self {
            planes: std::array::from_fn(|_| OnceLock::new()),
        }
    }
    fn word(&self, k: u32, make: bool) -> Option<(&AtomicU64, u64)> {
        let p = self.planes.get((k >> 16) as usize)?;
        let p = if make {
            p.get_or_init(|| (0..256).map(|_| OnceLock::new()).collect())
        } else {
            p.get()?
        };
        let b = &p[((k & 0xffff) >> 8) as usize];
        let b = if make {
            b.get_or_init(|| Box::new(std::array::from_fn(|_| AtomicU64::new(0))))
        } else {
            b.get()?
        };
        Some((&b[((k & 0xff) >> 6) as usize], 1u64 << (k & 63)))
    }
    fn has(&self, k: u32) -> bool {
        self.word(k, false)
            .is_some_and(|(w, bit)| w.load(Ordering::Relaxed) & bit != 0)
    }
    fn add(&self, k: u32) {
        if let Some((w, bit)) = self.word(k, true)
            && w.load(Ordering::Relaxed) & bit == 0
        {
            w.fetch_or(bit, Ordering::Relaxed);
        }
    }
}

/// Wine's `ScriptCache`: per LOGFONT, shared and reference counted.
#[repr(C)]
pub struct ScriptCache {
    magic: u64,
    pub lf: LOGFONTW,
    pub tm: TEXTMETRICW,
    pub otm: Option<OutlineMetrics>,
    pub sfp: SCRIPT_FONTPROPERTIES,
    pub sfnt: bool,
    refcount: AtomicU32,
    /// The font instance's glyph/width caches and face, shared with every cache of the same
    /// LOGFONT and metrics, also across cache lifetimes ([`instance_for`]).
    inst: Arc<Instance>,
    pub user_script: AtomicU32,
    pub user_lang: AtomicU32,
    /// Wine's own cache for this font, made when a call on this cache goes to Wine (an
    /// unsupported script); freed with this one. Opaque to the core.
    pub wine_cache: AtomicUsize,
    /// What this cache has learned of the instance's glyph and width maps ([`Seen`]).
    glyphs_seen: Seen,
    widths_seen: Seen,
}

impl ScriptCache {
    /// The instance's glyph for `c` (0: unknown); with no DC only what this cache has learned.
    fn cached_glyph(&self, c: u32, dc: bool) -> u16 {
        let g = self.inst.glyphs.get(c);
        if g != 0 {
            if dc {
                self.glyphs_seen.add(c);
            } else if !self.glyphs_seen.has(c) {
                return 0;
            }
        }
        g
    }
    fn set_glyph(&self, c: u32, g: u16) -> u16 {
        self.glyphs_seen.add(c);
        self.inst.glyphs.set(c, g)
    }
    /// The instance's ABC widths of `glyph`; with no DC only what this cache has learned.
    fn cached_abc(&self, glyph: u16, dc: bool) -> Option<ABC> {
        let abc = self.inst.widths.get(glyph)?;
        if dc {
            self.widths_seen.add(u32::from(glyph));
        } else if !self.widths_seen.has(u32::from(glyph)) {
            return None;
        }
        Some(abc)
    }
    fn set_abc(&self, glyph: u16, abc: &ABC) {
        self.widths_seen.add(u32::from(glyph));
        self.inst.widths.set(glyph, abc);
    }
    /// What an analysis the shaping cache replays would have taught this cache had it run (its
    /// text's characters, mirrored ones included, and its glyphs' widths): a hit asks no map.
    pub(super) fn learn(&self, text: &[u16], glyphs: &[u16]) {
        for c in char::decode_utf16(text.iter().copied()) {
            let c = c.map_or_else(|e| u32::from(e.unpaired_surrogate()), u32::from);
            self.glyphs_seen.add(c);
            if let Ok(u) = u16::try_from(c) {
                self.glyphs_seen.add(u32::from(mirror_char(u)));
            }
        }
        for &g in glyphs {
            self.widths_seen.add(u32::from(g));
        }
    }

    /// The OpenType tables of the cache's face (Wine's load_ot_tables), loaded on first need
    /// through `dc` and shared process-wide.
    pub fn ot(&self, dc: Option<&dyn Dc>) -> Arc<OtFace> {
        if let Some(f) = self.inst.face.get() {
            return f.clone();
        }
        let f = match dc {
            Some(dc) => face_for_key(dc, &self.inst.face_key),
            None => Arc::new(OtFace::new(None, None, None, None)),
        };
        // a NULL-HDC call never stores the empty face: a later call with an HDC loads it
        if dc.is_some() {
            let _ = self.inst.face.set(f.clone());
        }
        f
    }

    fn pitch_family(&self) -> u8 {
        self.tm.tmPitchAndFamily
    }

    fn ctx<'a>(&'a self, dc: Option<&'a dyn Dc>, ot: &'a OtFace) -> FontCtx<'a> {
        FontCtx {
            dc,
            ot,
            otm: self.otm.as_ref(),
            lf: &self.lf,
            tm: &self.tm,
            sfp: &self.sfp,
            user_script: self.user_script.load(Ordering::Relaxed),
            user_lang: self.user_lang.load(Ordering::Relaxed),
        }
    }
}

/// What a script cache learns from GDI about one realised font, kept beyond the cache's life:
/// the edit controls make and free a cache per keystroke, and Wine then asks GDI again for every
/// glyph index and width (two system calls per character). Keyed by the LOGFONT and the text
/// metrics GDI reports for it (the realisation: size, weight, mapping); the outline metrics and
/// font properties are those of the first cache of the instance, as Wine's cache would have them.
struct Instance {
    lf: LOGFONTW,
    tm: TEXTMETRICW,
    /// The DC's mapping and world transform ([`Dc::transform_key`]).
    xform: [u32; 12],
    /// The face's identity: two fonts realised alike (a private font shadowing a system one)
    /// never share glyph indices.
    face_key: FaceKey,
    otm: Option<OutlineMetrics>,
    sfp: SCRIPT_FONTPROPERTIES,
    sfnt: bool,
    glyphs: GlyphMap,
    widths: WidthMap,
    face: OnceLock<Arc<OtFace>>,
    /// Left the instance list: the shaping cache and the incremental store drop
    /// what they hold of it and store nothing more for it, so they never keep more instances
    /// alive than the list's [`MAX_INSTANCES`] (an instance's maps and face are not budgeted).
    evicted: AtomicBool,
}

/// Instances kept (most recently used last); a few hundred fonts at most in practice.
const MAX_INSTANCES: usize = 128;

static INSTANCES: Mutex<Vec<Arc<Instance>>> = Mutex::new(Vec::new());

/// The instance for (lf, tm): an existing one, or a new one from GDI (Wine's init_script_cache
/// queries). None when GDI fails (Wine: E_INVALIDARG).
fn instance_for(dc: &dyn Dc, lf: &LOGFONTW, tm: &TEXTMETRICW) -> Option<Arc<Instance>> {
    let xform = dc.transform_key();
    let face_key = face_key(dc);
    let same =
        |x: &Instance| x.lf == *lf && x.tm == *tm && x.xform == xform && x.face_key == face_key;
    {
        let mut list = INSTANCES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(i) = list.iter().position(|x| same(x)) {
            let it = list.remove(i);
            list.push(it.clone());
            return Some(it);
        }
    }
    let mut inst = Instance {
        lf: *lf,
        tm: *tm,
        xform,
        sfnt: face_key.head_size != GDI_ERROR,
        face_key: face_key.clone(),
        otm: dc.outline_metrics(),
        sfp: SCRIPT_FONTPROPERTIES::default(),
        glyphs: GlyphMap::new(),
        widths: WidthMap::new(),
        face: OnceLock::new(),
        evicted: AtomicBool::new(false),
    };
    if !set_font_properties(dc, &mut inst) {
        return None;
    }
    let inst = Arc::new(inst);
    let mut list = INSTANCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(other) = list.iter().find(|x| same(x)) {
        return Some(other.clone());
    }
    let gone = (list.len() >= MAX_INSTANCES).then(|| {
        let g = list.remove(0);
        // before the caches are purged: a store that runs after the purge sees the flag
        g.evicted.store(true, Ordering::SeqCst);
        g
    });
    list.push(inst.clone());
    drop(list);
    if let Some(g) = gone {
        cache::forget_instance(&g);
    }
    Some(inst)
}

/// A script cache handle as apps hold it (`SCRIPT_CACHE`, a pointer).
pub type Handle = *const ScriptCache;

/// Is `h` (non-null, readable for 8 bytes) one of ours?
///
/// # Safety
/// `h` points to at least 8 readable bytes (ours or Wine's cache).
#[must_use]
pub unsafe fn is_ours(h: *const core::ffi::c_void) -> bool {
    // SAFETY: the caller's contract.
    !h.is_null() && unsafe { (h as *const u64).read_unaligned() } == CACHE_MAGIC
}

static CACHES: Mutex<Vec<Arc<ScriptCache>>> = Mutex::new(Vec::new());

fn caches() -> std::sync::MutexGuard<'static, Vec<Arc<ScriptCache>>> {
    CACHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Borrow the cache behind a handle (no reference count change).
///
/// # Safety
/// `h` came from [`init_cache`] and was not freed.
#[must_use]
pub unsafe fn cache_ref<'a>(h: Handle) -> &'a ScriptCache {
    // SAFETY: the caller's contract: a live handle.
    unsafe { &*h }
}

fn set_font_properties(dc: &dyn Dc, sc: &mut Instance) -> bool {
    sc.sfp.cBytes = size_of::<SCRIPT_FONTPROPERTIES>() as i32;
    if !sc.sfnt {
        sc.sfp.wgBlank = sc.tm.tmBreakChar;
        sc.sfp.wgDefault = sc.tm.tmDefaultChar;
        sc.sfp.wgInvalid = sc.sfp.wgBlank;
        sc.sfp.wgKashida = 0xFFFF;
        sc.sfp.iKashidaWidth = 0;
        return true;
    }
    let chars = [0x0020u16, 0x200B, 0xF71B, 0x0640];
    let mut gi = [0u16; 4];
    if !dc.glyph_indices(&chars, &mut gi, GGI_MARK_NONEXISTING_GLYPHS) {
        return false;
    }
    sc.sfp.wgBlank = if gi[0] != 0xFFFF { gi[0] } else { 0 };
    sc.sfp.wgDefault = 0;
    sc.sfp.wgInvalid = [gi[2], gi[1], gi[0]]
        .into_iter()
        .find(|&g| g != 0xFFFF)
        .unwrap_or(0);
    sc.sfp.wgKashida = gi[3];
    sc.sfp.iKashidaWidth = 0;
    true
}

/// Wine's init_script_cache: `*psc` stays when set; else the cache of the HDC's LOGFONT (shared,
/// counted) or a new one.
pub fn init_cache(dc: Option<&dyn Dc>, psc: Option<&mut Handle>) -> HRESULT {
    let Some(psc) = psc else { return E_INVALIDARG };
    if !psc.is_null() {
        return S_OK;
    }
    let Some(dc) = dc else { return E_PENDING };
    let Some(mut lf) = dc.logfont() else {
        return E_INVALIDARG;
    };
    let n = lf.lfFaceName.iter().position(|&c| c == 0).unwrap_or(32);
    lf.lfFaceName[n..].fill(0);
    {
        let list = caches();
        if let Some(sc) = list.iter().find(|sc| sc.lf == lf) {
            sc.refcount.fetch_add(1, Ordering::Relaxed);
            *psc = Arc::as_ptr(sc);
            return S_OK;
        }
    }
    let Some(tm) = dc.text_metrics() else {
        return E_INVALIDARG;
    };
    let Some(inst) = instance_for(dc, &lf, &tm) else {
        return E_INVALIDARG;
    };
    let sc = ScriptCache {
        magic: CACHE_MAGIC,
        lf,
        tm,
        otm: inst.otm,
        sfp: inst.sfp,
        sfnt: inst.sfnt,
        refcount: AtomicU32::new(1),
        inst,
        user_script: AtomicU32::new(0),
        user_lang: AtomicU32::new(0),
        wine_cache: AtomicUsize::new(0),
        glyphs_seen: Seen::new(),
        widths_seen: Seen::new(),
    };
    let mut list = caches();
    // another thread may have made the cache meanwhile: share theirs (Wine does the same)
    if let Some(other) = list.iter().find(|o| o.lf == lf) {
        other.refcount.fetch_add(1, Ordering::Relaxed);
        *psc = Arc::as_ptr(other);
        return S_OK;
    }
    let sc = Arc::new(sc);
    *psc = Arc::as_ptr(&sc);
    list.push(sc);
    S_OK
}

/// ScriptFreeCache for one of ours. Returns Wine's inner cache when this was the last reference
/// and one was made (the face frees it with Wine's ScriptFreeCache).
///
/// # Safety
/// `*psc` is null or a live handle of ours.
pub unsafe fn free_cache(psc: Option<&mut Handle>) -> (HRESULT, usize) {
    let Some(psc) = psc else { return (S_OK, 0) };
    if psc.is_null() {
        return (S_OK, 0);
    }
    let h = *psc;
    *psc = core::ptr::null();
    let mut list = caches();
    // SAFETY: a live handle (caller's contract), kept alive by the list entry.
    let sc = unsafe { &*h };
    if sc.refcount.fetch_sub(1, Ordering::Relaxed) > 1 {
        return (S_OK, 0);
    }
    let wine = sc.wine_cache.swap(0, Ordering::Relaxed);
    list.retain(|o| Arc::as_ptr(o) != h);
    (S_OK, wine)
}

// ------------------------------------------------------------------ font faces (process-wide)

/// Identity of a font face as seen through GetFontData: the `head` table and the sizes of the
/// tables the core reads. Same identity -> same tables, so the compiled face is shared.
#[derive(Clone, PartialEq, Eq, Hash)]
struct FaceKey {
    head: Vec<u8>,
    head_size: u32,
    sizes: [u32; 4],
}

const OT_TABLES: [&[u8; 4]; 4] = [b"GSUB", b"GPOS", b"GDEF", b"cmap"];

/// Compiled faces kept (least recently used dropped first).
const MAX_FACES: usize = 64;

fn read_table(dc: &dyn Dc, tag: u32, size: u32) -> Option<Vec<u8>> {
    if size == GDI_ERROR || size == 0 {
        return None;
    }
    let mut v = vec![0u8; size as usize];
    (dc.font_data(tag, 0, Some(&mut v)) == size).then_some(v)
}

/// The identity of the font selected into `dc`.
fn face_key(dc: &dyn Dc) -> FaceKey {
    let sizes = OT_TABLES.map(|t| dc.font_data(ms_tag(t), 0, None));
    let head_size = dc.font_data(ms_tag(b"head"), 0, None);
    let head = read_table(dc, ms_tag(b"head"), head_size).unwrap_or_default();
    FaceKey {
        head,
        head_size,
        sizes,
    }
}

/// Process-wide compiled faces by identity, each with its last use (a tick).
struct Faces {
    map: std::collections::HashMap<FaceKey, (Arc<OtFace>, u64)>,
    tick: u64,
}

fn faces() -> std::sync::MutexGuard<'static, Faces> {
    static FACES: OnceLock<Mutex<Faces>> = OnceLock::new();
    FACES
        .get_or_init(|| {
            Mutex::new(Faces {
                map: std::collections::HashMap::new(),
                tick: 0,
            })
        })
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The compiled OpenType face of the font selected into `dc` (shared process-wide by identity).
pub fn face_for(dc: &dyn Dc) -> Arc<OtFace> {
    face_for_key(dc, &face_key(dc))
}

fn face_for_key(dc: &dyn Dc, key: &FaceKey) -> Arc<OtFace> {
    let keyed = !key.head.is_empty();
    let lookup = |f: &mut Faces| {
        f.tick += 1;
        let t = f.tick;
        f.map.get_mut(key).map(|e| {
            e.1 = t;
            e.0.clone()
        })
    };
    if keyed && let Some(f) = lookup(&mut faces()) {
        return f;
    }
    let [gsub, gpos, gdef, cmap] =
        std::array::from_fn(|i| read_table(dc, ms_tag(OT_TABLES[i]), key.sizes[i]));
    let face = Arc::new(OtFace::new(gsub, gpos, gdef, cmap));
    if keyed {
        let mut f = faces();
        if let Some(other) = lookup(&mut f) {
            return other;
        }
        if f.map.len() >= MAX_FACES
            && let Some(old) = f
                .map
                .iter()
                .min_by_key(|(_, e)| e.1)
                .map(|(k, _)| k.clone())
        {
            f.map.remove(&old);
        }
        let t = f.tick;
        f.map.insert(key.clone(), (face.clone(), t));
    }
    face
}

#[cfg(test)]
fn faces_len() -> usize {
    faces().map.len()
}

// ------------------------------------------------------------------ character helpers

fn decode_surrogate_pair(s: &[u16], i: usize) -> u32 {
    if i + 1 < s.len() && (0xd800..0xdc00).contains(&s[i]) && (0xdc00..0xe000).contains(&s[i + 1]) {
        0x10000 + ((u32::from(s[i]) - 0xd800) << 10) + (u32::from(s[i + 1]) - 0xdc00)
    } else {
        0
    }
}

fn mirror_char(c: u16) -> u16 {
    crate::bidi::mirror_char(c)
}

/// Does `script` take the Rust path for shaping/placing (else the call goes to Wine)?
#[must_use]
pub fn script_supported(e: u16) -> bool {
    usize::from(e) < script::SCRIPT_COUNT && shape::script_supported(e)
}

// ------------------------------------------------------------------ exhaustion

/// Exhaustion bits after which a call's result is not Wine's and the face declines the call to
/// Wine: the operation budget (after one grown retry), a table's compile allowance, a full glyph
/// buffer, an unusable shaping result. The step bounds ([`crate::ot::EXHAUSTED_STEPS`]: a lookup
/// recursing past 32 levels, a feature re-applied 4096 times) are where Wine never finishes
/// (stack overflow, endless loop): those calls keep the bounded Rust result and are traced.
pub const EXHAUSTED_DECLINE: u8 = crate::ot::EXHAUSTED_OPS
    | crate::ot::EXHAUSTED_COMPILE
    | crate::ot::EXHAUSTED_BUFFER
    | crate::ot::EXHAUSTED_UNSHAPED;

/// Whether a call with exhaustion bits `x` declines to Wine: a bit of [`EXHAUSTED_DECLINE`] and
/// no step bound (with [`crate::ot::EXHAUSTED_STEPS`] Wine would never finish, so the bounded
/// Rust result is served whatever else ran out).
#[must_use]
pub const fn declines(x: u8) -> bool {
    x & EXHAUSTED_DECLINE != 0 && x & crate::ot::EXHAUSTED_STEPS == 0
}

/// Runs one API call under watch: exhaustion bits cleared, `run` run; when the operation
/// budget ran out (and no step bound was hit: then Wine would not finish either) `discard`
/// drops the result and `run` runs again with an 8 times larger budget
/// ([`crate::ot::grown_ops`]). Returns the result and the bits of the last run: the caller
/// declines to Wine when [`declines`] says so.
pub fn watched<R>(mut run: impl FnMut() -> R, discard: impl FnOnce(R)) -> (R, u8) {
    let _ = crate::ot::take_exhausted();
    let r = run();
    let x = crate::ot::take_exhausted();
    if x & crate::ot::EXHAUSTED_OPS == 0 || x & crate::ot::EXHAUSTED_STEPS != 0 {
        return (r, x);
    }
    discard(r);
    let r = crate::ot::grown_ops(&mut run);
    (r, crate::ot::take_exhausted())
}

/// Where `VMMATE_TEXT_TRACE` sends traces: unset or empty: nowhere; `1`: stderr; else a file
/// (appended).
fn trace_target() -> Option<&'static str> {
    static T: OnceLock<Option<String>> = OnceLock::new();
    T.get_or_init(|| {
        std::env::var("VMMATE_TEXT_TRACE")
            .ok()
            .filter(|v| !v.is_empty())
    })
    .as_deref()
}

/// Whether exhaustion traces are on (`VMMATE_TEXT_TRACE`).
pub fn trace_on() -> bool {
    trace_target().is_some()
}

/// One trace line for a call that hit an exhaustion bound: the export, what ran out, whether
/// it went to Wine, the script and the DC's font.
pub fn trace_exhausted(
    export: &str,
    bits: u8,
    declined: bool,
    script_id: Option<u16>,
    dc: Option<&dyn Dc>,
) {
    let Some(t) = trace_target() else { return };
    let face = dc
        .and_then(Dc::logfont)
        .map(|lf| {
            let n = lf
                .lfFaceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(lf.lfFaceName.len());
            String::from_utf16_lossy(&lf.lfFaceName[..n])
        })
        .unwrap_or_default();
    let script = script_id.map_or_else(
        || "-".to_string(),
        |e| {
            let tag = if usize::from(e) < script::SCRIPT_COUNT {
                script::info(e).tag.to_le_bytes()
            } else {
                *b"????"
            };
            format!("{e}({})", String::from_utf8_lossy(&tag).trim_end())
        },
    );
    let line = format!(
        "vmmate-text: {export} exhausted={} {} script={script} font=\"{}\"\n",
        crate::ot::exhausted_names(bits),
        if declined {
            "declined-to-wine"
        } else {
            "served-bounded"
        },
        trace_escape(&face),
    );
    trace_write(t, &line);
}

/// One trace line for a shaping cache hit that differs from a fresh analysis
/// (`VMMATE_TEXT_CACHE=verify`): the text's length and the DC's font.
pub fn trace_cache_mismatch(n_chars: usize, flags: u32, dc: Option<&dyn Dc>) {
    let Some(t) = trace_target() else { return };
    let face = dc
        .and_then(Dc::logfont)
        .map(|lf| {
            let n = lf.lfFaceName.iter().position(|&c| c == 0).unwrap_or(32);
            String::from_utf16_lossy(&lf.lfFaceName[..n])
        })
        .unwrap_or_default();
    let line = format!(
        "vmmate-text: ScriptStringAnalyse cache-mismatch chars={n_chars} flags={flags:#x} font=\"{}\"\n",
        trace_escape(&face)
    );
    trace_write(t, &line);
}

/// Writes one line to the trace target (if any).
pub(crate) fn trace_line(line: &str) {
    if let Some(t) = trace_target() {
        trace_write(t, line);
    }
}

fn trace_write(t: &str, line: &str) {
    if t == "1" {
        eprint!("{line}");
    } else if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(t)
    {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}

/// A font name for a one-line trace inside double quotes: `"` and `\` escaped, control characters
/// (newlines included) and line separators as `\u{..}`, so a hostile face name cannot forge or split trace lines.
fn trace_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                use std::fmt::Write as _;
                let _ = write!(o, "\\u{{{:x}}}", u32::from(c));
            }
            c => o.push(c),
        }
    }
    o
}

// ------------------------------------------------------------------ ScriptGetCMap / glyph widths

/// ScriptGetCMap on an initialised cache.
pub fn get_cmap(
    dc: Option<&dyn Dc>,
    sc: &ScriptCache,
    chars: &[u16],
    flags: u32,
    out: &mut [u16],
) -> HRESULT {
    let mut hr = S_OK;
    for (i, &c) in chars.iter().enumerate() {
        let inc = if flags == SGCM_RTL { mirror_char(c) } else { c };
        out[i] = sc.cached_glyph(u32::from(inc), dc.is_some());
        if out[i] == 0 {
            let Some(dc) = dc else { return E_PENDING };
            let mut g = [0u16];
            if !dc.glyph_indices(&[inc], &mut g, GGI_MARK_NONEXISTING_GLYPHS) {
                return S_FALSE;
            }
            if g[0] == 0xffff {
                hr = S_FALSE;
                g[0] = 0;
            }
            out[i] = sc.set_glyph(u32::from(inc), g[0]);
        }
    }
    hr
}

/// Wine's cached glyph width lookup (ScriptGetGlyphABCWidth / ScriptPlaceOpenType's inner part).
fn glyph_abc(dc: Option<&dyn Dc>, sc: &ScriptCache, glyph: u16) -> Result<ABC, HRESULT> {
    if let Some(abc) = sc.cached_abc(glyph, dc.is_some()) {
        return Ok(abc);
    }
    let Some(dc) = dc else { return Err(E_PENDING) };
    let mut abc = ABC::default();
    if sc.pitch_family() & TMPF_TRUETYPE != 0 {
        let mut a = [ABC::default()];
        if !dc.char_abc_widths_i(&[glyph], &mut a) {
            return Err(S_FALSE);
        }
        abc = a[0];
    } else {
        let mut w = [0i32];
        if !dc.char_width_i(&[glyph], &mut w) {
            return Err(S_FALSE);
        }
        abc.abcB = w[0] as u32;
    }
    sc.set_abc(glyph, &abc);
    Ok(abc)
}

/// ScriptGetGlyphABCWidth on an initialised cache.
pub fn get_glyph_abc_width(
    dc: Option<&dyn Dc>,
    sc: &ScriptCache,
    glyph: u16,
    abc: &mut ABC,
) -> HRESULT {
    match glyph_abc(dc, sc, glyph) {
        Ok(a) => {
            *abc = a;
            S_OK
        }
        Err(hr) => hr,
    }
}

// ------------------------------------------------------------------ ScriptShapeOpenType

/// ScriptShapeOpenType after the argument checks and init_script_cache (the caller declines to
/// Wine first when the script is not [`script_supported`]). Buffers have the caller's sizes:
/// `log_clust`/`char_props` `chars.len()`, `glyphs`/`glyph_props` `max_glyphs`.
pub fn shape_open_type(
    dc: Option<&dyn Dc>,
    sc: &ScriptCache,
    sa: Option<&mut SCRIPT_ANALYSIS>,
    tag_script: u32,
    tag_lang: u32,
    chars: &[u16],
    max_glyphs: i32,
    log_clust: &mut [u16],
    char_props: &mut [SCRIPT_CHARPROP],
    glyphs: &mut [u16],
    glyph_props: &mut [SCRIPT_GLYPHPROP],
    n_glyphs: &mut i32,
) -> HRESULT {
    let n = chars.len();
    let rtl = sa
        .as_ref()
        .is_some_and(|a| a.fLogicalOrder() == 0 && a.fRTL() != 0);
    *n_glyphs = n as i32;
    sc.user_script.store(tag_script, Ordering::Relaxed);
    sc.user_lang.store(tag_lang, Ordering::Relaxed);
    for i in 0..n {
        let idx = if rtl { n - 1 - i } else { i };
        let mut sva = SCRIPT_VISATTR(0);
        sva.set_uJustification(if chars[idx] == u16::from(b' ') {
            SCRIPT_JUSTIFY_BLANK
        } else {
            SCRIPT_JUSTIFY_CHARACTER
        });
        sva.set_fClusterStart(1);
        glyph_props[i].sva = sva;
        char_props[i] = SCRIPT_CHARPROP(0);
        log_clust[i] = idx as u16;
    }
    match sa {
        Some(sa) if sa.fNoGlyphIndex() == 0 && sc.sfnt => {
            let _ops = crate::ot::ops_scope(n);
            // a substitution refused for a full buffer becomes E_OUTOFMEMORY here (native's
            // answer for a run that does not fit), not a decline: the bit is this call's own
            let outer = crate::ot::peek_exhausted();
            crate::ot::set_exhausted(outer & !crate::ot::EXHAUSTED_BUFFER);
            let ot = sc.ot(dc);
            let ctx = sc.ctx(dc, &ot);
            let hr = shape::check_required_features(&ctx, sa);
            if hr != S_OK {
                return hr;
            }
            // Shaping can grow the run past cMaxGlyphs (Thai SARA AM: ccmp 1 -> 2): shape into a
            // buffer with headroom, then fail like native with E_OUTOFMEMORY when the result does
            // not fit the caller's (Wine writes past it). Lookups never grow past `work`.
            let max = usize::try_from(max_glyphs).unwrap_or(0).min(glyphs.len());
            let cap = (3 * n + 16).max(max);
            let mut stack = [0u16; 512];
            let mut heap = Vec::new();
            let work: &mut [u16] = if cap <= stack.len() {
                &mut stack[..cap]
            } else {
                heap.resize(cap, 0);
                &mut heap
            };
            let mut r_chars = vec![0u16; n];
            let mut g = 0usize;
            let mut cluster = 0;
            for i in 0..n {
                let idx = if rtl { n - 1 - i } else { i };
                if cluster == 0 {
                    let mut ch = decode_surrogate_pair(chars, idx);
                    if ch == 0 {
                        ch = u32::from(if sa.fRTL() != 0 {
                            mirror_char(chars[idx])
                        } else {
                            chars[idx]
                        });
                        r_chars[i] = ch as u16;
                    } else {
                        r_chars[i] = chars[idx];
                        if i + 1 < n {
                            r_chars[i + 1] = chars[if rtl { idx - 1 } else { idx + 1 }];
                        }
                        cluster = 1;
                    }
                    work[g] = sc.cached_glyph(ch, dc.is_some());
                    if work[g] == 0 {
                        if dc.is_none() {
                            return E_PENDING;
                        }
                        let (r, glyph) = shape::cmap_glyph_index(&ctx, ch, 0);
                        if r == GDI_ERROR {
                            return S_FALSE;
                        }
                        work[g] = sc.set_glyph(ch, glyph);
                    }
                    g += 1;
                } else {
                    cluster -= 1;
                    log_clust[idx] = if rtl {
                        log_clust[idx + 1]
                    } else {
                        log_clust[idx - 1]
                    };
                    if rtl {
                        for c in &mut log_clust[..idx] {
                            *c = c.wrapping_sub(1);
                        }
                    } else {
                        for c in &mut log_clust[idx + 1..n] {
                            *c = c.wrapping_sub(1);
                        }
                    }
                }
            }
            *n_glyphs = g as i32;
            shape::contextual_shaping(
                &ctx,
                sa,
                &mut r_chars,
                work,
                n_glyphs,
                max_glyphs,
                log_clust,
            );
            shape::apply_default_features(
                &ctx, sa, work, n_glyphs, max_glyphs, n as i32, log_clust,
            );
            let now = crate::ot::peek_exhausted();
            let refused = now & crate::ot::EXHAUSTED_BUFFER != 0;
            crate::ot::set_exhausted(
                (now & !crate::ot::EXHAUSTED_BUFFER) | (outer & crate::ot::EXHAUSTED_BUFFER),
            );
            let mut ng = usize::try_from(*n_glyphs).unwrap_or(0).min(work.len());
            // a hostile font can delete every glyph (or leave log_clust past the run): keep one
            // .notdef and every log_clust entry on a glyph the caller gets (valid fonts: no-op)
            if ng == 0 && n > 0 {
                work[0] = 0;
                ng = 1;
            }
            if ng > 0 {
                let last = sat_u16(ng - 1);
                for c in &mut log_clust[..n] {
                    *c = (*c).min(last);
                }
            }
            if refused || ng > max || ng > glyph_props.len() {
                let max = max.min(ng);
                glyphs[..max].copy_from_slice(&work[..max]);
                *n_glyphs = max as i32;
                // log_clust indexes `work`; keep it inside what the caller got
                let last = sat_u16(max.saturating_sub(1));
                for c in &mut log_clust[..n] {
                    *c = (*c).min(last);
                }
                return E_OUTOFMEMORY;
            }
            *n_glyphs = ng as i32;
            glyphs[..ng].copy_from_slice(&work[..ng]);
            shape::char_glyph_prop(
                &ctx,
                sa,
                chars,
                &glyphs[..ng],
                log_clust,
                char_props,
                &mut glyph_props[..ng],
            );
            for i in 0..n {
                if matches!(chars[i], 0x0009 | ZWSP | ZWNJ | ZWJ) {
                    let gi = usize::from(log_clust[i]);
                    if gi < ng {
                        glyphs[gi] = sc.sfp.wgBlank;
                        glyph_props[gi].sva.set_fZeroWidth(1);
                    }
                }
            }
        }
        sa => {
            for i in 0..n {
                let idx = if rtl { n - 1 - i } else { i };
                glyphs[i] = chars[idx];
                let Some(sa) = sa.as_deref() else { continue };
                let c = chars[idx];
                if sa.fNoGlyphIndex() != 0 {
                    if matches!(c, ZWSP | ZWNJ | ZWJ) {
                        glyphs[i] = 0x20;
                        glyph_props[i].sva.set_fZeroWidth(1);
                    }
                } else if (sa.eScript() == script::SCRIPT_CONTROL || matches!(c, ZWSP | ZWNJ | ZWJ))
                    && (matches!(c, 0x0009 | 0x000A | 0x000D) || c >= 0x001C)
                {
                    glyphs[i] = sc.sfp.wgBlank;
                    glyph_props[i].sva.set_fZeroWidth(1);
                }
            }
        }
    }
    S_OK
}

// ------------------------------------------------------------------ ScriptPlaceOpenType

/// ScriptPlaceOpenType after its argument checks and init_script_cache (pGoffset present).
pub fn place_open_type(
    dc: Option<&dyn TextDc>,
    sc: &ScriptCache,
    sa: &SCRIPT_ANALYSIS,
    tag_script: u32,
    tag_lang: u32,
    glyphs: &[u16],
    glyph_props: &[SCRIPT_GLYPHPROP],
    mut advances: Option<&mut [i32]>,
    goffsets: &mut [GOFFSET],
    mut abc_out: Option<&mut ABC>,
) -> HRESULT {
    let ddc: Option<&dyn Dc> = dc.map(|d| d as &dyn Dc);
    let _ops = crate::ot::ops_scope(glyphs.len());
    sc.user_script.store(tag_script, Ordering::Relaxed);
    sc.user_lang.store(tag_lang, Ordering::Relaxed);
    if let Some(a) = abc_out.as_deref_mut() {
        *a = ABC::default();
    }
    let hr = place_base(
        dc,
        sc,
        sa,
        glyphs,
        glyph_props,
        advances.as_deref_mut(),
        goffsets,
        abc_out,
    );
    if hr != S_OK {
        return hr;
    }
    // Wine's SHAPE_ApplyOpenTypePositions: GPOS needs the table and outline metrics; it writes
    // the advances in place (a NULL piAdvance reaches it only with no GPOS work to do in practice)
    if let Some(adv) = advances {
        let ot = sc.ot(ddc);
        if ot.has_gpos() && sc.otm.is_some() {
            shape::apply_positions(&sc.ctx(ddc, &ot), sa, glyphs, adv, goffsets);
        }
    }
    S_OK
}

/// ScriptPlaceOpenType's per-glyph part (before GPOS): every glyph's ABC width, summed into
/// `abc_out` (wrapping, as Wine); offsets zeroed. Glyph by glyph, so a slice of a run gives the
/// same values as the whole run there (used to splice edited runs).
#[allow(clippy::too_many_arguments, reason = "Wine's call shape")]
pub(crate) fn place_base(
    dc: Option<&dyn TextDc>,
    sc: &ScriptCache,
    sa: &SCRIPT_ANALYSIS,
    glyphs: &[u16],
    glyph_props: &[SCRIPT_GLYPHPROP],
    mut advances: Option<&mut [i32]>,
    goffsets: &mut [GOFFSET],
    mut abc_out: Option<&mut ABC>,
) -> HRESULT {
    let ddc: Option<&dyn Dc> = dc.map(|d| d as &dyn Dc);
    for i in 0..glyphs.len() {
        goffsets[i] = GOFFSET::default();
        if glyph_props[i].sva.fZeroWidth() != 0 {
            if let Some(adv) = advances.as_deref_mut() {
                adv[i] = 0;
            }
            continue;
        }
        let (hr, glyph) = if sa.fNoGlyphIndex() != 0 {
            let mut g = [0u16];
            let hr = get_cmap(ddc, sc, &glyphs[i..=i], 0, &mut g);
            if hr < 0 {
                return hr;
            }
            (hr, g[0])
        } else {
            (S_OK, glyphs[i])
        };
        let abc = if hr == S_FALSE {
            let Some(dc) = dc else { return E_PENDING };
            if sc.pitch_family() & TMPF_TRUETYPE != 0 {
                let mut a = ABC::default();
                if !dc.char_abc_width_w(u32::from(glyphs[i]), &mut a) {
                    return S_FALSE;
                }
                a
            } else {
                let Some(w) = dc.char_width32_w(u32::from(glyphs[i])) else {
                    return S_FALSE;
                };
                ABC {
                    abcA: 0,
                    abcB: w as u32,
                    abcC: 0,
                }
            }
        } else {
            match glyph_abc(ddc, sc, glyph) {
                Ok(a) => a,
                Err(hr) => return hr,
            }
        };
        if let Some(a) = abc_out.as_deref_mut() {
            a.abcA = a.abcA.wrapping_add(abc.abcA);
            a.abcB = a.abcB.wrapping_add(abc.abcB);
            a.abcC = a.abcC.wrapping_add(abc.abcC);
        }
        if let Some(adv) = advances.as_deref_mut() {
            adv[i] = abc
                .abcA
                .wrapping_add(abc.abcB as i32)
                .wrapping_add(abc.abcC);
        }
    }
    S_OK
}

// ------------------------------------------------------------------ ScriptTextOut

/// ScriptTextOut after its argument checks and init_script_cache.
pub fn text_out(
    dc: &dyn TextDc,
    sc: Option<&ScriptCache>,
    mut x: i32,
    mut y: i32,
    options: u32,
    rect: Option<&RECT>,
    sa: &SCRIPT_ANALYSIS,
    glyphs: &[u16],
    advances: &[i32],
    goffsets: Option<&[GOFFSET]>,
) -> HRESULT {
    let n = glyphs.len();
    let mut opts = (options & (ETO_CLIPPED | ETO_OPAQUE)) | ETO_IGNORELANGUAGE;
    if sa.fNoGlyphIndex() == 0 && sc.is_some_and(|s| s.sfnt) {
        opts |= ETO_GLYPH_INDEX;
    }
    opts |= ETO_PDY;
    let mut dx = vec![0i32; n * 2];
    let reversed = sa.fRTL() != 0 && sa.fLogicalOrder() != 0;
    let rev: Vec<u16>;
    let (out, dir) = if reversed {
        rev = glyphs.iter().rev().copied().collect();
        (&rev[..], -1)
    } else {
        (glyphs, 1)
    };
    for i in 0..n {
        let o = if dir > 0 { i } else { n - 1 - i };
        dx[i * 2] = advances[o];
        dx[i * 2 + 1] = 0;
        if let Some(go) = goffsets {
            if i == 0 {
                x = x.wrapping_add(go[o].du.wrapping_mul(dir));
                y = y.wrapping_add(go[o].dv);
            } else {
                dx[(i - 1) * 2] = dx[(i - 1) * 2].wrapping_add(go[o].du.wrapping_mul(dir));
                dx[(i - 1) * 2 + 1] = dx[(i - 1) * 2 + 1].wrapping_add(go[o].dv);
            }
            dx[i * 2] = dx[i * 2].wrapping_sub(go[o].du.wrapping_mul(dir));
            dx[i * 2 + 1] = dx[i * 2 + 1].wrapping_sub(go[o].dv);
        }
    }
    if dc.ext_text_out(x, y, opts, rect, out, Some(&dx)) {
        S_OK
    } else {
        S_FALSE
    }
}

// ------------------------------------------------------------------ caret and widths

fn find_glyph_in_log_clust(lc: &[u16], target: u16) -> i32 {
    // Wine: bsearch over an ascending or descending array, then back to the first equal entry
    let n = lc.len();
    let asc = lc[0] < lc[n - 1];
    let (mut min, mut max) = (0isize, n as isize - 1);
    let mut found = None;
    while min <= max {
        let cur = min + (max - min) / 2;
        let v = lc[cur as usize];
        let mut rc = target.cmp(&v) as i32;
        if !asc {
            rc = -rc;
        }
        if rc == 0 {
            found = Some(cur as usize);
            break;
        }
        if rc < 0 {
            max = cur - 1;
        } else {
            min = cur + 1;
        }
    }
    let Some(p) = found else { return -1 };
    let mut k = p as isize - 1;
    while k >= 0 && lc[k as usize] == target {
        k -= 1;
    }
    (k + 1) as i32
}

/// A glyph or character index as a log_clust WORD: indices past 65535 saturate (a
/// plain `as u16` wrapped them to small indices, so a clamp could move entries backwards).
#[inline]
pub(crate) fn sat_u16(v: usize) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

fn does_glyph_start_cluster(sva: &[SCRIPT_VISATTR], lc: &[u16], glyph: i32) -> bool {
    sva[glyph as usize].fClusterStart() != 0 || find_glyph_in_log_clust(lc, glyph as u16) >= 0
}

fn get_cluster_size(lc: &[u16], item: i32, dir: i32, cluster: Option<&mut i32>) -> (i32, i32) {
    let n = lc.len() as i32;
    let clust = lc[item as usize];
    let mut size = 1;
    let mut cl = cluster;
    let mut check = item + dir;
    while check < n && check >= 0 {
        if lc[check as usize] == clust {
            size += 1;
            if let Some(c) = cl.as_deref_mut()
                && *c == -1
            {
                *c = item;
            }
        } else {
            break;
        }
        check += dir;
    }
    (size, check)
}

fn get_glyph_cluster_advance(
    adv: &[i32],
    sva: &[SCRIPT_VISATTR],
    lc: &[u16],
    n_glyphs: i32,
    glyph: i32,
    dir: i32,
) -> i32 {
    glyph_cluster_advance_by(adv, sva.len(), lc, n_glyphs, glyph, dir, |g| {
        does_glyph_start_cluster(sva, lc, g)
    })
}

/// Wine's get_glyph_cluster_advance with `starts(g)` answering does_glyph_start_cluster (the plain
/// function, or a table of its answers: [`CaretTable`]).
#[inline]
fn glyph_cluster_advance_by(
    adv: &[i32],
    sva_len: usize,
    lc: &[u16],
    n_glyphs: i32,
    glyph: i32,
    dir: i32,
    starts: impl Fn(i32) -> bool,
) -> i32 {
    let n = lc.len();
    let n_glyphs = n_glyphs.min(adv.len().min(sva_len) as i32);
    if n == 0 || glyph < 0 || glyph >= n_glyphs {
        return 0;
    }
    let mut advance = adv[glyph as usize];
    let max = i32::from(lc[0].max(lc[n - 1]));
    if glyph > max {
        return advance;
    }
    let mut g = glyph + dir;
    while g < n_glyphs && g >= 0 {
        if starts(g) || g > max {
            break;
        }
        advance = advance.wrapping_add(adv[g as usize]);
        g += dir;
    }
    advance
}

/// ScriptCPtoX.
pub fn cp_to_x(
    icp: i32,
    trailing: bool,
    n_chars: i32,
    n_glyphs: i32,
    lc: &[u16],
    sva: &[SCRIPT_VISATTR],
    adv: &[i32],
    sa: &SCRIPT_ANALYSIS,
) -> i32 {
    let lc = &lc[..n_chars.max(0) as usize];
    let icp = if trailing { icp.wrapping_add(1) } else { icp };
    let (pos, max_pos) = cp_walk(icp, n_chars, n_glyphs, lc, sva, adv, sa, None, |g| {
        does_glyph_start_cluster(sva, lc, g)
    });
    cp_finish(pos, max_pos)
}

/// Wine's ScriptCPtoX loop over the first `icp` characters (`icp` already moved by `trailing`):
/// (pos, max_pos). With `record`, pushes `pos` after every turn (for [`CaretTable`]): the
/// loop's state never depends on `icp`, so the answer for any `icp` is the value after `icp`
/// turns, bit for bit.
#[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
fn cp_walk(
    icp: i32,
    n_chars: i32,
    n_glyphs: i32,
    lc: &[u16],
    sva: &[SCRIPT_VISATTR],
    adv: &[i32],
    sa: &SCRIPT_ANALYSIS,
    mut record: Option<&mut Vec<f32>>,
    starts: impl Fn(i32) -> bool + Copy,
) -> (f32, i32) {
    let rtl = sa.fRTL() != 0 && sa.fLogicalOrder() == 0;
    let caret = script::info(sa.eScript()).props.fNeedsCaretInfo();
    let gca = |g: i32| glyph_cluster_advance_by(adv, sva.len(), lc, n_glyphs, g, 1, starts);
    let mut max_pos = 0i32;
    if rtl {
        let max_clust = lc[0];
        for item in (0..=i32::from(max_clust)).rev() {
            max_pos = max_pos.wrapping_add(adv[item as usize]);
        }
    }
    let mut pos: f32 = 0.0;
    let mut special = -1;
    let mut cluster = -1;
    let mut clust_size = 1;
    let mut special_size: f32 = 0.0;
    let mut item = 0;
    while item < icp && item < n_chars {
        if special == -1 && (cluster == -1 || cluster + clust_size <= item) {
            let clust = i32::from(lc[item as usize]);
            cluster = -1;
            let (size, check) = get_cluster_size(lc, item, 1, Some(&mut cluster));
            clust_size = size;
            let advance = gca(clust);
            if check >= n_chars && max_pos == 0 {
                for g in clust..n_glyphs {
                    special_size += gca(g) as f32;
                }
                special = item;
                special_size /= (n_chars - item) as f32;
                pos += special_size;
            } else if caret {
                clust_size -= 1;
                if clust_size == 0 {
                    pos += advance as f32;
                }
            } else {
                pos += advance as f32 / clust_size as f32;
            }
        } else if special != -1 {
            pos += special_size;
        } else {
            let a = gca(i32::from(lc[cluster as usize]));
            if caret {
                clust_size -= 1;
                if clust_size == 0 {
                    pos += a as f32;
                }
            } else {
                pos += a as f32 / clust_size as f32;
            }
        }
        item += 1;
        if let Some(r) = record.as_deref_mut() {
            r.push(pos);
        }
    }
    (pos, max_pos)
}

fn cp_finish(mut pos: f32, max_pos: i32) -> i32 {
    if max_pos > 0 {
        pos = max_pos as f32 - pos;
        if pos < 0.0 {
            pos = 0.0;
        }
    }
    pos as i32
}

/// Caret tables carried across a splice (tests, trace).
pub static CARETS_CARRIED: AtomicU64 = AtomicU64::new(0);

/// Items at least this long get a [`CaretTable`] on their first ScriptStringCPtoX: below it
/// Wine's loop is cheaper than building the table.
pub(crate) const CARET_TABLE_MIN: i32 = 24;
/// ... and after this many plain answers on one copy of the analysis.
const CARET_TABLE_AFTER: u8 = 4;

/// One item's ScriptCPtoX answers for every character position: edit controls ask
/// ScriptStringCPtoX once per character on every paint, and Wine's loop starts from the first
/// character each time (quadratic per paint, with a bsearch per glyph inside). Built once per
/// item by running that loop to the end with does_glyph_start_cluster's answers memoised.
#[derive(Clone)]
pub struct CaretTable {
    /// `pos[k]`: the loop's `pos` after k characters (`pos[0]` = 0).
    pos: Vec<f32>,
    max_pos: i32,
    /// The item is LTR with identity clusters and one glyph per character,
    /// so the loop adds `advances[k] as f32` at step k, and every advance and every `pos` is an
    /// integer below [`EXACT`] in magnitude, so each sum is exact: `pos[k]` is the integer sum
    /// of the first k advances. Such a table can be carried across a splice ([`CaretTable::carried`]).
    linear: bool,
    /// The largest `|pos[k]|` (when `linear`).
    bound: f32,
}

/// Integers below this are exact in f32 (2^24).
const EXACT: f32 = 16_777_216.0;

/// Where a spliced item's caret table can come from: the old item's built
/// table, the window [lo, hi) of glyphs whose advances were recomputed, and the length change.
pub struct Carry {
    from: Arc<CaretCell>,
    lo: usize,
    hi: usize,
    dl: i64,
}

/// One item's caret state shared by the copies of an analysis (caret table, width memo
/// and carried tables).
#[derive(Default)]
pub struct CaretCell {
    table: OnceLock<CaretTable>,
    /// ScriptStringCPtoX answers given by Wine's loop on any copy (the table comes after a few).
    walks: AtomicU8,
    /// The item's width (`item_max_x`), once one copy computed it.
    max_x: OnceLock<i32>,
    /// The item was spliced: it takes a table on its first ScriptStringCPtoX, carried from the
    /// old item's when that one was built (taken when the table is built, so chains stay short).
    spliced: bool,
    carry: Mutex<Option<Carry>>,
}

impl CaretCell {
    /// A spliced item's cell; `carry` when the old item's table is built.
    #[must_use]
    pub fn spliced(carry: Option<Carry>) -> Self {
        Self {
            spliced: true,
            carry: Mutex::new(carry),
            ..Self::default()
        }
    }

    /// The built table, if any.
    #[must_use]
    pub fn get(&self) -> Option<&CaretTable> {
        self.table.get()
    }

    /// A [`Carry`] from this cell (an old item being spliced), when its table is built and linear.
    #[must_use]
    pub fn carry_to(self: &Arc<Self>, lo: usize, hi: usize, dl: i64) -> Option<Carry> {
        self.table.get().filter(|t| t.linear).map(|_| Carry {
            from: self.clone(),
            lo,
            hi,
            dl,
        })
    }
}

impl CaretTable {
    #[must_use]
    pub fn new(
        n_chars: i32,
        n_glyphs: i32,
        lc: &[u16],
        sva: &[SCRIPT_VISATTR],
        adv: &[i32],
        sa: &SCRIPT_ANALYSIS,
    ) -> Self {
        let n = n_chars.max(0) as usize;
        let lc = &lc[..n.min(lc.len())];
        // does_glyph_start_cluster for every glyph the loop can ask about (0..n_glyphs)
        let ng = n_glyphs.clamp(0, sva.len() as i32);
        let starts: Vec<bool> = (0..ng)
            .map(|g| !lc.is_empty() && does_glyph_start_cluster(sva, lc, g))
            .collect();
        let st = |g: i32| starts.get(g as usize).copied().unwrap_or(false);
        let mut pos = Vec::with_capacity(n + 1);
        pos.push(0.0);
        let rtl = sa.fRTL() != 0 && sa.fLogicalOrder() == 0;
        let mut linear = !rtl
            && n_glyphs == n_chars
            && lc.len() == n
            && adv.len() >= n
            && lc.iter().enumerate().all(|(k, &c)| usize::from(c) == k)
            && adv[..n].iter().all(|&a| (a as f32).abs() < EXACT);
        let (_, max_pos) = if lc.is_empty() {
            (0.0, 0)
        } else {
            cp_walk(
                n_chars,
                n_chars,
                n_glyphs,
                lc,
                sva,
                adv,
                sa,
                Some(&mut pos),
                st,
            )
        };
        let bound = pos.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        linear &= bound < EXACT && pos.len() == n + 1;
        CaretTable {
            pos,
            max_pos,
            linear,
            bound,
        }
    }

    /// The table of a spliced item from the old item's: `adv` the new
    /// item's advances (`n` glyphs, one per character, identity clusters, LTR), equal to the old
    /// ones before `lo` and, shifted by `dl` = n - old n, from `hi` on. The old prefix is copied,
    /// the window summed as the loop does, the suffix is the old one plus one integer delta;
    /// that equals the loop's sequential sums bit for bit because every value is an exact
    /// integer (checked against [`EXACT`]). None when that cannot be shown.
    #[must_use]
    pub fn carried(
        old: &CaretTable,
        adv: &[i32],
        n: usize,
        lo: usize,
        hi: usize,
        dl: i64,
    ) -> Option<Self> {
        let on = old.pos.len().checked_sub(1)?;
        let ohi = usize::try_from(hi as i64 - dl).ok()?;
        if !old.linear || lo > hi || hi > n || lo > on || ohi > on || adv.len() < n {
            return None;
        }
        if on as i64 + dl != n as i64 {
            return None;
        }
        let mut pos = Vec::with_capacity(n + 1);
        pos.extend_from_slice(&old.pos[..=lo]);
        let mut bound = old.pos[..=lo].iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        for &a in &adv[lo..hi] {
            let a = a as f32;
            let x = pos[pos.len() - 1] + a;
            if a.abs() >= EXACT || x.abs() >= EXACT {
                return None;
            }
            bound = bound.max(x.abs());
            pos.push(x);
        }
        let d = pos[hi] - old.pos[ohi];
        if d.abs() + old.bound >= EXACT {
            return None;
        }
        pos.extend(old.pos[ohi + 1..].iter().map(|&x| x + d));
        bound = bound.max(old.bound + d.abs());
        if pos.len() != n + 1 {
            return None;
        }
        Some(CaretTable {
            pos,
            max_pos: 0,
            linear: true,
            bound,
        })
    }

    /// [`cp_to_x`]'s answer for (`icp`, `trailing`).
    #[must_use]
    pub fn x(&self, icp: i32, trailing: bool) -> i32 {
        let icp = if trailing { icp.saturating_add(1) } else { icp };
        let k = (icp.max(0) as usize).min(self.pos.len() - 1);
        cp_finish(self.pos[k], self.max_pos)
    }
}

fn get_cluster_data(lc: &[u16], cluster: i32) -> (i32, i32) {
    let mut size = 0;
    let mut start = 0;
    for (i, &c) in lc.iter().enumerate() {
        if i32::from(c) == cluster {
            if size == 0 {
                start = i as i32;
            }
            size += 1;
        } else if size != 0 {
            break;
        }
    }
    (size, start)
}

fn get_cluster_advance(
    adv: &[i32],
    sva: &[SCRIPT_VISATTR],
    lc: &[u16],
    n_glyphs: i32,
    cluster: i32,
    dir: i32,
) -> i32 {
    let n = lc.len() as i32;
    let mut i = if dir > 0 { 0 } else { n - 1 };
    let (mut start, mut end) = (-1i32, -1i32);
    while i < n && i >= 0 && (start < 0 || end < 0) {
        let c = i32::from(lc[i as usize]);
        if start < 0 && c != cluster {
            i += dir;
            continue;
        }
        if c == cluster && start < 0 {
            start = c;
        }
        if start >= 0 && end < 0 && c != cluster {
            end = c;
        }
        i += dir;
    }
    if end < 0 {
        end = if dir > 0 { n_glyphs } else { start + 1 };
    }
    for g in start + 1..end {
        if sva[g as usize].fClusterStart() != 0 {
            end = g;
            break;
        }
    }
    (start..end).fold(0i32, |s, g| s.wrapping_add(adv[g as usize]))
}

/// ScriptXtoCP: (cp, trailing).
pub fn x_to_cp(
    ix: i32,
    n_chars: i32,
    n_glyphs: i32,
    lc: &[u16],
    sva: &[SCRIPT_VISATTR],
    adv: &[i32],
    sa: &SCRIPT_ANALYSIS,
) -> (i32, i32) {
    let dir = if sa.fRTL() != 0 && sa.fLogicalOrder() == 0 {
        -1
    } else {
        1
    };
    let caret = script::info(sa.eScript()).props.fNeedsCaretInfo();
    if ix < 0 {
        return if dir < 0 { (n_chars, 0) } else { (-1, 1) };
    }
    let lc = &lc[..n_chars.max(0) as usize];
    // Wine reads piAdvance[cGlyphs] once past the end here; that value is never used on the
    // left-to-right path, and right-to-left runs get 0 for it
    let a = |g: i32| adv.get(g as usize).copied().unwrap_or(0);
    let mut gi = -1;
    let mut pos = ix;
    if dir > 0 {
        while pos >= 0 && gi < n_glyphs {
            pos = pos.wrapping_sub(a(gi + 1));
            gi += 1;
        }
    } else {
        while pos > 0 && gi < n_glyphs {
            pos = pos.wrapping_sub(a(gi + 1));
            gi += 1;
        }
    }
    let mut trailing = 0;
    let mut i;
    if gi >= 0 && gi < n_glyphs {
        let mut ci = i32::from(lc[0]);
        i = 0;
        if dir > 0 {
            while i < n_chars && i32::from(lc[i as usize]) <= gi {
                ci = i32::from(lc[i as usize]);
                i += 1;
            }
        } else {
            while i < n_chars && i32::from(lc[i as usize]) >= gi {
                ci = i32::from(lc[i as usize]);
                i += 1;
            }
        }
        if dir < 0 && pos >= 0 && gi != ci {
            return (-1, 1);
        }
        let (cluster_size, start) = get_cluster_data(lc, ci);
        i = start;
        let half = a(gi) / 2;
        if caret {
            if gi != ci
                || (dir > 0 && pos.wrapping_abs() <= half)
                || (dir < 0 && pos.wrapping_abs() >= half)
            {
                trailing = cluster_size;
            }
        } else if cluster_size > 1 {
            let cluster_adv = get_cluster_advance(adv, sva, lc, n_glyphs, ci, dir);
            let part_w = f64::from(cluster_adv as f32 / cluster_size as f32);
            let mut advd = f64::from(pos);
            for p in ci..=gi {
                advd += f64::from(a(p));
            }
            if advd > f64::from(ix) {
                advd = f64::from(ix);
            }
            // Wine steps part_w at a time; an app's advances can make part_w tiny, zero or
            // negative (Wine then loops for minutes or forever), so a walk past the cluster takes
            // the same count in one step and a non-positive part_w counts as the whole cluster
            let mut part = 0;
            let short = f64::from(cluster_size) + 2.0;
            let mut walk = |advd: &mut f64, past: fn(f64) -> bool| {
                if part_w <= 0.0 {
                    if past(*advd) {
                        part = cluster_size + 1;
                    }
                } else if *advd / part_w > short {
                    // the loop's count: advd >= 0 runs floor + 1 times, advd > 0 runs ceil
                    let q = *advd / part_w;
                    let n = if past(0.0) { q.floor() + 1.0 } else { q.ceil() };
                    *advd -= n * part_w;
                    part = n.min(f64::from(i32::MAX)) as i32;
                } else {
                    while past(*advd) {
                        *advd -= part_w;
                        part += 1;
                    }
                }
            };
            if dir > 0 {
                walk(&mut advd, |a| a >= 0.0);
                if part != 0 {
                    part -= 1;
                }
            } else {
                walk(&mut advd, |a| a > 0.0);
                if part > cluster_size {
                    advd += part_w;
                    part = cluster_size;
                }
            }
            if dir > 0 {
                i = i.saturating_add(part);
            } else {
                i += cluster_size - part;
            }
            if (dir > 0 && advd.abs() <= part_w / 2.0)
                || (dir < 0 && advd != 0.0 && advd.abs() >= part_w / 2.0)
            {
                trailing = 1;
            }
        } else if (dir > 0 && pos.wrapping_abs() <= half) || (dir < 0 && pos.wrapping_abs() >= half)
        {
            trailing = 1;
        }
    } else {
        i = if gi < 0 { n_chars - 1 } else { n_chars };
        if dir < 0 {
            if !caret && pos.wrapping_abs() == a(gi) {
                i += 1;
            } else {
                trailing = 1;
            }
        }
    }
    (i, trailing)
}

/// ScriptGetLogicalWidths.
pub fn get_logical_widths(
    sa: &SCRIPT_ANALYSIS,
    n_glyphs: i32,
    adv: &[i32],
    lc: &[u16],
    sva: &[SCRIPT_VISATTR],
    widths: &mut [i32],
) {
    let dir = if sa.fRTL() != 0 && sa.fLogicalOrder() == 0 {
        -1
    } else {
        1
    };
    let n = lc.len() as i32;
    let mut next = 0usize;
    let mut i = 0;
    while i < n {
        let (size, _) = get_cluster_size(lc, i, dir, None);
        let advance =
            get_glyph_cluster_advance(adv, sva, lc, n_glyphs, i32::from(lc[i as usize]), dir);
        for j in 0..size {
            // a right-to-left cluster counted backwards from `i` can run `next` past the end
            // (Wine writes past piDx there)
            let Some(w) = widths.get_mut(next) else {
                return;
            };
            *w = advance / size;
            next += 1;
            if j != 0 {
                i += 1;
            }
        }
        i += 1;
    }
}

// ------------------------------------------------------------------ script string analysis

const SSA_FLAGS_SIZE: u32 = 1;
const SSA_FLAGS_INVALID: u32 = 2;

/// One item's shaping result (Wine's StringGlyphs).
pub struct StringGlyphs {
    /// Our cache handle for the item's font (null when none was made).
    pub sc: Handle,
    // the shaped run is immutable once analysed and shared (`Arc`) between the copies of an
    // analysis the shaping cache hands out: a hit allocates no per-item buffers
    pub glyphs: Arc<Vec<u16>>,
    pub n_glyphs: i32,
    pub log_clust: Arc<Vec<u16>>,
    pub advances: Arc<Vec<i32>>,
    pub sva: Arc<Vec<SCRIPT_VISATTR>>,
    pub goffsets: Arc<Vec<GOFFSET>>,
    pub abc: ABC,
    pub max_pos_x: i32,
    /// ScriptStringCPtoX answers for every character and the item's width, built
    /// on first need and shared with every copy of the analysis that has this item's glyphs
    /// (cached copies, and reused items of incremental re-analyses).
    pub caret: Arc<CaretCell>,
    pub fallback_font: usize,
    /// Shaped and placed with S_OK and no fallback font asked for (only such items
    /// are reused or spliced by an incremental re-analysis).
    pub clean: bool,
    /// Operations the item's analysis took (bounds an incremental re-analysis's
    /// full run; saturating).
    pub ops: u32,
}

/// Wine's StringAnalysis. `#[repr(C)]` with the magic first: the face tells ours from Wine's.
#[repr(C)]
pub struct StringAnalysis {
    magic: u64,
    pub hdc: usize,
    pub ssa_flags: u32,
    pub flags: u32,
    /// `clip_len` (ScriptString_pcOutChars returns its address).
    pub clip_len: i32,
    pub items: Vec<SCRIPT_ITEM>,
    pub n_items: i32,
    pub glyphs: Vec<StringGlyphs>,
    pub logattrs: Vec<SCRIPT_LOGATTR>,
    pub sz: SIZE,
    pub logical2visual: Vec<i32>,
}

pub const SSA_MAGIC: u64 = 0x5643_4d4d_5353_4131; // "VCMMSSA1"

/// Is `p` (non-null, 8 readable bytes) one of our analyses?
///
/// # Safety
/// `p` points to at least 8 readable bytes.
#[must_use]
pub unsafe fn is_our_ssa(p: *const core::ffi::c_void) -> bool {
    // SAFETY: the caller's contract.
    !p.is_null() && unsafe { (p as *const u64).read_unaligned() } == SSA_MAGIC
}

fn tab_width(sc: &ScriptCache, tabdef: Option<&TabDef>, current_x: i32) -> i32 {
    let ave = sc.tm.tmAveCharWidth;
    let mut org = 0;
    let mut stops: &[i32] = &[];
    let mut scale = 0;
    if let Some(t) = tabdef {
        scale = t.scale;
        stops = &t.stops;
        if t.origin != 0 {
            org = if scale != 0 {
                (t.origin * scale) / 4
            } else {
                t.origin * ave
            };
        }
    }
    let mut count = stops.len();
    let def;
    if count == 1 {
        def = if scale != 0 {
            (stops[0] * scale) / 4
        } else {
            stops[0] * ave
        };
        count = 0;
    } else if tabdef.is_none() {
        // Wine dereferences the NULL tab definition here; treat it as no scale
        def = 8 * ave;
    } else {
        def = if scale != 0 {
            (32 * scale) / 4
        } else {
            8 * ave
        };
    }
    let mut x = 0;
    let mut k = 0;
    while count > 0 {
        let mut p = stops[k].abs();
        p = if scale != 0 { (p * scale) / 4 } else { p * ave };
        if org + p > current_x {
            x = (org + p) - current_x;
            break;
        }
        k += 1;
        count -= 1;
    }
    if count == 0 && def > 0 {
        x = (((current_x - org) / def) + 1) * def - current_x;
    }
    x
}

/// A copy of the caller's SCRIPT_TABDEF.
pub struct TabDef {
    pub scale: i32,
    pub stops: Vec<i32>,
    pub origin: i32,
}

/// ScriptStringAnalyse's inputs (the Unicode case; the face declines the rest to Wine).
pub struct AnalyseArgs<'a> {
    pub hdc: usize,
    pub chars: &'a [u16],
    pub flags: u32,
    pub control: Option<SCRIPT_CONTROL>,
    pub state: Option<SCRIPT_STATE>,
    pub tabdef: Option<TabDef>,
}

/// Every item's script takes the Rust path (decide before any side effect: the face sends the
/// whole analysis to Wine otherwise).
pub fn analysis_supported(items: &[SCRIPT_ITEM]) -> bool {
    items.iter().all(|it| script_supported(it.a.eScript()))
}

/// ScriptStringAnalyse after Wine's argument checks. `itemized` holds ScriptItemize's result
/// (`n_items + 1` entries); the face itemizes first to decide Rust vs Wine.
pub fn string_analyse(
    dc: Option<&dyn TextDc>,
    nls: &dyn crate::itemize::Nls,
    args: &AnalyseArgs<'_>,
    itemized: Vec<SCRIPT_ITEM>,
    n_items: i32,
) -> Result<Box<StringAnalysis>, HRESULT> {
    let chars = args.chars;
    let pw;
    let s: &[u16] = if args.flags & SSA_PASSWORD != 0 {
        pw = vec![chars[0]; chars.len()];
        &pw
    } else {
        chars
    };
    let mut a = Box::new(StringAnalysis {
        magic: SSA_MAGIC,
        hdc: args.hdc,
        ssa_flags: args.flags,
        flags: 0,
        clip_len: chars.len() as i32,
        items: itemized,
        n_items,
        glyphs: Vec::new(),
        logattrs: Vec::new(),
        sz: SIZE::default(),
        logical2visual: vec![0; n_items as usize],
    });
    let ni = n_items as usize;
    if args.flags & SSA_BREAK != 0 {
        a.logattrs = vec![SCRIPT_LOGATTR(0); chars.len()];
        for i in 0..ni {
            let (st, en) = (
                a.items[i].iCharPos as usize,
                a.items[i + 1].iCharPos as usize,
            );
            let sa = a.items[i].a;
            let _ = crate::brk::script_break(&s[st..en], &sa, &mut a.logattrs[st..en]);
        }
    }
    let _ = nls;
    let mut levels = Vec::with_capacity(ni);
    if args.flags & SSA_GLYPHS != 0 {
        let dc = dc.ok_or(E_PENDING)?;
        // one lookup budget for the whole analysis (every item's fallback check, shape, retry
        // and place share it), not one per call
        let _ops = crate::ot::ops_scope(chars.len());
        let ddc: &dyn Dc = dc;
        let mut tab_x = 0;
        for i in 0..ni {
            let st = a.items[i].iCharPos as usize;
            let n = a.items[i + 1].iCharPos as usize - st;
            let max_glyphs = (1.5 * n as f64 + 16.0) as usize;
            let mut g = StringGlyphs {
                sc: core::ptr::null(),
                glyphs: Arc::default(),
                n_glyphs: 0,
                log_clust: Arc::default(),
                advances: Arc::default(),
                sva: Arc::default(),
                goffsets: Arc::default(),
                abc: ABC::default(),
                max_pos_x: -1,
                caret: Arc::default(),
                fallback_font: 0,
                clean: false,
                ops: 0,
            };
            let ops0 = crate::ot::ops_remaining();
            let mut glyphs = vec![0u16; max_glyphs];
            let mut log_clust = vec![0u16; n];
            let mut advances = vec![0i32; max_glyphs];
            let mut sva = vec![SCRIPT_VISATTR(0); max_glyphs];
            let mut goffsets = vec![GOFFSET::default(); max_glyphs];
            let text = &s[st..st + n];
            let mut original = 0usize;
            let needs_fallback = args.flags & SSA_FALLBACK != 0
                && requires_fallback(ddc, &mut g.sc, &a.items[i].a, text);
            if needs_fallback && let Some(mut lf) = dc.logfont() {
                {
                    lf.lfCharSet = script::info(a.items[i].a.eScript()).props.bCharSet() as u8;
                    lf.lfFaceName = dc.fallback_face(a.items[i].a.eScript());
                    if lf.lfFaceName[0] != 0 {
                        g.fallback_font = dc.create_font(&lf);
                        if g.fallback_font != 0 {
                            release(&mut g.sc);
                            original = dc.select_object(g.fallback_font);
                        }
                    }
                }
            }
            let item_a = &mut a.items[i].a;
            if args.flags & SSA_LINK != 0
                && g.fallback_font == 0
                && item_a.eScript() == SCRIPT_HANGUL
            {
                item_a.set_fNoGlyphIndex(1);
            }
            if args.flags & SSA_LINK != 0
                && g.fallback_font == 0
                && !script::info(item_a.eScript()).props.fComplex()
                && item_a.fRTL() == 0
            {
                item_a.set_fNoGlyphIndex(1);
            }
            // Native retries ScriptShape with a larger buffer on E_OUTOFMEMORY (shaping can
            // grow a run past 1.5n+16: Thai SARA AM); shaping never grows past 3n+16.
            let mut max_glyphs = max_glyphs;
            let mut n_out = 0;
            let mut hr;
            loop {
                hr = script_shape(
                    ddc,
                    &mut g.sc,
                    text,
                    max_glyphs as i32,
                    item_a,
                    &mut glyphs,
                    &mut log_clust,
                    &mut sva,
                    &mut n_out,
                );
                if hr != E_OUTOFMEMORY || max_glyphs >= 3 * n + 16 {
                    break;
                }
                max_glyphs = 3 * n + 16;
                glyphs.resize(max_glyphs, 0);
                advances.resize(max_glyphs, 0);
                sva.resize(max_glyphs, SCRIPT_VISATTR(0));
                goffsets.resize(max_glyphs, GOFFSET::default());
            }
            let mut ng = (n_out.max(0) as usize).min(max_glyphs);
            let bad_clust = n > 0 && log_clust.iter().any(|&c| usize::from(c) >= ng);
            let shaped = hr == S_OK && !bad_clust;
            if hr == E_OUTOFMEMORY || bad_clust {
                // not Wine's result (Wine writes past its buffer): the face declines the analysis
                crate::ot::note_exhausted(crate::ot::EXHAUSTED_UNSHAPED);
            }
            if hr < 0 || bad_clust {
                // unusable result: one .notdef glyph per character keeps every later lookup
                // (log_clust < n_glyphs) in bounds
                let rtl = item_a.fRTL() != 0 && item_a.fLogicalOrder() == 0;
                for (i, c) in log_clust.iter_mut().enumerate() {
                    *c = sat_u16(if rtl { n - 1 - i } else { i });
                }
                glyphs[..n].fill(0);
                for v in &mut sva[..n] {
                    *v = SCRIPT_VISATTR(0);
                    v.set_fClusterStart(1);
                }
                ng = n;
            }
            g.n_glyphs = ng as i32;
            let hr = script_place(
                dc,
                &mut g.sc,
                &glyphs[..ng],
                &sva[..ng],
                item_a,
                &mut advances,
                &mut goffsets,
                &mut g.abc,
            );
            g.clean = shaped && hr == S_OK && !needs_fallback;
            g.ops = u32::try_from((ops0 - crate::ot::ops_remaining()).max(0)).unwrap_or(u32::MAX);
            if original != 0 {
                dc.select_object(original);
            }
            if args.flags & SSA_TAB != 0 {
                for t in 0..n {
                    if s[st + t] == 0x0009 && !g.sc.is_null() {
                        // SAFETY: a live handle of ours, made by this analysis
                        let sc = unsafe { cache_ref(g.sc) };
                        advances[t] = tab_width(sc, args.tabdef.as_ref(), tab_x);
                    }
                    tab_x += advances[t];
                }
            }
            levels.push(a.items[i].a.s.uBidiLevel() as u8);
            g.glyphs = Arc::new(glyphs);
            g.log_clust = Arc::new(log_clust);
            g.advances = Arc::new(advances);
            g.sva = Arc::new(sva);
            g.goffsets = Arc::new(goffsets);
            a.glyphs.push(g);
        }
    } else {
        levels.extend(a.items[..ni].iter().map(|it| it.a.s.uBidiLevel() as u8));
    }
    let mut l2v = vec![0i32; ni];
    let _ = crate::itemize::layout(&levels, None, Some(&mut l2v));
    a.logical2visual = l2v;
    Ok(a)
}

fn release(h: &mut Handle) {
    // SAFETY: null or a live handle of ours, owned by the caller.
    let (_, wine) = unsafe { free_cache(Some(h)) };
    // the core never makes Wine caches for string analyses (unsupported scripts go to Wine whole)
    debug_assert_eq!(wine, 0);
}

fn requires_fallback(dc: &dyn Dc, sc: &mut Handle, sa: &SCRIPT_ANALYSIS, text: &[u16]) -> bool {
    if sa.fNoGlyphIndex() != 0 {
        return false;
    }
    if init_cache(Some(dc), Some(sc)) != S_OK {
        return false;
    }
    // SAFETY: just initialised.
    let c = unsafe { cache_ref(*sc) };
    let ot = c.ot(Some(dc));
    let _ops = crate::ot::ops_scope(text.len());
    if shape::check_required_features(&c.ctx(Some(dc), &ot), sa) != S_OK {
        return true;
    }
    let mut g = vec![0u16; text.len()];
    get_cmap(Some(dc), c, text, 0, &mut g) != S_OK
}

/// ScriptShape (the analysis' own use: Rust path only).
fn script_shape(
    dc: &dyn Dc,
    psc: &mut Handle,
    chars: &[u16],
    max_glyphs: i32,
    sa: &mut SCRIPT_ANALYSIS,
    glyphs: &mut [u16],
    log_clust: &mut [u16],
    sva: &mut [SCRIPT_VISATTR],
    n_glyphs: &mut i32,
) -> HRESULT {
    if chars.len() as i32 > max_glyphs {
        return E_OUTOFMEMORY;
    }
    let mut cp = vec![SCRIPT_CHARPROP(0); chars.len()];
    let mut gp = vec![SCRIPT_GLYPHPROP::default(); max_glyphs as usize];
    *n_glyphs = chars.len() as i32;
    let hr = init_cache(Some(dc), Some(psc));
    if hr != S_OK {
        return hr;
    }
    // SAFETY: just initialised.
    let sc = unsafe { cache_ref(*psc) };
    let tag = script::info(sa.eScript()).tag;
    let hr = shape_open_type(
        Some(dc),
        sc,
        Some(sa),
        tag,
        0,
        chars,
        max_glyphs,
        log_clust,
        &mut cp,
        glyphs,
        &mut gp,
        n_glyphs,
    );
    if hr >= 0 {
        for i in 0..(*n_glyphs).max(0) as usize {
            sva[i] = gp[i].sva;
        }
    }
    hr
}

/// ScriptPlace (the analysis' own use).
fn script_place(
    dc: &dyn TextDc,
    psc: &mut Handle,
    glyphs: &[u16],
    sva: &[SCRIPT_VISATTR],
    sa: &SCRIPT_ANALYSIS,
    adv: &mut [i32],
    go: &mut [GOFFSET],
    abc: &mut ABC,
) -> HRESULT {
    let gp: Vec<SCRIPT_GLYPHPROP> = sva
        .iter()
        .map(|&s| SCRIPT_GLYPHPROP {
            sva: s,
            reserved: 0,
        })
        .collect();
    let hr = init_cache(Some(dc), Some(psc));
    if hr != S_OK {
        return hr;
    }
    // SAFETY: just initialised.
    let sc = unsafe { cache_ref(*psc) };
    let tag = script::info(sa.eScript()).tag;
    let n = glyphs.len();
    place_open_type(
        Some(dc),
        sc,
        sa,
        tag,
        0,
        glyphs,
        &gp,
        Some(&mut adv[..n]),
        &mut go[..n],
        Some(abc),
    )
}

impl StringAnalysis {
    /// Item `i`'s caret table, built on first need ([`CaretTable`]).
    fn caret(&self, i: usize) -> &CaretTable {
        let g = &self.glyphs[i];
        g.caret.table.get_or_init(|| {
            let cp = self.items[i + 1].iCharPos - self.items[i].iCharPos;
            let fresh = || {
                CaretTable::new(
                    cp,
                    g.n_glyphs,
                    &g.log_clust,
                    &g.sva,
                    &g.advances,
                    &self.items[i].a,
                )
            };
            // a spliced item: from the old item's table; the carry is taken,
            // so the old table is not kept alive by this one
            let carry = g
                .caret
                .carry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let carried = carry.and_then(|c| {
                let old = c.from.table.get()?;
                let n = usize::try_from(cp).ok()?;
                (g.n_glyphs == cp && self.items[i].a.fRTL() == 0)
                    .then(|| CaretTable::carried(old, &g.advances, n, c.lo, c.hi, c.dl))?
            });
            match carried {
                Some(t) => {
                    CARETS_CARRIED.fetch_add(1, Ordering::Relaxed);
                    if cache::mode() == cache::Mode::Verify {
                        let f = fresh();
                        if f.pos != t.pos || f.max_pos != t.max_pos {
                            cache::MISMATCHES.fetch_add(1, Ordering::Relaxed);
                            return f;
                        }
                    }
                    t
                }
                None => fresh(),
            }
        })
    }

    /// Item `i`'s ScriptCPtoX(`icp`, `trailing`): from the caret table when the item has one, or
    /// is long enough and asked often enough to be worth one (an edit control re-analyses its line
    /// per keystroke and asks two or three positions of the new analysis: a table per keystroke
    /// would cost more than Wine's loop); else Wine's loop.
    fn item_x(&mut self, i: usize, icp: i32, trailing: bool) -> i32 {
        let cp = self.items[i + 1].iCharPos - self.items[i].iCharPos;
        let g = &self.glyphs[i];
        // tables are built only with VMMATE_TEXT_CACHE on: cache off is main's loop.
        // A spliced item takes its table at once (carried from the old one's)
        if g.caret.table.get().is_some()
            || (cp >= CARET_TABLE_MIN
                && (g.caret.spliced || g.caret.walks.load(Ordering::Relaxed) >= CARET_TABLE_AFTER)
                && cache::mode() != cache::Mode::Off)
        {
            return self.caret(i).x(icp, trailing);
        }
        let w = g.caret.walks.load(Ordering::Relaxed);
        g.caret.walks.store(w.saturating_add(1), Ordering::Relaxed);
        cp_to_x(
            icp,
            trailing,
            cp,
            g.n_glyphs,
            &g.log_clust,
            &g.sva,
            &g.advances,
            &self.items[i].a,
        )
    }

    fn item_max_x(&mut self, i: usize) -> i32 {
        if self.glyphs[i].max_pos_x == -1 {
            let cp = self.items[i + 1].iCharPos - self.items[i].iCharPos;
            // the width is a function of the item's glyphs and analysis, which every copy that
            // shares the cell has (reused items of an edited line keep it)
            let shared = self.glyphs[i].caret.max_x.get().copied();
            let v = match shared {
                Some(v) => v,
                None => {
                    let v = if self.items[i].a.fRTL() != 0 {
                        self.item_x(i, 0, false)
                    } else {
                        self.item_x(i, cp, true)
                    };
                    if cache::mode() != cache::Mode::Off {
                        let _ = self.glyphs[i].caret.max_x.set(v);
                    }
                    v
                }
            };
            self.glyphs[i].max_pos_x = v;
        }
        self.glyphs[i].max_pos_x
    }

    /// ScriptStringCPtoX.
    pub fn cp_to_x(&mut self, mut icp: i32, trailing: bool) -> Result<i32, HRESULT> {
        if self.ssa_flags & SSA_GLYPHS == 0 {
            return Err(S_FALSE);
        }
        if icp < 0 {
            self.flags |= SSA_FLAGS_INVALID;
            return Err(E_INVALIDARG);
        }
        let mut running = 0;
        for item in 0..self.n_items as usize {
            let i = self.logical2visual[item] as usize;
            let max = self.item_max_x(i);
            if icp >= self.items[i + 1].iCharPos || icp < self.items[i].iCharPos {
                running += max;
                continue;
            }
            icp -= self.items[i].iCharPos;
            running += self.item_x(i, icp, trailing);
            return Ok(running);
        }
        self.flags |= SSA_FLAGS_INVALID;
        Err(E_INVALIDARG)
    }

    /// ScriptStringXtoCP: (cp, trailing).
    pub fn x_to_cp(&mut self, mut ix: i32) -> Result<(i32, i32), HRESULT> {
        if self.ssa_flags & SSA_GLYPHS == 0 {
            return Err(S_FALSE);
        }
        if ix < 0 {
            return Ok(if self.items[0].a.fRTL() != 0 {
                (1, 0)
            } else {
                (-1, 1)
            });
        }
        let ni = self.n_items as usize;
        for item in 0..ni {
            let mut i = 0;
            while i < ni && self.logical2visual[i] != item as i32 {
                i += 1;
            }
            // Wine indexes with i == numItems when no entry matches; logical2visual is a
            // permutation, so that does not happen
            let cp = self.items[i + 1].iCharPos - self.items[i].iCharPos;
            let max = self.item_max_x(i);
            if ix > max {
                ix -= max;
                continue;
            }
            let g = &self.glyphs[i];
            let (c, t) = x_to_cp(
                ix,
                cp,
                g.n_glyphs,
                &g.log_clust,
                &g.sva,
                &g.advances,
                &self.items[i].a,
            );
            return Ok((c.saturating_add(self.items[i].iCharPos), t));
        }
        Ok((self.items[ni].iCharPos, 0))
    }

    /// ScriptStringOut.
    pub fn out(
        &mut self,
        dc: &dyn TextDc,
        x: i32,
        y: i32,
        options: u32,
        rect: Option<&RECT>,
        min_sel: i32,
        max_sel: i32,
        disabled: bool,
    ) -> HRESULT {
        if self.ssa_flags & SSA_GLYPHS == 0 {
            return E_INVALIDARG;
        }
        for item in 0..self.n_items as usize {
            let v = self.logical2visual[item] as usize;
            let hr = self.item_out(dc, x, y, v, -1, -1, options, rect, false, disabled);
            if hr < 0 {
                return hr;
            }
        }
        let mut min_sel = min_sel;
        if min_sel < max_sel && (min_sel > 0 || max_sel > 0) {
            if max_sel > 0 && min_sel < 0 {
                min_sel = 0;
            }
            for item in 0..self.n_items as usize {
                let v = self.logical2visual[item] as usize;
                let hr =
                    self.item_out(dc, x, y, v, min_sel, max_sel, options, rect, true, disabled);
                if hr < 0 {
                    return hr;
                }
            }
        }
        S_OK
    }

    fn item_out(
        &mut self,
        dc: &dyn TextDc,
        ix: i32,
        iy: i32,
        item: usize,
        cstart: i32,
        cend: i32,
        options: u32,
        rect: Option<&RECT>,
        selected: bool,
        disabled: bool,
    ) -> HRESULT {
        let (p0, p1) = (self.items[item].iCharPos, self.items[item + 1].iCharPos);
        if (cstart >= 0 && p1 <= cstart) || (cend >= 0 && p0 >= cend) {
            return S_OK;
        }
        let mut crc = rect.copied().unwrap_or_default();
        let (mut bk_mode, mut bk_color, mut text_color) = (0, 0, 0);
        if selected {
            bk_mode = dc.bk_mode();
            dc.set_bk_mode(OPAQUE);
            bk_color = dc.bk_color();
            dc.set_bk_color(dc.sys_color(COLOR_HIGHLIGHT));
            if !disabled {
                text_color = dc.text_color();
                dc.set_text_color(dc.sys_color(COLOR_HIGHLIGHTTEXT));
            }
        }
        let ff = self.glyphs[item].fallback_font;
        let old_font = if ff != 0 { dc.select_object(ff) } else { 0 };
        let run_start = if cstart >= 0 && p1 > cstart && p0 <= cstart {
            cstart - p0
        } else {
            0
        };
        let run_end = if cend >= 0 && p1 > cend && p0 <= cend {
            (cend - 1) - p0
        } else {
            (p1 - p0) - 1
        };
        let rtl = self.items[item].a.fRTL() != 0;
        let mut off_x = 0;
        let cpx = |s: &mut Self, cp: i32, tr: bool, off: &mut i32| {
            if let Ok(v) = s.cp_to_x(cp, tr) {
                *off = v;
            }
        };
        if rtl {
            if cend >= 0 && cend < p1 {
                cpx(self, cend, false, &mut off_x);
            } else {
                cpx(self, p1 - 1, true, &mut off_x);
            }
        } else if cstart >= 0 && run_start != 0 {
            cpx(self, cstart, false, &mut off_x);
        } else {
            cpx(self, p0, false, &mut off_x);
        }
        crc.left = ix + off_x;
        let lc = &self.glyphs[item].log_clust;
        let i_glyph = i32::from(if rtl {
            lc[run_end as usize]
        } else {
            lc[run_start as usize]
        });
        let mut c_glyphs = i32::from(if rtl {
            lc[run_start as usize]
        } else {
            lc[run_end as usize]
        }) - i_glyph
            + 1;
        let mut i = if rtl { p1 - 1 } else { p0 };
        while i >= p0 && i < p1 {
            if i32::from(self.glyphs[item].log_clust[(i - p0) as usize]) == i_glyph {
                cpx(self, i, rtl, &mut off_x);
                break;
            }
            if rtl {
                i -= 1;
            } else {
                i += 1;
            }
        }
        let a = self.items[item].a;
        if cend < 0 || script::info(a.eScript()).props.fNeedsCaretInfo() {
            let g = &self.glyphs[item];
            let mut cg = i_glyph + c_glyphs;
            while cg < g.n_glyphs && !does_glyph_start_cluster(&g.sva, &g.log_clust, cg) {
                c_glyphs += 1;
                cg += 1;
            }
        }
        let g = &self.glyphs[item];
        let sc = if g.sc.is_null() {
            None
        } else {
            // SAFETY: a live handle of ours owned by this analysis
            Some(unsafe { cache_ref(g.sc) })
        };
        let (s0, s1) = (
            i_glyph.max(0) as usize,
            (i_glyph + c_glyphs).max(0) as usize,
        );
        let s1 = s1.min(g.glyphs.len());
        let hr = if sc.is_none() {
            // Wine's ScriptTextOut fails init_script_cache only without an HDC; with one it
            // makes the cache: the analysis always made one when it shaped
            E_INVALIDARG
        } else {
            text_out(
                dc,
                sc,
                ix + off_x,
                iy,
                options,
                Some(&crc),
                &a,
                &g.glyphs[s0..s1],
                &g.advances[s0..s1],
                Some(&g.goffsets[s0..s1]),
            )
        };
        if selected {
            dc.set_bk_color(bk_color);
            dc.set_bk_mode(bk_mode);
            if !disabled {
                dc.set_text_color(text_color);
            }
        }
        if ff != 0 {
            dc.select_object(old_font);
        }
        hr
    }

    /// ScriptStringGetLogicalWidths.
    pub fn logical_widths(&self, dx: &mut [i32]) -> HRESULT {
        if self.ssa_flags & SSA_GLYPHS == 0 {
            return S_FALSE;
        }
        let mut next = 0usize;
        for i in 0..self.n_items as usize {
            let n = self.items[i + 1].iCharPos - self.items[i].iCharPos;
            let a = &self.items[i].a;
            let dir = if a.fRTL() != 0 && a.fLogicalOrder() == 0 {
                -1
            } else {
                1
            };
            let g = &self.glyphs[i];
            let lc = &g.log_clust[..n as usize];
            let mut j = 0;
            while j < n {
                let glyph = i32::from(lc[j as usize]);
                let (size, _) = get_cluster_size(lc, j, dir, None);
                let adv =
                    get_glyph_cluster_advance(&g.advances, &g.sva, lc, g.n_glyphs, glyph, dir);
                for k in 0..size {
                    if let Some(d) = dx.get_mut(next) {
                        *d = adv / size;
                    }
                    next += 1;
                    if k != 0 {
                        j += 1;
                    }
                }
                j += 1;
            }
        }
        S_OK
    }

    /// ScriptStringValidate.
    #[must_use]
    pub fn validate(&self) -> HRESULT {
        if self.flags & SSA_FLAGS_INVALID != 0 {
            S_FALSE
        } else {
            S_OK
        }
    }

    /// ScriptString_pSize (None: NULL).
    pub fn size(&mut self) -> Option<&SIZE> {
        if self.ssa_flags & SSA_GLYPHS == 0 {
            return None;
        }
        if self.flags & SSA_FLAGS_SIZE == 0 {
            let h = |g: &StringGlyphs| {
                if g.sc.is_null() {
                    0
                } else {
                    // SAFETY: live handles of ours owned by this analysis
                    unsafe { cache_ref(g.sc) }.tm.tmHeight
                }
            };
            self.sz.cy = self.glyphs.first().map_or(0, h);
            self.sz.cx = 0;
            for g in &self.glyphs {
                self.sz.cy = self.sz.cy.max(h(g));
                self.sz.cx += g.advances[..g.n_glyphs.max(0) as usize].iter().sum::<i32>();
            }
            self.flags |= SSA_FLAGS_SIZE;
        }
        Some(&self.sz)
    }

    /// ScriptString_pLogAttr (None: NULL).
    #[must_use]
    pub fn log_attrs(&self) -> Option<&[SCRIPT_LOGATTR]> {
        (self.ssa_flags & SSA_BREAK != 0).then_some(&self.logattrs[..])
    }

    /// ScriptStringGetOrder.
    pub fn order(&self, order: &mut [u32]) -> HRESULT {
        if self.ssa_flags & SSA_GLYPHS == 0 {
            return S_FALSE;
        }
        let total: usize = self.glyphs.iter().map(|g| g.n_glyphs.max(0) as usize).sum();
        for (k, o) in order.iter_mut().take(total).enumerate() {
            *o = k as u32;
        }
        S_OK
    }

    /// ScriptStringFree: releases fonts and caches; the HRESULT Wine returns.
    #[allow(
        clippy::boxed_local,
        reason = "the analysis the caller owned as a raw Box"
    )]
    pub fn free(mut self: Box<Self>, dc_delete: &dyn Fn(usize)) -> HRESULT {
        let invalid = self.flags & SSA_FLAGS_INVALID != 0;
        for g in &mut self.glyphs {
            if g.fallback_font != 0 {
                dc_delete(g.fallback_font);
            }
            release(&mut g.sc);
        }
        self.magic = 0;
        if invalid { E_INVALIDARG } else { S_OK }
    }
}

pub mod cache;
pub mod incr;

#[cfg(test)]
mod tests;
