//! How much work one command buffer may hold (`VMMATE_GPU_PROGRESS`, default on, `0` off,
//! docs/designs/d3d12-progress.md).
//!
//! The kernel's GPU watchdog kills a command buffer that runs too long
//! (`kIOGPUCommandBufferCallbackErrorTimeout`) and, after enough of those, revokes the process's
//! GPU access. The D3D11-shaped executor commits at frame ends and every 64 render encoders;
//! nothing bounds a compute-heavy batch. A fixed split would charge every normal frame an extra
//! commit and tile reload, so this starts with no limit at all: only a command buffer
//! *measured* over [`TARGET_S`] (or one the watchdog killed) sets a budget, proportional to the
//! work that took that long. Fast command buffers relax it again by doubling, and past
//! [`MAX_BUDGET`] it is off again. Nothing here assumes a chip: the cost unit is scaled by this
//! GPU's own measured time.

use std::collections::VecDeque;

/// A command buffer's GPU time above this sets the budget. Far below any watchdog report, and
/// above any frame a playable title renders.
pub(crate) const TARGET_S: f64 = 0.25;
/// A budget relaxes after a command buffer finished in under this.
const FAST_S: f64 = TARGET_S / 4.0;
/// A budget that grew past this is no budget.
const MAX_BUDGET: u64 = 1 << 24;
/// Never split more finely than this: below it a split costs more than the work.
const MIN_BUDGET: u64 = 16;
/// Fast command buffers in a row before a budget doubles.
const RELAX_AFTER: u32 = 8;
/// Ignored submissions in a row, with no success, that mean the GPU is lost.
const LOST_STREAK: u32 = 64;
/// One draw, or a dispatch of few groups, in cost units.
pub(crate) const UNIT_COST: u64 = 1;
/// A dispatch's cost: 1 + groups / this (a dispatch of a million groups is not one draw, and
/// the time feedback corrects the rest).
const GROUPS_PER_UNIT: u64 = 1 << 10;

/// The cost of a dispatch of `groups` thread groups.
pub(crate) fn dispatch_cost(groups: u64) -> u64 {
    UNIT_COST + groups / GROUPS_PER_UNIT
}

/// Whether the first watchdog kill removes the device (`VMMATE_GPU_REMOVE_LATCH`, default on;
/// exactly `0` is the kill switch, [`crate::allon::on_value`]). Metal has no TDR: after a kill
/// the app resubmits the same work, and a second hang can end in an AGX firmware panic (25 Nov
/// 05:48). As on Windows, the device is then removed: the executor runs no more draws or
/// dispatches and the API reports it.
pub(crate) fn remove_latch_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_REMOVE_LATCH").ok().as_deref())
    })
}

/// The process's devices are removed for good (`VMMATE_GPU_REMOVE_LATCH`), Windows' TDR limit
/// in spirit (TdrLimitCount kills within TdrLimitTime): a watchdog kill removes only the device
/// whose work it killed, and a device the app makes after it starts clean, but
/// [`remove_limit`] kills within [`REMOVE_WINDOW`] in this process remove every device of it,
/// those made later included, so a recreate loop cannot hang the GPU again and again.
/// The executor runs in the app's own process (or its one GPU
/// host process), so this is that app's latch; a GPU process serving several apps must key it
/// by client first (docs/designs/gpu-process.md). Never cleared.
static PROCESS_REMOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The watchdog kills of this process's executors within the last [`REMOVE_WINDOW`].
static PROCESS_KILLS: std::sync::Mutex<VecDeque<std::time::Instant>> =
    std::sync::Mutex::new(VecDeque::new());

/// TdrLimitTime's counterpart: kills further apart than this do not add up.
pub(crate) const REMOVE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// TdrLimitCount's counterpart (`VMMATE_GPU_REMOVE_LIMIT`, default 2): this many watchdog kills
/// within [`REMOVE_WINDOW`] remove the process's devices for good; `0` never does (each kill
/// removes only its own device), `1` the first kill does.
pub(crate) fn remove_limit() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        vmmate_brand::var("VMMATE_GPU_REMOVE_LIMIT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(2)
    })
}

/// Counts a watchdog kill at `now` in `kills` (dropping those older than `window`): the
/// kills within the window, and whether they reach `limit` (never for 0).
fn count_kill(
    kills: &mut VecDeque<std::time::Instant>,
    now: std::time::Instant,
    limit: usize,
    window: std::time::Duration,
) -> (usize, bool) {
    while kills
        .front()
        .is_some_and(|&t| now.saturating_duration_since(t) > window)
    {
        kills.pop_front();
    }
    kills.push_back(now);
    (kills.len(), limit != 0 && kills.len() >= limit)
}

/// A watchdog kill of one of this process's executors: the kills within [`REMOVE_WINDOW`], and
/// whether they latched [`PROCESS_REMOVED`].
pub(crate) fn note_process_kill() -> (usize, bool) {
    let mut kills = PROCESS_KILLS.lock().unwrap_or_else(|e| e.into_inner());
    let (n, latch) = count_kill(
        &mut kills,
        std::time::Instant::now(),
        remove_limit(),
        REMOVE_WINDOW,
    );
    if latch {
        PROCESS_REMOVED.store(true, std::sync::atomic::Ordering::Release);
    }
    (n, latch)
}

/// Whether this process's devices are removed for good ([`PROCESS_REMOVED`]).
pub(crate) fn process_removed() -> bool {
    PROCESS_REMOVED.load(std::sync::atomic::Ordering::Acquire)
}

/// Whether the budget is on (`VMMATE_GPU_PROGRESS`, default on since RUNTIME-FIX with the
/// remove latch, FUNDAMENTALS-GRAPHICS F27; exactly `0` is the kill switch).
pub(crate) fn progress_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_PROGRESS").ok().as_deref())
    })
}

/// See the module docs.
#[derive(Debug, Default)]
pub(crate) struct CbBudget {
    budget: Option<u64>,
    /// Work in the command buffer being encoded.
    open: u64,
    /// (serial, work) of committed command buffers not finished yet, oldest first.
    flying: VecDeque<(u64, u64)>,
    fast: u32,
    /// Splits made and watchdog kills seen (statistics).
    pub(crate) splits: u64,
    pub(crate) timeouts: u64,
    /// Command buffers failed in a row (ignored submissions recover by themselves).
    failed_streak: u32,
}

impl CbBudget {
    /// `cost` more work went into the open command buffer.
    pub(crate) fn note_work(&mut self, cost: u64) {
        self.open = self.open.saturating_add(cost);
    }

    /// The current budget (None: unlimited): what one MTL4 command buffer of native lists may
    /// hold before a split.
    pub(crate) fn limit(&self) -> Option<u64> {
        self.budget
    }

    /// Whether the open command buffer should be committed now.
    pub(crate) fn over(&self) -> bool {
        self.budget.is_some_and(|b| self.open >= b)
    }

    /// The current budget (None: unlimited).
    #[cfg(test)]
    fn budget(&self) -> Option<u64> {
        self.budget
    }

    /// The open command buffer was committed as `serial`; `split`: because of [`Self::over`].
    pub(crate) fn committed(&mut self, serial: u64, split: bool) {
        self.splits += u64::from(split);
        let work = std::mem::take(&mut self.open);
        if self.flying.len() >= 256 {
            self.flying.pop_front();
        }
        self.flying.push_back((serial, work));
    }

    /// A command buffer failed with `msg`. True when this process has lost the GPU: revoked
    /// access at once; submissions ignored only after [`LOST_STREAK`] failures with no
    /// success, since Metal also ignores those queued right behind one failure and recovers.
    pub(crate) fn note_failed(&mut self, msg: &str) -> bool {
        self.failed_streak = self.failed_streak.saturating_add(1);
        msg.contains("AccessRevoked")
            || msg.contains("Access revoked")
            || (is_ignored(msg) && self.failed_streak >= LOST_STREAK)
    }

    /// The command buffer `serial` finished after `gpu_s` seconds of GPU time.
    pub(crate) fn finished(&mut self, serial: u64, gpu_s: f64) {
        self.failed_streak = 0;
        let Some(work) = self.take_flying(serial) else {
            return;
        };
        if gpu_s > TARGET_S {
            self.fast = 0;
            if work > 0 {
                // what would have taken TARGET_S at the rate this one ran
                let fit = ((work as f64) * TARGET_S / gpu_s) as u64;
                self.lower(fit);
            }
        } else if gpu_s < FAST_S && self.budget.is_some() {
            self.fast += 1;
            if self.fast >= RELAX_AFTER {
                self.fast = 0;
                self.budget = self
                    .budget
                    .map(|b| b.saturating_mul(2))
                    .filter(|&b| b <= MAX_BUDGET);
            }
        }
    }

    /// The watchdog killed the command buffer `serial`: its time says nothing (it did not
    /// finish), so a quarter of its work must fit.
    pub(crate) fn killed(&mut self, serial: u64) {
        self.timeouts += 1;
        self.fast = 0;
        if let Some(work) = self.take_flying(serial)
            && work > 0
        {
            self.lower(work / 4);
        }
    }

    fn lower(&mut self, to: u64) {
        let to = to.max(MIN_BUDGET);
        self.budget = Some(self.budget.map_or(to, |b| b.min(to)));
    }

    fn take_flying(&mut self, serial: u64) -> Option<u64> {
        // in order: older ones were retired without a time (nothing to learn from them)
        while let Some(&(s, work)) = self.flying.front() {
            if s > serial {
                return None;
            }
            self.flying.pop_front();
            if s == serial {
                return Some(work);
            }
        }
        None
    }
}

/// Whether a command buffer's error is the watchdog's (a Metal error description).
pub(crate) fn is_watchdog_kill(msg: &str) -> bool {
    msg.contains("Timeout") || msg.contains("ImpactingInteractivity")
}

/// Whether Metal ignored the submission because of this process's earlier errors.
fn is_ignored(msg: &str) -> bool {
    msg.contains("SubmissionsIgnored") || msg.contains("Ignored (for causing")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(b: &mut CbBudget, serial: u64, work: u64, gpu_s: f64) {
        b.note_work(work);
        b.committed(serial, false);
        b.finished(serial, gpu_s);
    }

    /// The regression this protects: a normal title must never pay a split.
    #[test]
    fn normal_frames_never_set_a_budget() {
        let mut b = CbBudget::default();
        for s in 1..=1000 {
            run(&mut b, s, 50_000, 0.016);
            b.note_work(1 << 40);
            assert!(!b.over());
            b.committed(s + 10_000, false);
        }
    }

    #[test]
    fn a_slow_command_buffer_sets_a_budget_proportional_to_what_fit() {
        let mut b = CbBudget::default();
        run(&mut b, 1, 8_000, 1.0);
        assert_eq!(b.budget(), Some(2_000));
        b.note_work(1_999);
        assert!(!b.over());
        b.note_work(1);
        assert!(b.over());
    }

    #[test]
    fn a_budget_only_goes_down_while_buffers_stay_slow() {
        let mut b = CbBudget::default();
        run(&mut b, 1, 8_000, 1.0);
        run(&mut b, 2, 100, 10.0);
        assert_eq!(b.budget(), Some(MIN_BUDGET));
        run(&mut b, 3, 8_000, 0.5);
        assert_eq!(b.budget(), Some(MIN_BUDGET), "not raised by a slow buffer");
    }

    #[test]
    fn fast_buffers_relax_it_until_it_is_off() {
        let mut b = CbBudget::default();
        run(&mut b, 1, 8_000, 1.0);
        let mut s = 2;
        for _ in 0..RELAX_AFTER {
            run(&mut b, s, 10, 0.001);
            s += 1;
        }
        assert_eq!(b.budget(), Some(4_000));
        while b.budget().is_some() {
            run(&mut b, s, 10, 0.001);
            s += 1;
            assert!(s < 10_000, "must end");
        }
        b.note_work(1 << 40);
        assert!(!b.over());
    }

    /// A medium buffer neither lowers nor relaxes, and resets nothing it should not.
    #[test]
    fn a_buffer_between_fast_and_target_changes_nothing() {
        let mut b = CbBudget::default();
        run(&mut b, 1, 8_000, 1.0);
        for s in 2..100 {
            run(&mut b, s, 1_000, TARGET_S * 0.9);
        }
        assert_eq!(b.budget(), Some(2_000));
    }

    #[test]
    fn a_watchdog_kill_sets_a_quarter_and_counts() {
        let mut b = CbBudget::default();
        b.note_work(4_000);
        b.committed(1, false);
        b.killed(1);
        assert_eq!(b.budget(), Some(1_000));
        assert_eq!(b.timeouts, 1);
    }

    #[test]
    fn work_is_attributed_to_its_own_serial_when_buffers_overlap() {
        let mut b = CbBudget::default();
        b.note_work(100);
        b.committed(1, false);
        b.note_work(8_000);
        b.committed(2, true);
        assert_eq!(b.splits, 1);
        b.finished(1, 0.001);
        assert_eq!(b.budget(), None);
        b.finished(2, 1.0);
        assert_eq!(b.budget(), Some(2_000));
        b.finished(2, 9.0); // reported once only
        assert_eq!(b.budget(), Some(2_000));
    }

    /// The executor only commits when over the budget at a boundary: an empty commit must not
    /// make the next buffer look split-worthy.
    #[test]
    fn commit_clears_the_open_work() {
        let mut b = CbBudget::default();
        run(&mut b, 1, 8_000, 1.0);
        b.note_work(5_000);
        assert!(b.over());
        b.committed(2, true);
        assert!(!b.over());
    }

    #[test]
    fn the_flying_list_stays_bounded() {
        let mut b = CbBudget::default();
        for s in 0..10_000 {
            b.committed(s, false);
        }
        assert!(b.flying.len() <= 256);
    }

    #[test]
    fn dispatch_cost_grows_with_groups() {
        assert_eq!(dispatch_cost(1), 1);
        assert_eq!(dispatch_cost(1 << 20), 1 + 1024);
    }

    #[test]
    fn watchdog_and_revocation_errors_are_told_apart() {
        let timeout = "command buffer status 5: Error Domain=MTLCommandBufferErrorDomain Code=2 \"Caused GPU Timeout Error (00000002:kIOGPUCommandBufferCallbackErrorTimeout)\"";
        assert!(is_watchdog_kill(timeout));
        let ignored = "command buffer status 5: Ignored (for causing prior/excessive GPU errors) (00000004:kIOGPUCommandBufferCallbackErrorSubmissionsIgnored)";
        assert!(!is_watchdog_kill(ignored));
        let mut b = CbBudget::default();
        assert!(!b.note_failed(timeout), "one kill does not lose the GPU");
        for _ in 0..LOST_STREAK - 2 {
            assert!(!b.note_failed(ignored));
        }
        assert!(
            b.note_failed(ignored),
            "a long run of ignored submissions does"
        );
        b.failed_streak = 0;
        assert!(b.note_failed("Code=7 AccessRevoked"), "revoked at once");
    }

    #[test]
    fn a_success_ends_a_failure_streak() {
        let ignored = "Ignored (for causing prior/excessive GPU errors)";
        let mut b = CbBudget::default();
        for s in 0..1_000 {
            for _ in 0..LOST_STREAK - 1 {
                assert!(!b.note_failed(ignored));
            }
            b.committed(s, false);
            b.finished(s, 0.001);
        }
    }

    /// VMMATE_GPU_REMOVE_LIMIT (TdrLimitCount and TdrLimitTime in spirit): kills further apart
    /// than the window never add up, the limit's kill within it latches, and 0 never does.
    #[test]
    fn kills_latch_the_process_only_at_the_limit_within_the_window() {
        let w = std::time::Duration::from_secs(60);
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + std::time::Duration::from_secs(s);
        let mut k = VecDeque::new();
        assert_eq!(
            count_kill(&mut k, at(0), 2, w),
            (1, false),
            "one kill: a clean recreate"
        );
        assert_eq!(
            count_kill(&mut k, at(61), 2, w),
            (1, false),
            "the first left the window"
        );
        assert_eq!(
            count_kill(&mut k, at(120), 2, w),
            (2, true),
            "two within 60 s"
        );
        let mut k = VecDeque::new();
        assert_eq!(
            count_kill(&mut k, at(0), 1, w),
            (1, true),
            "1: the first kill"
        );
        let mut k = VecDeque::new();
        for s in 0..5 {
            assert!(!count_kill(&mut k, at(s), 0, w).1, "0: never");
        }
    }
}
