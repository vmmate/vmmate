//! Opt-in API call trace (`VMMATE_D3D_CALLS=<n>`, n = 1..=9999): the first `n` calls of
//! every D3D11/DXGI method with the calling thread, then per-method call counts each time
//! a method is first seen after a quiet second, written to the D3D log (`log_line`). An
//! app that draws only part of its UI calls no failing method (2026-11-04: Office's
//! hardware renderer drew backgrounds, not labels or icons); what it calls, and in which
//! order, is the next thing to read. Off: one relaxed load per call.
//!
//! Every generated COM method (`generated.rs`, scripts/gen-d3d-impls.py) calls [`hit`]
//! first. Hand-written detail lines (texture descriptions) use [`on`] and [`detail`].

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering::Relaxed};

/// 0: not read yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);
static LIMIT: AtomicU32 = AtomicU32::new(0);

struct Table {
    counts: HashMap<&'static str, u64>,
    /// Calls since the last counts line.
    since: u64,
    last: Option<std::time::Instant>,
}

static TABLE: Mutex<Option<Table>> = Mutex::new(None);

/// The call limit `VMMATE_D3D_CALLS` asks for: a decimal of 1..=9999 digits, else None
/// (off).
pub(crate) fn parse_limit(v: &str) -> Option<u32> {
    if v.is_empty() || v.len() > 4 || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse::<u32>().ok().filter(|n| *n > 0)
}

/// Whether the trace is on (reads the environment once).
#[inline]
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        1 => false,
        2 => true,
        _ => init(),
    }
}

#[cold]
fn init() -> bool {
    let n = std::env::var("VMMATE_D3D_CALLS")
        .ok()
        .and_then(|v| parse_limit(&v));
    if let Some(n) = n {
        LIMIT.store(n, Relaxed);
    }
    STATE.store(if n.is_some() { 2 } else { 1 }, Relaxed);
    n.is_some()
}

/// What one call does to the table: whether to log the call itself, and the counts line
/// to log after it (platform-free, host-tested).
pub(crate) fn record(
    counts: &mut HashMap<&'static str, u64>,
    method: &'static str,
    limit: u32,
) -> (bool, u64) {
    let c = counts.entry(method).or_insert(0);
    *c += 1;
    (*c <= u64::from(limit), *c)
}

/// One counts line, busiest first: `calls: Method=count ...` (at most 60 methods).
pub(crate) fn counts_line(counts: &HashMap<&'static str, u64>) -> String {
    counts_line_of(counts.iter().map(|(m, c)| (*m, *c)))
}

/// [`counts_line`] of any (method, count) list (the D3D9 face's counters, d3d9/com.rs).
pub(crate) fn counts_line_of<'a>(counts: impl IntoIterator<Item = (&'a str, u64)>) -> String {
    let mut v: Vec<_> = counts.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let mut s = String::from("calls:");
    for (m, c) in v.into_iter().take(60) {
        s.push_str(&format!(" {m}={c}"));
    }
    s
}

/// A periodic counts line is due at `now_ms` when the last one was at `last_ms` (both + 1,
/// 0: none yet): the first one at once, then every 2 s.
pub(crate) fn line_due(last_ms: u64, now_ms: u64) -> bool {
    last_ms == 0 || now_ms.saturating_sub(last_ms) >= 2000
}

/// A call of `method` (generated wrappers call it first).
#[inline]
pub(crate) fn hit(method: &'static str) {
    if on() {
        hit_slow(method);
    }
}

#[cold]
fn hit_slow(method: &'static str) {
    let limit = LIMIT.load(Relaxed);
    let (log, n, summary) = {
        let Ok(mut g) = TABLE.lock() else {
            return;
        };
        let t = g.get_or_insert_with(|| Table {
            counts: HashMap::new(),
            since: 0,
            last: None,
        });
        let (log, n) = record(&mut t.counts, method, limit);
        t.since += 1;
        let now = std::time::Instant::now();
        let due = t.last.is_none_or(|l| now.duration_since(l).as_secs() >= 2);
        let summary = (due && t.since > 0).then(|| {
            t.last = Some(now);
            t.since = 0;
            counts_line(&t.counts)
        });
        (log, n, summary)
    };
    // outside the table lock: log_line opens a file
    if log {
        // SAFETY: no arguments.
        let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        super::log_line(&format!("call {tid:04x} {method} #{n}"));
    }
    if let Some(s) = summary {
        super::log_line(&s);
    }
}

/// A detail line (an argument the method name does not show), logged while the trace is on.
pub(crate) fn detail(msg: impl FnOnce() -> String) {
    if on() {
        super::log_line(&msg());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_takes_small_decimals_only() {
        assert_eq!(parse_limit("20"), Some(20));
        assert_eq!(parse_limit("9999"), Some(9999));
        assert_eq!(parse_limit("0"), None);
        assert_eq!(parse_limit(""), None);
        assert_eq!(parse_limit("10000"), None);
        assert_eq!(parse_limit("1x"), None);
        assert_eq!(parse_limit("-1"), None);
    }

    #[test]
    fn calls_past_the_limit_are_counted_not_logged() {
        let mut c = HashMap::new();
        assert_eq!(record(&mut c, "A::x", 2), (true, 1));
        assert_eq!(record(&mut c, "A::x", 2), (true, 2));
        assert_eq!(record(&mut c, "A::x", 2), (false, 3));
        assert_eq!(record(&mut c, "B::y", 2), (true, 1));
        assert_eq!(counts_line(&c), "calls: A::x=3 B::y=1");
    }

    #[test]
    fn counts_lines_of_lists_sort_busiest_first_and_cap_at_60() {
        assert_eq!(
            counts_line_of([("B::y", 2), ("A::x", 2), ("C::z", 9)]),
            "calls: C::z=9 A::x=2 B::y=2"
        );
        assert_eq!(counts_line_of([]), "calls:");
        let names: Vec<String> = (0..70).map(|i| format!("M{i:02}")).collect();
        let line = counts_line_of(names.iter().map(|n| (n.as_str(), 1)));
        assert_eq!(line.matches('=').count(), 60);
    }

    #[test]
    fn periodic_lines_come_first_at_once_then_every_two_seconds() {
        assert!(line_due(0, 1));
        assert!(!line_due(1, 1999));
        assert!(line_due(1, 2001));
        assert!(!line_due(5000, 4000));
    }
}
