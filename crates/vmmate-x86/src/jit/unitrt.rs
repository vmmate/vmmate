//! TIER3 stage 1, work package E (plan tier3-function-translation §3.3-E): the runtime side of
//! function units (`VMMATE_X86_UNIT`, translate/unit.rs) and of per-instruction state records
//! (`VMMATE_X86_STATEMAP`, jit/statemap.rs).
//!
//! - A unit is published as one [`Block`] keyed by its entry (`Jit::publish`): the indirect
//!   table holds the entry only, side exits are ordinary link slots, call continuations are
//!   `Block::conts`. Its guest span covers every range it was translated from ([`unit_span`]),
//!   so `by_page` (or `wide`) indexes every page it covers and a write to any of them drops it
//!   whole.
//! - Its internal back edges are no link slots a drop could undo, so dropping a unit kicks the
//!   running threads (`Block::loops`); its loop heads' safe points take them out.
//! - Neither a unit nor a block with state records is saved by the persistent cache, staged by
//!   the ahead worker ([`persistable`]; stage 1: their records have no cache format; stage 3
//!   adds one); JITAPP parks blocks without state records or with entry-carrier records alone
//!   (`Out::other_records` false: `Block::states` stays in memory in `dead` across park and
//!   revive).
//! - Tier 2 does not seed a region whose head is an instruction of a live unit
//!   ([`Jit::in_unit`]).
//! - Units are refused on given-up, untracked and written pages, in entry-checked and staging
//!   translators and under single-step ([`Jit::unit_allowed`]); publish refuses one whose pages
//!   changed state since it was formed, and the next round at that entry forms a block.
//!
//! Counters (`VMMATE_X86_STATS`, [`stats_line`]) are process-wide atomics: one relaxed add, so
//! the fault paths may bump them in signal context.

use super::translate::Out;
use super::{Block, Config, Jit, smc};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Why a unit was not formed at an entry (`unit_refused{cause}`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Cause {
    /// a page it covers is given up (written without faults: blocks there are entry-checked)
    GivenUp,
    /// a page it covers is writable with no smc slot (its writes fault nowhere)
    Untracked,
    /// a page it covers took a write since it was first tracked (`smc::written`: JIT code)
    Written,
    /// the translation is entry-checked (given-up or untracked pages, `check_all`)
    Checked,
    /// a staging translator of the ahead worker (units are never staged)
    Staging,
    /// single-step translations run one instruction and never form units
    SingleStep,
    /// publish refused this entry's unit last round (its pages changed state meanwhile)
    Retry,
    /// formation refused it (translate/unit.rs: no plan, extent, cap, decode)
    Form,
}

const NCAUSE: usize = 8;
const CAUSE_NAMES: [&str; NCAUSE] = [
    "given-up",
    "untracked",
    "written",
    "checked",
    "staging",
    "single-step",
    "retry",
    "form",
];

/// Where a state record was applied (`statemap_applied{path}`, jit/statemap.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Applied {
    /// a guest fault (redirect_exit, spill_context)
    Fault,
    /// a floating-point trap (FP_STEP)
    Fp,
    /// a NaN-defer or x87 screened-run rollback
    Rollback,
    /// a write to its own code (smc_fault)
    Smc,
    /// the SIGBUS alignment back-patch (the arena entry's origin)
    Align,
}

const NAPPLIED: usize = 5;
const APPLIED_NAMES: [&str; NAPPLIED] = ["fault", "fp", "rollback", "smc", "align"];

/// Who left a unit or a block with state records out ([`persistable`]): the persistent cache's
/// record of a translation, the ahead worker's staging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Store {
    Tc,
    Ahead,
}

/// Units published (translate/unit.rs counts the units formed).
pub static UNITS_PUBLISHED: AtomicU64 = AtomicU64::new(0);
/// Guest instructions of the units published (each copy of a duplicated one counted).
pub static UNIT_INSTS_PUBLISHED: AtomicU64 = AtomicU64::new(0);
/// Units dropped (a write, an invalidation; the cache's replacement is not counted).
pub static UNIT_DROPS: AtomicU64 = AtomicU64::new(0);
static REFUSED: [AtomicU64; NCAUSE] = [const { AtomicU64::new(0) }; NCAUSE];
static APPLIED: [AtomicU64; NAPPLIED] = [const { AtomicU64::new(0) }; NAPPLIED];
static NOT_STORED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The cause [`Jit::unit_allowed`] counts for a refusal of unit formation
/// (translate/unit.rs `form_cfg`).
pub(crate) fn form_refused(r: super::translate::unit::Refuse) -> Cause {
    use super::translate::unit::Refuse;
    let c = match r {
        Refuse::SingleStep => Cause::SingleStep,
        Refuse::GivenUp => Cause::GivenUp,
        Refuse::EntryChecked => Cause::Checked,
        Refuse::Untracked => Cause::Untracked,
        Refuse::Written => Cause::Written,
        Refuse::NotImplemented | Refuse::Cap | Refuse::Decode | Refuse::Single => Cause::Form,
    };
    refused(c);
    c
}

/// A unit was refused at an entry.
pub(crate) fn refused(c: Cause) {
    REFUSED[c as usize].fetch_add(1, Relaxed);
}

/// A state record was applied on a raising path. Signal-safe.
pub fn applied(p: Applied) {
    APPLIED[p as usize].fetch_add(1, Relaxed);
}

/// Units refused for `c` so far.
pub fn refused_count(c: Cause) -> u64 {
    REFUSED[c as usize].load(Relaxed)
}

/// State records applied on path `p` so far.
pub fn applied_count(p: Applied) -> u64 {
    APPLIED[p as usize].load(Relaxed)
}

/// Units and blocks with state records `s` left out so far.
pub fn not_stored(s: Store) -> u64 {
    NOT_STORED[s as usize].load(Relaxed)
}

/// Does the translation hold state records (jit/statemap.rs: some instruction's state is not in
/// its tier-1 home)?
pub(crate) fn has_records(out: &Out) -> bool {
    !out.states.is_empty()
}

/// May the persistent cache save `out`, or the ahead worker stage it? Not a unit, nor a block
/// with state records (stage 1: their records have no cache format, plan §10). Counted under
/// `s` when not.
pub(crate) fn persistable(out: &Out, s: Store) -> bool {
    let ok = !out.unit && !has_records(out);
    if !ok {
        NOT_STORED[s as usize].fetch_add(1, Relaxed);
    }
    ok
}

/// The guest span of a unit: [`Out::guest_lo`, `guest_end`) widened to every instruction it
/// holds and every run it hashed (a loop head below its entry, a path past its last
/// fall-through), so the index covers every page a write to which must drop it.
pub(crate) fn unit_span(out: &Out) -> (u64, u64) {
    span_of(out.guest_lo, out.guest_end, &out.bounds, &out.hashed)
}

fn span_of(lo: u64, end: u64, bounds: &[(u32, u64)], hashed: &[(u64, u8)]) -> (u64, u64) {
    let (mut lo, mut end) = (lo, end);
    for &(_, g) in bounds {
        lo = lo.min(g);
        end = end.max(g.saturating_add(1));
    }
    for &(a, n) in hashed {
        lo = lo.min(a);
        end = end.max(a.saturating_add(u64::from(n)));
    }
    (lo, end.max(lo.saturating_add(1)))
}

/// The `VMMATE_X86_STATS` line of this module (one per process, at thread exit).
pub fn stats_line() -> String {
    let refused: Vec<String> = CAUSE_NAMES
        .iter()
        .zip(REFUSED.iter())
        .map(|(n, c)| format!("{n} {}", c.load(Relaxed)))
        .collect();
    let applied: Vec<String> = APPLIED_NAMES
        .iter()
        .zip(APPLIED.iter())
        .map(|(n, c)| format!("{n} {}", c.load(Relaxed)))
        .collect();
    format!(
        "vmmate-x86: process: units published {} unit insts published {} unit drops {} | unit refused: {} | not persisted (a unit, state records, or live under a tier-3 switch): tc {} ahead {} | tc_tierup {} hot_tierup {} tierup_capped {} hot_off_image {} unit_heat_waits {} | loop_steady {} dropped {} retries {} | statemap applied: {}",
        UNITS_PUBLISHED.load(Relaxed),
        UNIT_INSTS_PUBLISHED.load(Relaxed),
        UNIT_DROPS.load(Relaxed),
        refused.join(" "),
        NOT_STORED[Store::Tc as usize].load(Relaxed),
        NOT_STORED[Store::Ahead as usize].load(Relaxed),
        TC_TIERUP.load(Relaxed),
        HOT_TIERUP.load(Relaxed),
        TIERUP_CAPPED.load(Relaxed),
        HOT_OFF_IMAGE.load(Relaxed),
        UNIT_HEAT_WAITS.load(Relaxed),
        super::LOOP_STEADY.load(Relaxed),
        super::LOOP_STEADY_DROPPED.load(Relaxed),
        super::LOOP_STEADY_RETRIES.load(Relaxed),
        applied.join(" ")
    )
}

/// What makes a page of a unit refuse it: given up, or written since tracked. Lock-free reads
/// of the smc table.
fn page_refusal(a: u64) -> Option<Cause> {
    if smc::given_up(a) {
        Some(Cause::GivenUp)
    } else if smc::written(a) {
        Some(Cause::Written)
    } else {
        None
    }
}

/// Pages [`Jit::unit_allowed`] reads at most.
const FORM_PAGES: u64 = 64;

impl Jit {
    /// May a unit at `entry` covering the guest code [lo, end) be formed now
    /// (translate/unit.rs asks before forming one)? A refusal is counted; the entry then keeps
    /// a block (or REGION's). Lock-free page reads.
    pub fn unit_allowed(&self, entry: u64, lo: u64, end: u64) -> Result<(), Cause> {
        let r = self.unit_refusal(entry, lo, end, true);
        if let Err(c) = r {
            refused(c);
        }
        r
    }

    pub(super) fn unit_refusal(
        &self,
        entry: u64,
        lo: u64,
        end: u64,
        pages: bool,
    ) -> Result<(), Cause> {
        if self.cfg.single_step {
            return Err(Cause::SingleStep);
        }
        if self.ahead_exec {
            return Err(Cause::Staging);
        }
        if self.check_untracked || self.check_all {
            return Err(Cause::Checked);
        }
        if self.unit_veto == Some(entry) {
            return Err(Cause::Retry);
        }
        if !pages || self.smc_id.is_none() {
            return Ok(());
        }
        // (at most FORM_PAGES pages from the span's start: an early answer only, publish checks
        // every page of the unit's own exactly; the span's length is the app's code's)
        let ps = smc::page_size();
        let mut p = lo.min(entry) & !(ps - 1);
        let end = end
            .max(entry.saturating_add(1))
            .min(p.saturating_add(FORM_PAGES * ps));
        while p < end {
            // (untracked is publish's to tell: before the protection every fresh writable page
            // has no slot)
            if let Some(c) = page_refusal(p) {
                return Err(c);
            }
            let Some(n) = p.checked_add(ps) else { break };
            p = n;
        }
        Ok(())
    }

    /// Publish's check of a unit after its pages were protected: a page of its own (its
    /// instructions' and hashed runs', not the look-ahead's, which drop it as they drop a block)
    /// given up or written since the unit was formed, or one left writable with no slot
    /// (`untracked`), refuses it. The entry is vetoed for the next round, which forms a block
    /// ([`Cause::Retry`]).
    pub(super) fn unit_publish_refusal(
        &mut self,
        entry: u64,
        out: &Out,
        untracked: bool,
    ) -> Option<Cause> {
        let c = if untracked {
            Some(Cause::Untracked)
        } else {
            out.bounds
                .iter()
                .flat_map(|&(_, g)| [g, g.saturating_add(15)])
                .chain(
                    out.hashed
                        .iter()
                        .flat_map(|&(a, n)| [a, a.saturating_add(u64::from(n.max(1)) - 1)]),
                )
                .find_map(page_refusal)
        }?;
        refused(c);
        self.unit_veto = Some(entry);
        Some(c)
    }

    /// Is `rip` the first byte of an instruction of a live unit (tier 2 does not seed a region
    /// there: stage 1 keeps the unit)?
    pub(crate) fn in_unit(&self, rip: u64) -> bool {
        UNITS_PUBLISHED.load(Relaxed) != 0
            && self
                .candidates(rip, rip.saturating_add(1))
                .into_iter()
                .filter_map(|g| self.blocks.get(&g))
                .any(|b: &Block| b.unit && b.bounds.iter().any(|&(_, a)| a == rip))
    }
}

/// Tests (`test-hooks`): mark translations as units at the runtime level (translate/unit.rs
/// forms the real ones): 0 off; 1 every translation [`Jit::unit_allowed`] lets through; 2 the
/// same without its page checks (a page that changes state between formation and publish).
/// `u64::MAX`: read `VMMATE_X86_UNIT_TEST_MARK` (the smc and jitapp executables' marked pass).
#[cfg(feature = "test-hooks")]
pub static TEST_MARK: AtomicU64 = AtomicU64::new(u64::MAX);

/// Tests (`test-hooks`): with [`TEST_MARK`] on, only the translation of this entry (0: every
/// one).
#[cfg(feature = "test-hooks")]
pub static TEST_MARK_RIP: AtomicU64 = AtomicU64::new(0);

/// Tests (`test-hooks`): with [`TEST_MARK`] on, the translation of this entry stays a block
/// (0: none): a plain live translation while "FUNC is on".
#[cfg(feature = "test-hooks")]
pub static TEST_MARK_SKIP: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "test-hooks")]
fn test_mark() -> u64 {
    let v = TEST_MARK.load(Relaxed);
    if v != u64::MAX {
        return v;
    }
    let e = std::env::var("VMMATE_X86_UNIT_TEST_MARK")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    TEST_MARK.store(e, Relaxed);
    e
}

#[cfg(feature = "test-hooks")]
impl Jit {
    /// [`TEST_MARK`]: make `out`, the translation of `rip`, a unit (not a native entry's, an
    /// entry-checked one or one with no instruction).
    pub(super) fn unit_test_mark(&self, rip: u64, out: &mut Out) {
        let m = test_mark();
        let only = TEST_MARK_RIP.load(Relaxed);
        if m == 0
            || (only != 0 && only != rip)
            || TEST_MARK_SKIP.load(Relaxed) == rip
            || out.unit
            || out.checked
            || out.body.is_some()
            || out.bounds.is_empty()
        {
            return;
        }
        let (lo, end) = unit_span(out);
        let r = self.unit_refusal(rip, lo, end, m != 2);
        if let Err(c) = r {
            refused(c);
        }
        out.unit = r.is_ok();
    }
}

/// Tests (`test-hooks`): the entry whose unit publish refused last (None: none waiting).
#[cfg(feature = "test-hooks")]
pub fn veto(j: &Jit) -> Option<u64> {
    j.unit_veto
}

/// Tests (`test-hooks`): the translation of `rip` in `j`: (a unit, its guest span, dropping it
/// kicks the running threads).
#[cfg(feature = "test-hooks")]
pub fn block_shape(j: &Jit, rip: u64) -> Option<(bool, (u64, u64), bool)> {
    j.blocks
        .get(&rip)
        .map(|b| (b.unit, (b.guest_lo, b.guest_end), b.loops))
}

/// Tests (`test-hooks`): is `rip` an instruction of a live unit in `j`?
#[cfg(feature = "test-hooks")]
pub fn in_unit(j: &Jit, rip: u64) -> bool {
    j.in_unit(rip)
}

/// Tests (`test-hooks`): is the translation of `rip` indexed under the guest page of `addr` (or
/// in `wide`)?
#[cfg(feature = "test-hooks")]
pub fn indexed_at(j: &Jit, rip: u64, addr: u64) -> bool {
    j.wide.contains(&rip)
        || j.by_page
            .get(&(addr >> 12))
            .is_some_and(|e| e.contains(&rip))
}

// ---- TIER3 option A (decided 18 Nov): the persistent cache and the ahead worker hold
// canonical translations only; hot cache-loaded blocks are translated again in their tier-3 form

/// Cache-loaded canonical blocks translated again with the live Config (`tc_tierup`).
pub static TC_TIERUP: AtomicU64 = AtomicU64::new(0);

/// Hot entries translated with units allowed under `Jit::unit_hot` (`hot_tierup`, x86-unit.md
/// §7): a back edge's canonical target tiered up, or an untranslated one translated at once (a
/// unit where one forms; `units published` counts those).
pub static HOT_TIERUP: AtomicU64 = AtomicU64::new(0);

/// Back edges into a canonical block not tiered up because [`TIERUP_FAILED_MAX`] entries had
/// failed (`tierup_capped`; the set empties at a flush, and an invalidated range leaves it).
pub static TIERUP_CAPPED: AtomicU64 = AtomicU64::new(0);

/// Back edges under `Jit::unit_hot` into code outside a mapped PE image, not tiered up
/// (`hot_off_image`, x86-unit.md §7).
pub static HOT_OFF_IMAGE: AtomicU64 = AtomicU64::new(0);

/// Back edges under `Jit::unit_hot` held back while counting toward `Config::unit_heat`
/// (`unit_heat_waits`).
pub static UNIT_HEAT_WAITS: AtomicU64 = AtomicU64::new(0);

/// Does translate/unit.rs form units (WP-D's `form_cfg`)? Yes since the D merge: UNIT on (the
/// engine default) makes units, so UNIT counts as a tier-3 switch here and the persistent cache
/// keeps canonical blocks only (option A).
pub(crate) const UNITS_FORM: bool = true;

/// The tier-3 switches of `cfg` that change generated code: FLAGS2 and YWB (each only with
/// STATEMAP, which alone translates word for word as with it off, so it keeps the cache's live
/// translations and tiers nothing up: on x64 Octane STATEMAP alone read 0.924 of STATEMAP=0 with
/// 14.7k tier-ups of identical code), and UNIT where units form (not under
/// `interp_only` or single-step, which translate.rs never forms one in; under tier 2 they do, and
/// tier 2 seeds only outside them, x86-unit.md §7).
fn tier3_cfg(cfg: &Config) -> bool {
    cfg.flags2_on()
        || cfg.ywb_on()
        || (UNITS_FORM && cfg.unit_cap > 0 && !cfg.interp_only && !cfg.single_step)
}

/// Is a tier-3 switch on: may this Jit's translations hold state records or be units?
/// (Tests: [`TEST_MARK`] marking every translation stands for UNIT on.)
pub(crate) fn tier3_on(cfg: &Config) -> bool {
    tier3_cfg(cfg) || marks_all()
}

/// The Config the persistent cache and the ahead worker translate and key with: `cfg` with
/// every tier-3 switch off. Their records hold no state record and no unit, so a block loaded
/// from them is valid in any process (no record means canonical state at every raising
/// instruction), and the key still names the Config that made them. LOOPSTEADY, which acts
/// only under FLAGS2, goes off with it.
pub(crate) fn canonical(cfg: Config) -> Config {
    Config {
        statemap: false,
        flags2: false,
        ywb: false,
        unit_cap: 0,
        unit_flags2: false,
        unit_heat: 0,
        loop_steady: false,
        ..cfg
    }
}

/// No live translation is saved by the persistent cache (they are made with tier-3 switches
/// on, which the cache's canonical key does not name). Counted as a [`Store::Tc`] refusal.
pub(crate) fn live_unsaved(cfg: &Config) -> bool {
    let off = tier3_on(cfg);
    if off {
        NOT_STORED[Store::Tc as usize].fetch_add(1, Relaxed);
    }
    off
}

#[cfg(feature = "test-hooks")]
fn marks_all() -> bool {
    test_mark() == 1 && TEST_MARK_RIP.load(Relaxed) == 0
}

#[cfg(not(feature = "test-hooks"))]
fn marks_all() -> bool {
    false
}

/// Entries whose tier-3 translation failed, remembered at most: once that many failed, no back
/// edge tiers up any more until a flush empties the set (an entry past the
/// set would be dropped and translated again at every back-edge link; [`TIERUP_CAPPED`]).
pub(super) const TIERUP_FAILED_MAX: usize = 1 << 12;

impl Jit {
    /// With a tier-3 switch on, does the link slot at `slot` go back to `target` (at or below
    /// its block's start: a loop, so `target` is hot)? A call slot (BL) never does: a callee
    /// below its caller is no loop, and taking it for one would translate it live instead of
    /// loading it from the cache.
    pub(super) fn back_edge(&self, slot: usize, target: u64) -> bool {
        // (without the cache or hot-entry units there is no canonical block to tier up and none
        // to load instead)
        (self.tc_load || self.unit_hot)
            && tier3_on(&self.cfg)
            // SAFETY: `slot` is a 4-byte instruction inside our cache (Jit::link's slot).
            && !super::a64::is_bl(unsafe { *(slot as *const u32) })
            && self
                .by_host
                .range(..=slot)
                .next_back()
                .is_some_and(|(_, &src)| target <= src & !super::tier2::T1_HEAD)
    }

    /// Translate the hot canonical block of `rip` (a back edge's target: cache-loaded, or a
    /// miss's under [`Jit::unit_hot`], which may form a unit only here) again with the live
    /// Config and put it in the old one's place through the drop and publish paths. Only hot blocks: a warm start keeps the rest canonical and translates nothing
    /// more. Its guest bytes did not change, so a thread still in the old code runs right code
    /// and is not kicked: it leaves through a slot (unlinked now) or a continuation (patched)
    /// into the new one. A translation that fails leaves the entry to the canonical block the
    /// next miss loads, and the entry is not tried again. `gpr`, the guest registers at the back
    /// edge (rip's entry), predict i386 `call reg` targets as at a miss (`Jit::compile_pred`): without
    /// them a unit took in the direct native calls it stops at (7z-q1 i386 0.971 of UNIT=0).
    pub(super) fn tier_up(&mut self, rip: u64, gpr: &[u64; 16]) {
        // (verify mode: the pending compare belongs to another rip's translation)
        if self.tc_verify.is_some()
            || self.tierup_failed.contains(&rip)
            || self.tierup_failed.len() >= TIERUP_FAILED_MAX
        {
            return;
        }
        let Some(cached) = self.blocks.get(&rip).filter(|b| b.canon).map(|b| b.cached) else {
            return;
        };
        if let Some(b) = self.blocks.get_mut(&rip) {
            b.loops = false;
        }
        self.drop_blocks(vec![rip]);
        self.clear_memos();
        self.unit_now = self.unit_hot;
        self.pred_gpr = self.cfg.bits32.then_some(*gpr);
        self.pred_gpr64 = (!self.cfg.bits32 && self.cfg.x64_heap).then_some(*gpr);
        let r = self.compile_inner(rip);
        self.pred_gpr = None;
        self.pred_gpr64 = None;
        self.unit_now = false;
        if r.is_ok() {
            if cached {
                TC_TIERUP.fetch_add(1, Relaxed);
            } else {
                HOT_TIERUP.fetch_add(1, Relaxed);
            }
        } else if self.tierup_failed.len() < TIERUP_FAILED_MAX {
            self.tierup_failed.insert(rip);
        }
        // (a page to verify is the caller's own translation's to ask for)
        self.need_verify = None;
    }

    /// Verify mode with a tier-3 switch on: `rip` translated with the [`canonical`] Config (the
    /// cache's), unplaced; None when it does not translate.
    /// With it, whether it used a register prediction and was limited (verify mode's
    /// `dry_pred` and `dry_limited` of that translation).
    pub(super) fn canonical_translate(&mut self, rip: u64) -> Option<(Out, bool, bool)> {
        let live = self.cfg;
        self.cfg = canonical(live);
        self.clear_memos();
        self.dry_pred = false;
        self.dry_limited = false;
        let r = super::translate::translate(self, rip).ok();
        let r = r.map(|o| (o, self.dry_pred, self.dry_limited));
        self.cfg = live;
        self.clear_memos();
        self.need_verify = None;
        r
    }
}

#[cfg(test)]
mod tests {
    use super::{canonical, span_of, tier3_cfg};
    use crate::jit::Config;

    /// FLAGS2 and YWB under STATEMAP, and UNIT once units form, turn the canonical cache on;
    /// STATEMAP alone, or FLAGS2 or YWB without it, changes no code and leaves it off. The
    /// canonical Config has them all off and the rest of the live one.
    #[test]
    fn code_changing_switches_are_tier3_and_canonical_turns_them_off() {
        let off = Config {
            statemap: false,
            flags2: false,
            ywb: false,
            unit_cap: 0,
            ..Config::default()
        };
        assert!(!tier3_cfg(&off));
        for c in [
            Config {
                statemap: true,
                ..off
            },
            Config {
                flags2: true,
                ..off
            },
            Config { ywb: true, ..off },
        ] {
            assert!(!tier3_cfg(&c), "{c:?}");
        }
        let on = [
            Config {
                statemap: true,
                flags2: true,
                ..off
            },
            Config {
                statemap: true,
                ywb: true,
                ..off
            },
            Config {
                unit_cap: crate::jit::UNIT_CAP_DEFAULT,
                ..off
            },
        ];
        for c in on {
            assert_eq!(
                tier3_cfg(&c),
                c.flags2_on() || c.ywb_on() || super::UNITS_FORM,
                "{c:?}"
            );
            let k = canonical(Config { jitapp: true, ..c });
            assert!(!tier3_cfg(&k), "{k:?}");
            assert!(k.jitapp, "the rest of the live Config stays");
        }
    }

    /// Failed tier-ups leave the set when their code goes (an invalidated range) and at a flush,
    /// so the cap counts current failures only.
    #[test]
    fn failed_tier_ups_leave_with_their_code() {
        let mut j = crate::jit::Jit::new(Config::default());
        j.tierup_failed.extend([0x1000, 0x2000, 0x2fff, 0x3000]);
        j.invalidate(0x2000, 0x1000);
        assert_eq!(
            j.tierup_failed.iter().copied().collect::<Vec<_>>(),
            [0x1000, 0x3000]
        );
        j.flush();
        assert!(j.tierup_failed.is_empty());
    }

    /// A unit's span takes in a loop head below its entry and a path's run past its end.
    #[test]
    fn a_units_span_covers_every_range_it_holds() {
        let bounds = [(0, 0x5000), (8, 0x5004), (40, 0x4ff0), (60, 0x7000)];
        let hashed = [(0x5000, 8), (0x4ff0, 6), (0x7000, 12)];
        assert_eq!(span_of(0x5000, 0x5008, &bounds, &hashed), (0x4ff0, 0x700c));
        // nothing outside: unchanged
        assert_eq!(
            span_of(0x5000, 0x5008, &bounds[..2], &hashed[..1]),
            (0x5000, 0x5008)
        );
    }
}
