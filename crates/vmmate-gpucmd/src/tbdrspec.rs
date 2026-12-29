//! Speculative tile-store policy (block TB2, docs/designs/tbdr-speculative.md): which render
//! pass attachments may end with a DontCare store, and which attachments are transient enough
//! to live only in tile memory (memoryless), learned from the previous frames.
//!
//! The exact reductions of vmmate-gpu's `tbdr` drop a store only when the command that makes
//! the contents dead arrives while the encoder still lingers. Most dead stores are proven dead
//! later: a depth buffer is cleared by the next frame's first pass, an MSAA colour is resolved
//! in its pass and cleared again a frame later. Metal needs the store action before the encoder
//! ends, so these can only be predicted. This module keeps, per attachment and per ordinal of
//! its stores within a frame, what the next use of each store was: an overwrite (a whole-view
//! clear or DontCare/Clear load, a discard, a full copy) or a read (anything else that can see
//! the texture). A store whose next use was an overwrite in [`MIN_STREAK`] consecutive frames,
//! with the same pass signature, is predicted dead. A predicted store that is read after its
//! encoder ended is a miss: that texture never speculates again (after [`MAX_MISSED`] missed
//! textures nothing does), and the caller logs the first one.
//!
//! Textures the executor pins (presented, read by the CPU, shared, placed, reserved, in a
//! descriptor heap, imported) never speculate: not all their reads are visible in the command
//! stream, or a wrong read would leave the GPU.
//!
//! Pure policy: object identities are opaque `u64`s chosen by the caller, so the rules are
//! tested on every host. The executor (vmmate-gpu tbdr.rs) feeds it the command stream in D3D
//! order and applies its decisions.
//!
//! The default mode is [`Mode::Exact`] (no guesses; only placed-texture lossless compression
//! via [`Mode::lean_placed`] stays on). [`Mode::Stores`] and [`Mode::On`] (`1`) are opt-in:
//! they can lose contents for good when a texture is overwritten unread for several frames and
//! then drawn once and read later.

use crate::cmd::{Cmd, Ext};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

/// Consecutive frames a store's next use must have been an overwrite before it is predicted
/// dead. One frame is too few: a screenshot, a resize or a menu frame reads a target once.
pub const MIN_STREAK: u8 = 2;
/// Consecutive clean frames before an eligible texture is treated as transient (memoryless).
pub const MIN_TRANSIENT: u8 = 3;
/// Stores of one attachment per frame that are learned (later ones are never predicted).
pub const MAX_ORDINALS: usize = 16;
/// Textures tracked at once (more: untracked, never predicted; pins have no cap).
pub const MAX_PARENTS: usize = 4096;
/// Attachment views tracked per texture.
pub const MAX_KEYS_PER_PARENT: usize = 32;
/// Textures that missed before speculation is turned off for the whole process.
pub const MAX_MISSED: u32 = 8;
/// Pass signatures the census ([`Policy::set_census`]) keeps between two takes.
pub const MAX_CENSUS: usize = 1024;

/// Aspect bitmask for [`Key`] and [`Policy::read`].
pub const ASPECT_COLOR: u8 = 1 << 0;
pub const ASPECT_DEPTH: u8 = 1 << 1;
pub const ASPECT_STENCIL: u8 = 1 << 2;
pub const ASPECT_ALL: u8 = ASPECT_COLOR | ASPECT_DEPTH | ASPECT_STENCIL;

#[inline]
fn aspect_matches(key_aspect: u8, mask: u8) -> bool {
    let ka = if key_aspect == 0 {
        ASPECT_ALL
    } else {
        key_aspect
    };
    (ka & mask) != 0
}

/// The tile-memory census of one pass signature (`VMMATE_GPU_STATS`): what its attachments
/// loaded, what they stored, and what became of each store (its next use), in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SigUse {
    /// Attachments attached (one per aspect and pass encoder).
    pub attaches: u64,
    /// Loaded from memory (a Load action, or a partial Clear/DontCare that keeps the rest).
    pub loaded_bytes: u64,
    /// Stores the attachments would make (before any reduction).
    pub stored_bytes: u64,
    /// Next use a read: the store was needed.
    pub read_bytes: u64,
    /// Next use an overwrite, stored anyway: dead stores.
    pub dead_bytes: u64,
    /// Next use an overwrite, not stored: the executor's exact reductions, and predictions.
    pub exact_bytes: u64,
    pub spec_bytes: u64,
}

/// `VMMATE_TBDR_SPEC`: `exact` (no guesses; the default), `0` off (the kill switch), `log`
/// (learn and count, change nothing: the G-TILE counter), `stores` (speculative DontCare
/// stores), `1` / `on` (stores and memoryless transients). `stores` and `1` can lose contents
/// for good when a texture is overwritten unread for several frames and then drawn once and
/// read later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    /// No guesses; the default.
    Exact,
    Log,
    Stores,
    On,
}

impl Mode {
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            None | Some("exact") => Mode::Exact,
            Some("log") => Mode::Log,
            Some("stores") => Mode::Stores,
            Some("1" | "on") => Mode::On,
            _ => Mode::Off,
        }
    }

    /// Learns from the stream (every mode except Off and Exact).
    pub fn observes(self) -> bool {
        !matches!(self, Mode::Off | Mode::Exact)
    }

    /// Predicted stores really become DontCare.
    pub fn applies(self) -> bool {
        matches!(self, Mode::Stores | Mode::On)
    }

    /// Transient textures are substituted by memoryless ones.
    pub fn memoryless(self) -> bool {
        self == Mode::On
    }

    /// Placed D3D12 textures get pixel-format-view usage only where their format needs it,
    /// which keeps lossless compression; it does not depend on any guess.
    pub fn lean_placed(self) -> bool {
        self != Mode::Off
    }
}

/// One attachment store target: a texture (`parent`) and one aspect of one view of it (`view`,
/// any identity the caller derives from the view, its layers and the aspect; `aspect` is one of
/// [`ASPECT_COLOR`], [`ASPECT_DEPTH`], [`ASPECT_STENCIL`], or 0 for all aspects).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    pub parent: u64,
    pub view: u64,
    pub aspect: u8,
}

/// What an attachment's load action does to its previous contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadUse {
    /// Loaded (or only part of it overwritten): the previous store is read.
    Load,
    /// Clear or DontCare over the whole view: the previous store is dead.
    Overwrite,
}

/// An attachment of a render encoder whose stores are deferred.
#[derive(Clone, Copy, Debug)]
pub struct Attach {
    pub key: Key,
    /// The pass's attachment set (any stable hash): a prediction holds only for the same set.
    pub sig: u64,
    pub load: LoadUse,
    /// Bytes its store moves (render area x samples x bytes per pixel).
    pub bytes: u64,
    /// The texture qualifies for memoryless storage: depth/stencil or multisampled, one level,
    /// one slice, render-target use only.
    pub eligible: bool,
    /// The texture's own size in bytes (what memoryless would not keep resident).
    pub resident: u64,
    /// This attachment could take a memoryless stand-in (the view is the whole texture).
    pub substitutable: bool,
    /// The texture must never speculate, from facts only the caller has (placed in a heap
    /// or sparse: another resource aliases its memory).
    pub pinned: bool,
}

/// What to do with an [`Attach`]ed attachment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// Its store is predicted dead (made DontCare when [`Mode::applies`]).
    pub dont_care: bool,
    /// Attach a memoryless stand-in instead of the texture (implies `dont_care`).
    pub memoryless: bool,
    /// The texture stopped being transient: make it resident again before this use.
    pub fallback: bool,
    /// The load read a store predicted dead (see [`Read`]).
    pub miss: Read,
}

/// What a read of a texture found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Read {
    /// A store of it was predicted dead and its encoder has ended: the read sees undefined
    /// contents.
    pub miss: bool,
    /// The first miss of this policy (log it).
    pub first_miss: bool,
    /// Speculation was turned off for every texture by this miss.
    pub disabled_all: bool,
    /// The texture stopped being transient: make it resident again before this use.
    pub fallback: bool,
}

/// Counters since the last [`Policy::take_stats`] (`VMMATE_GPU_STATS` adds them to its line).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Stores predicted dead (DontCare when the mode applies them) and their bytes.
    pub spec_stores: u64,
    pub spec_bytes: u64,
    /// Predicted stores turned back into stores before their encoder ended (a read while it
    /// was still open): no cost.
    pub revived: u64,
    /// Predicted stores whose next use was an overwrite.
    pub hits: u64,
    /// Predicted stores read after their encoder ended.
    pub misses: u64,
    /// Real stores whose next use was an overwrite (stored and never read): the dead-store
    /// share G-TILE measures in `log` mode, with their bytes.
    pub dead_stores: u64,
    pub dead_bytes: u64,
    /// Attachments given a memoryless stand-in.
    pub memoryless: u64,
    /// Textures transient at the last frame (memoryless candidates in `log` and `stores`
    /// mode) and their resident bytes.
    pub transients: u64,
    pub transient_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    sig: u64,
    streak: u8,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    k: u16,
    sig: u64,
    bytes: u64,
    /// Predicted dead (counted in `spec_*`).
    spec: bool,
    /// Made dead by the executor's exact reductions before its encoder ended.
    exact: bool,
}

#[derive(Default)]
struct KeyState {
    hist: Vec<Entry>,
    ordinal: u16,
    pending: Option<Pending>,
}

#[derive(Default)]
struct ParentState {
    keys: Vec<Key>,
    eligible: bool,
    resident: u64,
    missed: bool,
    seen: bool,
    dirty: bool,
    clean_frames: u8,
    transient: bool,
}

/// The policy of one executor (see the module docs).
pub struct Policy {
    pub mode: Mode,
    keys: BTreeMap<Key, KeyState>,
    parents: BTreeMap<u64, ParentState>,
    /// Textures that never speculate (no cap: a pin may not be lost to a full table).
    pins: BTreeSet<u64>,
    /// Textures that stopped being transient without a use reporting it (see
    /// [`Policy::take_released`]).
    released: Vec<u64>,
    stats: Stats,
    missed: u32,
    disabled: bool,
    logged: bool,
    /// Per pass signature, while the census is on.
    census: Option<BTreeMap<u64, SigUse>>,
    /// `VMMATE_TBDR_ASPECT`: two-phase encoder attach + aspect-filtered loads and reads.
    aspect_aware: bool,
}

impl Policy {
    pub fn new(mode: Mode) -> Policy {
        Policy {
            mode,
            keys: BTreeMap::new(),
            parents: BTreeMap::new(),
            pins: BTreeSet::new(),
            released: Vec::new(),
            stats: Stats::default(),
            missed: 0,
            disabled: false,
            logged: false,
            census: None,
            aspect_aware: false,
        }
    }

    /// Enables or disables two-phase encoder attach and aspect-aware loads/reads
    /// (`VMMATE_TBDR_ASPECT=1`; default off = byte-identical to main).
    pub fn set_aspect_aware(&mut self, on: bool) {
        self.aspect_aware = on;
    }

    /// Whether two-phase encoder attach and aspect-aware loads/reads are active.
    pub fn aspect_aware(&self) -> bool {
        self.aspect_aware
    }

    /// Turns the per-signature census ([`SigUse`]) on or off (off drops what it holds).
    pub fn set_census(&mut self, on: bool) {
        self.census = on.then(BTreeMap::new);
    }

    /// The census since the last call, by pass signature (empty when it is off).
    pub fn take_census(&mut self) -> BTreeMap<u64, SigUse> {
        self.census
            .as_mut()
            .map(core::mem::take)
            .unwrap_or_default()
    }

    fn tally(&mut self, sig: u64, f: impl FnOnce(&mut SigUse)) {
        let Some(c) = self.census.as_mut() else {
            return;
        };
        if !c.contains_key(&sig) && c.len() >= MAX_CENSUS {
            return;
        }
        f(c.entry(sig).or_default());
    }

    /// The counters since the last call (the transient gauges stay).
    pub fn take_stats(&mut self) -> Stats {
        let s = self.stats;
        self.stats = Stats {
            transients: s.transients,
            transient_bytes: s.transient_bytes,
            ..Stats::default()
        };
        s
    }

    /// Whether `parent` is a transient texture (memoryless stand-ins, not resident).
    pub fn transient(&self, parent: u64) -> bool {
        self.parents.get(&parent).is_some_and(|p| p.transient)
    }

    /// Whether `parent` has a store predicted dead whose next use has not come yet.
    pub fn speculated(&self, parent: u64) -> bool {
        self.parents.get(&parent).is_some_and(|p| {
            p.keys.iter().any(|k| {
                self.keys
                    .get(k)
                    .and_then(|s| s.pending)
                    .is_some_and(|p| p.spec)
            })
        })
    }

    /// Whether speculation was turned off for every texture.
    pub fn disabled(&self) -> bool {
        self.disabled
    }

    /// Whether the policy knows `parent` (it was attached).
    pub fn tracked(&self, parent: u64) -> bool {
        self.parents.contains_key(&parent)
    }

    /// A memoryless decision for `parent` could not be followed (the caller attaches the
    /// texture itself): it is no longer transient. True if it was (make it resident again).
    pub fn keep_resident(&mut self, parent: u64) -> bool {
        self.parents.get_mut(&parent).is_some_and(|p| {
            p.dirty = true;
            Self::untransient(p)
        })
    }

    /// Whether `parent` never speculates.
    pub fn pinned(&self, parent: u64) -> bool {
        self.pins.contains(&parent)
    }

    /// The textures that stopped being transient because speculation was turned off for
    /// every texture ([`Read::disabled_all`]): make them resident again.
    pub fn take_released(&mut self) -> Vec<u64> {
        core::mem::take(&mut self.released)
    }

    /// Memoryless textures cannot be made here: from now on only stores are speculated.
    /// Returns the textures that were transient (make them resident again).
    pub fn stop_memoryless(&mut self) -> Vec<u64> {
        if self.mode == Mode::On {
            self.mode = Mode::Stores;
        }
        let mut was = Vec::new();
        for (&id, p) in self.parents.iter_mut() {
            if Self::untransient(p) {
                was.push(id);
            }
        }
        was
    }

    /// A render encoder with deferred stores opened with attachment `a`: its load is the next
    /// use of the attachment's previous store; returns what to do with this encoder's store.
    pub fn attach(&mut self, a: &Attach) -> Decision {
        let mut d = Decision::default();
        if !self.mode.observes() {
            return d;
        }
        if a.pinned {
            self.pins.insert(a.key.parent);
        }
        if !self.parents.contains_key(&a.key.parent) && self.parents.len() >= MAX_PARENTS {
            return d;
        }
        let p = self.parents.entry(a.key.parent).or_default();
        p.eligible = a.eligible;
        p.resident = a.resident;
        p.seen = true;
        if a.load == LoadUse::Load || a.pinned {
            p.dirty = true;
            d.fallback |= Self::untransient(p);
        }
        let room = p.keys.contains(&a.key) || p.keys.len() < MAX_KEYS_PER_PARENT;
        if room && !p.keys.contains(&a.key) {
            p.keys.push(a.key);
        } else if !room {
            // Unconditional correctness fix (F2a): a key that cannot be tracked cannot take
            // a memoryless stand-in, so a transient texture must become resident before Metal
            // attaches it.
            p.dirty = true;
            d.fallback |= Self::untransient(p);
        }
        let bytes = a.bytes;
        self.tally(a.sig, |u| {
            u.attaches += 1;
            u.stored_bytes += bytes;
            if a.load == LoadUse::Load {
                u.loaded_bytes += bytes;
            }
        });
        match a.load {
            LoadUse::Load => {
                let mask = if self.aspect_aware {
                    if a.key.aspect == 0 {
                        ASPECT_ALL
                    } else {
                        a.key.aspect
                    }
                } else {
                    ASPECT_ALL
                };
                // a load reads the texture's memory for matching aspect(s), whichever view
                // stored it last
                let mut miss = false;
                let mut i = 0;
                while let Some(&key) = self.parents.get(&a.key.parent).and_then(|p| p.keys.get(i)) {
                    i += 1;
                    if !aspect_matches(key.aspect, mask) {
                        continue;
                    }
                    miss |= self.resolve_read(key);
                }
                if miss {
                    d.miss = self.note_miss(a.key.parent);
                }
            }
            LoadUse::Overwrite => self.resolve_overwrite(a.key),
        }
        if !room {
            return d;
        }
        let transient = self.transient(a.key.parent);
        self.install_pending_store(a, false, &mut d);
        if transient && self.mode.memoryless() {
            if d.dont_care && a.substitutable && a.load == LoadUse::Overwrite {
                d.memoryless = true;
                self.stats.memoryless += 1;
            } else if let Some(p) = self.parents.get_mut(&a.key.parent) {
                // this use needs the texture's own memory
                p.dirty = true;
                d.fallback |= Self::untransient(p);
            }
        }
        d
    }

    /// All attachments of one render encoder opened together (`atts`), writing one
    /// [`Decision`] per element into `out`.
    ///
    /// With [`Self::aspect_aware`] off (default), delegates to [`Self::attach`] in order
    /// (identical to main). With it on, runs two phases:
    /// 1. Register parents/keys, update dirty/fallback/census, and resolve all incoming loads
    ///    (filtered by aspect) and overwrites against *prior* encoders' pending stores.
    /// 2. Install the new pending stores and predictions for this encoder (deduplicating any
    ///    repeated key conservatively), then apply parent-coherent memoryless decisions.
    ///
    /// No attachment of an encoder ever resolves a pending store installed by the same encoder.
    pub fn attach_group(&mut self, atts: &[Attach], out: &mut Vec<Decision>) {
        out.clear();
        if !self.mode.observes() {
            out.resize(atts.len(), Decision::default());
            return;
        }
        if !self.aspect_aware {
            out.reserve(atts.len());
            for a in atts {
                out.push(self.attach(a));
            }
            return;
        }
        const FLAG_TRACKED: u8 = 1 << 0;
        const FLAG_ROOM: u8 = 1 << 1;
        const FLAG_FIRST_KEY: u8 = 1 << 2;
        const FLAG_DUP: u8 = 1 << 3;
        out.resize(atts.len(), Decision::default());
        let mut stack_flags = [0u8; 16];
        let mut heap_flags: Vec<u8> = Vec::new();
        let flags: &mut [u8] = if atts.len() <= stack_flags.len() {
            &mut stack_flags[..atts.len()]
        } else {
            heap_flags.resize(atts.len(), 0);
            &mut heap_flags
        };

        // Phase 1a: register parents and keys, mark dirty/fallback, tally census once per key.
        for (idx, a) in atts.iter().enumerate() {
            let first_key = !atts[..idx].iter().any(|b| b.key == a.key);
            let dup = atts
                .iter()
                .enumerate()
                .any(|(j, b)| j != idx && b.key == a.key);
            if a.pinned {
                self.pins.insert(a.key.parent);
            }
            if !self.parents.contains_key(&a.key.parent) && self.parents.len() >= MAX_PARENTS {
                continue;
            }
            let p = self.parents.entry(a.key.parent).or_default();
            p.eligible = a.eligible;
            p.resident = a.resident;
            p.seen = true;
            if a.load == LoadUse::Load || a.pinned || dup {
                p.dirty = true;
                out[idx].fallback |= Self::untransient(p);
            }
            let room = p.keys.contains(&a.key) || p.keys.len() < MAX_KEYS_PER_PARENT;
            if room && !p.keys.contains(&a.key) {
                p.keys.push(a.key);
            } else if !room {
                p.dirty = true;
                out[idx].fallback |= Self::untransient(p);
            }
            flags[idx] = FLAG_TRACKED
                | if room { FLAG_ROOM } else { 0 }
                | if first_key { FLAG_FIRST_KEY } else { 0 }
                | if dup { FLAG_DUP } else { 0 };
            if first_key {
                let bytes = a.bytes;
                let any_load = atts
                    .iter()
                    .any(|b| b.key == a.key && b.load == LoadUse::Load);
                self.tally(a.sig, |u| {
                    u.attaches += 1;
                    u.stored_bytes += bytes;
                    if any_load {
                        u.loaded_bytes += bytes;
                    }
                });
            }
        }

        // Phase 1b: resolve all incoming loads (aspect-filtered), then overwrites, against
        // prior encoders' pending stores.
        for (idx, a) in atts.iter().enumerate() {
            if flags[idx] & FLAG_TRACKED == 0 || a.load != LoadUse::Load {
                continue;
            }
            let mask = if a.key.aspect == 0 {
                ASPECT_ALL
            } else {
                a.key.aspect
            };
            let mut miss = false;
            let mut i = 0;
            while let Some(&key) = self.parents.get(&a.key.parent).and_then(|p| p.keys.get(i)) {
                i += 1;
                if !aspect_matches(key.aspect, mask) {
                    continue;
                }
                miss |= self.resolve_read(key);
            }
            if miss {
                out[idx].miss = self.note_miss(a.key.parent);
            }
        }
        for (idx, a) in atts.iter().enumerate() {
            if flags[idx] & FLAG_TRACKED == 0 || a.load != LoadUse::Overwrite {
                continue;
            }
            self.resolve_overwrite(a.key);
        }

        // Phase 2a: install this encoder's new pending stores and predictions (once per unique key;
        // duplicate keys in one encoder conservatively disable speculation on all sharing slots).
        for (idx, a) in atts.iter().enumerate() {
            if flags[idx] & FLAG_ROOM == 0 || flags[idx] & FLAG_FIRST_KEY == 0 {
                continue;
            }
            self.install_pending_store(a, flags[idx] & FLAG_DUP != 0, &mut out[idx]);
        }

        // Phase 2b: parent-coherent memoryless decisions — a transient parent uses memoryless
        // only when every attachment of that parent in this encoder qualifies; otherwise all
        // siblings stay resident with a single fallback and zero memoryless overcount.
        if self.mode.memoryless() {
            for (idx, a) in atts.iter().enumerate() {
                if flags[idx] & FLAG_TRACKED == 0 {
                    continue;
                }
                if atts[..idx].iter().any(|b| b.key.parent == a.key.parent) {
                    continue;
                }
                let parent = a.key.parent;
                if !self.transient(parent) {
                    continue;
                }
                let all_ok = atts.iter().enumerate().all(|(j, b)| {
                    b.key.parent != parent
                        || (flags[j] & FLAG_ROOM != 0
                            && flags[j] & FLAG_DUP == 0
                            && out[j].dont_care
                            && b.substitutable
                            && b.load == LoadUse::Overwrite)
                });
                if all_ok {
                    for (j, b) in atts.iter().enumerate() {
                        if b.key.parent == parent {
                            out[j].memoryless = true;
                            self.stats.memoryless += 1;
                        }
                    }
                } else if let Some(p) = self.parents.get_mut(&parent) {
                    p.dirty = true;
                    out[idx].fallback |= Self::untransient(p);
                }
            }
        }
    }

    fn install_pending_store(&mut self, a: &Attach, force_no_spec: bool, d: &mut Decision) {
        let blocked = force_no_spec
            || self.pins.contains(&a.key.parent)
            || self.disabled
            || self.parents.get(&a.key.parent).is_some_and(|p| p.missed);
        let ks = self.keys.entry(a.key).or_default();
        let k = ks.ordinal;
        ks.ordinal = ks.ordinal.saturating_add(1);
        let slot = usize::from(k);
        let predicted = !blocked
            && ks
                .hist
                .get(slot)
                .is_some_and(|e| e.sig == a.sig && e.streak >= MIN_STREAK);
        let fresh = Entry {
            sig: a.sig,
            streak: 0,
        };
        if slot < MAX_ORDINALS && slot == ks.hist.len() {
            ks.hist.push(fresh);
        } else if let Some(e) = ks.hist.get_mut(slot)
            && e.sig != a.sig
        {
            *e = fresh;
        }
        ks.pending = Some(Pending {
            k,
            sig: a.sig,
            bytes: a.bytes,
            spec: predicted,
            exact: false,
        });
        d.dont_care = predicted;
        if predicted {
            self.stats.spec_stores += 1;
            self.stats.spec_bytes += a.bytes;
        }
    }

    /// Conservative pessimization after Metal fails to open an encoder whose attachments were
    /// already fed to [`Self::attach_group`]: pins `parent` (no future speculative DontCare or
    /// memoryless stand-in, even if the failed attach shifted `ordinal`), marks it dirty and
    /// non-transient, clears every pending store of `parent` so no later pass can mis-resolve a
    /// never-executed encoder, and zeroes all streak counters. Returns `true` if `parent` was
    /// transient.
    pub fn abort_parent(&mut self, parent: u64) -> bool {
        if !self.mode.observes() {
            return false;
        }
        self.pins.insert(parent);
        let Some(p) = self.parents.get_mut(&parent) else {
            return false;
        };
        p.dirty = true;
        let fallback = Self::untransient(p);
        let mut i = 0;
        while let Some(&key) = self.parents.get(&parent).and_then(|p| p.keys.get(i)) {
            i += 1;
            if let Some(ks) = self.keys.get_mut(&key) {
                if let Some(pend) = ks.pending.take()
                    && pend.spec
                {
                    self.stats.spec_stores = self.stats.spec_stores.saturating_sub(1);
                    self.stats.spec_bytes = self.stats.spec_bytes.saturating_sub(pend.bytes);
                }
                for e in &mut ks.hist {
                    e.streak = 0;
                }
            }
        }
        fallback
    }

    /// The executor's exact reductions made `key`'s store of the open encoder dead: the
    /// saving is theirs, not a prediction's.
    pub fn exact_kill(&mut self, key: Key) {
        let Some(p) = self.keys.get_mut(&key).and_then(|k| k.pending.as_mut()) else {
            return;
        };
        if p.spec {
            p.spec = false;
            self.stats.spec_stores = self.stats.spec_stores.saturating_sub(1);
            self.stats.spec_bytes = self.stats.spec_bytes.saturating_sub(p.bytes);
        }
        p.exact = true;
    }

    /// `key`'s store of the open encoder is a real store again (a read while the encoder is
    /// still open): true if it had been predicted dead.
    pub fn revive(&mut self, key: Key) -> bool {
        let Some(p) = self.keys.get_mut(&key).and_then(|k| k.pending.as_mut()) else {
            return false;
        };
        p.exact = false;
        if !p.spec {
            return false;
        }
        p.spec = false;
        self.stats.spec_stores = self.stats.spec_stores.saturating_sub(1);
        self.stats.spec_bytes = self.stats.spec_bytes.saturating_sub(p.bytes);
        self.stats.revived += 1;
        true
    }

    /// Something can see `parent`'s contents (a shader resource or UAV bind, a copy or resolve
    /// source, a partial write, a CPU read, a Present). `aspects` is a bitmask of
    /// [`ASPECT_COLOR`] / [`ASPECT_DEPTH`] / [`ASPECT_STENCIL`] (ignored when
    /// [`Self::aspect_aware`] is off, which treats every read as [`ASPECT_ALL`]). For each
    /// matching predicted store of it, `revive(key)` is asked first: true if the caller made
    /// that store a real store because its encoder is still open (no miss). `pin`: the texture
    /// never speculates again.
    pub fn read(
        &mut self,
        parent: u64,
        aspects: u8,
        pin: bool,
        mut revive: impl FnMut(Key) -> bool,
    ) -> Read {
        let mut r = Read::default();
        if !self.mode.observes() {
            return r;
        }
        if pin {
            self.pins.insert(parent);
        }
        let mask = if self.aspect_aware {
            aspects
        } else {
            ASPECT_ALL
        };
        if mask == 0 && !pin {
            return r;
        }
        let Some(p) = self.parents.get_mut(&parent) else {
            return r;
        };
        p.dirty = true;
        r.fallback = Self::untransient(p);
        if mask == 0 {
            return r;
        }
        let mut i = 0;
        while let Some(&key) = self.parents.get(&parent).and_then(|p| p.keys.get(i)) {
            i += 1;
            if !aspect_matches(key.aspect, mask) {
                continue;
            }
            let spec = self
                .keys
                .get(&key)
                .and_then(|k| k.pending)
                .is_some_and(|p| p.spec);
            if spec && revive(key) {
                self.revive(key);
            }
            r.miss |= self.resolve_read(key);
        }
        if r.miss {
            let m = self.note_miss(parent);
            (r.first_miss, r.disabled_all) = (m.first_miss, m.disabled_all);
        }
        r
    }

    /// A read of `parent` missed: it never speculates again (nothing does after
    /// [`MAX_MISSED`] textures).
    fn note_miss(&mut self, parent: u64) -> Read {
        let mut r = Read {
            miss: true,
            ..Read::default()
        };
        if let Some(p) = self.parents.get_mut(&parent)
            && !p.missed
        {
            p.missed = true;
            self.missed += 1;
            if self.missed >= MAX_MISSED && !self.disabled {
                self.disabled = true;
                r.disabled_all = true;
                for (&id, p) in self.parents.iter_mut() {
                    if Self::untransient(p) {
                        self.released.push(id);
                    }
                }
            }
        }
        r.first_miss = !core::mem::replace(&mut self.logged, true);
        r
    }

    /// The whole view `key` is overwritten (a clear, a discard of it) before anything reads it.
    pub fn overwrite(&mut self, key: Key) {
        if self.mode.observes() {
            self.resolve_overwrite(key);
        }
    }

    /// Every subresource of `parent` is overwritten (CopyResource into it, a discard of it).
    pub fn overwrite_all(&mut self, parent: u64) {
        if !self.mode.observes() {
            return;
        }
        let mut i = 0;
        while let Some(&key) = self.parents.get(&parent).and_then(|p| p.keys.get(i)) {
            self.resolve_overwrite(key);
            i += 1;
        }
    }

    /// The attachment keys known for `parent`.
    pub fn keys_of(&self, parent: u64) -> &[Key] {
        self.parents.get(&parent).map_or(&[], |p| &p.keys)
    }

    /// `parent` is gone (or its identity was reused): forget everything about it.
    pub fn forget(&mut self, parent: u64) {
        self.pins.remove(&parent);
        if let Some(p) = self.parents.remove(&parent) {
            for k in p.keys {
                self.keys.remove(&k);
            }
        }
    }

    /// A frame ended (Present). Returns the textures that became transient this frame (the
    /// caller stops keeping them resident).
    pub fn frame(&mut self) -> Vec<u64> {
        let mut newly = Vec::new();
        if !self.mode.observes() {
            return newly;
        }
        for k in self.keys.values_mut() {
            k.ordinal = 0;
        }
        let (mut n, mut bytes) = (0u64, 0u64);
        let off = self.disabled;
        for (&id, p) in self.parents.iter_mut() {
            let blocked = self.pins.contains(&id) || p.missed || off;
            if p.eligible && p.seen && !p.dirty && !blocked {
                p.clean_frames = p.clean_frames.saturating_add(1);
            } else if p.dirty || blocked {
                // (a transient texture made dirty was already reported by that use)
                p.clean_frames = 0;
                p.transient = false;
            }
            if p.clean_frames >= MIN_TRANSIENT {
                if !p.transient && self.mode.memoryless() {
                    p.transient = true;
                    newly.push(id);
                }
                n += 1;
                bytes += p.resident;
            }
            p.seen = false;
            p.dirty = false;
        }
        self.stats.transients = n;
        self.stats.transient_bytes = bytes;
        newly
    }

    /// Clears `p`'s transient state; true if it was transient.
    fn untransient(p: &mut ParentState) -> bool {
        p.clean_frames = 0;
        core::mem::replace(&mut p.transient, false)
    }

    /// `key`'s pending store was read; true on a miss (predicted and not made a store again).
    fn resolve_read(&mut self, key: Key) -> bool {
        let Some(ks) = self.keys.get_mut(&key) else {
            return false;
        };
        let Some(p) = ks.pending.take() else {
            return false;
        };
        if let Some(e) = ks.hist.get_mut(usize::from(p.k))
            && e.sig == p.sig
        {
            e.streak = 0;
        }
        let miss = p.spec && !p.exact;
        if miss {
            self.stats.misses += 1;
        }
        self.tally(p.sig, |u| u.read_bytes += p.bytes);
        miss
    }

    fn resolve_overwrite(&mut self, key: Key) {
        let Some(ks) = self.keys.get_mut(&key) else {
            return;
        };
        let Some(p) = ks.pending.take() else {
            return;
        };
        if let Some(e) = ks.hist.get_mut(usize::from(p.k))
            && e.sig == p.sig
        {
            e.streak = e.streak.saturating_add(1);
        }
        if p.spec {
            self.stats.hits += 1;
            self.tally(p.sig, |u| u.spec_bytes += p.bytes);
        } else if !p.exact {
            self.stats.dead_stores += 1;
            self.stats.dead_bytes += p.bytes;
            self.tally(p.sig, |u| u.dead_bytes += p.bytes);
        } else {
            self.tally(p.sig, |u| u.exact_bytes += p.bytes);
        }
    }
}

/// How a command uses an object id, for the policy (in D3D order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    /// Can see the contents of all aspects (applied before the command runs).
    Read(u32),
    /// Shader resource or UAV view bind: can see only the view's aspect(s) when
    /// [`Policy::aspect_aware`] is on (applied before the command runs).
    ReadView(u32),
    /// Can see them, and the texture must never speculate (CPU reads, presents, sharing,
    /// tile mappings, descriptor heaps; applied before the command runs).
    Pin(u32),
    /// The command makes this texture, which must never speculate (an opened shared texture,
    /// an imported surface): applied after the command ran, once it exists. Placed and
    /// reserved textures are pinned through [`Attach::pinned`] instead (their command names
    /// the next CreateTexture, and the placement may be refused).
    PinCreated(u32),
    /// Every subresource is overwritten (applied after the command ran).
    OverwriteAll(u32),
}

/// The [`Use`]s of a core command, passed to `f`. Clears and pass attachments are the
/// executor's (they need the view's aspects and the pass's size).
pub fn core_uses(cmd: &Cmd<'_>, mut f: impl FnMut(Use)) {
    match cmd {
        Cmd::UpdateSubresource { id, .. } => f(Use::Read(*id)),
        Cmd::SetShaderResources { views, .. } => views.iter().for_each(|v| f(Use::ReadView(v))),
        Cmd::Present { texture, .. } => f(Use::Pin(*texture)),
        _ => {}
    }
}

/// The [`Use`]s of an extended command, passed to `f`. Discards are the executor's.
pub fn ext_uses(cmd: &Ext<'_>, mut f: impl FnMut(Use)) {
    match cmd {
        Ext::CopyResource { dst, src } => {
            f(Use::Read(*src));
            f(Use::OverwriteAll(*dst));
        }
        Ext::CopySubresourceRegion { dst, src, .. } | Ext::ResolveSubresource { dst, src, .. } => {
            f(Use::Read(*src));
            f(Use::Read(*dst));
        }
        Ext::GenerateMips { view } | Ext::ClearUnorderedAccessView { view, .. } => {
            f(Use::Read(*view))
        }
        Ext::SetUnorderedAccessViews { views, .. } => {
            views.iter().for_each(|v| f(Use::ReadView(v)))
        }
        Ext::CopyBufferToTexture { dst, .. } => f(Use::Read(*dst)),
        Ext::Upscale {
            color,
            depth,
            motion,
            exposure,
            reactive,
            output,
            ..
        } => [color, depth, motion, exposure, reactive, output]
            .into_iter()
            .for_each(|v| f(Use::Read(*v))),
        Ext::Readback { resource, .. }
        | Ext::ReadbackMemory { resource, .. }
        | Ext::TileMappings { resource, .. } => f(Use::Pin(*resource)),
        Ext::ShareTexture { id, .. } => f(Use::Pin(*id)),
        Ext::OpenSharedTexture { id, .. } => f(Use::PinCreated(*id)),
        Ext::ImportSurface { luma, chroma, .. } => {
            f(Use::PinCreated(*luma));
            f(Use::PinCreated(*chroma));
        }
        // records of four words: kind, object id, byte offset, byte size
        Ext::HeapWrite { entries, .. } => entries
            .iter()
            .skip(1)
            .step_by(4)
            .for_each(|v| f(Use::Pin(v))),
        _ => {}
    }
}

/// DXGI_FORMAT values of the TYPELESS formats (resources whose views may take another format
/// of the family).
pub fn dxgi_typeless(f: u32) -> bool {
    matches!(
        f,
        1 | 5
            | 9
            | 15
            | 19
            | 21
            | 22
            | 23
            | 27
            | 33
            | 39
            | 44
            | 46
            | 47
            | 48
            | 53
            | 60
            | 70
            | 73
            | 76
            | 79
            | 82
            | 90
            | 92
            | 94
            | 97
    )
}

/// D3D12 placed textures: whether one needs pixel-format-view usage from the start (it cannot
/// be recreated with it later without leaving its heap). Only TYPELESS formats take views of
/// another layout (our D3D12 reports CastingFullyTypedFormatSupported FALSE), and depth/stencil
/// formats take stencil views. Swizzled views (X8 SRVs, app component mappings) and sRGB-twin
/// views need no usage (vmmate-metal `PixelFormat::needs_format_view`, tests/format_views.rs),
/// so X8 textures and aliased render targets and UAVs keep lossless compression without ever
/// leaving their heap (the component-mapping case is gone).
pub fn placed_needs_format_views(dxgi: u32, stencil: bool) -> bool {
    dxgi_typeless(dxgi) || stencil
}

#[cfg(test)]
mod tests;
