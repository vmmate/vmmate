//! OCTANE-JIT 1.1: a write fault holds every owner translator's lock while it drops
//! the page's blocks. Octane's V8 writes next to hot code (lockprof: smc n 4,497, hold 408 ms,
//! ~91 us each, ~4 blocks parked per fault). These tests drive many write faults over pages
//! whose blocks are parked and revived each round ([`Config::jitapp`]), with a background of
//! translated pages that grows the translator's maps, and read lockprof's split of the smc
//! site's hold ([`lockprof::smc_parts`]): the parts must add up to the hold, and the results
//! stay exact. `smc_hold_split` (ignored; `--nocapture`) prints the split at a larger scale.
//! Its own test binary: smc, lockprof and the fault handler are process-wide.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault, lockprof, smc};
use vmmate_x86::{CpuState, Exit};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Per page (offsets): MAIN calls three leaf functions `iters` times, then leaves at EXIT
/// (eax = iters * 6); a data word next to the code.
const MAIN: u64 = 0x000;
const F: u64 = 0x100;
const NF: u64 = 3;
const DATA: u64 = 0xf00;
const EXIT: u64 = 0xff0;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: before any thread of this binary reads the environment (lockprof reads it once;
    // the tests run one at a time under SERIAL).
    unsafe { std::env::set_var("VMMATE_X86_LOCKPROF", "1") };
    assert!(lockprof::on());
    smc::enable();
    fault::install_guest_faults();
    g
}

fn map(len: u64) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn put(at: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

fn branch(op: u8, at: u64, to: u64) -> [u8; 5] {
    let r = (to.wrapping_sub(at + 5) as u32).to_le_bytes();
    [op, r[0], r[1], r[2], r[3]]
}

fn build(p: u64, iters: u32) {
    let mut m = vec![0xb9];
    m.extend_from_slice(&iters.to_le_bytes());
    let l = p + MAIN + 5;
    for i in 0..NF {
        let at = p + MAIN + m.len() as u64;
        m.extend_from_slice(&branch(0xe8, at, p + F + 16 * i));
    }
    m.extend_from_slice(&[0xff, 0xc9]);
    let at = p + MAIN + m.len() as u64;
    m.extend_from_slice(&[0x75, (l.wrapping_sub(at + 2)) as u8]);
    let at = p + MAIN + m.len() as u64;
    m.extend_from_slice(&branch(0xe9, at, p + EXIT));
    put(p + MAIN, &m);
    for i in 0..NF {
        let mut f = vec![0x05];
        f.extend_from_slice(&(i as u32 + 1).to_le_bytes());
        f.push(0xc3);
        put(p + F + 16 * i, &f);
    }
}

fn run(th: &mut JitThread, p: u64) -> u64 {
    let mut stack = [0u64; 64];
    stack[56] = p + EXIT;
    let mut cpu = CpuState::new();
    cpu.rip = p + MAIN;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(p + EXIT));
    cpu.gpr[0]
}

struct Split {
    parts: [u64; lockprof::SP_N],
    faults: u64,
    hold: u64,
    takes: u64,
    parked: u64,
}

/// `hot` pages written and run `rounds` times each (every write parks the page's blocks, every
/// run revives them), next to `cold` pages translated once; the lockprof split over the hot
/// rounds ([`Config::smc_trim`] as `trim`).
fn drive(hot: u64, cold: u64, rounds: u32, trim: bool) -> Split {
    let ps = smc::page_size();
    let base = map(ps * (hot + cold));
    let j: Arc<SharedJit> = SharedJit::new(Config {
        jitapp: true,
        smc_trim: trim,
        ..Config::default()
    });
    let pages: Vec<u64> = (0..hot + cold).map(|k| base + k * ps).collect();
    for &p in &pages {
        build(p, 2);
        j.lock().add_exit(p + EXIT);
    }
    let mut th = JitThread::new(j.clone());
    for &p in &pages {
        assert_eq!(run(&mut th, p), 12);
    }
    // the hot pages written once: their next translations keep what reviving needs
    for &p in &pages[..hot as usize] {
        put(p + DATA, &[1]);
        assert_eq!(run(&mut th, p), 12);
    }
    let (p0, f0, h0, t0) = lockprof::smc_parts();
    let k0 = jit::JITAPP_PARKED.load(Ordering::Relaxed);
    for r in 0..rounds {
        for &p in &pages[..hot as usize] {
            put(p + DATA, &[r as u8 + 2]);
            assert_eq!(run(&mut th, p), 12, "page {p:#x} round {r}");
        }
    }
    let (p1, f1, h1, t1) = lockprof::smc_parts();
    let parked = jit::JITAPP_PARKED.load(Ordering::Relaxed) - k0;
    drop((th, j));
    // SAFETY: our own mapping.
    unsafe { libc::munmap(base as *mut _, (ps * (hot + cold)) as usize) };
    Split {
        parts: std::array::from_fn(|k| p1[k] - p0[k]),
        faults: f1 - f0,
        hold: h1 - h0,
        takes: t1 - t0,
        parked,
    }
}

fn report(s: &Split) -> String {
    let names = [
        "covering", "forget", "unlink", "unindex", "park", "kick", "memos", "protect", "rest",
    ];
    let n = s.faults.max(1) as f64;
    let mut out = format!(
        "{} faults, {:.2} parked each, hold {:.2} us each:",
        s.faults,
        s.parked as f64 / n,
        s.hold as f64 / 1000.0 / n
    );
    for (k, name) in names.iter().enumerate() {
        out += &format!(" {name} {:.2}", s.parts[k] as f64 / 1000.0 / n);
    }
    out
}

/// Every hot write is one smc take of one owner, split into parts that add up to its hold
/// (the hold also counts taking the guard, outside the parts: a small share).
#[test]
fn smc_hold_parts_sum_to_the_hold() {
    let _g = setup();
    let s = drive(16, 64, 20, true);
    eprintln!("{}", report(&s));
    assert_eq!(s.faults, 16 * 20, "one resolved write fault per write");
    assert_eq!(s.takes, s.faults, "one owner locked per fault");
    assert!(s.parked >= s.faults * 4, "blocks parked in each fault");
    let sum: u64 = s.parts.iter().sum();
    assert!(sum <= s.hold, "parts {sum} ns over the hold {} ns", s.hold);
    assert!(
        sum * 10 >= s.hold * 8,
        "parts {sum} ns cover under 80 % of the hold {} ns",
        s.hold
    );
}

/// The split at a scale closer to a JIT guest's (`--ignored --nocapture`).
#[test]
#[ignore]
fn smc_hold_split() {
    let _g = setup();
    for (hot, cold) in [(64, 0), (64, 2048)] {
        for trim in [false, true] {
            let s = drive(hot, cold, 50, trim);
            eprintln!("hot {hot} cold {cold} trim {trim}: {}", report(&s));
        }
    }
}
