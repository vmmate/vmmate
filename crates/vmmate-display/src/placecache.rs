//! Present placement cache (`VMMATE_PLACE_CACHE`, on by default, `=0` off; docs/designs/place-cache.md,
//! stall audit F6/W1).
//!
//! Every Direct3D Present that reaches the executor asks the C glue where its window is
//! (`magic_place`: the top-level ancestor, the client origin in screen coordinates, the
//! window's visible region and the root's virtual client rect). That lookup is up to four
//! wineserver requests on the app thread, every frame. The answer changes only when a window
//! moves, resizes, changes style, is shown or hidden, is destroyed or another presenter
//! appears, and the glue already tells this library about each of those (`vmm_win_style` on
//! every `WindowPosChanged` and `SetWindowStyle` of a top-level window, `vmm_frame_set_rects`,
//! `vmm_window_destroyed`, `vmm_frame_set_clip` for every presenter it places).
//!
//! So the library keeps the last answer per window with a process-wide window generation that
//! those notifications bump, and answers a Present from it while:
//! - the generation is the one read *before* the glue was asked (a change during the lookup
//!   makes the entry stale at once);
//! - the window is top-level (its own root): a child window's position inside its parent
//!   changes without a notification here;
//! - every other presenter the glue placed is a known top-level window of another root (the
//!   clip of a window depends on the presenters of its root, which may be children);
//! - the answer is younger than [`REFRESH`] (the glue's own clip refresh period: changes no
//!   notification covers, such as a re-parent, are picked up within it).
//!
//! The visible region and the virtual client rect the glue records stay in the core between
//! lookups, so a cached Present uses the same ones the last lookup recorded.

#![cfg_attr(
    not(all(feature = "gpu", target_os = "macos")),
    allow(
        dead_code,
        reason = "the lookup side is used by the GPU present path (gpu.rs) only"
    )
)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The longest a cached placement is used without asking the glue again.
pub const REFRESH: Duration = Duration::from_millis(250);
/// Presenters remembered; more disables caching until a window goes.
const MAX: usize = 32;
/// Lookups after which the hit ratio is reported once ([`PlaceCache::report_due`]).
pub const REPORT_AT: u64 = 1000;

/// `VMMATE_PLACE_CACHE=1` (read once).
pub fn on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_ON.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch_value(std::env::var("VMMATE_PLACE_CACHE").ok().as_deref()))
}

/// Whether a value of the switch turns it on: anything but exactly "0" (on by default since the
/// all-on build, docs/release/all-on-switches.md).
pub fn switch_value(v: Option<&str>) -> bool {
    v != Some("0")
}

#[cfg(test)]
thread_local! {
    static TEST_ON: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// This thread's key (a process-unique number, assigned on first use).
fn thread_key() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static KEY: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    KEY.with(|k| *k)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    hwnd: u64,
    /// The thread that asked ([`thread_key`]): win32u answers in the calling thread's DPI
    /// awareness context, so another thread's answer is never reused.
    thread: u64,
    root: u64,
    x: i32,
    y: i32,
    generation: u64,
    at: Instant,
}

struct State {
    /// The last placement the glue gave per window.
    entries: Vec<Entry>,
    /// Every window the glue placed (its `frame_set_clip`), with or without an entry here: a
    /// presenter of another path (Vulkan frames, GDI blits) has none.
    seen: Vec<u64>,
    /// `seen` overflowed: no answer is cached until a window goes.
    overflow: bool,
}

/// The cache; one per process ([`CACHE`]).
pub struct PlaceCache {
    generation: AtomicU64,
    state: Mutex<State>,
    hits: AtomicU64,
    lookups: AtomicU64,
    reported: AtomicBool,
}

/// The process's placement cache.
pub static CACHE: PlaceCache = PlaceCache::new();

impl PlaceCache {
    pub const fn new() -> PlaceCache {
        PlaceCache {
            generation: AtomicU64::new(1),
            state: Mutex::new(State {
                entries: Vec::new(),
                seen: Vec::new(),
                overflow: false,
            }),
            hits: AtomicU64::new(0),
            lookups: AtomicU64::new(0),
            reported: AtomicBool::new(false),
        }
    }

    /// A window changed (moved, resized, restyled, shown, hidden, re-ordered): every cached
    /// placement is stale.
    pub fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// The generation to pass to [`PlaceCache::store`], read before the glue is asked.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The glue placed `hwnd` (its visible region was recorded): a presenter not seen before
    /// changes the clip of the others of its root, so everything cached goes stale.
    pub fn placed(&self, hwnd: u64) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.seen.contains(&hwnd) {
            return;
        }
        if s.seen.len() >= MAX {
            s.overflow = true;
        } else {
            s.seen.push(hwnd);
        }
        drop(s);
        self.changed();
    }

    /// Window `hwnd` is being destroyed (a later window may get its handle).
    pub fn destroyed(&self, hwnd: u64) {
        if let Ok(mut s) = self.state.lock() {
            s.entries.retain(|e| e.hwnd != hwnd);
            let before = s.seen.len();
            s.seen.retain(|&h| h != hwnd);
            if s.overflow && s.seen.len() != before {
                // which windows went unrecorded is unknown: start over
                s.seen.clear();
                s.entries.clear();
                s.overflow = false;
            }
        }
        self.changed();
    }

    /// The cached placement of `hwnd` (root, client origin x, y), when it may be used at `now`.
    pub fn hit(&self, hwnd: u64, now: Instant) -> Option<(u64, i32, i32)> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let generation = self.generation();
        let s = self.state.lock().ok()?;
        if s.overflow {
            return None;
        }
        let thread = thread_key();
        let e = s
            .entries
            .iter()
            .find(|e| e.hwnd == hwnd && e.thread == thread)?;
        let fresh = e.generation == generation
            && e.root == hwnd
            && now
                .checked_duration_since(e.at)
                .is_some_and(|d| d < REFRESH);
        if !fresh {
            return None;
        }
        // every other presenter is a known top-level window: none of them is a child of
        // `hwnd` whose region the glue would cut out of it
        let alone = s
            .seen
            .iter()
            .filter(|&&h| h != hwnd)
            .all(|&h| s.entries.iter().any(|o| o.hwnd == h && o.root == h));
        if !alone {
            return None;
        }
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some((e.root, e.x, e.y))
    }

    /// Keeps the glue's answer for `hwnd`, asked at `now` with `generation` read before.
    pub fn store(&self, hwnd: u64, generation: u64, (root, x, y): (u64, i32, i32), now: Instant) {
        let Ok(mut s) = self.state.lock() else { return };
        let thread = thread_key();
        let e = Entry {
            hwnd,
            thread,
            root,
            x,
            y,
            generation,
            at: now,
        };
        if let Some(old) = s
            .entries
            .iter_mut()
            .find(|e| e.hwnd == hwnd && e.thread == thread)
        {
            *old = e;
        } else if s.entries.len() < MAX {
            s.entries.push(e);
        }
    }

    /// (lookups, hits) once, when the lookups first reach [`REPORT_AT`]: the proof a run used the
    /// cache, for runs whose app is ended before its executor detaches (the detach line never prints).
    pub fn report_due(&self) -> Option<(u64, u64)> {
        if self.reported.load(Ordering::Relaxed)
            || self.lookups.load(Ordering::Relaxed) < REPORT_AT
            || self.reported.swap(true, Ordering::Relaxed)
        {
            return None;
        }
        Some(self.counts())
    }

    /// (lookups, hits) so far.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.lookups.load(Ordering::Relaxed),
            self.hits.load(Ordering::Relaxed),
        )
    }
}

impl Default for PlaceCache {
    fn default() -> Self {
        PlaceCache::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u64 = 0x10010;
    const C: u64 = 0x10020;
    const V: u64 = 0x10030;

    /// The glue's side of one lookup: the generation read first, the glue placing the window
    /// (which records its region), then the answer kept.
    fn slow(c: &PlaceCache, hwnd: u64, p: (u64, i32, i32), now: Instant) {
        let g = c.generation();
        c.placed(hwnd);
        c.store(hwnd, g, p, now);
    }

    #[test]
    fn steady_top_level_window_is_answered_from_the_cache() {
        let c = PlaceCache::new();
        let t = Instant::now();
        assert_eq!(c.hit(W, t), None, "nothing cached yet");
        slow(&c, W, (W, 10, 20), t);
        // the first lookup saw a new presenter: its own answer is stale once
        assert_eq!(c.hit(W, t), None);
        slow(&c, W, (W, 10, 20), t);
        assert_eq!(c.hit(W, t), Some((W, 10, 20)));
        assert_eq!(c.hit(W, t + Duration::from_millis(100)), Some((W, 10, 20)));
        assert_eq!(c.counts(), (4, 2));
    }

    /// Another thread (possibly another DPI awareness context) never gets this thread's answer.
    #[test]
    fn answers_are_per_thread() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 10, 20), t);
        slow(&c, W, (W, 10, 20), t);
        assert_eq!(c.hit(W, t), Some((W, 10, 20)));
        std::thread::scope(|s| {
            s.spawn(|| {
                assert_eq!(c.hit(W, t), None);
                slow(&c, W, (W, 20, 40), t);
                assert_eq!(c.hit(W, t), Some((W, 20, 40)), "its own answer");
            });
        });
        assert_eq!(
            c.hit(W, t),
            Some((W, 10, 20)),
            "this thread's answer is kept"
        );
    }

    #[test]
    fn a_window_change_invalidates() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        slow(&c, W, (W, 0, 0), t);
        assert!(c.hit(W, t).is_some());
        c.changed();
        assert_eq!(c.hit(W, t), None);
        slow(&c, W, (W, 5, 5), t);
        assert_eq!(c.hit(W, t), Some((W, 5, 5)));
    }

    #[test]
    fn a_change_during_the_lookup_leaves_the_answer_stale() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        let g = c.generation();
        c.changed(); // the window moved while the glue was asked
        c.store(W, g, (W, 0, 0), t);
        assert_eq!(c.hit(W, t), None);
    }

    #[test]
    fn entries_expire_after_the_refresh_period() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        slow(&c, W, (W, 0, 0), t);
        assert!(c.hit(W, t + REFRESH - Duration::from_millis(1)).is_some());
        assert_eq!(c.hit(W, t + REFRESH), None);
    }

    #[test]
    fn child_windows_are_never_cached() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, C, (W, 30, 40), t);
        slow(&c, C, (W, 30, 40), t);
        assert_eq!(c.hit(C, t), None);
    }

    #[test]
    fn a_child_presenter_of_the_root_disables_its_cache() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        slow(&c, C, (W, 30, 40), t);
        slow(&c, W, (W, 0, 0), t);
        assert_eq!(c.hit(W, t), None, "C's region is cut out of W's");
        c.destroyed(C);
        slow(&c, W, (W, 0, 0), t);
        assert_eq!(c.hit(W, t), Some((W, 0, 0)));
    }

    #[test]
    fn a_presenter_of_another_path_disables_the_cache() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        c.placed(V); // a Vulkan frame present: placed by the glue, root unknown here
        slow(&c, W, (W, 0, 0), t);
        assert_eq!(c.hit(W, t), None);
        // once V is known as a top-level window of its own, both are cached
        slow(&c, V, (V, 100, 0), t);
        slow(&c, W, (W, 0, 0), t);
        assert_eq!(c.hit(W, t), Some((W, 0, 0)));
    }

    #[test]
    fn two_top_level_presenters_are_cached_independently() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        slow(&c, V, (V, 50, 50), t);
        slow(&c, W, (W, 0, 0), t);
        slow(&c, V, (V, 50, 50), t);
        assert_eq!(c.hit(W, t), Some((W, 0, 0)));
        assert_eq!(c.hit(V, t), Some((V, 50, 50)));
    }

    #[test]
    fn a_destroyed_window_forgets_its_placement() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        slow(&c, W, (W, 0, 0), t);
        c.destroyed(W);
        assert_eq!(c.hit(W, t), None);
    }

    #[test]
    fn overflowing_the_table_disables_caching_until_a_window_goes() {
        let c = PlaceCache::new();
        let t = Instant::now();
        for i in 0..=MAX as u64 {
            c.placed(0x1000 + i);
        }
        slow(&c, W, (W, 0, 0), t);
        slow(&c, W, (W, 0, 0), t);
        assert_eq!(c.hit(W, t), None);
        c.destroyed(0x1000);
        slow(&c, W, (W, 0, 0), t);
        slow(&c, W, (W, 0, 0), t);
        assert_eq!(c.hit(W, t), Some((W, 0, 0)));
    }

    #[test]
    fn the_hit_ratio_is_reported_once() {
        let c = PlaceCache::new();
        let t = Instant::now();
        slow(&c, W, (W, 0, 0), t);
        slow(&c, W, (W, 0, 0), t);
        assert_eq!(c.hit(V, t), None, "a miss counts as a lookup");
        for _ in 1..REPORT_AT {
            assert_eq!(c.report_due(), None);
            assert!(c.hit(W, t).is_some());
        }
        assert_eq!(c.report_due(), Some((REPORT_AT, REPORT_AT - 1)));
        assert!(c.hit(W, t).is_some());
        assert_eq!(c.report_due(), None, "once");
    }

    #[test]
    fn switch_is_on_unless_exactly_zero() {
        assert!(!switch_value(Some("0")), "the kill switch");
        for v in [None, Some("1"), Some(""), Some("on"), Some("11")] {
            assert!(switch_value(v), "{v:?}");
        }
        TEST_ON.with(|o| o.set(Some(true)));
        assert!(on());
        TEST_ON.with(|o| o.set(Some(false)));
        assert!(!on());
        TEST_ON.with(|o| o.set(None));
    }
}
