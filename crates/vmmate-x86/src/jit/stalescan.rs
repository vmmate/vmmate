//! `VMMATE_X86_STALE_SCAN=<ms>` (diagnostic): does a flooding Signal run stale
//! translations at all? Every published tier-1 block's guest bytes are kept when it is published
//! (a translation's hashed runs, a persistent-cache block's byte runs); a background thread takes
//! the translation lock every `<ms>` and compares each live block's bytes with memory. A block
//! whose bytes changed while it stayed live is stale: the first [`LOG_MAX`] are logged once each
//! with `smc::audit` of the first changed byte's page, the thread that translated it and the
//! threads whose last dispatch was inside it. The check costs no guest instruction: the lock is
//! held for one rehash pass per period (its longest pass is in STATS). Tier-2 regions are not
//! kept (tier 2 is off by default).

use super::{Jit, SharedJit, smc, xcopy};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Stale blocks logged (the first of the process; every one is counted).
const LOG_MAX: u64 = 64;

/// Scans done, distinct stale blocks found, the longest scan (µs), blocks compared.
pub static SCANS: AtomicU64 = AtomicU64::new(0);
pub static FOUND: AtomicU64 = AtomicU64::new(0);
/// Of [`FOUND`]: those of the current cache (a live block whose bytes changed: no drop came),
/// logged on a budget of their own ([`LOG_MAX`]) so that retired caches' cannot use it up.
pub static FOUND_CURRENT: AtomicU64 = AtomicU64::new(0);
pub static MAX_US: AtomicU64 = AtomicU64::new(0);
pub static COMPARED: AtomicU64 = AtomicU64::new(0);
/// Code caches replaced (full) as of the last scan ([`Jit::cache_use`]).
pub static REPLACED: AtomicU64 = AtomicU64::new(0);
/// How guest threads ran retired code (a cache replaced since): entered from the run loop's
/// lock-free path through a table entry holding a retired host address ([`entered`]); left at
/// a retired link slot after an entry at a current block, so reached through the return ring
/// ([`exited`]); left at a retired link slot after an entry made before the replacement
/// (still running since then).
pub static RETIRED_TABLE: AtomicU64 = AtomicU64::new(0);
pub static RETIRED_RING: AtomicU64 = AtomicU64::new(0);
pub static RETIRED_HELD: AtomicU64 = AtomicU64::new(0);
/// Lines logged for them (the first [`LOG_MAX`] of the process).
static RETIRED_LOGGED: AtomicU64 = AtomicU64::new(0);

/// Guest faults in generated code with no guest instruction found at the faulting pc
/// (`Jit::insn_at`: not a live block, nor a dropped block of the current or the last
/// retired cache), so reported at the thread's last entry rip; counted whatever the switches,
/// the first [`NO_RIP_KEPT`] kept as (pc, exit code, in the current cache) for the scan thread to
/// log (the fault handler only stores).
pub static NO_RIP: AtomicU64 = AtomicU64::new(0);
/// Those whose pc is outside the current cache (a cache retired two or more replacements ago).
pub static NO_RIP_RETIRED: AtomicU64 = AtomicU64::new(0);
const NO_RIP_KEPT: usize = 32;
static NO_RIP_PC: [AtomicU64; NO_RIP_KEPT] = [const { AtomicU64::new(0) }; NO_RIP_KEPT];
static NO_RIP_CODE: [AtomicU64; NO_RIP_KEPT] = [const { AtomicU64::new(0) }; NO_RIP_KEPT];
static NO_RIP_LOGGED: AtomicUsize = AtomicUsize::new(0);

/// The fault handler found no guest instruction at `pc` (async-signal-safe: atomics only).
pub(crate) fn note_no_rip(pc: u64, code: u64, current: bool) {
    if !current {
        NO_RIP_RETIRED.fetch_add(1, Relaxed);
    }
    let i = NO_RIP.fetch_add(1, Relaxed) as usize;
    if i < NO_RIP_KEPT {
        NO_RIP_CODE[i].store(code << 1 | current as u64, Relaxed);
        NO_RIP_PC[i].store(pc, std::sync::atomic::Ordering::Release);
    }
}

/// Log the kept no-rip faults not logged yet (scan thread and STATS).
pub fn log_no_rip() {
    let n = (NO_RIP.load(Relaxed) as usize).min(NO_RIP_KEPT);
    let mut k = NO_RIP_LOGGED.load(Relaxed);
    while k < n {
        let pc = NO_RIP_PC[k].load(std::sync::atomic::Ordering::Acquire);
        if pc == 0 {
            break;
        }
        let c = NO_RIP_CODE[k].load(Relaxed);
        eprintln!(
            "vmmate-x86: stale scan: guest fault with no guest rip: pc {pc:#x} code {:#x} {} (reported at the last entry rip)",
            c >> 1,
            if c & 1 != 0 {
                "in the current cache"
            } else {
                "in an older retired cache"
            }
        );
        k += 1;
    }
    NO_RIP_LOGGED.store(k, Relaxed);
}

/// Is `a` generated code of a cache other than the live ones (as of the last unlock: the
/// current one and the older units, Config::cache_units)?
fn in_retired(shared: &SharedJit, a: usize) -> bool {
    shared.cache_now[0].0.load(Relaxed) != 0
        && !shared.cache_now.iter().any(|(b, n)| {
            let b = b.load(Relaxed);
            b != 0 && (b..b + n.load(Relaxed)).contains(&a)
        })
        && super::cache::contains(a as u64)
}

fn log_retired(how: &str, rip: u64, host: usize, at: usize) {
    if RETIRED_LOGGED.fetch_add(1, Relaxed) < LOG_MAX {
        eprintln!(
            "vmmate-x86: stale scan: retired code {how}: rip {rip:#x} entry host {host:#x} at {at:#x} thread {:#x}",
            super::host::thread_port()
        );
    }
}

/// The run loop's lock-free path is entering `host` for `rip`: counts and logs an entry into a
/// retired cache; returns whether it was one.
pub(crate) fn entered(shared: &SharedJit, rip: u64, host: usize) -> bool {
    let r = in_retired(shared, host);
    if r {
        RETIRED_TABLE.fetch_add(1, Relaxed);
        log_retired("entered from the table", rip, host, host);
    }
    r
}

/// Generated code entered at `host` returned `r` (now at `rip`): a link exit from a retired
/// cache is counted by how the thread got there.
pub(crate) fn exited(shared: &SharedJit, host: usize, via_table: bool, r: u64, rip: u64) {
    if r & 3 != super::EXIT_LINK || via_table {
        return;
    }
    let slot = (r & !3) as usize;
    if !in_retired(shared, slot) {
        return;
    }
    if in_retired(shared, host) {
        RETIRED_HELD.fetch_add(1, Relaxed);
        log_retired(
            "left, running since before the replacement",
            rip,
            host,
            slot,
        );
    } else {
        RETIRED_RING.fetch_add(1, Relaxed);
        log_retired(
            "left after an entry at a current block (the ring or an inline table probe)",
            rip,
            host,
            slot,
        );
    }
}

/// Each guest thread's last dispatch: (thread port, guest rip); a slot per [`super::JitThread`]
/// while the scan is on.
const THREADS: usize = 512;
static PORT: [AtomicU32; THREADS] = [const { AtomicU32::new(0) }; THREADS];
static LAST: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A slot for the calling guest thread (None when they ran out).
pub(crate) fn claim() -> Option<usize> {
    let i = NEXT.fetch_add(1, Relaxed);
    (i < THREADS).then(|| {
        PORT[i].store(super::host::thread_port(), Relaxed);
        i
    })
}

/// The run loop is about to dispatch `rip` (one relaxed store; never generated code).
pub(crate) fn dispatched(slot: usize, rip: u64) {
    LAST[slot].store(rip, Relaxed);
}

/// What a live block was made from.
pub(crate) struct Entry {
    lo: u64,
    end: u64,
    port: u32,
    /// The bytes no longer hashed as translated when it was published.
    born_stale: bool,
    runs: Vec<(u64, Box<[u8]>)>,
}

/// The kept bytes of every live block (`Jit::stale_book`) by (guest, host) address, and the
/// stale ones already reported. A block of a retired cache ([`Jit::replace_cache`]) stays: no
/// drop finds it, so a thread still chained through its links (or one that re-entered it before
/// the table was cleared) runs it whatever its guest bytes become.
#[derive(Default)]
pub(crate) struct Book {
    entries: HashMap<(u64, usize), Entry>,
    reported: HashSet<(u64, usize)>,
}

impl Book {
    /// Block `rip` at `host` was published from the bytes of `runs` (read now; `born_stale`:
    /// they already differ from what was translated).
    pub(crate) fn record(
        &mut self,
        rip: u64,
        host: usize,
        span: (u64, u64),
        runs: &[(u64, usize)],
        born_stale: bool,
    ) {
        let runs = runs
            .iter()
            .filter_map(|&(a, n)| {
                let mut b = vec![0u8; n];
                xcopy::copy(&mut b, a).then(|| (a, b.into_boxed_slice()))
            })
            .collect();
        let port = super::host::thread_port();
        self.entries.insert(
            (rip, host),
            Entry {
                lo: span.0,
                end: span.1,
                port,
                born_stale,
                runs,
            },
        );
    }
}

/// A stale block found by a pass: its first changed address and what its [`Entry`] says.
struct Found {
    rip: u64,
    at: u64,
    lo: u64,
    end: u64,
    port: u32,
    born: bool,
    retired: bool,
}

impl Jit {
    /// One pass (lock held): the live blocks, and those of retired caches, whose bytes changed
    /// and are not reported yet. A dropped block of the current cache is forgotten (its links
    /// were undone).
    fn stale_pass(&mut self) -> Vec<Found> {
        let live: HashMap<u64, usize> = self.blocks.iter().map(|(&r, b)| (r, b.host)).collect();
        let cur = self.cache.base..self.cache.base + self.cache.size;
        REPLACED.store(self.cache_use().1 as u64, Relaxed);
        let book = &mut self.stale_book;
        book.entries
            .retain(|(r, h), _| live.get(r) == Some(h) || !cur.contains(h));
        let mut out = Vec::new();
        let mut c = Vec::new();
        for (&(rip, host), e) in &book.entries {
            COMPARED.fetch_add(1, Relaxed);
            let changed = e.born_stale.then_some(e.lo).or_else(|| {
                e.runs.iter().find_map(|(a, b)| {
                    c.resize(b.len(), 0);
                    let c = &mut c[..];
                    if !xcopy::copy(c, *a) {
                        return Some(*a);
                    }
                    c.iter()
                        .zip(b.iter())
                        .position(|(x, y)| x != y)
                        .map(|k| a + k as u64)
                })
            });
            if let Some(at) = changed
                && book.reported.insert((rip, host))
            {
                out.push(Found {
                    rip,
                    at,
                    lo: e.lo,
                    end: e.end,
                    port: e.port,
                    born: e.born_stale,
                    retired: !cur.contains(&host),
                });
            }
        }
        out
    }
}

/// One scan of `shared`: counts the stale blocks not reported yet and returns the lines it
/// logged (the first [`LOG_MAX`] of the process).
pub fn scan(shared: &SharedJit) -> Vec<String> {
    let t0 = std::time::Instant::now();
    let stale = shared.lock().stale_pass();
    MAX_US.fetch_max(t0.elapsed().as_micros() as u64, Relaxed);
    SCANS.fetch_add(1, Relaxed);
    let mut lines = Vec::new();
    for Found {
        rip,
        at,
        lo,
        end,
        port,
        born,
        retired,
    } in stale
    {
        let n = if retired {
            FOUND.fetch_add(1, Relaxed) - FOUND_CURRENT.load(Relaxed)
        } else {
            FOUND.fetch_add(1, Relaxed);
            FOUND_CURRENT.fetch_add(1, Relaxed)
        };
        if n >= LOG_MAX {
            continue;
        }
        let near: Vec<String> = (0..NEXT.load(Relaxed).min(THREADS))
            .filter(|&i| (lo..end.max(lo + 1)).contains(&LAST[i].load(Relaxed)))
            .map(|i| format!("{:#x}", PORT[i].load(Relaxed)))
            .collect();
        let line = format!(
            "vmmate-x86: stale scan: block {rip:#x} [{lo:#x}, {end:#x}) changed at {at:#x}{}{}, translated by thread {port:#x}, last dispatched by [{}]: {}{}",
            if born {
                " (already when published)"
            } else {
                ""
            },
            if retired { " in a retired cache" } else { "" },
            near.join(" "),
            smc::audit(at),
            if smc::why_on() && !smc::tracked(at) {
                format!("; {}", smc::why(at))
            } else {
                String::new()
            }
        );
        eprintln!("{line}");
        lines.push(line);
    }
    lines
}

/// Start the scan thread for `shared`: a [`scan`] every `every_ms` (at least 10).
pub fn start(shared: std::sync::Arc<SharedJit>, every_ms: u64) {
    let every = std::time::Duration::from_millis(every_ms.max(10));
    let _ = std::thread::Builder::new()
        .name("vmm-stale-scan".into())
        .spawn(move || {
            loop {
                std::thread::sleep(every);
                scan(&shared);
                log_no_rip();
            }
        });
}
