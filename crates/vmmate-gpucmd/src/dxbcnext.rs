//! The `VMMATE_DXBC_NEXT` route line: how many shaders of each class the executor
//! translated with the DXBC classes that used to be refused switched on, and how often the
//! features only that path handles ran, so a harness A/B can prove the flip took effect.
//!
//! ```text
//! dxbc-next: v1 on=1 vs=412 ps=377 gs=3 hs=2 ds=2 cs=58 append_consume=4 isoline_draws=120
//! ```
//!
//! `on` is the switch; every count stays 0 while it is off. `vs` .. `cs`: DXBC shaders made
//! under the switch (translated or loaded from the translated-shader cache), by stage;
//! `append_consume`: of them, shaders that update a UAV's append / consume counter; and
//! `isoline_draws`: isoline tessellation draws. The executor (vmmate-gpu) counts and prints
//! the line at its last live executor's release, once, and again only if a count grew since
//! (an app's probe device does not leave the run with a line of zeros only).
//!
//! This module is the bookkeeping and the format (no I/O); the writer is vmmate-gpu, through
//! [`crate::diag::line`].

use alloc::string::String;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The line's first words: the marker and the format version.
pub const PREFIX: &str = "dxbc-next: v1";

/// The counts' keys, in line order.
pub const KEYS: [&str; 8] = [
    "vs",
    "ps",
    "gs",
    "hs",
    "ds",
    "cs",
    "append_consume",
    "isoline_draws",
];

/// Indexes into [`KEYS`].
pub const VS: usize = 0;
pub const PS: usize = 1;
pub const GS: usize = 2;
pub const HS: usize = 3;
pub const DS: usize = 4;
pub const CS: usize = 5;
pub const APPEND_CONSUME: usize = 6;
pub const ISOLINE_DRAWS: usize = 7;

/// A process's counts and its live executors (relaxed atomics: counted off the hot path, at
/// shader creation and isoline draws).
pub struct Route {
    n: [AtomicU64; KEYS.len()],
    live: AtomicU32,
    /// 1 + the sum of the counts the last line printed (0: none yet).
    printed: AtomicU64,
}

impl Default for Route {
    fn default() -> Self {
        Self::new()
    }
}

impl Route {
    pub const fn new() -> Route {
        Route {
            n: [const { AtomicU64::new(0) }; KEYS.len()],
            live: AtomicU32::new(0),
            printed: AtomicU64::new(0),
        }
    }

    /// One more of count `k` (an index into [`KEYS`]; others are ignored).
    pub fn bump(&self, k: usize) {
        if let Some(c) = self.n.get(k) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn totals(&self) -> [u64; KEYS.len()] {
        core::array::from_fn(|i| self.n[i].load(Ordering::Relaxed))
    }

    /// An executor started.
    pub fn attach(&self) {
        self.live.fetch_add(1, Ordering::Relaxed);
    }

    /// An executor ended; `on`: the switch. The line when it was the last live one and no line
    /// was printed yet or a count grew since the last.
    pub fn detach(&self, on: bool) -> Option<String> {
        let mut was = self.live.load(Ordering::Acquire);
        while was > 0 {
            match self
                .live
                .compare_exchange_weak(was, was - 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(now) => was = now,
            }
        }
        if was > 1 {
            return None;
        }
        let t = self.totals();
        let mark = t.iter().fold(1u64, |a, &v| a.saturating_add(v));
        (self.printed.swap(mark, Ordering::AcqRel) != mark).then(|| line(on, &t))
    }
}

/// The line for switch `on` and counts `t` (no newline).
pub fn line(on: bool, t: &[u64; KEYS.len()]) -> String {
    let mut s = String::with_capacity(160);
    let _ = write!(s, "{PREFIX} on={}", u8::from(on));
    for (k, v) in KEYS.iter().zip(t) {
        let _ = write!(s, " {k}={v}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_names_every_key_in_order() {
        let r = Route::new();
        for k in [
            VS,
            VS,
            PS,
            CS,
            APPEND_CONSUME,
            ISOLINE_DRAWS,
            HS,
            DS,
            GS,
            99,
        ] {
            r.bump(k);
        }
        assert_eq!(
            line(true, &r.totals()),
            "dxbc-next: v1 on=1 vs=2 ps=1 gs=1 hs=1 ds=1 cs=1 append_consume=1 isoline_draws=1"
        );
        assert_eq!(
            line(false, &Route::new().totals()),
            "dxbc-next: v1 on=0 vs=0 ps=0 gs=0 hs=0 ds=0 cs=0 append_consume=0 isoline_draws=0"
        );
    }

    #[test]
    fn printed_at_the_last_release_and_again_only_after_growth() {
        let r = Route::new();
        r.attach();
        r.attach();
        r.bump(PS);
        assert_eq!(r.detach(true), None, "another executor lives");
        let first = r.detach(true).expect("the last release prints");
        assert!(first.contains(" vs=0 ps=1 gs=0 "), "{first}");
        r.attach();
        assert_eq!(r.detach(true), None, "no count grew");
        r.attach();
        r.bump(CS);
        assert!(
            r.detach(true)
                .expect("grew")
                .contains(" ps=1 gs=0 hs=0 ds=0 cs=1 ")
        );
        assert_eq!(r.detach(true), None, "a detach without an attach");
    }

    #[test]
    fn a_line_of_zeros_prints_once() {
        let r = Route::new();
        r.attach();
        assert!(r.detach(false).is_some());
        r.attach();
        assert!(r.detach(false).is_none());
    }
}
