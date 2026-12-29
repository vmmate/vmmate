// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! The shaping cache (docs/designs/text-cache.md): ScriptStringAnalyse results kept per
//! process by (font instance, flags, control, state, tab stops, text). GUI apps analyse the same
//! lines on every paint and keystroke (edit controls, list views); a hit is a hash of the text and
//! a copy of the analysis instead of itemizing, shaping (GSUB) and placing (GPOS) again.
//!
//! Exact by construction: the stored value is a copy of what the uncached path produced, taken
//! before the app saw it; a hit is valid only for the same font instance (the `Arc` is kept, so its
//! address is never reused while the entry lives). Analyses that made fallback fonts (they own an
//! HFONT) or ran out of a bound (the face may decline them to Wine) are never stored.
//!
//! `VMMATE_TEXT_CACHE`: unset or `1` on (default: a 32-bit Delphi app's typing
//! drive 60 -> 26 CPU ms per keystroke), `0`/`off`/`false`/`no` (any case) off (the kill switch: main's loop before the
//! caches), `verify` on and every hit compared with a fresh analysis (a mismatch is traced and the
//! fresh one returned). Any other value is on.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use super::{
    AnalyseArgs, Handle, Instance, StringAnalysis, StringGlyphs, TextDc, cache_ref, init_cache,
    release,
};
use crate::font::Dc;
use crate::types::*;

/// Longest text cached (UTF-16 units): longer strings are rare repaint traffic and costly to copy.
pub const MAX_TEXT: usize = 1024;
/// Most tab stops cached (the stop list is part of the key and app-sized).
const MAX_TAB_STOPS: usize = 64;
/// Bytes kept per process (all shards).
const BUDGET: usize = 4 << 20;
const SHARDS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Off,
    On,
    Verify,
}

/// The mode from `VMMATE_TEXT_CACHE` (read once per process).
#[must_use]
pub fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| parse_mode(std::env::var("VMMATE_TEXT_CACHE").ok().as_deref()))
}

/// [`mode`] for a value of `VMMATE_TEXT_CACHE` (None: unset).
#[must_use]
pub fn parse_mode(v: Option<&str>) -> Mode {
    let v = v.map(|s| s.trim().to_ascii_lowercase());
    match v.as_deref() {
        Some("0" | "off" | "false" | "no") => Mode::Off,
        Some("verify") => Mode::Verify,
        _ => Mode::On,
    }
}

/// Everything a ScriptStringAnalyse result depends on besides the font instance.
#[derive(PartialEq, Eq, Clone)]
pub(super) struct Key {
    /// The instance's address (0: no glyphs asked, no font involved).
    pub(super) inst: usize,
    // not the cache's OpenType script/language tags: every shape and place call stores its own
    // before any lookup reads them, so an analysis never depends on what an earlier call left
    pub(super) flags: u32,
    pub(super) control: u32,
    pub(super) state: u16,
    pub(super) tab: Option<(i32, Vec<i32>, i32)>,
    /// Empty for texts too long to hash ([`Lookup::hashable`] false).
    pub(super) text: Vec<u16>,
}

fn hash(k: &Key) -> u64 {
    // multiply-xor over the words (a collision costs a key compare, never a wrong answer)
    const M: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = (k.inst as u64) ^ M;
    let mut mix = |v: u64| {
        h = (h ^ v).wrapping_mul(M);
        h ^= h >> 29;
    };
    mix(u64::from(k.flags) | u64::from(k.control) << 32);
    mix(u64::from(k.state));
    if let Some((s, stops, o)) = &k.tab {
        mix(*s as u32 as u64 | (*o as u32 as u64) << 32);
        for &v in stops {
            mix(v as u32 as u64);
        }
    }
    let (quads, rest) = k.text.as_chunks::<4>();
    for c in quads {
        mix(u64::from(c[0])
            | u64::from(c[1]) << 16
            | u64::from(c[2]) << 32
            | u64::from(c[3]) << 48);
    }
    for &c in rest {
        mix(u64::from(c) | 1 << 63);
    }
    mix(k.text.len() as u64);
    h
}

struct Entry {
    key: Key,
    a: Box<StringAnalysis>,
    /// Keeps the instance (and so `key.inst`) alive.
    _inst: Option<Arc<Instance>>,
    bytes: usize,
    referenced: bool,
}

// SAFETY: a stored analysis is [`detached`]: every `sc` is null and the HFONTs (`fallback_font`)
// are 0, so it holds no pointer into thread-bound state; the rest is plain owned data.
unsafe impl Send for Entry {}

#[derive(Default)]
struct Shard {
    map: HashMap<u64, Entry>,
    /// CLOCK ring of hashes in insertion order (second chance for referenced entries).
    ring: std::collections::VecDeque<u64>,
    bytes: usize,
}

/// A shard's lock on its own 128-byte line (Apple Silicon line size: no false sharing between
/// threads hitting different shards).
#[repr(align(128))]
struct Padded(Mutex<Shard>);

fn shards() -> &'static [Padded; SHARDS] {
    static S: OnceLock<[Padded; SHARDS]> = OnceLock::new();
    S.get_or_init(|| core::array::from_fn(|_| Padded(Mutex::new(Shard::default()))))
}

fn shard(h: u64) -> std::sync::MutexGuard<'static, Shard> {
    shards()[(h >> 59) as usize % SHARDS]
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Hit/miss/store counters (tests, benchmarks and the trace).
pub static HITS: AtomicU64 = AtomicU64::new(0);
pub static MISSES: AtomicU64 = AtomicU64::new(0);
pub static STORES: AtomicU64 = AtomicU64::new(0);
pub static MISMATCHES: AtomicU64 = AtomicU64::new(0);

/// Bytes held by a stored analysis, counting each item's caret table as built: a
/// table is built lazily into the `Arc` the stored copy shares with the copies handed out, so an
/// item long enough to get one (>= [`super::CARET_TABLE_MIN`] characters) is charged for it up
/// front (4 bytes per character, up to 256 KB for a 64K-unit item of the incremental store).
pub(super) fn bytes_of(a: &StringAnalysis, text: usize) -> usize {
    let g: usize = a
        .glyphs
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let cp = match (a.items.get(i), a.items.get(i + 1)) {
                (Some(x), Some(y)) => (y.iCharPos - x.iCharPos).max(0) as usize,
                _ => 0,
            };
            let caret = match g.caret.get() {
                Some(t) => size_of::<super::CaretTable>() + t.pos.capacity() * 4,
                None if cp >= super::CARET_TABLE_MIN as usize => {
                    size_of::<super::CaretTable>() + (cp + 1) * 4
                }
                None => 0,
            };
            size_of::<StringGlyphs>()
                + g.glyphs.len() * (2 + 4 + 2 + 8)
                + g.log_clust.len() * 2
                + caret
        })
        .sum();
    size_of::<StringAnalysis>()
        + text * 2 * 2
        + a.items.len() * size_of::<SCRIPT_ITEM>()
        + a.logattrs.len()
        + a.logical2visual.len() * 4
        + g
        + 64
}

/// A copy of `a` that holds no script cache references (`sc` null) and no lazily built state.
pub(super) fn detached(a: &StringAnalysis) -> Box<StringAnalysis> {
    Box::new(StringAnalysis {
        magic: a.magic,
        hdc: a.hdc,
        ssa_flags: a.ssa_flags,
        flags: a.flags,
        clip_len: a.clip_len,
        items: a.items.clone(),
        n_items: a.n_items,
        glyphs: a
            .glyphs
            .iter()
            .map(|g| StringGlyphs {
                sc: core::ptr::null(),
                glyphs: g.glyphs.clone(),
                n_glyphs: g.n_glyphs,
                log_clust: g.log_clust.clone(),
                advances: g.advances.clone(),
                sva: g.sva.clone(),
                goffsets: g.goffsets.clone(),
                abc: g.abc,
                max_pos_x: g.max_pos_x,
                caret: g.caret.clone(),
                fallback_font: g.fallback_font,
                clean: g.clean,
                ops: g.ops,
            })
            .collect(),
        logattrs: a.logattrs.clone(),
        sz: a.sz,
        logical2visual: a.logical2visual.clone(),
    })
}

/// Field-by-field equality of two analyses as the app can observe them (verify mode, tests).
#[must_use]
pub fn same_analysis(x: &StringAnalysis, y: &StringAnalysis) -> bool {
    x.ssa_flags == y.ssa_flags
        && x.flags == y.flags
        && x.clip_len == y.clip_len
        && x.items == y.items
        && x.n_items == y.n_items
        && x.logattrs == y.logattrs
        && x.sz == y.sz
        && x.logical2visual == y.logical2visual
        && x.glyphs.len() == y.glyphs.len()
        && x.glyphs.iter().zip(&y.glyphs).all(|(a, b)| {
            let n = a.n_glyphs.max(0) as usize;
            a.n_glyphs == b.n_glyphs
                && a.sc.is_null() == b.sc.is_null()
                && a.glyphs.get(..n) == b.glyphs.get(..n)
                && a.log_clust == b.log_clust
                && a.advances.get(..n) == b.advances.get(..n)
                && a.sva.get(..n) == b.sva.get(..n)
                && a.goffsets.get(..n) == b.goffsets.get(..n)
                && a.abc == b.abc
                && a.max_pos_x == b.max_pos_x
                && a.fallback_font == b.fallback_font
        })
}

/// One ScriptStringAnalyse call's cache transaction: made by [`begin`], answered by
/// [`Lookup::hit`], filled by [`Lookup::store`]. Holds one script cache reference while it
/// lives (released on drop unless a hit handed it to the analysis).
pub struct Lookup {
    pub(super) key: Key,
    hash: u64,
    pub(super) handle: Handle,
    pub(super) inst: Option<Arc<Instance>>,
    /// The text fits the shaping cache (else only the incremental store sees it).
    hashable: bool,
}

impl Drop for Lookup {
    fn drop(&mut self) {
        release(&mut self.handle);
    }
}

/// Starts a lookup for `args` on `dc` (None: cache off, text too long or empty, or no font).
#[must_use]
pub fn begin(dc: Option<&dyn TextDc>, args: &AnalyseArgs<'_>) -> Option<Lookup> {
    begin_with(mode(), dc, args)
}

/// [`begin`] with an explicit mode (tests, benchmarks).
#[must_use]
pub fn begin_with(m: Mode, dc: Option<&dyn TextDc>, args: &AnalyseArgs<'_>) -> Option<Lookup> {
    if m == Mode::Off
        || args.chars.is_empty()
        || args.chars.len() > MAX_TEXT.max(super::incr::MAX_TEXT)
        || args
            .tabdef
            .as_ref()
            .is_some_and(|t| t.stops.len() > MAX_TAB_STOPS)
    {
        return None;
    }
    let hashable = args.chars.len() <= MAX_TEXT;
    if !hashable && args.flags & super::SSA_GLYPHS == 0 {
        return None;
    }
    let mut handle: Handle = core::ptr::null();
    let mut inst = None;
    if args.flags & super::SSA_GLYPHS != 0 {
        let d: &dyn Dc = dc?;
        if init_cache(Some(d), Some(&mut handle)) != S_OK || handle.is_null() {
            return None;
        }
        // SAFETY: a live handle we hold a reference to.
        inst = Some(unsafe { cache_ref(handle) }.inst.clone());
    }
    let key = Key {
        inst: inst.as_ref().map_or(0, |i| Arc::as_ptr(i) as usize),
        flags: args.flags,
        control: args.control.unwrap_or_default().0,
        state: args.state.unwrap_or_default().0,
        tab: args
            .tabdef
            .as_ref()
            .map(|t| (t.scale, t.stops.clone(), t.origin)),
        text: if hashable {
            args.chars.to_vec()
        } else {
            Vec::new()
        },
    };
    let hash = hash(&key);
    Some(Lookup {
        key,
        hash,
        handle,
        inst,
        hashable,
    })
}

impl Lookup {
    /// The cached analysis for this call as a new analysis of the caller's `hdc`, holding its
    /// own script cache references like the uncached path's; None on a miss.
    #[must_use]
    pub fn hit(&mut self, hdc: usize) -> Option<Box<StringAnalysis>> {
        if !self.hashable {
            return None;
        }
        let mut a = {
            let mut s = shard(self.hash);
            match s.map.get_mut(&self.hash) {
                Some(e) if e.key == self.key => {
                    e.referenced = true;
                    detached(&e.a)
                }
                _ => {
                    MISSES.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
            }
        };
        HITS.fetch_add(1, Ordering::Relaxed);
        a.hdc = hdc;
        self.adopt(&mut a);
        Some(a)
    }

    /// Gives every item of a detached analysis (no fallback fonts) a reference to the DC's
    /// cache, as init_cache gave the uncached path's items.
    pub(super) fn adopt(&self, a: &mut StringAnalysis) {
        for g in &mut a.glyphs {
            if g.fallback_font == 0 && !self.handle.is_null() {
                // SAFETY: a live handle we hold a reference to.
                let sc = unsafe { cache_ref(self.handle) };
                sc.refcount.fetch_add(1, Ordering::Relaxed);
                // the uncached path would have taught the cache these
                sc.learn(
                    &self.key.text,
                    &g.glyphs[..g.glyphs.len().min(g.n_glyphs.max(0) as usize)],
                );
                g.sc = self.handle;
            }
        }
    }

    /// An analysis of this call's text made from a recent analysis of a similar line (lane
    /// WX-1j, [`super::incr`]); None when not provably equal to the full analysis.
    #[must_use]
    pub fn incremental(
        &self,
        dc: &dyn TextDc,
        args: &AnalyseArgs<'_>,
        items: &[SCRIPT_ITEM],
        n_items: i32,
    ) -> Option<Box<StringAnalysis>> {
        super::incr::analyse(self, dc, args, items, n_items)
    }

    /// [`Lookup::incremental`] with the prior line already found ([`Lookup::prior`]).
    #[must_use]
    pub fn incremental_from(
        &self,
        prior: &super::incr::Prior,
        dc: &dyn TextDc,
        args: &AnalyseArgs<'_>,
        items: &[SCRIPT_ITEM],
        n_items: i32,
    ) -> Option<Box<StringAnalysis>> {
        super::incr::analyse_from(self, prior, dc, args, items, n_items)
    }

    /// The closest recent version of this call's line, if any is close enough to re-analyse
    /// incrementally ([`super::incr::Prior::itemize`], then
    /// [`Lookup::incremental_from`]).
    #[must_use]
    pub fn prior(&self, args: &AnalyseArgs<'_>) -> Option<super::incr::Prior> {
        super::incr::prior(self, args)
    }

    /// Keeps a clean analysis of a long line for later incremental re-analysis (no incremental
    /// itemize from it).
    pub fn remember(&self, args: &AnalyseArgs<'_>, a: &StringAnalysis) {
        super::incr::remember(self, args, a, &[], false);
    }

    /// [`Lookup::remember`] with ScriptItemize's items of the line (`raw`, terminator included)
    /// and whether it was plain ([`crate::itemize::itemize_ex`]).
    pub fn remember_items(
        &self,
        args: &AnalyseArgs<'_>,
        a: &StringAnalysis,
        raw: &[SCRIPT_ITEM],
        plain: bool,
    ) {
        super::incr::remember(self, args, a, raw, plain);
    }

    /// Keeps a copy of `a` (the uncached path's result for this call, before the app saw it)
    /// when it is cacheable: no fallback fonts, every item's cache the DC's own.
    pub fn store(&self, a: &StringAnalysis) {
        if !self.hashable {
            return;
        }
        let cacheable = a
            .glyphs
            .iter()
            .all(|g| g.fallback_font == 0 && (g.sc.is_null() || g.sc == self.handle))
            && (a.glyphs.is_empty() || a.glyphs.len() == a.n_items.max(0) as usize);
        // a glyph analysis whose items hold no cache cannot be rebuilt with references
        let glyphs_ok = self.handle.is_null() || a.glyphs.iter().all(|g| !g.sc.is_null());
        if !cacheable || !glyphs_ok {
            return;
        }
        let e = Entry {
            key: self.key.clone(),
            a: detached(a),
            _inst: self.inst.clone(),
            bytes: bytes_of(a, self.key.text.len()),
            referenced: false,
        };
        if e.bytes > BUDGET / SHARDS / 4 {
            return;
        }
        let bytes = e.bytes;
        let mut s = shard(self.hash);
        // checked under the shard lock: forget_instance sets the flag before it takes the lock
        if self
            .inst
            .as_ref()
            .is_some_and(|i| i.evicted.load(Ordering::SeqCst))
        {
            return;
        }
        STORES.fetch_add(1, Ordering::Relaxed);
        if let Some(old) = s.map.insert(self.hash, e) {
            s.bytes -= old.bytes;
        } else {
            s.ring.push_back(self.hash);
        }
        s.bytes += bytes;
        // CLOCK: drop unreferenced entries from the front, give referenced ones a second chance
        let mut turns = 2 * s.ring.len();
        while s.bytes > BUDGET / SHARDS && turns > 0 {
            turns -= 1;
            let Some(h) = s.ring.pop_front() else { break };
            let referenced = match s.map.get_mut(&h) {
                Some(e) if e.referenced && h != self.hash => {
                    e.referenced = false;
                    true
                }
                Some(_) => false,
                None => continue,
            };
            if referenced {
                s.ring.push_back(h);
            } else if let Some(old) = s.map.remove(&h) {
                s.bytes -= old.bytes;
            }
        }
    }
}

/// Drops every entry (and incremental slot) made for `inst`, which just left the instance list:
/// the cache never keeps more font instances alive than the list does.
pub(super) fn forget_instance(inst: &Arc<Instance>) {
    let p = Arc::as_ptr(inst) as usize;
    for sh in shards() {
        let mut s =
            sh.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Shard { map, ring, bytes } = &mut *s;
        let before = map.len();
        map.retain(|_, e| {
            if e.key.inst == p {
                *bytes -= e.bytes;
                false
            } else {
                true
            }
        });
        if map.len() != before {
            ring.retain(|h| map.contains_key(h));
        }
    }
    super::incr::forget_instance(p);
}

/// Entries and bytes held (tests).
#[must_use]
pub fn usage() -> (usize, usize) {
    shards().iter().fold((0, 0), |(n, b), p| {
        let s =
            p.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        (n + s.map.len(), b + s.bytes)
    })
}

/// Empties the cache (tests).
pub fn clear() {
    for p in shards() {
        let mut s =
            p.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        *s = Shard::default();
    }
}
