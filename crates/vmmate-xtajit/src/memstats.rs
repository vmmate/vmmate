//! Diagnostic build only (cargo feature `memstats`, never in an engine build): a global
//! allocator that counts the emulator library's own heap (live bytes and blocks, peak, by size
//! band), printed to stderr every `VMMATE_X86_MEMSTATS` ms (footprint lane).
//! The library is a cdylib, so this counts exactly its Rust allocations.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

pub struct Counting;

pub static LIVE: AtomicUsize = AtomicUsize::new(0);
pub static PEAK: AtomicUsize = AtomicUsize::new(0);
pub static BLOCKS: AtomicUsize = AtomicUsize::new(0);
pub static TOTAL: AtomicU64 = AtomicU64::new(0);
/// live bytes by size band: <=256, <=4K, <=64K, <=1M, larger
pub static BAND: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];

fn band(n: usize) -> usize {
    match n {
        0..=256 => 0,
        257..=4096 => 1,
        4097..=65536 => 2,
        65537..=1048576 => 3,
        _ => 4,
    }
}

fn add(n: usize) {
    let l = LIVE.fetch_add(n, Relaxed) + n;
    PEAK.fetch_max(l, Relaxed);
    BLOCKS.fetch_add(1, Relaxed);
    TOTAL.fetch_add(n as u64, Relaxed);
    BAND[band(n)].fetch_add(n, Relaxed);
}

fn sub(n: usize) {
    LIVE.fetch_sub(n, Relaxed);
    BLOCKS.fetch_sub(1, Relaxed);
    BAND[band(n)].fetch_sub(n, Relaxed);
}

// SAFETY: forwards to System with the same layouts; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: caller's contract.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            add(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // SAFETY: caller's contract.
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            add(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        sub(l.size());
        // SAFETY: caller's contract.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // SAFETY: caller's contract.
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            sub(l.size());
            add(n);
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Start the reporter thread once (`VMMATE_X86_MEMSTATS=<every ms>`).
pub fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(every) = std::env::var("VMMATE_X86_MEMSTATS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("x86-memstats".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(every.max(100)));
                    let b: Vec<usize> = BAND.iter().map(|a| a.load(Relaxed) >> 10).collect();
                    eprintln!(
                        "x86-memstats pid {}: live {} KiB in {} blocks, peak {} KiB, allocated in all {} KiB; live by band (<=256, <=4K, <=64K, <=1M, more) {:?} KiB",
                        std::process::id(),
                        LIVE.load(Relaxed) >> 10,
                        BLOCKS.load(Relaxed),
                        PEAK.load(Relaxed) >> 10,
                        TOTAL.load(Relaxed) >> 10,
                        b
                    );
                }
            });
    });
}
