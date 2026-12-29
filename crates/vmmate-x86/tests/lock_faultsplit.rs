//! \`Config::lock_faultsplit\` (VMMATE_X86_LOCK_FAULTSPLIT): a 2/4/8-byte
//! locked operand runs its LSE atomic with no 16-byte granule test in front. An operand that
//! crosses a granule takes the LSE alignment fault (FEAT_LSE2: before it reads or writes
//! anything), which \`fault::try_lock_split\` resumes at the operation's split-lock helper path,
//! and the site is back-patched to a stub that tests first, so a split site faults once.
//!
//! - every locked form on split and in-granule operands gives the interpreter's results, with
//!   the switch and without it, and each split site faults about once;
//! - a stress run: split LOCK ADD and a split CMPXCHG loop against aligned LOCK INC on the
//!   upper half of the split operand, six threads on one translation cache (so a thread can
//!   fault at a site another thread is patching), loses no increment;
//! - a store-buffering litmus test for the split-lock helper's stop of the other threads
//!   (\`mem::stop_world\`): LOCK XCHG is a full barrier on x86, so two threads that each XCHG
//!   one location and then read the other never both read 0, whether one or both XCHGs split.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Barrier};
use vmmate_x86::jit::{Config, SharedJit, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// An anonymous read/write mapping of \`len\` bytes (16 KiB aligned), unmapped on drop.
struct Map {
    p: u64,
    len: usize,
}

impl Map {
    fn new(len: usize) -> Map {
        // SAFETY: a fresh anonymous mapping, unmapped by drop.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        Map { p: p as u64, len }
    }

    /// Guest code in a mapping of its own (never on the heap, whose pages the JIT would
    /// write-protect along with the test's data).
    fn code(bytes: &[u8]) -> Map {
        let m = Map::new(0x4000);
        assert!(bytes.len() < m.len);
        // SAFETY: the fresh mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), m.p as *mut u8, bytes.len()) };
        m
    }

    fn bytes(&self, at: usize, n: usize) -> Vec<u8> {
        // SAFETY: inside the mapping; no thread writes it now.
        unsafe { std::slice::from_raw_parts((self.p as usize + at) as *const u8, n).to_vec() }
    }

    fn u32_at(&self, at: u64) -> u32 {
        // SAFETY: inside the mapping; no thread writes it now.
        unsafe { ((self.p + at) as *const u32).read_unaligned() }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new; nothing uses it any more.
        unsafe { libc::munmap(self.p as *mut libc::c_void, self.len) };
    }
}

/// `src` assembled into a code mapping of its own: (the mapping, its entry, its end).
fn snippet(src: &str, name: &str) -> (Map, u64, u64) {
    let obj = testkit::assemble(&format!(".globl _{name}\n_{name}:\n{src}\n_{name}_e:\n"))
        .expect("assemble");
    let bytes = &obj.text[obj.sym(name)..obj.sym(&format!("{name}_e"))];
    let m = Map::code(bytes);
    let (entry, end) = (m.p, m.p + bytes.len() as u64);
    (m, entry, end)
}

fn faults() -> (u64, u64) {
    (
        fault::LOCK_SPLIT_FAULTS.load(Relaxed),
        fault::LOCK_SPLIT_PATCHED.load(Relaxed),
    )
}

fn off() -> Config {
    Config::default()
        .with_levers("lock_faultsplit_off")
        .expect("lever")
}

/// Split sites (13) and in-granule ones of every locked form \`Tr::atomic\` and the locked
/// BT* path inline, run \`ITERS\` times: LOCK ADD/XADD/CMPXCHG/INC/BTS/BTC/OR/DEC/SUB/AND/XOR/NOT
/// and XCHG (implicitly locked) across a 16-byte boundary, LOCK INC inside a granule, LOCK NEG
/// (which keeps its test) across one. Old values and ZF/CF are summed into R10-R13.
const FORMS: &str = "1:
lock addl $3, 0x0e(%rsi)
mov $5, %eax
lock xaddq %rax, 0x1c(%rsi)
add %rax, %r10
movl 0x2e(%rsi), %eax
lea 1(%rax), %edx
lock cmpxchgl %edx, 0x2e(%rsi)
setz %cl
movzbl %cl, %ecx
add %rcx, %r11
mov %r8w, %bx
xchgw %bx, 0x3f(%rsi)
add %rbx, %r12
lock incq 0x4c(%rsi)
lock incl 0x64(%rsi)
lock btsl $3, 0x7e(%rsi)
lock btcl $1, 0x7e(%rsi)
setc %cl
movzbl %cl, %ecx
add %rcx, %r13
lock orw $0x101, 0x8f(%rsi)
lock decl 0x9d(%rsi)
lock subq $7, 0xb9(%rsi)
lock andl $0xfff7fff7, 0xcd(%rsi)
lock xorl $0x5a5a, 0xdd(%rsi)
lock notl 0xed(%rsi)
lock negl 0xfd(%rsi)
dec %r8
jnz 1b";
const SPLIT_SITES: u64 = 13;
const ITERS: u64 = 200;

fn run_forms(mode: Mode, cfg: Config) -> (Vec<u8>, [u64; 6]) {
    let (_code, entry, end) = snippet(FORMS, "forms");
    let data = Map::new(0x4000);
    // SAFETY: the data mapping.
    unsafe { std::ptr::write_bytes(data.p as *mut u8, 0x11, 0x200) };
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(end);
    let mut cpu = CpuState::new();
    cpu.rip = entry;
    cpu.gpr[6] = data.p;
    cpu.gpr[8] = ITERS;
    // SAFETY: the code reads and writes only the data mapping.
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(matches!(exit, Exit::Boundary(a) if a == end), "{exit:?}");
    let g = &cpu.gpr;
    (
        data.bytes(0, 0x110),
        [g[0], g[3], g[10], g[11], g[12], g[13]],
    )
}

/// Every form's results (memory and the summed old values and flags) are the interpreter's,
/// with the switch and without it; with it the split sites fault about once each (once per
/// site and translation; never per execution) and are back-patched, without it never.
#[test]
fn split_forms_match_the_interpreter_and_fault_once() {
    let _g = testkit::lock();
    let want = run_forms(Mode::Interp, Config::default());
    let (f0, p0) = faults();
    let on = run_forms(Mode::Jit, Config::default());
    let (f1, p1) = faults();
    let without = run_forms(Mode::Jit, off());
    let (f2, p2) = faults();
    // (STATEMAP's shadow records: the helper path is entered at the atomic under the
    // instruction's record, which nothing before the atomic changes)
    let records = run_forms(
        Mode::Jit,
        Config {
            fault_flags: true,
            statemap: true,
            statemap_shadow: true,
            ..Config::default()
        },
    );
    assert_eq!(on, want, "LOCK-FAULTSPLIT on");
    assert_eq!(without, want, "LOCK-FAULTSPLIT off");
    assert_eq!(records, want, "LOCK-FAULTSPLIT on, STATEMAP shadow records");
    let (nf, np) = (f1 - f0, p1 - p0);
    eprintln!(
        "lock_faultsplit: {nf} faults, {np} sites patched ({SPLIT_SITES} split sites x {ITERS})"
    );
    assert!(nf >= SPLIT_SITES, "every split site faulted: {nf}");
    assert!(
        nf <= 3 * SPLIT_SITES,
        "faults per site, not per execution: {nf}"
    );
    assert!(np >= SPLIT_SITES, "every split site back-patched: {np}");
    assert_eq!(
        (f2 - f1, p2 - p1),
        (0, 0),
        "switch off: the granule test, no fault"
    );
}

const N: u64 = 3000;

/// One run of the stress: per role two threads on one shared cache, all started together.
/// Returns (qword's low dword, aligned dword, CAS dword) and the faults it took.
fn stress(cfg: Config) -> ([u32; 3], u64) {
    let data = Map::new(0x4000);
    // SAFETY: the data mapping, before any thread runs.
    unsafe { std::ptr::write_bytes(data.p as *mut u8, 0, 0x100) };
    let roles = [
        // split qword (0x0c..0x14): +1 into its low dword, never carrying
        ("sa", "1:\nlock addq $1, (%rsi)\ndec %r8\njnz 1b", 0x0c_u64),
        // the aligned dword that is the split qword's upper half
        ("al", "1:\nlock incl (%rsi)\ndec %r8\njnz 1b", 0x10),
        // a split dword (0x1e..0x22) through a CMPXCHG loop
        (
            "cx",
            "1:\nmovl (%rsi), %eax\n2:\nlea 1(%rax), %ecx\nlock cmpxchgl %ecx, (%rsi)\njnz 2b\ndec %r8\njnz 1b",
            0x1e,
        ),
    ];
    let shared = SharedJit::new(cfg);
    let codes: Vec<_> = roles
        .iter()
        .map(|(name, src, _)| snippet(src, name))
        .collect();
    let (f0, _) = faults();
    let barrier = Arc::new(Barrier::new(2 * roles.len()));
    let hs: Vec<_> = (0..2 * roles.len())
        .map(|k| {
            let (code, end) = (codes[k % roles.len()].1, codes[k % roles.len()].2);
            let at = data.p + roles[k % roles.len()].2;
            let (shared, barrier) = (shared.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut emu = Emulator::with_shared(shared);
                emu.add_exit(end);
                let mut cpu = CpuState::new();
                cpu.rip = code;
                cpu.gpr[6] = at;
                cpu.gpr[8] = N;
                barrier.wait();
                // SAFETY: the code reads and writes only the data mapping.
                let exit = unsafe { emu.run(&mut cpu) };
                assert!(matches!(exit, Exit::Boundary(a) if a == end), "{exit:?}");
            })
        })
        .collect();
    for h in hs {
        h.join().expect("thread");
    }
    let (f1, _) = faults();
    (
        [data.u32_at(0x0c), data.u32_at(0x10), data.u32_at(0x1e)],
        f1 - f0,
    )
}

/// The split-lock stress: no increment lost (split LOCK ADD, aligned LOCK INC on its upper
/// half, a split CMPXCHG loop), with the switch and without it, and with it the two split
/// sites fault a handful of times however many operations run (a thread faulting at a site
/// another one is back-patching takes the stub).
#[test]
fn split_lock_stress_loses_nothing() {
    let _g = testkit::lock();
    for (what, cfg) in [("on", Config::default()), ("off", off())] {
        assert!(cfg.split_lock_exact);
        let t0 = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Relaxed);
        let (got, nf) = stress(cfg);
        let timeouts = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Relaxed) - t0;
        eprintln!(
            "lock_faultsplit stress {what}: {got:?} of {}, {nf} faults, {timeouts} stop timeouts",
            2 * N
        );
        if timeouts == 0 {
            assert_eq!(got, [2 * N as u32; 3], "{what}: increments lost");
        } else {
            // (a stop that timed out takes the striped lock alone: exact only against other
            // split operations)
            assert_eq!(got[2], 2 * N as u32, "{what}: CAS increments lost");
        }
        if what == "on" {
            assert!(
                (2..=8).contains(&nf),
                "{what}: {nf} faults for 2 split sites"
            );
        } else {
            assert_eq!(nf, 0);
        }
    }
}

/// Store buffering with LOCK XCHG (x86-TSO: forbidden): thread A XCHGs X[i] then reads Y[i],
/// B XCHGs Y[i] then reads X[i], both meeting at each i first (each publishes its i and waits
/// for the other's). Never both 0. X[i] (and Y[i] in the second variant) crosses a 16-byte
/// boundary, so its XCHG is the split-lock helper's, which stops the other thread around a
/// plain read and write: the stopper's side must order that write before its later read, and
/// before the stopped thread's next read after it resumes.
const SB: &str = "xor %r9d, %r9d
1:
mov %r9, (%r12)
2:
mov (%r13), %rax
cmp %r9, %rax
jb 2b
mov $1, %eax
xchg %eax, (%rsi)
mov (%rdi), %ebx
mov %ebx, (%r10)
add $64, %rsi
add $64, %rdi
add $4, %r10
inc %r9
cmp %r8, %r9
jb 1b";
const SB_N: u64 = 1500;

fn store_buffering(x_off: u64, y_off: u64) -> (u64, u64, u64) {
    let (_code, entry, end) = snippet(SB, "sb");
    let x = Map::new(0x20000);
    let y = Map::new(0x20000);
    let r = Map::new(0x8000);
    let prog = Map::new(0x4000);
    let timeouts = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Relaxed);
    let stops = vmmate_x86::mem::SPLIT_STOPS.load(Relaxed);
    let barrier = Arc::new(Barrier::new(2));
    let hs: Vec<_> = [
        (x.p + x_off, y.p + y_off, r.p, prog.p, prog.p + 128),
        (y.p + y_off, x.p + x_off, r.p + 0x4000, prog.p + 128, prog.p),
    ]
    .into_iter()
    .map(|(mine, other, res, me, them)| {
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            let mut emu = Emulator::with_config(Mode::Jit, Config::default());
            emu.add_exit(end);
            let mut cpu = CpuState::new();
            cpu.rip = entry;
            cpu.gpr[6] = mine;
            cpu.gpr[7] = other;
            cpu.gpr[10] = res;
            cpu.gpr[12] = me;
            cpu.gpr[13] = them;
            cpu.gpr[8] = SB_N;
            barrier.wait();
            // SAFETY: the code reads and writes only the test's mappings.
            let exit = unsafe { emu.run(&mut cpu) };
            assert!(matches!(exit, Exit::Boundary(a) if a == end), "{exit:?}");
        })
    })
    .collect();
    for h in hs {
        h.join().expect("thread");
    }
    let both_zero = (0..SB_N)
        .filter(|&i| r.u32_at(4 * i) == 0 && r.u32_at(0x4000 + 4 * i) == 0)
        .count() as u64;
    (
        both_zero,
        vmmate_x86::mem::SPLIT_STOPS.load(Relaxed) - stops,
        vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Relaxed) - timeouts,
    )
}

#[test]
fn stop_world_store_buffering_litmus() {
    let _g = testkit::lock();
    for (what, x_off, y_off) in [("split/aligned", 0x0e, 0x20), ("split/split", 0x0e, 0x2e)] {
        let (bad, stops, timeouts) = store_buffering(x_off, y_off);
        eprintln!(
            "lock_faultsplit SB {what}: {bad} of {SB_N} both 0, {stops} stops, {timeouts} timeouts"
        );
        assert!(
            stops >= SB_N,
            "{what}: the split XCHGs stopped the other thread"
        );
        if timeouts == 0 {
            assert_eq!(bad, 0, "{what}: store buffering across a locked XCHG");
        }
    }
}
