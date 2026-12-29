//! Translation cost per guest MB over a real x64 PE's code (XPERF third branch:
//! Wukong's code caches fill with code it never ran before, so compile time per MB is the
//! lever). Maps the image's executable sections at their RVAs, sweeps a sample of its .pdata
//! functions block by block through the engine's translator configuration
//! (`vmmate_xtajit::x64_config`, so `VMMATE_X86_*` switches apply; units only at hot
//! entries, as the engine sets them), and prints ns per
//! block, per guest instruction and per guest MB, plus the compile phases
//! (`VMMATE_X86_LOCKPROF=1` is set here).
//!
//!   cargo run --release -p vmmate-xtajit --example xlatecost -- <file.exe> [guest MB, default 32]
//!
//! Translation only: no guest code runs. Jump threading is off (`thread_jumps`) so each block's
//! guest span is contiguous and the sweep can step from one block's end to the next.
//! `XLATECOST_ENGINE=1` keeps jump threading and the timing-free path (no LOCKPROF): the
//! engine's real cost per instruction, with guest bytes approximate (a threaded block's span).
//! Allocations during the sweep are counted (calls per block, by size class): a figure that
//! does not move with host load, unlike the times.

use std::alloc::{GlobalAlloc, Layout, System};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use vmmate_x86::jit::{SharedJit, block_host_len_now, block_span_now, compile_now};

static COUNTING: AtomicBool = AtomicBool::new(false);
/// allocations by size class (2^k bytes and up, k < 16; the last class is 64 KiB and up)
static ALLOCS: [AtomicU64; 17] = [const { AtomicU64::new(0) }; 17];
static REALLOCS: AtomicU64 = AtomicU64::new(0);
/// `XLATECOST_ALLOC_SITES=1`: every [`SITE_EVERY`]th allocation's first VMMate frames
static SITES_ON: AtomicBool = AtomicBool::new(false);
static TICK: AtomicU64 = AtomicU64::new(0);
const SITE_EVERY: u64 = 997;
static SITES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

thread_local! {
    static INSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The first three frames in vmmate-x86's sources (function and file:line; the build needs
/// line tables: `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`).
fn site(bt: &str) -> String {
    let lines: Vec<&str> = bt.lines().map(str::trim).collect();
    let mut found = Vec::new();
    for (k, l) in lines.iter().enumerate() {
        let Some(at) = l
            .strip_prefix("at ")
            .and_then(|a| a.split_once("vmmate-x86/src/"))
        else {
            continue;
        };
        let name = lines[k.saturating_sub(1)]
            .split_once(": ")
            .map_or("?", |p| p.1);
        let name = name.split('<').next().unwrap_or(name);
        found.push(format!("{name} {}", at.1));
        if found.len() == 3 {
            break;
        }
    }
    found.join(" <- ")
}

struct Counting;

// SAFETY: forwards every call to System unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if COUNTING.load(Relaxed) {
            let k = (usize::BITS - l.size().leading_zeros()).min(16) as usize;
            ALLOCS[k].fetch_add(1, Relaxed);
            if SITES_ON.load(Relaxed)
                && TICK.fetch_add(1, Relaxed).is_multiple_of(SITE_EVERY)
                && !INSIDE.get()
            {
                INSIDE.set(true);
                let bt = std::backtrace::Backtrace::force_capture().to_string();
                let mut s = site(&bt);
                if s.is_empty() {
                    s = "(outside vmmate-x86)".into();
                }
                SITES.lock().unwrap_or_else(|e| e.into_inner()).push(s);
                INSIDE.set(false);
            }
        }
        // SAFETY: the caller's layout.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: allocated by System with this layout.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if COUNTING.load(Relaxed) {
            REALLOCS.fetch_add(1, Relaxed);
        }
        // SAFETY: allocated by System with this layout.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn u16_at(b: &[u8], o: usize) -> usize {
    u16::from_le_bytes([b[o], b[o + 1]]) as usize
}

fn u32_at(b: &[u8], o: usize) -> usize {
    u32::from_le_bytes(b[o..o + 4].try_into().expect("4 bytes")) as usize
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("usage: xlatecost <file.exe> [guest MB]");
    let want = args
        .get(2)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(32)
        << 20;
    let engine = std::env::var("XLATECOST_ENGINE").as_deref() == Ok("1");
    if !engine {
        // SAFETY: set before any thread reads the environment (lockprof caches it at first use).
        unsafe { std::env::set_var("VMMATE_X86_LOCKPROF", "1") };
    }
    let f = std::fs::File::open(path).expect("open");
    let mut h = vec![0u8; 4096];
    f.read_exact_at(&mut h, 0).expect("headers");
    let pe = u32_at(&h, 0x3c);
    assert_eq!(&h[pe..pe + 4], b"PE\0\0");
    let (nsec, optsize) = (u16_at(&h, pe + 6), u16_at(&h, pe + 20));
    let opt = pe + 24;
    assert_eq!(u16_at(&h, opt), 0x20b, "PE32+ only");
    let image = u32_at(&h, opt + 56);
    let (exc_rva, exc_len) = (u32_at(&h, opt + 112 + 24), u32_at(&h, opt + 112 + 28));
    // SAFETY: a fresh private mapping of the image's size.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            image,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(base, libc::MAP_FAILED);
    let base = base as usize;
    let mut code = Vec::new();
    for k in 0..nsec {
        let s = opt + optsize + 40 * k;
        let (vs, va, raw, at, ch) = (
            u32_at(&h, s + 8),
            u32_at(&h, s + 12),
            u32_at(&h, s + 16),
            u32_at(&h, s + 20),
            u32_at(&h, s + 36),
        );
        let n = raw.min(vs).min(image.saturating_sub(va));
        let exec = ch & 0x2000_0000 != 0;
        let exc = (va..va + vs).contains(&exc_rva);
        if n == 0 || !(exec || exc) {
            continue;
        }
        // SAFETY: inside the image mapping (n is clamped to it).
        let dst = unsafe { std::slice::from_raw_parts_mut((base + va) as *mut u8, n) };
        f.read_exact_at(dst, at as u64).expect("section");
        if exec {
            code.push((va, va + vs));
        }
    }
    let rf = |k: usize| {
        let p = base + exc_rva + 12 * k;
        // SAFETY: inside the exception directory just read.
        let w = |o: usize| unsafe { std::ptr::read_unaligned((p + o) as *const u32) } as usize;
        (w(0), w(4))
    };
    let mut funcs: Vec<(usize, usize)> = (0..exc_len / 12)
        .map(rf)
        .filter(|&(b, e)| e > b && code.iter().any(|&(lo, hi)| b >= lo && e <= hi))
        .collect();
    funcs.sort_unstable();
    funcs.dedup_by_key(|f| f.0);
    let total: usize = funcs.iter().map(|f| f.1 - f.0).sum();
    let step = (total / want.max(1)).max(1);
    eprintln!(
        "xlatecost: {} functions in {} MB of code sections, {} MB of function bytes; every {step}th",
        funcs.len(),
        code.iter().map(|c| c.1 - c.0).sum::<usize>() >> 20,
        total >> 20
    );
    let mut cfg = vmmate_xtajit::x64_config();
    if cfg.tso == vmmate_x86::jit::Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        cfg.tso = vmmate_x86::jit::Tso::Rcpc;
    }
    vmmate_xtajit::nan_hw_env(&mut cfg);
    cfg.thread_jumps &= engine;
    cfg.xlate_pool = std::env::var("VMMATE_X86_XLATE_POOL").as_deref() != Ok("0");
    cfg.xlate_jcc = std::env::var("VMMATE_X86_XLATE_JCC").as_deref() != Ok("0");
    // XLATECOST_COMPARE_JCC=1: every block translated again with Config::xlate_jcc flipped,
    // its host length compared
    let other = (std::env::var("XLATECOST_COMPARE_JCC").as_deref() == Ok("1")).then(|| {
        let mut c = cfg;
        c.xlate_jcc = !c.xlate_jcc;
        let o = SharedJit::new(c);
        o.lock().set_unit_hot(true);
        o
    });
    let (mut same, mut differ, mut delta) = (0u64, 0u64, 0i64);
    let j = SharedJit::new(cfg);
    j.lock().set_unit_hot(true);
    let (mut nf, mut nb, mut bytes, mut fails) = (0u64, 0u64, 0u64, 0u64);
    SITES_ON.store(
        std::env::var("XLATECOST_ALLOC_SITES").as_deref() == Ok("1"),
        Relaxed,
    );
    COUNTING.store(true, Relaxed);
    let t0 = std::time::Instant::now();
    for &(b, e) in funcs.iter().step_by(step) {
        nf += 1;
        let (mut rip, end) = ((base + b) as u64, (base + e) as u64);
        for _ in 0..256 {
            let mut g = j.lock();
            if !compile_now(&mut g, rip) {
                fails += 1;
                break;
            }
            nb += 1;
            if let Some(o) = &other {
                let mut og = o.lock();
                if compile_now(&mut og, rip) {
                    let (a, b) = (block_host_len_now(&g, rip), block_host_len_now(&og, rip));
                    if a == b {
                        same += 1;
                    } else {
                        differ += 1;
                        delta += b.unwrap_or(0) as i64 - a.unwrap_or(0) as i64;
                    }
                }
            }
            let Some((lo, hi)) = block_span_now(&g, rip) else {
                break;
            };
            if hi <= rip || hi - lo > 1 << 16 {
                break;
            }
            bytes += hi - lo;
            if hi >= end {
                break;
            }
            rip = hi;
        }
    }
    let wall = t0.elapsed().as_nanos() as u64;
    COUNTING.store(false, Relaxed);
    let st = j.lock().stats();
    let per = |n: u64| wall.checked_div(n).unwrap_or(0);
    println!(
        "xlatecost: functions {nf} blocks {nb} (failed {fails}) guest-insts {} guest {:.1} MB host {:.1} MB ({:.2} host bytes per guest byte) | wall {} ms, compile {} ms | {} ns/block {} ns/inst {:.0} ms per guest MB ({:.1} guest MB/s)",
        st.guest_insts,
        bytes as f64 / (1 << 20) as f64,
        st.host_bytes as f64 / (1 << 20) as f64,
        st.host_bytes as f64 / bytes.max(1) as f64,
        wall / 1_000_000,
        st.compile_ns / 1_000_000,
        per(nb),
        per(st.guest_insts),
        wall as f64 / 1e6 / (bytes as f64 / (1 << 20) as f64),
        (bytes as f64 / (1 << 20) as f64) / (wall as f64 / 1e9),
    );
    println!(
        "xlatecost: statemap retranslations: eager {} in {} blocks, off {}",
        vmmate_x86::jit::STATEMAP_EAGER.load(Relaxed),
        vmmate_x86::jit::STATEMAP_EAGER_BLOCKS.load(Relaxed),
        vmmate_x86::jit::STATEMAP_RETRIES.load(Relaxed)
    );
    let classes: Vec<u64> = ALLOCS.iter().map(|a| a.load(Relaxed)).collect();
    let n: u64 = classes.iter().sum();
    let x100 = |v: u64| (v * 100).checked_div(nb).unwrap_or(0);
    println!(
        "xlatecost: allocations {n} ({}.{:02} per block), reallocs {} ({}.{:02} per block); per 100 blocks by size bit length 0..16: {:?}",
        x100(n) / 100,
        x100(n) % 100,
        REALLOCS.load(Relaxed),
        x100(REALLOCS.load(Relaxed)) / 100,
        x100(REALLOCS.load(Relaxed)) % 100,
        classes.iter().map(|&v| x100(v)).collect::<Vec<_>>()
    );
    if other.is_some() {
        println!(
            "xlatecost: xlate_jcc flipped: {same} blocks the same host length, {differ} differ ({delta:+} bytes in the flipped one)"
        );
    }
    let mut sites: Vec<String> =
        std::mem::take(&mut *SITES.lock().unwrap_or_else(|e| e.into_inner()));
    if !sites.is_empty() {
        sites.sort_unstable();
        let mut runs: Vec<(usize, &str)> = sites
            .chunk_by(|a, b| a == b)
            .map(|c| (c.len(), c[0].as_str()))
            .collect();
        runs.sort_unstable_by(|a, b| b.cmp(a));
        println!(
            "xlatecost: allocation sites, {} samples (1 in {SITE_EVERY}), per 100 blocks:",
            sites.len()
        );
        for (n, s) in runs.iter().take(30) {
            println!(
                "  {:>6} {s}",
                (*n as u64 * SITE_EVERY * 100).checked_div(nb).unwrap_or(0)
            );
        }
    }
    let seen = std::mem::take(
        &mut *vmmate_x86::jit::EAGER_SEEN
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let mut ops: Vec<String> = seen.iter().map(|&a| opcode(a)).collect();
    ops.sort_unstable();
    let mut runs: Vec<(usize, &str)> = ops
        .chunk_by(|a, b| a == b)
        .map(|c| (c.len(), c[0].as_str()))
        .collect();
    runs.sort_unstable_by(|a, b| b.cmp(a));
    println!("xlatecost: eager instructions by opcode ({}):", seen.len());
    for (n, s) in runs.iter().take(25) {
        println!("  {n:>7} {s}");
    }
    println!("{}", vmmate_x86::jit::lockprof::line());
}

/// The opcode at guest `a` (a host address here): legacy prefixes and REX skipped, the map
/// (0f, 0f38, 0f3a, VEX), and the ModRM reg field for group opcodes.
fn opcode(a: u64) -> String {
    // SAFETY: inside the mapped image (a translated instruction's address).
    let b = |k: u64| unsafe { std::ptr::read((a + k) as *const u8) };
    let mut k = 0;
    let mut pre = String::new();
    while matches!(
        b(k),
        0x66 | 0x67 | 0xf0 | 0xf2 | 0xf3 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65
    ) {
        pre += &format!("{:02x} ", b(k));
        k += 1;
    }
    if (0x40..0x50).contains(&b(k)) {
        k += 1;
    }
    let op = b(k);
    let s = match op {
        0x0f => match b(k + 1) {
            0x38 | 0x3a => format!("0f {:02x} {:02x}", b(k + 1), b(k + 2)),
            o => format!("0f {o:02x}"),
        },
        0xc5 => format!("vex2 {:02x}", b(k + 2)),
        0xc4 => format!("vex3 m{} {:02x}", b(k + 1) & 0x1f, b(k + 3)),
        0x80..=0x83 | 0xc0 | 0xc1 | 0xd0..=0xd3 | 0xf6 | 0xf7 | 0xfe | 0xff => {
            format!("{op:02x} /{}", (b(k + 1) >> 3) & 7)
        }
        o => format!("{o:02x}"),
    };
    format!("{pre}{s}")
}
