//! The incremental front end: what the runtime asks per RIP, answered lazily from a mapped image.
//!
//! [`LazyImage`] parses only the cheap metadata up front (unwind entries, exports, the CFG
//! table, import slots); a CFG is built the first time someone asks for it and cached. Lookups:
//!
//! - [`LazyImage::function_containing`]: with unwind info, a binary search of `.pdata` and
//!   its chain; otherwise the nearest known starts below RIP, whose CFGs are built until one holds
//!   it; otherwise a [`Lookup::Region`] discovered from RIP itself.
//! - [`LazyImage::cfg`]: the CFG of the function at an entry.
//!
//! [`discover_region`] serves code outside every image (guest JIT output): a bounded walk from
//! RIP that trusts nothing but the bytes.
//!
//! Memory input: the crate never touches guest memory itself. [`LazyImage`] takes a byte buffer
//! the caller copied out of the guest with its own fault-safe reads, through
//! [`LazyImage::from_mapped`] (`buf` laid out as mapped at `base`); pages the copy could not
//! read must be zero-filled, and a walk that reaches two `00 00` instructions in a row stops
//! there as a conflict ([`crate::Confidence::Unknown`]) instead of decoding padding as code.
//! [`discover_region`] takes any caller-supplied [`Memory`] implementation, so a runtime can
//! back it with its own fault-safe reader directly.
//!
//! Not thread-safe by itself (`&mut self`): the runtime holds it under its per-module lock. CFGs
//! are shared as `Arc` so a reader keeps a consistent graph after an invalidation.

use std::sync::Arc;

use crate::cfg::{self, Cfg, Limits, Nothing, Target};
use crate::discover::{Kb, build_one};
use crate::image::PeMemory;
use crate::unwind::Pdata;
use crate::{Confidence, Error, FastMap as HashMap, Memory, Mode, Sources};

/// What holds an address.
#[derive(Clone, Debug)]
pub enum Lookup {
    Function {
        entry: u64,
        /// The function's bytes (unwind ranges, or the CFG's).
        ranges: Vec<(u64, u64)>,
        confidence: Confidence,
        cfg: Arc<Cfg>,
    },
    /// No known function holds it: a region discovered from the address (low confidence).
    Region(Arc<Cfg>),
}

/// How many known starts below an address are tried before falling back to a region.
const NEAREST: usize = 8;

pub struct LazyImage<'a> {
    m: PeMemory<'a>,
    kb: Kb,
    cache: HashMap<u64, Arc<Cfg>>,
    limits: Limits,
}

impl<'a> LazyImage<'a> {
    /// An image as the loader mapped it (offset == RVA), at load address `base`.
    pub fn from_mapped(image: &'a [u8], base: u64) -> Result<Self, Error> {
        Ok(Self::new(PeMemory::from_mapped(image, base)?))
    }

    /// A PE file, at its preferred base.
    pub fn from_file(file: &'a [u8]) -> Result<Self, Error> {
        Ok(Self::new(PeMemory::from_file(file)?))
    }

    pub fn new(m: PeMemory<'a>) -> Self {
        let pdata = Pdata::parse(&m);
        let mut kb = Kb::new(&m, pdata);
        let unwind_src = if kb.pdata.from_eh_frame {
            Sources::EH_FRAME
        } else {
            Sources::PDATA
        };
        for i in 0..kb.pdata.entries.len() {
            if kb.pdata.is_primary(i) {
                let b = kb.pdata.entries[i].begin;
                kb.add(b, unwind_src);
            }
        }
        let mut seeds: Vec<(u64, Sources)> = Vec::new();
        seeds.extend(m.entry().map(|e| (e, Sources::ENTRY)));
        seeds.extend(m.exports().into_iter().map(|e| (e, Sources::EXPORT)));
        seeds.extend(m.tls_callbacks().into_iter().map(|e| (e, Sources::TLS)));
        let (guard, seh) = m.load_config_tables();
        seeds.extend(guard.into_iter().map(|e| (e, Sources::GUARD_CF)));
        if m.mode == Mode::X86 {
            seeds.extend(seh.into_iter().map(|e| (e, Sources::SAFESEH)));
        }
        seeds.extend(kb.pdata.handlers.iter().map(|&e| (e, Sources::EH_HANDLER)));
        for (va, s) in seeds {
            if kb
                .pdata
                .containing(va)
                .is_none_or(|i| kb.pdata.entries[i].begin == va)
            {
                kb.add(va, s);
            }
        }
        LazyImage {
            m,
            kb,
            cache: HashMap::default(),
            limits: Limits::default(),
        }
    }

    pub fn memory(&self) -> &PeMemory<'a> {
        &self.m
    }

    /// Record a function start the runtime observed (control arrived by a call).
    pub fn add_start(&mut self, va: u64) {
        if self.m.is_exec(va) {
            self.kb.add(va, Sources::RUNTIME);
        }
    }

    /// Drop cached CFGs that overlap `[start, end)` (code was written there).
    pub fn invalidate(&mut self, start: u64, end: u64) {
        self.cache
            .retain(|_, c| !c.blocks.iter().any(|b| b.start < end && b.end > start));
    }

    /// The CFG of the function at `entry` (built once, then cached). Direct call targets it
    /// finds become known starts.
    pub fn cfg(&mut self, entry: u64) -> Arc<Cfg> {
        if let Some(c) = self.cache.get(&entry) {
            return c.clone();
        }
        let c = Arc::new(build_one(&self.m, &self.kb, entry, self.limits));
        if !matches!(c.status, cfg::Status::Conflict { .. }) {
            for call in &c.calls {
                if let Target::Direct(t) = call.target
                    && self.m.is_exec(t)
                    && self
                        .kb
                        .pdata
                        .containing(t)
                        .is_none_or(|i| self.kb.pdata.entries[i].begin == t)
                {
                    self.kb.add(t, Sources::CALL);
                }
            }
        }
        self.cache.insert(entry, c.clone());
        c
    }

    fn confidence(&self, entry: u64, c: &Cfg) -> Confidence {
        let s = self.kb.starts.get(&entry).copied().unwrap_or_default();
        if matches!(c.status, cfg::Status::Conflict { .. }) {
            Confidence::Unknown
        } else if c.status == cfg::Status::Truncated {
            Confidence::Low
        } else if s.intersects(Sources::METADATA) {
            Confidence::High
        } else if s.intersects(Sources::CALL | Sources::RUNTIME) {
            Confidence::Medium
        } else {
            Confidence::Low
        }
    }

    /// The function holding `va`, or a region discovered from it.
    pub fn function_containing(&mut self, va: u64) -> Option<Lookup> {
        if !self.m.is_exec(va) {
            return None;
        }
        if let Some(i) = self.kb.pdata.containing(va)
            && let Some(p) = self.kb.pdata.primary[i]
        {
            let entry = self.kb.pdata.entries[p].begin;
            let cfg = self.cfg(entry);
            let ranges = self.kb.bounds(entry).unwrap_or_else(|| cfg.ranges());
            let confidence = self.confidence(entry, &cfg);
            return Some(Lookup::Function {
                entry,
                ranges,
                confidence,
                cfg,
            });
        }
        let near: Vec<u64> = self
            .kb
            .ordered
            .range(..=va)
            .rev()
            .take(NEAREST)
            .copied()
            .collect();
        for entry in near {
            let cfg = self.cfg(entry);
            if cfg.block_at(va).is_some() {
                let confidence = self.confidence(entry, &cfg);
                return Some(Lookup::Function {
                    entry,
                    ranges: cfg.ranges(),
                    confidence,
                    cfg,
                });
            }
        }
        let r = Arc::new(cfg::build(
            &self.m,
            self.m.mode,
            &self.kb,
            va,
            None,
            Limits {
                max_insns: 4096,
                tail_before_entry: false,
            },
        ));
        Some(Lookup::Region(r))
    }
}

/// A bounded CFG walk from `va` in memory no image describes (guest JIT code): no unwind
/// info, no known starts, nothing but the bytes. Calls are recorded, not followed.
pub fn discover_region(mem: &dyn Memory, mode: Mode, va: u64, max_insns: usize) -> Cfg {
    cfg::build(
        mem,
        mode,
        &Nothing,
        va,
        None,
        Limits {
            max_insns,
            tail_before_entry: false,
        },
    )
}
