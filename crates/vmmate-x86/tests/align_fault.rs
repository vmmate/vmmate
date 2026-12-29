//! Misaligned ordered accesses (`Tso::Rcpc`, `Tso::AcqRel`) that their page refuses. LDAPUR,
//! STLUR, LDAR and STLR take an alignment fault across a 16-byte granule, before any page is
//! looked at; the handler used to make the access itself, and a page that refused it faulted
//! there again with the signal blocked, for ever. The access now runs as a plain one, whose
//! page fault is an ordinary one. Every case runs under `Tso::None` too, whose stores are plain
//! from the start: what the ordered modes must match. A hang ends the binary (`alarm`).
//! Its own test binary: the fault handlers are process-wide.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Barrier};
use vmmate_x86::jit::{self, Config, SharedJit, Tso, fault, smc};
use vmmate_x86::state::{fault as info, fl};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, testkit};

const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
const TSOS: [Tso; 3] = [Tso::None, Tso::Rcpc, Tso::AcqRel];

/// The page the host resolves a fault on once, as Wine does a guard page's or a write watch's.
static GUARD: AtomicU64 = AtomicU64::new(0);
static RESOLVED: AtomicU64 = AtomicU64::new(0);

/// The host's handler, asked first (`set_chain_first`): lifts [`GUARD`]'s protection and
/// retries, and sends any other fault to its exception path (the pc moved on).
extern "C" fn host_handler(_: libc::c_int, si: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: the kernel's siginfo and ucontext for this signal; GUARD is a page of ours.
    unsafe {
        #[cfg(target_os = "linux")]
        let addr = (*si).si_addr() as u64;
        #[cfg(target_os = "macos")]
        let addr = (*si).si_addr as u64;
        let (g, ps) = (GUARD.load(SeqCst), smc::page_size());
        if g != 0 && addr & !(ps - 1) == g {
            GUARD.store(0, SeqCst);
            RESOLVED.fetch_add(1, SeqCst);
            libc::mprotect(g as *mut _, ps as usize, RW);
            return;
        }
        #[cfg(target_os = "linux")]
        {
            (*(ctx as *mut libc::ucontext_t)).uc_mcontext.pc += 4;
        }
        #[cfg(target_os = "macos")]
        {
            (*(*(ctx as *mut libc::ucontext_t)).uc_mcontext).__ss.__pc += 4;
        }
    }
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let g = testkit::lock();
    ONCE.call_once(|| {
        // SAFETY: a plain SA_SIGINFO handler, installed before the emulator's.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = host_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGBUS, &sa, std::ptr::null_mut());
        }
        fault::set_chain_first(true);
        smc::enable();
        fault::install_guest_faults();
    });
    // SAFETY: no preconditions.
    unsafe { libc::alarm(120) };
    g
}

/// Four host pages: code on the first, data on the others.
struct Mem {
    base: u64,
    ps: u64,
}

impl Mem {
    fn new() -> Mem {
        let ps = smc::page_size();
        // SAFETY: a fresh anonymous mapping of our own.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4 * ps as usize,
                RW,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        Mem { base: p as u64, ps }
    }

    fn page(&self, k: u64) -> u64 {
        self.base + k * self.ps
    }

    /// Page `k` with `prot`, or unmapped (None).
    fn set(&self, k: u64, prot: Option<i32>) {
        let (p, n) = (self.page(k) as *mut libc::c_void, self.ps as usize);
        // SAFETY: a page of our own mapping, which nothing else has a reference into.
        let r = unsafe {
            match prot {
                Some(prot) => libc::mprotect(p, n, prot),
                None => libc::munmap(p, n),
            }
        };
        assert_eq!(r, 0);
    }

    /// Page `k` mapped again, zeroed.
    fn remap(&self, k: u64) {
        // SAFETY: a page of our own range.
        let p = unsafe {
            libc::mmap(
                self.page(k) as *mut _,
                self.ps as usize,
                RW,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        assert_eq!(p as u64, self.page(k));
    }
}

impl Drop for Mem {
    fn drop(&mut self) {
        // SAFETY: our own mapping.
        unsafe { libc::munmap(self.base as *mut _, 4 * self.ps as usize) };
    }
}

fn put(at: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping, on writable pages.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

fn get(at: u64, n: u64) -> Vec<u8> {
    (0..n)
        // SAFETY: inside our mapping, on readable pages.
        .map(|i| unsafe { std::ptr::read_volatile((at + i) as *const u8) })
        .collect()
}

/// `src` at `at`; the address after it.
fn code(at: u64, src: &str) -> u64 {
    let o = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n"))).expect("asm");
    put(at, o.func("p"));
    at + o.func("p").len() as u64
}

fn config(tso: Tso, statemap: bool) -> Config {
    Config {
        tso,
        statemap,
        ..Config::default()
    }
}

/// An emulator thread on a translator of its own, leaving at `end`.
fn emulator(cfg: Config, end: u64) -> (Arc<SharedJit>, Emulator) {
    let j = SharedJit::new(cfg);
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(end);
    (j, emu)
}

const VALUE: u64 = 0x1122_3344_5566_7788;
/// `inc %ecx` before each access: 2 bytes, run once per access that is reached.
const FORMS: [(&str, u64, bool); 6] = [
    ("inc %ecx; mov %ax,(%rsi)", 2, true),
    ("inc %ecx; mov %eax,(%rsi)", 4, true),
    ("inc %ecx; mov %rax,(%rsi)", 8, true),
    ("inc %ecx; movzwl (%rsi),%edx", 2, false),
    ("inc %ecx; mov (%rsi),%edx", 4, false),
    ("inc %ecx; mov (%rsi),%rdx", 8, false),
];

/// How the access gets to run.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// In its block, back-patched at its first fault.
    Block,
    /// Single-stepped (the trap flag), in the thread's scratch block.
    Step,
    /// With no room for a back-patch.
    Full,
}

/// Every form on a page that refuses it, whole or by one side only: the access violation at the
/// instruction with the first refused byte's address, the allowed side untouched, twice (the
/// second time the site is back-patched), and the access completes once the page allows it.
#[test]
fn a_refused_access_is_an_access_violation() {
    let _g = setup();
    for tso in TSOS {
        for way in [Way::Block, Way::Step, Way::Full] {
            for statemap in [false, true] {
                for prot in [Some(libc::PROT_READ), Some(libc::PROT_NONE), None] {
                    for (src, size, store) in FORMS {
                        if !store && prot == Some(libc::PROT_READ) {
                            continue;
                        }
                        refused(tso, way, statemap, prot, src, size, store);
                    }
                }
            }
        }
    }
}

fn refused(
    tso: Tso,
    way: Way,
    statemap: bool,
    prot: Option<i32>,
    src: &str,
    size: u64,
    store: bool,
) {
    let m = Mem::new();
    let end = code(m.base, src);
    let (bad, bad_end) = (m.page(2), m.page(3));
    // inside the refused page across a granule; its first bytes on the page before; its last
    // bytes on the page after
    for at in [bad + 0x11 * 16 - 1, bad - 1, bad_end - 1] {
        let what = format!("{tso:?} {way:?} statemap {statemap} {prot:?} `{src}` at {at:#x}");
        for k in 1..4 {
            put(m.page(k), &vec![0x5a; m.ps as usize]);
        }
        m.set(2, prot);
        let (j, mut emu) = emulator(config(tso, statemap), end);
        if way == Way::Full {
            jit::fill_patch_arena(&mut j.lock());
        }
        let mut cpu = CpuState::new();
        cpu.rip = m.base;
        cpu.gpr[0] = VALUE;
        cpu.gpr[4] = m.page(1) + 0x800;
        cpu.gpr[6] = at;
        let step = |cpu: &mut CpuState| {
            if way == Way::Step {
                cpu.flags.rflags |= fl::TF;
            }
        };
        if way == Way::Step {
            step(&mut cpu);
            // SAFETY: the code lies in our mapping.
            assert_eq!(unsafe { emu.run(&mut cpu) }, Exit::Fault(Fault::SingleStep));
        }
        for round in 0..2 {
            step(&mut cpu);
            // SAFETY: the code lies in our mapping; its data faults are caught.
            let e = unsafe { emu.run(&mut cpu) };
            assert_eq!(e, Exit::Fault(Fault::PageFault), "{what} round {round}");
            assert_eq!(cpu.rip, m.base + 2, "{what} round {round}: rip");
            assert_eq!(cpu.gpr[1], 1, "{what} round {round}: ecx");
            assert_eq!(cpu.fault_addr, at.max(bad), "{what} round {round}: address");
            assert_eq!(
                cpu.fault_info,
                if store { info::WRITE } else { 0 },
                "{what} round {round}: kind"
            );
            for (p, n) in [(bad - 8, 8), (bad_end, 8)] {
                assert_eq!(get(p, n), [0x5a; 8], "{what} round {round}: half done");
            }
            cpu.flags.rflags &= !fl::TF;
        }
        match prot {
            Some(_) => m.set(2, Some(RW)),
            None => {
                m.remap(2);
                put(m.page(2), &vec![0x5a; m.ps as usize]);
            }
        }
        // SAFETY: as above.
        let e = unsafe { emu.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(end), "{what}: retried");
        if store {
            assert_eq!(
                get(at, size),
                VALUE.to_le_bytes()[..size as usize],
                "{what}"
            );
        } else {
            let want = 0x5a5a_5a5a_5a5a_5a5au64 & (u64::MAX >> (64 - 8 * size));
            assert_eq!(cpu.gpr[2], want, "{what}");
        }
    }
}

/// A page whose fault the host resolves (a guard page, a write watch): seen by the host once,
/// at an address on it, then the access completes, whole.
#[test]
fn a_page_the_host_resolves_completes_the_access() {
    let _g = setup();
    for tso in TSOS {
        for statemap in [false, true] {
            for (src, size, store) in FORMS {
                let m = Mem::new();
                let end = code(m.base, src);
                for at in [m.page(2) + 15, m.page(2) - 1, m.page(3) - 1] {
                    let what = format!("{tso:?} `{src}` at {at:#x}");
                    m.set(2, Some(libc::PROT_NONE));
                    GUARD.store(m.page(2), SeqCst);
                    let n = RESOLVED.load(SeqCst);
                    let (_j, mut emu) = emulator(config(tso, statemap), end);
                    let mut cpu = CpuState::new();
                    cpu.rip = m.base;
                    cpu.gpr[0] = VALUE;
                    cpu.gpr[4] = m.page(1) + 0x800;
                    cpu.gpr[6] = at;
                    // SAFETY: the code lies in our mapping; its data faults are caught.
                    let e = unsafe { emu.run(&mut cpu) };
                    assert_eq!(e, Exit::Boundary(end), "{what}");
                    assert_eq!(RESOLVED.load(SeqCst), n + 1, "{what}: seen once");
                    if store {
                        assert_eq!(
                            get(at, size),
                            VALUE.to_le_bytes()[..size as usize],
                            "{what}"
                        );
                    }
                }
            }
        }
    }
}

/// A store into translated code, from its own page and across a page boundary with either side
/// write-protected by the emulator: the new code runs. The last case rewrites the instruction
/// after the store, in the store's own block.
#[test]
fn a_store_into_translated_code_is_seen() {
    let _g = setup();
    for tso in TSOS {
        for statemap in [false, true] {
            let cfg = config(tso, statemap);
            // `mov $imm32, %eax; ret` with its immediate across a granule, or a page
            for back in [smc::page_size() - 0x10d, 3] {
                let m = Mem::new();
                let f = m.page(3) - back;
                put(f, &[0xb8, 1, 0, 0, 0, 0xc3]);
                let store = m.base;
                let end = code(store, "mov %edi,1(%rsi); nop");
                let (_j, mut emu) = emulator(cfg, end);
                let call = |emu: &mut Emulator| {
                    let mut cpu = CpuState::new();
                    cpu.rip = f;
                    cpu.gpr[4] = m.page(1) + 0x800;
                    put(m.page(1) + 0x800, &end.to_le_bytes());
                    // SAFETY: code and stack lie in our mapping.
                    assert_eq!(unsafe { emu.run(&mut cpu) }, Exit::Boundary(end));
                    cpu.gpr[0]
                };
                assert_eq!(call(&mut emu), 1);
                for v in [0x0203_0405u64, 0x0607_0809] {
                    let mut cpu = CpuState::new();
                    cpu.rip = store;
                    cpu.gpr[4] = m.page(1) + 0x800;
                    (cpu.gpr[6], cpu.gpr[7]) = (f, v);
                    // SAFETY: as above.
                    assert_eq!(unsafe { emu.run(&mut cpu) }, Exit::Boundary(end));
                    assert_eq!(call(&mut emu), v, "{tso:?} {f:#x}: old code ran");
                }
            }
            let m = Mem::new();
            // the store, nops, then `mov $1, %eax` with its immediate at +0x1e, in one block
            let start = m.base + 0x10;
            put(start, &[0x90; 0x20]);
            put(start, &[0x89, 0x3e]); // mov %edi, (%rsi)
            put(m.base + 0x1d, &[0xb8, 1, 0, 0, 0]);
            let end = m.base + 0x22;
            let (_j, mut emu) = emulator(cfg, end);
            for v in [0x0203_0405u64, 0x0607_0809] {
                let mut cpu = CpuState::new();
                cpu.rip = start;
                cpu.gpr[4] = m.page(1) + 0x800;
                (cpu.gpr[6], cpu.gpr[7]) = (m.base + 0x1e, v);
                // SAFETY: as above.
                assert_eq!(unsafe { emu.run(&mut cpu) }, Exit::Boundary(end));
                assert_eq!(cpu.gpr[0], v, "{tso:?}: the stale rest of the block ran");
            }
        }
    }
}

/// Two threads at one misaligned site of a shared translation: one finds it back-patched by
/// the other after its own fault, and both accesses complete.
#[test]
fn two_threads_fault_at_one_site() {
    let _g = setup();
    let m = Mem::new();
    let end = code(m.base, "mov %rax,(%rsi); mov (%rsi),%rdx; nop");
    for _ in 0..300 {
        let shared = SharedJit::new(config(Tso::Rcpc, true));
        shared.lock().add_exit(end);
        let gate = Arc::new(Barrier::new(2));
        let t: Vec<_> = (0..2u64)
            .map(|k| {
                let (shared, gate) = (shared.clone(), gate.clone());
                let (rip, data) = (m.base, m.page(1 + k) + 0xff9);
                std::thread::spawn(move || {
                    let mut emu = Emulator::with_shared(shared);
                    let mut cpu = CpuState::new();
                    cpu.rip = rip;
                    cpu.gpr[0] = VALUE + k;
                    cpu.gpr[4] = data & !0xfff;
                    cpu.gpr[6] = data;
                    gate.wait();
                    // SAFETY: code and data lie in the mapping, which outlives the thread.
                    let e = unsafe { emu.run(&mut cpu) };
                    (e, cpu.gpr[2])
                })
            })
            .collect();
        for (k, t) in t.into_iter().enumerate() {
            let r = t.join().expect("thread");
            assert_eq!(r, (Exit::Boundary(end), VALUE + k as u64));
        }
    }
}

/// A thread that single-stepped, on a translator since gone: code of the next one, whose cache
/// may lie at the same address, is not taken for the step's scratch block. Its site is
/// back-patched once, and faults no more.
#[test]
fn an_old_step_does_not_claim_new_code() {
    let _g = setup();
    let m = Mem::new();
    let end = code(m.base, "inc %ecx; mov %rax,(%rsi)");
    for _ in 0..8 {
        for tf in [fl::TF, 0] {
            let (_j, mut emu) = emulator(config(Tso::Rcpc, false), end);
            let n = fault::BACKPATCHED.load(SeqCst);
            for _ in 0..3 {
                let mut cpu = CpuState::new();
                cpu.rip = m.base;
                cpu.gpr[0] = VALUE;
                cpu.gpr[4] = m.page(1) + 0x800;
                cpu.gpr[6] = m.page(2) + 9;
                while cpu.rip != end {
                    cpu.flags.rflags |= tf;
                    // SAFETY: code and data lie in our mapping.
                    unsafe { emu.run(&mut cpu) };
                }
                assert_eq!(get(m.page(2) + 9, 8), VALUE.to_le_bytes());
            }
            let patched = fault::BACKPATCHED.load(SeqCst) - n;
            assert_eq!(patched, u64::from(tf == 0), "steps {}", tf != 0);
        }
    }
}
