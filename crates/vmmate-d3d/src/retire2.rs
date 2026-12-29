//! FX2 (`VMMATE_D3D11_RETIRE2`, default on since FL1, `0` off): bounded producer memory for D3D11, and the
//! memory ledger that attributes a process's growth to its owners
//! (`VMMATE_D3D11_RETIRE2_STATS=<seconds>`, either arm). Design: docs/designs/d3d11-retire2.md.
//!
//! The switch changes three things, each decided here so it is host-testable:
//! - [`keeps_shadow`]: resources the CPU can never reach (no CPU access, not dynamic or
//!   staging, not shared, not GDI-compatible) keep no CPU shadow while an executor runs. The
//!   executor owns their contents; on main every such texture still holds mip 0 and every
//!   such buffer its whole size in process memory, copied at creation and at every
//!   UpdateSubresource of it.
//! - [`RETIRE_BUDGET`]: producer memory retired behind a fence that is not submitted yet
//!   cannot be freed until the next submission; past the budget the recorder submits that
//!   fence (`Recorder::retire_memory`), and it frees retired memory whenever a wait sees a
//!   fence complete, not only when it submits the next one.
//! - [`ahead_evict`]: read-ahead entries are bounded in bytes as well as in count (32
//!   entries of up to 64 MiB each is 2 GiB per context on main).
//!
//! The ledger counts bytes and objects per owner with relaxed atomics, only while the stats
//! period is set; [`Held`] ties an object's share to its lifetime.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// `VMMATE_D3D11_RETIRE2`: on by default (FL1, 2026-11-10), `0` off (the kill switch).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch_on(std::env::var("VMMATE_D3D11_RETIRE2").ok().as_deref()))
}

fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Retired producer memory pending on fences above which the recorder submits the fence
/// that frees it (DXVK throttles discards at 48 MiB per submission, 12 MiB in 32-bit).
pub const RETIRE_BUDGET: usize = if cfg!(target_pointer_width = "64") {
    256 << 20
} else {
    64 << 20
};

/// Retired producer memory above which a retire waits for the oldest retired fence (the
/// budget only submits; a GPU that is behind would otherwise let it grow without bound,
/// which 32-bit address space cannot afford).
pub const RETIRE_CAP: usize = 2 * RETIRE_BUDGET;

/// Whether the recorder must wait for its oldest retired fence before going on: the switch
/// is on and the retired bytes passed [`RETIRE_CAP`].
pub fn retire_cap_exceeded(retire2: bool, retired: usize) -> bool {
    retire2 && retired > RETIRE_CAP
}

/// Whether a retire starts waiting for its oldest retired fences: past [`RETIRE_CAP`], unless
/// the last cap wait failed (`stalled_at`: the completed fence then) and no fence completed
/// since, so a hung GPU costs one wait timeout, not one per retire. Once started, the waits
/// go on down to [`RETIRE_BUDGET`] ([`retire_cap_wait_more`]), so a GPU far behind is waited
/// for once per budget's worth of retires.
pub fn retire_cap_wait_due(
    retire2: bool,
    retired: usize,
    completed: u64,
    stalled_at: Option<u64>,
) -> bool {
    retire_cap_exceeded(retire2, retired) && stalled_at.is_none_or(|f| completed > f)
}

/// Whether cap waits that started go on: more than [`RETIRE_BUDGET`] is still retired.
pub fn retire_cap_wait_more(retired: usize) -> bool {
    retired > RETIRE_BUDGET
}

/// Read-ahead bytes per context kept at most under the switch.
pub const AHEAD_BUDGET: usize = if cfg!(target_pointer_width = "64") {
    256 << 20
} else {
    64 << 20
};

const USAGE_DYNAMIC: u32 = 2;
const USAGE_STAGING: u32 = 3;
/// D3D11_RESOURCE_MISC_SHARED, _SHARED_KEYEDMUTEX, _GDI_COMPATIBLE, _SHARED_NTHANDLE: another
/// device, process or GDI may read the CPU side.
const MISC_CPU_VISIBLE: u32 = 0x2 | 0x100 | 0x200 | 0x800;

/// Whether a new resource keeps a CPU shadow. Without the switch or without an executor
/// every resource does (an executor-less device renders into it). With both, only a
/// resource the CPU may read or write does: any CPU access flag, dynamic or staging usage,
/// or a misc flag that hands it to someone else. D3D11 refuses Map on the rest
/// (`resdesc::map_ok`), and with an executor nothing else reads their shadow.
pub fn keeps_shadow(retire2: bool, executor: bool, usage: u32, cpu_access: u32, misc: u32) -> bool {
    !retire2
        || !executor
        || cpu_access != 0
        || usage == USAGE_DYNAMIC
        || usage == USAGE_STAGING
        || misc & MISC_CPU_VISIBLE != 0
}

/// Whether a context's read-ahead set must drop its least recently used entry: more than
/// `max_entries`, or (under the switch) more than [`AHEAD_BUDGET`] bytes while more than one
/// entry is left (the newest is never dropped for its size alone).
pub fn ahead_evict(retire2: bool, entries: usize, bytes: usize, max_entries: usize) -> bool {
    entries > max_entries || (retire2 && entries > 1 && bytes > AHEAD_BUDGET)
}

/// Whether a Map of subresource 0 must check for a copy from a shadowless source first
/// (`ReadAhead::gpu_dirty`): under the switch, a write-only mappable resource (staging with
/// only CPU_ACCESS_WRITE) mapped for WRITE. A copy into it from a resource without a CPU
/// shadow left its shadow without the copied bytes, and Map(WRITE) preserves every byte the
/// app does not write. CPU-readable resources read back through the read-ahead already.
pub fn write_map_checks_copies(
    retire2: bool,
    write: bool,
    sub: u32,
    cpu_read: bool,
    mappable: bool,
) -> bool {
    retire2 && write && sub == 0 && !cpu_read && mappable
}

/// Whether retiring memory pending on `fence` makes the recorder submit now: the switch is
/// on, the bytes retired behind unsubmitted fences since the last submission (`unsubmitted`)
/// passed the budget and the fence is not submitted yet (a submitted one completes on its
/// own). Memory already submitted is not counted: while the GPU is behind, the total pending
/// stays above the budget until it catches up, and gating on it would submit at every retire.
pub fn retire_flush_due(retire2: bool, unsubmitted: usize, fence: u64, submitted: u64) -> bool {
    retire2 && unsubmitted > RETIRE_BUDGET && fence > submitted
}

/// Subresources marked at most in an exact set.
pub const DIRTY_MAX: usize = 4096;

/// Subresources the GPU wrote since their CPU shadow was last made current (the read-ahead's
/// `gpu_dirty`), bounded: past [`DIRTY_MAX`] marks every subresource counts as written
/// (`overflow`). Without the switch that stays so for the device's lifetime (main). Under it,
/// a subresource read back or uploaded after the overflow is remembered as current (`clean`,
/// also bounded: forgetting one only costs it a readback), so the overflow costs each
/// resource at most one readback instead of one at every Map, and marks after the overflow
/// are tracked exactly again.
pub struct Dirty {
    retire2: bool,
    marks: crate::fasthash::FastSet<(u32, u32)>,
    overflow: bool,
    clean: crate::fasthash::FastSet<(u32, u32)>,
}

impl Default for Dirty {
    fn default() -> Dirty {
        Dirty::new(on())
    }
}

impl Dirty {
    pub fn new(retire2: bool) -> Dirty {
        Dirty {
            retire2,
            marks: Default::default(),
            overflow: false,
            clean: Default::default(),
        }
    }

    /// The GPU wrote `keys`.
    pub fn mark(&mut self, keys: impl IntoIterator<Item = (u32, u32)>) {
        let keys = keys.into_iter();
        if !self.retire2 {
            if self.marks.len() < DIRTY_MAX {
                self.marks.extend(keys);
            } else {
                self.marks.clear();
                self.overflow = true;
            }
            return;
        }
        for k in keys {
            self.clean.remove(&k);
            if self.marks.len() >= DIRTY_MAX {
                self.marks.clear();
                self.clean.clear();
                self.overflow = true;
            }
            self.marks.insert(k);
        }
    }

    /// Whether `k`'s shadow may lack what the GPU wrote.
    pub fn is_dirty(&self, k: (u32, u32)) -> bool {
        self.marks.contains(&k) || self.overflow && !self.clean.contains(&k)
    }

    /// `k`'s shadow is current again (read back, or uploaded whole).
    pub fn clean(&mut self, k: (u32, u32)) {
        self.marks.remove(&k);
        if self.retire2 && self.overflow {
            if self.clean.len() >= DIRTY_MAX {
                self.clean.clear();
            }
            self.clean.insert(k);
        }
    }

    /// [`Self::is_dirty`], then [`Self::clean`]: the caller reads `k` back if it was.
    pub fn take(&mut self, k: (u32, u32)) -> bool {
        let dirty = self.is_dirty(k);
        self.clean(k);
        dirty
    }
}

/// The owners the ledger tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Live textures: the bytes of every subresource (what the executor allocates for them).
    Tex,
    /// Live buffers: their size.
    Buf,
    /// CPU shadows of textures and buffers (process memory).
    TexShadow,
    BufShadow,
    /// Shadows the switch did not allocate (bytes saved; objects counted).
    Elided,
    /// Dynamic-buffer regions (`DynMem`, mapped in place).
    Dyn,
    /// Read-ahead memory (Map(READ) without the stall).
    Ahead,
    /// Producer memory waiting for a fence before it is freed (any owner above).
    Retired,
}

const KINDS: usize = 8;

struct Ledger {
    bytes: [AtomicI64; KINDS],
    count: [AtomicI64; KINDS],
    /// Objects of each kind made since the last snapshot (churn).
    made: [AtomicU64; KINDS],
}

static LEDGER: Ledger = Ledger {
    bytes: [const { AtomicI64::new(0) }; KINDS],
    count: [const { AtomicI64::new(0) }; KINDS],
    made: [const { AtomicU64::new(0) }; KINDS],
};

fn period() -> Option<Duration> {
    static PERIOD: OnceLock<Option<Duration>> = OnceLock::new();
    *PERIOD.get_or_init(|| {
        std::env::var("VMMATE_D3D11_RETIRE2_STATS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&s| s > 0)
            .map(Duration::from_secs)
    })
}

/// The ledger counts (`VMMATE_D3D11_RETIRE2_STATS` set).
#[inline]
pub fn counting() -> bool {
    period().is_some()
}

#[cfg(test)]
thread_local! {
    static TEST_DYN_BYTES: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Test-only: track `Kind::Dyn` `add`/`sub` deltas on the current thread without mutating the
/// process-wide ledger (avoids racing with parallel `retire2::tests`).
#[cfg(test)]
pub(crate) fn test_dyn_track_start() {
    TEST_DYN_BYTES.with(|c| c.set(Some(0)));
}

#[cfg(test)]
pub(crate) fn test_dyn_track_get() -> i64 {
    TEST_DYN_BYTES.with(|c| c.get().unwrap_or(0))
}

#[cfg(test)]
pub(crate) fn test_dyn_track_stop() -> i64 {
    TEST_DYN_BYTES.with(|c| c.replace(None).unwrap_or(0))
}

/// Adds one object of `bytes` to `kind`.
#[inline]
pub fn add(kind: Kind, bytes: usize) {
    #[cfg(test)]
    if kind == Kind::Dyn {
        TEST_DYN_BYTES.with(|c| {
            if let Some(v) = c.get() {
                c.set(Some(v.saturating_add(amount(bytes as u64))));
            }
        });
    }
    if counting() {
        add_always(kind, bytes as u64);
    }
}

/// Takes one object of `bytes` from `kind`.
#[inline]
pub fn sub(kind: Kind, bytes: usize) {
    #[cfg(test)]
    if kind == Kind::Dyn {
        TEST_DYN_BYTES.with(|c| {
            if let Some(v) = c.get() {
                c.set(Some(v.saturating_sub(amount(bytes as u64))));
            }
        });
    }
    if counting() {
        sub_always(kind, bytes as u64);
    }
}

/// `bytes` as a ledger amount (sizes past `i64::MAX` saturate, the same in and out).
fn amount(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

fn add_always(kind: Kind, bytes: u64) {
    let i = kind as usize;
    LEDGER.bytes[i].fetch_add(amount(bytes), Relaxed);
    LEDGER.count[i].fetch_add(1, Relaxed);
    LEDGER.made[i].fetch_add(1, Relaxed);
}

fn sub_always(kind: Kind, bytes: u64) {
    let i = kind as usize;
    LEDGER.bytes[i].fetch_sub(amount(bytes), Relaxed);
    LEDGER.count[i].fetch_sub(1, Relaxed);
}

/// An object's share of the ledger: (kind, bytes) entries taken back when it drops (u64:
/// a texture's full size can pass a 32-bit usize).
#[derive(Default)]
pub struct Held(Vec<(Kind, u64)>);

impl Held {
    /// Nothing held (also what [`Held::new`] returns while the ledger is off).
    pub fn none() -> Held {
        Held(Vec::new())
    }

    /// Counts `parts` now and takes them back on drop (nothing while the ledger is off).
    pub fn new(parts: &[(Kind, u64)]) -> Held {
        if !counting() {
            return Held::none();
        }
        Held::counted(parts)
    }

    fn counted(parts: &[(Kind, u64)]) -> Held {
        for &(k, b) in parts {
            add_always(k, b);
        }
        Held(parts.to_vec())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        for &(k, b) in &self.0 {
            sub_always(k, b);
        }
    }
}

/// One owner's state in a [`Snapshot`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Owner {
    pub bytes: i64,
    pub count: i64,
    pub made: u64,
}

/// The ledger at one moment (`made`: since the previous snapshot).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot([Owner; KINDS]);

impl Snapshot {
    pub fn get(&self, kind: Kind) -> Owner {
        self.0[kind as usize]
    }

    fn take() -> Snapshot {
        let mut s = Snapshot::default();
        for (i, o) in s.0.iter_mut().enumerate() {
            *o = Owner {
                bytes: LEDGER.bytes[i].load(Relaxed),
                count: LEDGER.count[i].load(Relaxed),
                made: LEDGER.made[i].swap(0, Relaxed),
            };
        }
        s
    }

    /// The process memory the producer side holds: shadows, dynamic regions, read-ahead and
    /// retired memory (texture and buffer bytes are the executor's, reported apart).
    pub fn producer_bytes(&self) -> i64 {
        [
            Kind::TexShadow,
            Kind::BufShadow,
            Kind::Dyn,
            Kind::Ahead,
            Kind::Retired,
        ]
        .iter()
        .map(|&k| self.get(k).bytes)
        .sum()
    }
}

fn mb(b: i64) -> String {
    format!("{:.1} MB", b as f64 / (1 << 20) as f64)
}

/// The ledger line: per owner, live objects (+ made this period) and bytes; then the
/// executor's own allocation (`gpu_live`: memory pressure 0-2, bytes allocated on its GPU).
pub fn line(
    s: &Snapshot,
    el: Duration,
    frames: u64,
    retire2: bool,
    gpu_live: (u32, u64),
) -> String {
    let o = |k: Kind| s.get(k);
    let (tex, buf) = (o(Kind::Tex), o(Kind::Buf));
    format!(
        "retire2 mem ({:.1} s, {frames} frames, switch {}): tex {} live +{} {}, buf {} live +{} {}; \
         shadows tex {} buf {}, elided {} ({}); dyn {} regions {}; ahead {} {}; retired {} {}; \
         producer {}; executor {} pressure {}",
        el.as_secs_f64(),
        if retire2 { "on" } else { "off" },
        tex.count,
        tex.made,
        mb(tex.bytes),
        buf.count,
        buf.made,
        mb(buf.bytes),
        mb(o(Kind::TexShadow).bytes),
        mb(o(Kind::BufShadow).bytes),
        o(Kind::Elided).count,
        mb(o(Kind::Elided).bytes),
        o(Kind::Dyn).count,
        mb(o(Kind::Dyn).bytes),
        o(Kind::Ahead).count,
        mb(o(Kind::Ahead).bytes),
        o(Kind::Retired).count,
        mb(o(Kind::Retired).bytes),
        mb(s.producer_bytes()),
        mb(gpu_live.1 as i64),
        gpu_live.0,
    )
}

/// A Present: counts the frame and returns the ledger line when the period is due
/// (`gpu_live` is read only then).
pub fn frame(gpu_live: impl FnOnce() -> (u32, u64)) -> Option<String> {
    use std::sync::Mutex;
    static SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    let period = period()?;
    FRAMES.fetch_add(1, Relaxed);
    let mut since = SINCE.lock().ok()?;
    let el = since.get_or_insert_with(Instant::now).elapsed();
    if el < period {
        return None;
    }
    *since = Some(Instant::now());
    drop(since);
    Some(line(
        &Snapshot::take(),
        el,
        FRAMES.swap(0, Relaxed),
        on(),
        gpu_live(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FL1: the switch is on by default; `0` is the kill switch.
    #[test]
    fn retire2_is_on_by_default() {
        assert!(switch_on(None));
        assert!(switch_on(Some("1")));
        assert!(!switch_on(Some("0")));
    }

    #[test]
    fn shadows_only_for_resources_the_cpu_can_reach() {
        // off, or no executor: every resource keeps its shadow (main)
        assert!(keeps_shadow(false, true, 0, 0, 0));
        assert!(keeps_shadow(true, false, 0, 0, 0));
        // default and immutable, no CPU access: none
        assert!(!keeps_shadow(true, true, 0, 0, 0));
        assert!(!keeps_shadow(true, true, 1, 0, 0));
        // generate-mips, drawindirect args, structured, resource clamp: still GPU-only
        assert!(!keeps_shadow(true, true, 0, 0, 0x1 | 0x10 | 0x40 | 0x400));
        // any CPU access (MapOnDefault*), dynamic, staging
        assert!(keeps_shadow(true, true, 0, 0x1_0000, 0));
        assert!(keeps_shadow(true, true, 0, 0x2_0000, 0));
        assert!(keeps_shadow(true, true, USAGE_DYNAMIC, 0, 0));
        assert!(keeps_shadow(true, true, USAGE_STAGING, 0, 0));
        // shared, keyed mutex, GDI-compatible, NT handle
        for m in [0x2, 0x100, 0x200, 0x800] {
            assert!(keeps_shadow(true, true, 0, 0, m), "misc {m:#x}");
        }
    }

    #[test]
    fn read_ahead_bounded_by_count_always_and_by_bytes_under_the_switch() {
        assert!(!ahead_evict(false, 32, usize::MAX, 32));
        assert!(ahead_evict(false, 33, 0, 32));
        assert!(!ahead_evict(true, 32, AHEAD_BUDGET, 32));
        assert!(ahead_evict(true, 2, AHEAD_BUDGET + 1, 32));
        // a single entry larger than the budget stays (the one just read)
        assert!(!ahead_evict(true, 1, AHEAD_BUDGET * 2, 32));
    }

    #[test]
    fn retire_flush_only_past_the_budget_of_unsubmitted_bytes_on_an_unsubmitted_fence() {
        assert!(!retire_flush_due(false, RETIRE_BUDGET * 4, 9, 8));
        assert!(!retire_flush_due(true, RETIRE_BUDGET, 9, 8));
        assert!(retire_flush_due(true, RETIRE_BUDGET + 1, 9, 8));
        assert!(
            !retire_flush_due(true, RETIRE_BUDGET + 1, 8, 8),
            "already submitted"
        );
    }

    #[test]
    fn only_write_only_mappable_subresource_0_write_maps_check_copies() {
        assert!(write_map_checks_copies(true, true, 0, false, true));
        assert!(!write_map_checks_copies(false, true, 0, false, true), "off");
        assert!(
            !write_map_checks_copies(true, false, 0, false, true),
            "READ, WRITE_DISCARD"
        );
        assert!(
            !write_map_checks_copies(true, true, 1, false, true),
            "no shadow past 0"
        );
        assert!(
            !write_map_checks_copies(true, true, 0, true, true),
            "read-ahead covers it"
        );
        assert!(
            !write_map_checks_copies(true, true, 0, false, false),
            "not mappable"
        );
    }

    #[test]
    fn retire_cap_is_a_hard_limit_above_the_budget_only_under_the_switch() {
        const { assert!(RETIRE_CAP > RETIRE_BUDGET) };
        assert!(!retire_cap_exceeded(false, usize::MAX));
        assert!(!retire_cap_exceeded(true, RETIRE_CAP));
        assert!(retire_cap_exceeded(true, RETIRE_CAP + 1));
    }

    /// The ledger is process-global: this is the one test that moves the kinds it checks
    /// (counted directly, so it does not depend on the stats variable).
    #[test]
    fn held_shares_come_back_on_drop_and_the_line_names_every_owner() {
        let ks = [Kind::Tex, Kind::TexShadow, Kind::Buf, Kind::Elided];
        let before = Snapshot::take();
        let t = Held::counted(&[(Kind::Tex, 4 << 20), (Kind::TexShadow, 1 << 20)]);
        let b = Held::counted(&[(Kind::Buf, 1 << 20), (Kind::Elided, 1 << 20)]);
        let s = Snapshot::take();
        assert_eq!(s.get(Kind::Tex).count - before.get(Kind::Tex).count, 1);
        assert_eq!(
            s.get(Kind::Tex).bytes - before.get(Kind::Tex).bytes,
            4 << 20
        );
        assert_eq!(s.get(Kind::Tex).made, 1);
        assert_eq!(
            s.get(Kind::Elided).bytes - before.get(Kind::Elided).bytes,
            1 << 20
        );
        let l = line(&s, Duration::from_secs(5), 150, true, (1, 3 << 30));
        for w in [
            "tex ",
            "buf ",
            "shadows",
            "elided",
            "dyn ",
            "ahead ",
            "retired ",
            "producer",
            "executor 3072.0 MB pressure 1",
            "switch on",
        ] {
            assert!(l.contains(w), "{w}: {l}");
        }
        drop((t, b));
        let after = Snapshot::take();
        for k in ks {
            assert_eq!(after.get(k).bytes, before.get(k).bytes, "{k:?}");
            assert_eq!(after.get(k).count, before.get(k).count, "{k:?}");
        }
        assert!(Held::none().0.is_empty());
        // Sizes past a 32-bit usize or i64 are carried whole and saturate
        // the same way in and out (here, not in a test of its own: `Snapshot::take` resets
        // `made`, which the asserts above read, and tests run in parallel)
        assert_eq!(amount(4 << 30), 4 << 30);
        assert_eq!(amount(u64::MAX), i64::MAX);
        let before = Snapshot::take().get(Kind::Retired);
        let h = Held::counted(&[(Kind::Retired, 6 << 30), (Kind::Retired, u64::MAX)]);
        let held = Snapshot::take().get(Kind::Retired);
        assert_eq!(held.count - before.count, 2);
        drop(h);
        let after = Snapshot::take().get(Kind::Retired);
        assert_eq!((after.bytes, after.count), (before.bytes, before.count));
    }

    #[test]
    fn cap_waits_go_down_to_the_budget_and_skip_after_a_stall_until_a_fence_completes() {
        assert!(!retire_cap_wait_due(false, usize::MAX, 0, None));
        assert!(!retire_cap_wait_due(true, RETIRE_CAP, 0, None));
        assert!(retire_cap_wait_due(true, RETIRE_CAP + 1, 0, None));
        assert!(
            !retire_cap_wait_due(true, RETIRE_CAP + 1, 7, Some(7)),
            "stalled"
        );
        assert!(
            retire_cap_wait_due(true, RETIRE_CAP + 1, 8, Some(7)),
            "a fence completed"
        );
        assert!(retire_cap_wait_more(RETIRE_BUDGET + 1));
        assert!(!retire_cap_wait_more(RETIRE_BUDGET));
    }

    #[test]
    fn dirty_overflow_sticks_off_and_costs_each_subresource_one_readback_on() {
        for retire2 in [false, true] {
            let mut d = Dirty::new(retire2);
            d.mark((0..DIRTY_MAX as u32).map(|i| (i, 0)));
            assert!(!d.overflow);
            assert!(d.take((1, 0)), "exact mark");
            assert!(!d.is_dirty((1, 0)));
            d.mark([(1, 0)]);
            d.mark([(DIRTY_MAX as u32, 0)]);
            assert!(d.overflow, "retire2 {retire2}");
            // every subresource counts as written, the one just marked too
            for k in [(0, 0), (DIRTY_MAX as u32, 0), (9999, 0)] {
                assert!(d.is_dirty(k), "retire2 {retire2} {k:?}");
            }
            assert!(d.take((0, 0)));
            assert_eq!(
                d.is_dirty((0, 0)),
                !retire2,
                "read back once: current under the switch"
            );
            d.clean((5, 0));
            assert_eq!(d.is_dirty((5, 0)), !retire2, "uploaded");
            if !retire2 {
                continue;
            }
            // a GPU write after the overflow is tracked exactly again
            d.mark([(0, 0)]);
            assert!(d.is_dirty((0, 0)));
            assert!(d.take((0, 0)));
            assert!(!d.is_dirty((0, 0)));
            // the clean set is bounded: forgetting falls back to dirty (a readback, never stale)
            for i in 0..=DIRTY_MAX as u32 {
                d.clean((100_000 + i, 0));
            }
            assert!(d.clean.len() <= DIRTY_MAX);
            assert!(d.is_dirty((0, 0)), "forgotten: read back again");
            // the exact set overflows again: everything counts as written once more
            d.mark((0..=DIRTY_MAX as u32).map(|i| (200_000 + i, 0)));
            assert!(d.marks.len() <= DIRTY_MAX);
            assert!(d.is_dirty((5, 0)) && d.is_dirty((200_000, 0)));
        }
    }
}
