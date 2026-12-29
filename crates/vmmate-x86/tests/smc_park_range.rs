//! OCTANE-JIT 1.2 (`Config::park_range`): under `Config::jitapp`, a flush (a free, a protection
//! change, an instruction-cache flush) forgets only the parked blocks with a host page in its
//! range; before, every parked block once the range met their span. Four host pages: A's code
//! (a loop calling three functions) on the first, nothing on the second, and on the third a
//! function whose block runs into the fourth. Each test parks every block with a write fault,
//! flushes a range, and checks what is forgotten, what comes back without a translation, and
//! that every result is the code's. Its own test binary: smc and the fault handler are
//! process-wide.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, coverage, fault, smc};
use vmmate_x86::{CpuState, Exit};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const MAIN: u64 = 0x000;
const F: u64 = 0x100;
const NF: u64 = 3;
const DATA: u64 = 0xf00;
const EXIT: u64 = 0xff0;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    g
}

/// `VMMATE_X86_LEVERS_FORCE` with park_range: its off arm runs with it on.
fn forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "park_range"))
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

/// The four pages, A's code and the straddling function (`mov eax, 42; ret`, 4 bytes before
/// the fourth page).
struct Pages {
    base: u64,
    ps: u64,
}

impl Pages {
    fn new() -> Self {
        let ps = smc::page_size();
        // SAFETY: a fresh anonymous mapping of our own.
        let m = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4 * ps as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(m, libc::MAP_FAILED);
        let (base, a) = (m as u64, m as u64);
        let mut code = vec![0xb9, 2, 0, 0, 0];
        let l = a + MAIN + 5;
        for i in 0..NF {
            let at = a + MAIN + code.len() as u64;
            code.extend_from_slice(&branch(0xe8, at, a + F + 16 * i));
        }
        code.extend_from_slice(&[0xff, 0xc9]);
        let at = a + MAIN + code.len() as u64;
        code.extend_from_slice(&[0x75, (l.wrapping_sub(at + 2)) as u8]);
        let at = a + MAIN + code.len() as u64;
        code.extend_from_slice(&branch(0xe9, at, a + EXIT));
        put(a + MAIN, &code);
        for i in 0..NF {
            put(a + F + 16 * i, &[0x05, i as u8 + 1, 0, 0, 0, 0xc3]);
        }
        let p = Pages { base, ps };
        put(p.straddle(), &[0xb8, 42, 0, 0, 0, 0xc3]);
        p
    }

    fn page(&self, k: u64) -> u64 {
        self.base + k * self.ps
    }

    fn straddle(&self) -> u64 {
        self.page(3) - 4
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: our own mapping.
        unsafe { libc::munmap(self.base as *mut _, 4 * self.ps as usize) };
    }
}

fn run(th: &mut JitThread, p: &Pages, rip: u64) -> u64 {
    let exit = p.page(0) + EXIT;
    let mut stack = [0u64; 64];
    stack[56] = exit;
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    cpu.gpr[0]
}

fn counts() -> [u64; 4] {
    [
        coverage::TRANSLATED_BLOCKS.load(Ordering::Relaxed),
        jit::JITAPP_PARKED.load(Ordering::Relaxed),
        jit::JITAPP_REVIVED.load(Ordering::Relaxed),
        jit::JITAPP_FORGOTTEN.load(Ordering::Relaxed),
    ]
}

fn delta(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    std::array::from_fn(|k| b[k] - a[k])
}

fn both(th: &mut JitThread, p: &Pages) {
    assert_eq!(run(th, p, p.page(0) + MAIN), 12);
    assert_eq!(run(th, p, p.straddle()), 42);
}

/// A translator with every block of A and the straddling one parked (each page written once
/// before its blocks' last translation, so they keep what reviving needs, then written again).
fn parked(p: &Pages, range: bool) -> (Arc<SharedJit>, JitThread, u64) {
    let j = SharedJit::new(Config {
        jitapp: true,
        park_range: range,
        ..Config::default()
    });
    j.lock().add_exit(p.page(0) + EXIT);
    let mut th = JitThread::new(j.clone());
    both(&mut th, p);
    put(p.page(0) + DATA, &[1]);
    put(p.page(2) + DATA, &[1]);
    both(&mut th, p);
    let c0 = counts();
    put(p.page(0) + DATA, &[2]);
    put(p.page(2) + DATA, &[2]);
    let parked = delta(c0, counts())[1];
    assert!(
        parked >= 5,
        "A's blocks and the straddling one parked: {parked}"
    );
    (j, th, parked)
}

/// A flush of the empty page between them, and of the last byte before the straddling block's
/// first page, forgets nothing with the switch on: everything comes back untranslated. With it
/// off, the flush meets the parked span and forgets them all.
#[test]
fn a_flush_outside_every_parked_block_keeps_them() {
    let _g = setup();
    for range in [false, true] {
        let p = Pages::new();
        let (j, mut th, parked) = parked(&p, range);
        let c0 = counts();
        j.lock().invalidate(p.page(1), p.ps);
        j.lock().invalidate(p.page(2) - 1, 1);
        both(&mut th, &p);
        let d = delta(c0, counts());
        if range || forced() {
            assert_eq!(d[3], 0, "nothing forgotten: {d:?}");
            assert_eq!(d[0], 0, "nothing translated again: {d:?}");
            assert_eq!(d[2], parked, "every parked block revived: {d:?}");
        } else {
            assert_eq!(d[3], parked, "all forgotten with the switch off: {d:?}");
            assert!(d[0] >= parked, "translated again: {d:?}");
        }
        drop((th, j));
    }
}

/// A flush of either page of the straddling block (the first byte of each) forgets it alone:
/// A's blocks come back untranslated, the straddling one is translated again.
#[test]
fn a_flush_of_either_page_forgets_only_the_block_on_it() {
    let _g = setup();
    for k in [2, 3] {
        let p = Pages::new();
        let (j, mut th, parked) = parked(&p, true);
        let c0 = counts();
        j.lock().invalidate(p.page(k), 1);
        let forgot = delta(c0, counts())[3];
        assert_eq!(run(&mut th, &p, p.page(0) + MAIN), 12);
        let d = delta(c0, counts());
        assert_eq!(forgot, 1, "page {k}: the straddling block alone: {d:?}");
        assert_eq!(d[0], 0, "page {k}: A untranslated: {d:?}");
        assert_eq!(d[2], parked - 1, "page {k}: A revived: {d:?}");
        let c1 = counts();
        assert_eq!(run(&mut th, &p, p.straddle()), 42);
        let d = delta(c1, counts());
        assert_eq!(d[2], 0, "page {k}: the forgotten block not revived: {d:?}");
        assert!(d[0] >= 1, "page {k}: translated again: {d:?}");
        drop((th, j));
    }
}

/// Code rewritten while it is parked, then flushed: the straddling block comes back as the new
/// code (a revival compares every byte; a forget retranslates), A's blocks as they were.
#[test]
fn rewritten_and_flushed_code_runs_as_written() {
    let _g = setup();
    let p = Pages::new();
    let (j, mut th, _) = parked(&p, true);
    // mov eax, 43 (the byte in the straddling block's first page)
    put(p.straddle() + 1, &[43]);
    j.lock().invalidate(p.page(3), 16);
    assert_eq!(run(&mut th, &p, p.page(0) + MAIN), 12);
    assert_eq!(run(&mut th, &p, p.straddle()), 43);
    // parked again, then its second page: mov eax, 0x0100_002b (the immediate's last byte is
    // the fourth page's first)
    put(p.page(2) + DATA, &[3]);
    put(p.page(3), &[1]);
    j.lock().invalidate(p.page(3), 16);
    assert_eq!(run(&mut th, &p, p.page(0) + MAIN), 12);
    assert_eq!(run(&mut th, &p, p.straddle()), 0x0100_002b);
    drop((th, j));
}

/// An empty flush (`FlushInstructionCache` of a real address with size 0) names no byte: it
/// drops and forgets nothing, whether the address is page-aligned or not and whether blocks are
/// parked or live, while a rewrite of parked code is still seen on revival.
#[test]
fn an_empty_flush_forgets_nothing() {
    let _g = setup();
    let addrs: [fn(&Pages) -> u64; 7] = [
        |p| p.page(0),
        |p| p.page(1),
        |p| p.page(2),
        |p| p.page(3),
        |p| p.page(0) + MAIN + 2,
        |p| p.page(2) + 8,
        |p| p.straddle() + 1,
    ];
    for range in [true, false] {
        for at in addrs {
            let p = Pages::new();
            let addr = at(&p);
            let off = addr - p.base;
            let (j, mut th, parked) = parked(&p, range);
            let c0 = counts();
            assert!(!j.lock().invalidate(addr, 0), "range {range} off {off:#x}");
            both(&mut th, &p);
            let d = delta(c0, counts());
            assert_eq!(d[3], 0, "range {range} off {off:#x}: forgotten: {d:?}");
            assert_eq!(d[0], 0, "range {range} off {off:#x}: translated: {d:?}");
            assert_eq!(d[2], parked, "range {range} off {off:#x}: revived: {d:?}");
            let c1 = counts();
            assert!(!j.lock().invalidate(addr, 0), "range {range} off {off:#x}");
            both(&mut th, &p);
            let d = delta(c1, counts());
            assert_eq!(d[0], 0, "range {range} off {off:#x}: live: {d:?}");
            drop((th, j));
        }
    }
    let p = Pages::new();
    let (j, mut th, _) = parked(&p, true);
    put(p.straddle() + 1, &[43]);
    assert!(!j.lock().invalidate(p.page(3), 0));
    assert_eq!(run(&mut th, &p, p.straddle()), 43);
    drop((th, j));
}

/// A range past the end of the address space ends without wrapping its page walk: a guest hands
/// both calls any address (`FlushInstructionCache`, `ReadFile`'s buffer).
#[test]
fn a_range_past_the_end_of_the_address_space_ends() {
    let _g = setup();
    let p = Pages::new();
    let (j, mut th, parked) = parked(&p, true);
    let c0 = counts();
    for (addr, len) in [
        (u64::MAX - 0xff, 0x1000),
        (u64::MAX, 1),
        (u64::MAX, u64::MAX),
        (!(p.ps - 1), p.ps),
    ] {
        assert!(!j.lock().invalidate(addr, len));
        smc::before_kernel_write(addr, len);
        let _ = smc::commit_may_matter(addr, len);
    }
    both(&mut th, &p);
    let d = delta(c0, counts());
    assert_eq!(d[3], 0, "nothing forgotten: {d:?}");
    assert_eq!(d[0], 0, "nothing translated again: {d:?}");
    assert_eq!(d[2], parked, "every parked block revived: {d:?}");
    drop((th, j));
}
