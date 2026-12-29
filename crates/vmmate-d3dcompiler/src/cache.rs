//! The persistent compile cache (block DC1, docs/designs/d3dcompiler-rust.md §DC1): ccache's
//! direct mode over D3DCompile's inputs. [`key`] hashes a call's inputs (K1) and its include
//! manifest (K2), [`store`] keeps one checksummed file per result and per manifest, and
//! [`flight`] runs one compile per K1 at a time in a process.
//!
//! Switches: `VMMATE_D3DCOMPILER_CACHE=1` (with `VMMATE_D3DCOMPILER=1`) serves the compile family;
//! `VMMATE_D3DCOMPILER_CACHE_DIR` (default `%LOCALAPPDATA%\vmmate\d3dcompiler`),
//! `VMMATE_D3DCOMPILER_CACHE_MB` (default 256) and `VMMATE_D3DCOMPILER_CACHE_STATS=1` (one
//! `d3dc-cache:` line on stderr at process exit).

pub mod flight;
pub mod fuzz;
pub mod key;
pub mod store;

use std::sync::atomic::{AtomicU64, Ordering};

/// `VMMATE_D3DCOMPILER_CACHE=1` and `VMMATE_D3DCOMPILER=1` (read once per process).
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::enabled() && std::env::var_os("VMMATE_D3DCOMPILER_CACHE").is_some_and(|v| v == "1")
    })
}

/// Process counters (relaxed: a statistic, never a decision).
#[derive(Default)]
pub struct Stats {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub stores: AtomicU64,
    /// Misses the backend failed (never cached).
    pub failed: AtomicU64,
    /// Successful misses not cacheable (an include call a replay could not reproduce, no code).
    pub uncacheable: AtomicU64,
    pub corrupt: AtomicU64,
    pub waits: AtomicU64,
}

pub static STATS: Stats = Stats {
    hits: AtomicU64::new(0),
    misses: AtomicU64::new(0),
    stores: AtomicU64::new(0),
    failed: AtomicU64::new(0),
    uncacheable: AtomicU64::new(0),
    corrupt: AtomicU64::new(0),
    waits: AtomicU64::new(0),
};

impl Stats {
    pub fn bump(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// With `VMMATE_D3DCOMPILER_CACHE_STATS=1`, writes the counters line to stderr after each
    /// served call (the last line is the total). Never at DLL detach: that runs under the loader
    /// lock, after ExitProcess killed threads that may hold the stderr or heap lock.
    pub fn report() {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ON.get_or_init(|| {
            std::env::var_os("VMMATE_D3DCOMPILER_CACHE_STATS").is_some_and(|v| v == "1")
        }) {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{}", STATS.line());
        }
    }

    #[must_use]
    pub fn line(&self) -> String {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        format!(
            "d3dc-cache: hits={} misses={} stores={} failed={} uncacheable={} corrupt={} waits={}",
            g(&self.hits),
            g(&self.misses),
            g(&self.stores),
            g(&self.failed),
            g(&self.uncacheable),
            g(&self.corrupt),
            g(&self.waits)
        )
    }
}
