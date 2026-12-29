//! Whole-image discovery: seeds from metadata, recursive descent to a fixed point (new call and
//! tail-call targets, no-return functions), then code-pointer hints, fragment folding and the
//! cross-function overlap check.

use std::collections::BTreeSet;
use std::time::Instant;

use crate::cfg::{self, Cfg, Knowledge, Limits, Status, Target, Term};
use crate::image::{PeMemory, noreturn_import};
use crate::unwind::Pdata;
use crate::{Confidence, FastMap as HashMap, FastSet as HashSet, Flags, Memory, Mode, Sources};

/// Which sources to use (all by default; switching some off measures what each contributes).
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub pdata: bool,
    pub guard_cf: bool,
    /// Exports, entry point, TLS callbacks, SafeSEH handlers.
    pub exports: bool,
    pub tail_calls: bool,
    /// Relocated pointers and RIP-relative operands as code-pointer hints.
    pub hints: bool,
    pub limits: Limits,
    /// Rebuild rounds for new starts and no-return functions.
    pub max_rounds: usize,
    /// Instructions decoded for the whole image (rebuilds and rejected hints included); once
    /// spent, no further CFG is built and [`Stats::out_of_budget`] is set.
    pub max_work_insns: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            pdata: true,
            guard_cf: true,
            exports: true,
            tail_calls: true,
            hints: true,
            limits: Limits::default(),
            max_rounds: 8,
            max_work_insns: 1 << 26,
        }
    }
}

/// A discovered function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub entry: u64,
    /// Its bytes, ascending and disjoint: unwind ranges (primary and chained) when the image has
    /// them for it, else the CFG's blocks.
    pub ranges: Vec<(u64, u64)>,
    pub sources: Sources,
    pub confidence: Confidence,
    pub flags: Flags,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub exec_bytes: u64,
    pub insns: u64,
    pub cfg_builds: u64,
    pub tables: u64,
    /// Functions with an unresolved indirect jump.
    pub incomplete: u64,
    pub conflicts: u64,
    /// Code-pointer hints tried and accepted.
    pub hints_tried: u64,
    pub hints_accepted: u64,
    /// Unwind fragments folded into their parent (GCC's cold partitions).
    pub fragments_folded: u64,
    /// Instructions decoded by every CFG build, and whether that hit [`Options::max_work_insns`].
    pub work_insns: u64,
    pub out_of_budget: bool,
    pub micros: u64,
}

/// The result of [`analyze`].
pub struct Analysis {
    pub mode: Mode,
    /// The VA of RVA 0.
    pub base: u64,
    /// Functions by entry address.
    pub functions: Vec<Function>,
    pub cfgs: HashMap<u64, Cfg>,
    pub stats: Stats,
}

impl Analysis {
    pub fn function(&self, entry: u64) -> Option<&Function> {
        self.functions
            .binary_search_by_key(&entry, |f| f.entry)
            .ok()
            .map(|i| &self.functions[i])
    }

    /// The function whose ranges hold `va` (the nearest entry when several share code).
    pub fn function_containing(&self, va: u64) -> Option<&Function> {
        let i = self.functions.partition_point(|f| f.entry <= va);
        self.functions[..i]
            .iter()
            .rev()
            .take(64)
            .find(|f| f.ranges.iter().any(|&(s, e)| va >= s && va < e))
            .or_else(|| {
                self.functions
                    .iter()
                    .find(|f| f.ranges.iter().any(|&(s, e)| va >= s && va < e))
            })
    }

    pub fn cfg(&self, entry: u64) -> Option<&Cfg> {
        self.cfgs.get(&entry)
    }
}

pub(crate) struct Kb {
    pub starts: HashMap<u64, Sources>,
    pub ordered: BTreeSet<u64>,
    pub noret: HashSet<u64>,
    pub slots: HashMap<u64, bool>,
    pub pdata: Pdata,
    /// Chained unwind entries by their primary's index.
    frags: HashMap<usize, Vec<usize>>,
    /// Starts in the order they were added (a CFG built when `added.len()` was n knows the
    /// first n).
    pub added: Vec<u64>,
}

impl Knowledge for Kb {
    fn is_start(&self, va: u64) -> bool {
        self.starts.contains_key(&va)
    }
    fn noreturn(&self, va: u64) -> bool {
        self.noret.contains(&va)
    }
    fn noreturn_slot(&self, slot: u64) -> bool {
        self.slots.get(&slot).copied().unwrap_or(false)
    }
    fn is_import_slot(&self, slot: u64) -> bool {
        self.slots.contains_key(&slot)
    }
    fn claimed(&self, va: u64) -> bool {
        self.pdata.containing(va).is_some()
    }
}

impl Kb {
    pub(crate) fn new(m: &PeMemory<'_>, pdata: Pdata) -> Kb {
        let slots = m
            .import_slots()
            .into_iter()
            .map(|(s, n)| (s, noreturn_import(&n)))
            .collect();
        let mut frags: HashMap<usize, Vec<usize>> = HashMap::default();
        for (j, p) in pdata.primary.iter().enumerate() {
            if let Some(p) = *p
                && p != j
            {
                frags.entry(p).or_default().push(j);
            }
        }
        Kb {
            starts: HashMap::default(),
            ordered: BTreeSet::new(),
            noret: HashSet::default(),
            slots,
            pdata,
            frags,
            added: Vec::new(),
        }
    }

    /// Add a start; returns true when it is new.
    pub(crate) fn add(&mut self, va: u64, s: Sources) -> bool {
        let e = self.starts.entry(va).or_default();
        let new = e.0 == 0;
        *e |= s;
        if new {
            self.ordered.insert(va);
            self.added.push(va);
        }
        new
    }

    /// Unwind bounds of a primary entry: its own range and its chained fragments'.
    pub(crate) fn bounds(&self, entry: u64) -> Option<Vec<(u64, u64)>> {
        let i = self.pdata.find_begin(entry)?;
        if !self.pdata.is_primary(i) {
            return None;
        }
        let mut r = vec![(self.pdata.entries[i].begin, self.pdata.entries[i].end)];
        if let Some(frags) = self.frags.get(&i) {
            r.extend(
                frags
                    .iter()
                    .map(|&j| (self.pdata.entries[j].begin, self.pdata.entries[j].end)),
            );
        }
        r.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(r.len());
        for (s, e) in r {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        Some(merged)
    }

    /// An address a call or tail call may start a function at: executable, and not inside
    /// another function's unwind range (only at its begin).
    fn startable(&self, m: &PeMemory<'_>, va: u64) -> bool {
        m.is_exec(va)
            && match self.pdata.containing(va) {
                Some(i) => self.pdata.entries[i].begin == va && self.pdata.is_primary(i),
                None => true,
            }
    }

    /// Whether no path of `c` returns (its exits all reach no-return code).
    fn cfg_noreturn(&self, c: &Cfg) -> bool {
        c.status == Status::Complete
            && !c.blocks.is_empty()
            && !c
                .blocks
                .iter()
                .any(|b| matches!(b.term, Term::Ret | Term::Indirect | Term::Broken))
            && c.tail_calls.iter().all(|t| match *t {
                Target::Direct(t) => self.noret.contains(&t),
                Target::Slot(s) => self.noreturn_slot(s),
                Target::Indirect => false,
            })
    }
}

/// Analyse a whole image.
pub fn analyze(m: &PeMemory<'_>, opts: &Options) -> Analysis {
    let t0 = Instant::now();
    // opts.pdata switches off unwind data of both kinds
    let pdata = if opts.pdata {
        Pdata::parse(m)
    } else {
        Pdata::empty()
    };
    let mut kb = Kb::new(m, pdata);
    let mut stats = Stats {
        exec_bytes: m.exec_bytes(),
        ..Stats::default()
    };
    // metadata seeds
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
    for h in kb.pdata.handlers.clone() {
        if kb.startable(m, h) {
            kb.add(h, Sources::EH_HANDLER);
        }
    }
    if opts.exports {
        let mut seeds: Vec<(u64, Sources)> = Vec::new();
        seeds.extend(m.entry().map(|e| (e, Sources::ENTRY)));
        seeds.extend(m.exports().into_iter().map(|e| (e, Sources::EXPORT)));
        seeds.extend(m.tls_callbacks().into_iter().map(|e| (e, Sources::TLS)));
        if m.mode == Mode::X86 {
            seeds.extend(
                m.load_config_tables()
                    .1
                    .into_iter()
                    .map(|e| (e, Sources::SAFESEH)),
            );
        }
        for (va, s) in seeds {
            if kb.startable(m, va) {
                kb.add(va, s);
            }
        }
    }
    if opts.guard_cf {
        for va in m.load_config_tables().0 {
            if kb.startable(m, va) {
                kb.add(va, Sources::GUARD_CF);
            }
        }
    }
    let mut cfgs: HashMap<u64, Cfg> = HashMap::default();
    let mut tried: HashSet<u64> = HashSet::default();
    for pass in 0..3 {
        fixpoint(m, &mut kb, &mut cfgs, opts, &mut stats);
        if !opts.hints || pass == 2 {
            break;
        }
        if !hints(m, &mut kb, &mut cfgs, opts, &mut stats, &mut tried) {
            break;
        }
    }
    let folded = fold_fragments(&kb, &mut cfgs);
    stats.fragments_folded = folded.len() as u64;
    let conflicted = overlaps(&cfgs);
    let has_pdata = !kb.pdata.entries.is_empty();
    let mut functions = Vec::with_capacity(cfgs.len());
    for (&entry, c) in &cfgs {
        if folded.contains(&entry) {
            continue;
        }
        let sources = kb.starts.get(&entry).copied().unwrap_or_default();
        let mut flags = Flags::default();
        if kb.noret.contains(&entry) {
            flags |= Flags::NORETURN;
        }
        if c.blocks
            .first()
            .is_some_and(|b| b.start == entry && b.insns == 1 && b.term == Term::TailCall)
            && matches!(c.tail_calls.first(), Some(Target::Slot(s)) if kb.is_import_slot(*s))
        {
            flags |= Flags::IMPORT_THUNK;
        }
        match c.status {
            Status::Incomplete => flags |= Flags::INCOMPLETE,
            Status::Conflict { .. } => flags |= Flags::CONFLICT,
            Status::Truncated => flags |= Flags::TRUNCATED,
            Status::Complete => {}
        }
        if conflicted.contains(&entry) {
            flags |= Flags::CONFLICT;
        }
        let bounds = kb.bounds(entry);
        if has_pdata && bounds.is_none() {
            flags |= Flags::NO_UNWIND;
        }
        let confidence = if flags.contains(Flags::CONFLICT) {
            Confidence::Unknown
        } else if flags.contains(Flags::TRUNCATED) {
            Confidence::Low
        } else if sources.intersects(Sources::METADATA) {
            Confidence::High
        } else if sources.intersects(Sources::CALL | Sources::RUNTIME | Sources::THUNK) {
            Confidence::Medium
        } else {
            Confidence::Low
        };
        let mut ranges = bounds.unwrap_or_else(|| c.ranges());
        // folded fragments carry blocks outside the unwind ranges
        let extra: Vec<(u64, u64)> = c
            .ranges()
            .into_iter()
            .filter(|&(s, _)| !ranges_contain(&ranges, s))
            .collect();
        if !extra.is_empty() {
            ranges.extend(extra);
            ranges.sort_unstable();
        }
        stats.insns += c.insns as u64;
        stats.tables += c.tables.len() as u64;
        stats.incomplete += flags.contains(Flags::INCOMPLETE) as u64;
        stats.conflicts += flags.contains(Flags::CONFLICT) as u64;
        functions.push(Function {
            entry,
            ranges,
            sources,
            confidence,
            flags,
        });
    }
    for f in &folded {
        cfgs.remove(f);
    }
    functions.sort_unstable_by_key(|f| f.entry);
    stats.micros = t0.elapsed().as_micros() as u64;
    Analysis {
        mode: m.mode,
        base: m.base,
        functions,
        cfgs,
        stats,
    }
}

fn ranges_contain(r: &[(u64, u64)], va: u64) -> bool {
    r.iter().any(|&(s, e)| va >= s && va < e)
}

pub(crate) fn build_one(m: &PeMemory<'_>, kb: &Kb, entry: u64, limits: Limits) -> Cfg {
    let bounds = kb.bounds(entry);
    cfg::build(m, m.mode, kb, entry, bounds.as_deref(), limits)
}

/// CFGs built with knowledge that has changed since: a start that became known after the CFG
/// was built and lies inside its blocks, or a call to a function that became no-return.
fn stale(
    kb: &Kb,
    cfgs: &HashMap<u64, Cfg>,
    built: &HashMap<u64, usize>,
    new_noret: &HashSet<u64>,
) -> Vec<u64> {
    let mut out: HashSet<u64> = HashSet::default();
    if !new_noret.is_empty() {
        for (&e, c) in cfgs {
            if c.calls
                .iter()
                .any(|call| matches!(call.target, Target::Direct(t) if new_noret.contains(&t)))
            {
                out.insert(e);
            }
        }
    }
    let first = built.values().copied().min().unwrap_or(0);
    if first < kb.added.len() {
        // every block, by start, to find the CFGs holding each late start
        let mut blocks: Vec<(u64, u64, u64)> = cfgs
            .iter()
            .filter(|(e, _)| built.get(e).is_some_and(|&n| n < kb.added.len()))
            .flat_map(|(&e, c)| c.blocks.iter().map(move |b| (b.start, b.end, e)))
            .collect();
        blocks.sort_unstable();
        let pos: HashMap<u64, usize> = kb
            .added
            .iter()
            .enumerate()
            .skip(first)
            .map(|(i, &s)| (s, i))
            .collect();
        for (&s, &i) in &pos {
            let k = blocks.partition_point(|b| b.0 <= s);
            for b in blocks[..k].iter().rev().take(64) {
                if s < b.1 && s != b.2 && built.get(&b.2).is_some_and(|&n| n <= i) {
                    out.insert(b.2);
                }
            }
        }
    }
    out.into_iter().collect()
}

fn fixpoint(
    m: &PeMemory<'_>,
    kb: &mut Kb,
    cfgs: &mut HashMap<u64, Cfg>,
    opts: &Options,
    stats: &mut Stats,
) {
    // starts known (kb.added.len()) when each CFG was built; hint CFGs count as current
    let mut built: HashMap<u64, usize> = cfgs.keys().map(|&e| (e, kb.added.len())).collect();
    for _ in 0..opts.max_rounds {
        let mut queue: Vec<u64> = kb
            .ordered
            .iter()
            .copied()
            .filter(|s| !cfgs.contains_key(s))
            .collect();
        while let Some(f) = queue.pop() {
            if cfgs.contains_key(&f) {
                continue;
            }
            if spent(stats, opts) {
                return;
            }
            let c = build_one(m, kb, f, opts.limits);
            stats.cfg_builds += 1;
            stats.work_insns += cost(&c);
            built.insert(f, kb.added.len());
            let mut new = Vec::new();
            if !matches!(c.status, Status::Conflict { .. }) {
                for call in &c.calls {
                    if let Target::Direct(t) = call.target
                        && kb.startable(m, t)
                    {
                        new.push((t, Sources::CALL));
                    }
                }
                if opts.tail_calls {
                    for t in &c.tail_calls {
                        if let Target::Direct(t) = *t
                            && kb.startable(m, t)
                        {
                            new.push((t, Sources::TAIL_CALL));
                        }
                    }
                }
            }
            cfgs.insert(f, c);
            for (t, s) in new {
                if kb.add(t, s) {
                    queue.push(t);
                }
            }
        }
        // no-return functions, to a fixed point
        let mut new_noret: HashSet<u64> = HashSet::default();
        // only functions with no return, indirect or broken exit can be no-return
        let mut cand: Vec<u64> = cfgs
            .iter()
            .filter(|(e, c)| {
                !kb.noret.contains(*e)
                    && c.status == Status::Complete
                    && !c
                        .blocks
                        .iter()
                        .any(|b| matches!(b.term, Term::Ret | Term::Indirect | Term::Broken))
            })
            .map(|(e, _)| *e)
            .collect();
        loop {
            let before = cand.len();
            cand.retain(|e| {
                if kb.cfg_noreturn(&cfgs[e]) {
                    kb.noret.insert(*e);
                    new_noret.insert(*e);
                    false
                } else {
                    true
                }
            });
            if cand.len() == before {
                break;
            }
        }
        let stale = stale(kb, cfgs, &built, &new_noret);
        // everything built so far is now current
        let now = kb.added.len();
        for v in built.values_mut() {
            *v = now;
        }
        if stale.is_empty() {
            return;
        }
        for e in stale {
            cfgs.remove(&e);
            built.remove(&e);
            // a no-return answer drawn from a stale CFG is redrawn
            kb.noret.remove(&e);
        }
    }
}

/// The work a CFG build did: its instructions and the jump-table entries it resolved.
fn cost(c: &Cfg) -> u64 {
    c.insns as u64 + c.tables.iter().map(|t| t.count as u64).sum::<u64>()
}

/// Whether the image-wide instruction budget is spent (and record that it was).
fn spent(stats: &mut Stats, opts: &Options) -> bool {
    stats.out_of_budget |= stats.work_insns >= opts.max_work_insns;
    stats.out_of_budget
}

/// Try code-pointer hints; returns true when any was accepted.
fn hints(
    m: &PeMemory<'_>,
    kb: &mut Kb,
    cfgs: &mut HashMap<u64, Cfg>,
    opts: &Options,
    stats: &mut Stats,
    tried: &mut HashSet<u64>,
) -> bool {
    let mut cand: Vec<u64> = m
        .reloc_code_pointers()
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    for c in cfgs.values() {
        cand.extend(&c.refs);
    }
    cand.sort_unstable();
    cand.dedup();
    // code and tables already claimed, by start (ranges may overlap where code is shared)
    let mut covered: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    let claim = |cov: &mut std::collections::BTreeMap<u64, u64>, s: u64, e: u64| {
        let v = cov.entry(s).or_insert(e);
        *v = (*v).max(e);
    };
    for c in cfgs
        .values()
        .filter(|c| !matches!(c.status, Status::Conflict { .. }))
    {
        for (s, e) in c.ranges() {
            claim(&mut covered, s, e);
        }
        for t in &c.tables {
            claim(
                &mut covered,
                t.table,
                t.table + t.count as u64 * t.entry_size as u64,
            );
        }
    }
    let inside = |cov: &std::collections::BTreeMap<u64, u64>, s: u64, e: u64| {
        cov.range(..e).rev().take(64).any(|(_, &end)| end > s)
    };
    // a hint between the entry of a function with an unresolved indirect jump and the next
    // known start is more likely one of its case targets than a function: refused
    let mut incomplete: Vec<(u64, u64)> = cfgs
        .iter()
        .filter(|(_, c)| c.status == Status::Incomplete)
        .map(|(&e, _)| {
            (
                e,
                kb.ordered
                    .range(e + 1..)
                    .next()
                    .copied()
                    .unwrap_or(u64::MAX),
            )
        })
        .collect();
    // disjoint (each ends at the next known start), so one binary search finds the candidate
    incomplete.sort_unstable();
    let in_incomplete = |c: u64| {
        let i = incomplete.partition_point(|&(s, _)| s < c);
        i > 0 && c < incomplete[i - 1].1
    };
    // code walked by a hint cut off at the instruction limit: hints inside it would walk it again
    let mut walked: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    let mut any = false;
    for t in thunk_scan(m, kb) {
        if spent(stats, opts) {
            return any;
        }
        if !kb.starts.contains_key(&t) && !inside(&covered, t, t + 1) && tried.insert(t) {
            let g = build_one(m, kb, t, opts.limits);
            stats.cfg_builds += 1;
            stats.work_insns += cost(&g);
            claim(&mut covered, t, t + 6);
            kb.add(t, Sources::THUNK);
            cfgs.insert(t, g);
            any = true;
        }
    }
    for c in cand {
        if kb.starts.contains_key(&c)
            || !tried.insert(c)
            || !kb.startable(m, c)
            || inside(&covered, c, c + 1)
            || inside(&walked, c, c + 1)
            || in_incomplete(c)
        {
            continue;
        }
        if spent(stats, opts) {
            return any;
        }
        let mut b = [0u8; 2];
        if m.read(c, &mut b) != 2 || b == [0, 0] {
            continue;
        }
        stats.hints_tried += 1;
        let g = build_one(m, kb, c, opts.limits);
        stats.cfg_builds += 1;
        stats.work_insns += cost(&g);
        if g.status == Status::Truncated {
            for (s, e) in g.ranges() {
                claim(&mut walked, s, e);
            }
        }
        let clean = matches!(g.status, Status::Complete | Status::Incomplete)
            && !g.blocks.iter().any(|b| b.term == Term::Broken)
            && !g.ranges().iter().any(|&(s, e)| inside(&covered, s, e));
        if !clean {
            continue;
        }
        for (s, e) in g.ranges() {
            claim(&mut covered, s, e);
        }
        kb.add(c, Sources::CODE_PTR);
        cfgs.insert(c, g);
        stats.hints_accepted += 1;
        any = true;
    }
    any
}

/// Import thunks: @@jmp [slot]@@ (FF 25) whose operand names an import address table slot
/// exactly, not preceded by a REX prefix (which would make it the tail of a longer jump).
fn thunk_scan(m: &PeMemory<'_>, kb: &Kb) -> Vec<u64> {
    let mut out = Vec::new();
    if kb.slots.is_empty() {
        return out;
    }
    for &(s, e) in &m.exec {
        let b = m.backed(s, e - s);
        let n = b.len();
        for i in 1..n.saturating_sub(5) {
            if b[i] != 0xff || b[i + 1] != 0x25 {
                continue;
            }
            if m.mode == Mode::X64 && (0x40..0x50).contains(&b[i - 1]) {
                continue;
            }
            let d = u32::from_le_bytes([b[i + 2], b[i + 3], b[i + 4], b[i + 5]]);
            let a = s + i as u64;
            let slot = if m.mode == Mode::X64 {
                (a + 6).wrapping_add(d as i32 as i64 as u64)
            } else {
                d as u64
            };
            if kb.slots.contains_key(&slot) {
                out.push(a);
            }
        }
    }
    out
}

/// Fold unwind entries that only a jump from one function reaches and that jump back into its
/// body (GCC's `.text.unlikely` cold partitions get their own unwind entry): returns the folded
/// entries.
fn fold_fragments(kb: &Kb, cfgs: &mut HashMap<u64, Cfg>) -> HashSet<u64> {
    let mut folded = HashSet::default();
    let mut entries: Vec<u64> = cfgs.keys().copied().collect();
    entries.sort_unstable();
    let mut tailers: HashMap<u64, Vec<u64>> = HashMap::default();
    for &e in &entries {
        for t in &cfgs[&e].tail_calls {
            if let Target::Direct(t) = *t {
                tailers.entry(t).or_default().push(e);
            }
        }
    }
    // the code of every function that tail-calls something, by start: (start, function, from
    // unwind) -> end. An unwind range holds any address in it; CFG code holds instruction starts.
    let mut held: std::collections::BTreeMap<(u64, u64, bool), u64> = Default::default();
    let tailing: HashSet<u64> = tailers.values().flatten().copied().collect();
    for &f in &tailing {
        for (s, e) in kb.bounds(f).unwrap_or_default() {
            held.insert((s, f, true), e);
        }
        for (s, e) in cfgs[&f].ranges() {
            held.insert((s, f, false), e);
        }
    }
    for x in entries {
        let src = kb.starts.get(&x).copied().unwrap_or_default();
        if !(Sources::UNWIND | Sources::TAIL_CALL).contains(src)
            || !src.contains(Sources::TAIL_CALL)
        {
            continue;
        }
        let Some(cx) = cfgs.get(&x) else { continue };
        // a function f that jumps to x, and that x jumps back into (not at its entry): the
        // lowest such f, looked up through the owners of x's targets
        let Some(callers) = tailers.get(&x) else {
            continue;
        };
        let callers: HashSet<u64> = callers.iter().copied().filter(|&f| f != x).collect();
        let mut parent: Option<u64> = None;
        for t in &cx.tail_calls {
            let Target::Direct(t) = *t else { continue };
            let owners = held.range(..=(t, u64::MAX, true)).rev().take(64).filter(
                |&(&(_, f, unwind), &e)| {
                    t < e
                        && (unwind
                            || cfgs
                                .get(&f)
                                .is_some_and(|c| c.insn_starts.binary_search(&t).is_ok()))
                },
            );
            for (&(_, f, _), _) in owners {
                if f != t && callers.contains(&f) && parent.is_none_or(|p| f < p) {
                    parent = Some(f);
                }
            }
        }
        let Some(f) = parent else { continue };
        if folded.contains(&f) {
            continue;
        }
        let Some(cx) = cfgs.get(&x).cloned() else {
            continue;
        };
        for (s, e) in cx.ranges() {
            held.insert((s, f, false), e);
        }
        let f_bounds = kb.bounds(f);
        if let Some(cf) = cfgs.get_mut(&f) {
            cf.blocks.extend(cx.blocks);
            cf.blocks.sort_unstable_by_key(|b| b.start);
            cf.calls.extend(cx.calls);
            cf.tables.extend(cx.tables);
            cf.insn_starts.extend(cx.insn_starts);
            cf.insn_starts.sort_unstable();
            cf.insns += cx.insns;
            cf.tail_calls.retain(|t| *t != Target::Direct(x));
            let back: Vec<u64> = cf.insn_starts.clone();
            cf.tail_calls
                .extend(cx.tail_calls.into_iter().filter(|t| match *t {
                    Target::Direct(t) => {
                        !(f_bounds.as_deref().is_some_and(|b| ranges_contain(b, t))
                            || back.binary_search(&t).is_ok())
                    }
                    _ => true,
                }));
            folded.insert(x);
        }
    }
    folded
}

/// Functions whose instructions overlap another function's with different boundaries, or that
/// decode a jump table's bytes as code.
fn overlaps(cfgs: &HashMap<u64, Cfg>) -> HashSet<u64> {
    let mut owner: HashMap<u64, u64> = HashMap::default();
    for (&e, c) in cfgs {
        if matches!(c.status, Status::Conflict { .. }) {
            continue;
        }
        for &s in &c.insn_starts {
            owner.entry(s).or_insert(e);
        }
    }
    let mut bad = HashSet::default();
    for (&e, c) in cfgs {
        if matches!(c.status, Status::Conflict { .. }) {
            continue;
        }
        for b in &c.blocks {
            let i0 = c.insn_starts.partition_point(|&s| s < b.start);
            let mut s = b.start;
            for &n in c.insn_starts[i0..]
                .iter()
                .skip(1)
                .chain(std::iter::once(&b.end))
            {
                let n = n.min(b.end);
                for a in s + 1..n {
                    if let Some(&o) = owner.get(&a) {
                        bad.insert(e);
                        bad.insert(o);
                    }
                }
                if n >= b.end {
                    break;
                }
                s = n;
            }
        }
        for t in &c.tables {
            for a in t.table..t.table + t.count as u64 * t.entry_size as u64 {
                if let Some(&o) = owner.get(&a) {
                    bad.insert(e);
                    bad.insert(o);
                }
            }
        }
    }
    bad
}
