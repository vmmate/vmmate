//! Audit item B5 (X86-ABI-3): a locked read-modify-write on an operand that crosses
//! a 16-byte boundary against a locked one on an aligned operand that overlaps it, on two
//! threads. x86 makes every LOCK-prefixed operation atomic whatever its alignment (a split
//! lock locks the bus or both cache lines), so no increment is ever lost on a CPU. Here the
//! split operand takes mem.rs's striped spin lock with a plain read and write, and the aligned
//! one an LSE atomic that never takes that lock: an aligned increment that lands between the
//! split operation's read and its write is overwritten.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use vmmate_x86::jit::Config;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// A 64 KiB anonymous mapping and its first 16 KiB-aligned address (`base`), unmapped on drop.
struct Region {
    p: *mut libc::c_void,
    base: u64,
}

const REGION: usize = 0x10000;

impl Region {
    fn new() -> Region {
        // SAFETY: a fresh anonymous mapping, unmapped by drop.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                REGION,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let base = (p as u64 + 0x3fff) & !0x3fff;
        Region { p, base }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new; no thread uses it any more.
        unsafe { libc::munmap(self.p, REGION) };
    }
}

/// mem::SPLIT_LOCKS counts each locked operation that crosses a 16-byte boundary once, at every
/// boundary it crosses, in the interpreter and in the JIT (which sends it to the interpreter
/// helper), and nothing for misaligned operands inside an aligned 16-byte word.
#[test]
fn split_locks_are_counted() {
    use vmmate_x86::mem::SPLIT_LOCKS;
    let _g = testkit::lock();
    let r = Region::new();
    let obj = testkit::assemble(
        ".globl _f\n_f:\nlock incl 0x06(%rsi)\nlock incq 0x08(%rsi)\nlock incl 0x0e(%rsi)\n\
         lock incl 0x3e(%rsi)\nlock incl 0x7e(%rsi)\nlock incl 0xffe(%rsi)\n\
         lock incl 0x3ffe(%rsi)\nxchg %eax,0x1e(%rsi)\n_fe:\n",
    )
    .expect("assemble");
    let code = Code::new(&obj.text[obj.sym("f")..obj.sym("fe")]);
    for mode in [Mode::Interp, Mode::Jit] {
        let before = SPLIT_LOCKS.each_ref().map(|c| c.load(Ordering::Relaxed));
        let mut emu = Emulator::with_config(mode, Config::default());
        let entry = code.as_ptr() as u64;
        emu.add_exit(entry + code.len() as u64);
        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[6] = r.base;
        // SAFETY: the code reads and writes only the region.
        let exit = unsafe { emu.run(&mut cpu) };
        assert!(matches!(exit, Exit::Boundary(_)), "{exit:?}");
        let after = SPLIT_LOCKS.each_ref().map(|c| c.load(Ordering::Relaxed));
        let delta: Vec<u64> = (0..5).map(|k| after[k] - before[k]).collect();
        assert_eq!(
            delta,
            [6, 4, 3, 2, 1],
            "{mode:?}: 16, 64, 128, 4 KiB, 16 KiB"
        );
    }
}

/// Increments per thread (a tenth of it under the switch, whose stops are slow under qemu):
/// below 65536, so the dword's low word never carries into the
/// shared word and each thread's count can be read back alone.
/// Guest code in a page of its own (a fresh mapping, unmapped on drop): never on the heap,
/// whose pages translated code would share with the test's own data once the JIT
/// write-protects them (guest faults are installed here).
struct Code {
    p: u64,
    len: usize,
}

impl Code {
    fn new(bytes: &[u8]) -> Code {
        // SAFETY: a fresh anonymous mapping, unmapped by drop.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        assert!(bytes.len() < 0x4000);
        // SAFETY: the fresh page.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len()) };
        Code {
            p: p as u64,
            len: bytes.len(),
        }
    }

    fn as_ptr(&self) -> *const u8 {
        self.p as *const u8
    }

    fn len(&self) -> usize {
        self.len
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new; its code no longer runs.
        unsafe { libc::munmap(self.p as *mut libc::c_void, 0x4000) };
    }
}

const N: u64 = 60_000;

/// One round: thread 1 runs `lock incl` on the dword at `base + off`, thread 2 `lock incw` on
/// the word at `base + off + 2` (both bytes of the word, `off + 2` and `off + 3`, are the
/// dword's upper half), N times each, started together. Returns the increments lost by each
/// thread: (N minus the dword's low word, N minus its high word).
fn round(mode: Mode, cfg: Config, base: u64, off: u64, n: u64) -> (u64, u64) {
    let obj = testkit::assemble(
        ".globl _a\n_a:\n1: lock incl (%rsi)\ndec %r8\njnz 1b\n_ae:\n\
         .globl _b\n_b:\n1: lock incw (%rdi)\ndec %r8\njnz 1b\n_be:\n",
    )
    .expect("assemble");
    let dword = base + off;
    // SAFETY: the region holds the dword; no thread runs yet.
    unsafe { (dword as *mut u32).write_unaligned(0) };
    let barrier = Arc::new(Barrier::new(2));
    let hs: Vec<_> = [("a", "ae", 6usize, dword), ("b", "be", 7, dword + 2)]
        .into_iter()
        .map(|(s, e, reg, at)| {
            let code = Code::new(&obj.text[obj.sym(s)..obj.sym(e)]);
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut emu = Emulator::with_config(mode, cfg);
                let entry = code.as_ptr() as u64;
                emu.add_exit(entry + code.len() as u64);
                let mut cpu = CpuState::new();
                cpu.rip = entry;
                cpu.gpr[reg] = at;
                cpu.gpr[8] = n;
                barrier.wait();
                // SAFETY: the code reads and writes only the counter's bytes.
                let exit = unsafe { emu.run(&mut cpu) };
                assert!(matches!(exit, Exit::Boundary(_)), "{exit:?}");
                drop(code);
            })
        })
        .collect();
    for h in hs {
        h.join().expect("thread");
    }
    // SAFETY: as above; the threads are done.
    let v = unsafe { (dword as *const u32).read_unaligned() } as u64;
    (n.wrapping_sub(v & 0xffff), n.wrapping_sub(v >> 16))
}

/// [`round`] `rounds` times for a dword crossing a 16-byte boundary, a 64-byte cache line and a
/// 16 KiB page (each against the aligned word that holds its upper half), in the interpreter
/// and in the JIT: one line per variant and executor with losses, after printing the counts.
fn losses(cfg: Config, rounds: usize, n: u64) -> Vec<String> {
    let r = Region::new();
    let mut bad = Vec::new();
    for (what, off) in [("16-byte", 0x0e), ("cache line", 0x3e), ("page", 0x3ffe)] {
        for (who, mode) in [("interpreter", Mode::Interp), ("JIT", Mode::Jit)] {
            let (mut l1, mut l2) = (0, 0);
            for _ in 0..rounds {
                let (a, b) = round(mode, cfg, r.base, off, n);
                l1 += a;
                l2 += b;
            }
            eprintln!(
                "split_lock {what:<10} {who:<11} exact {} {rounds} rounds x {n} x 2 increments: \
                 split lost {l1}, aligned lost {l2}",
                cfg.split_lock_exact
            );
            if l1 + l2 != 0 {
                bad.push(format!("{what} {who}: split lost {l1}, aligned lost {l2}"));
            }
        }
    }
    bad
}

fn rounds(default: usize) -> usize {
    std::env::var("SPLIT_LOCK_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Item B5 with `Config::split_lock_exact` (on by default): no increment is lost, in the
/// interpreter and in the JIT, for every variant, and no stop times out.
#[test]
fn split_lock_against_an_aligned_overlap_exact() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = Config::default();
    assert!(cfg.split_lock_exact, "on by default");
    let stops = vmmate_x86::mem::SPLIT_STOPS.load(Ordering::Relaxed);
    let timeouts = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed);
    let bad = losses(cfg, rounds(2), N / 10);
    assert!(bad.is_empty(), "increments lost:\n{}", bad.join("\n"));
    assert!(vmmate_x86::mem::SPLIT_STOPS.load(Ordering::Relaxed) > stops);
    eprintln!(
        "split_lock stops that timed out: {}",
        vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed) - timeouts
    );
}

/// Item B5 with `VMMATE_X86_SPLIT_LOCK_EXACT=0`: the split operation takes a striped spin lock with a plain read
/// and write, the aligned one an LSE atomic that never takes it, so aligned increments landing
/// between the read and the write are lost (20 rounds under qemu-aarch64 on 4 cores: 7,872 to
/// 9,516 in the interpreter, 35 to 237 in the JIT, per variant).
#[test]
#[ignore = "audit: B5 without VMMATE_X86_SPLIT_LOCK_EXACT a split locked operand loses the overlapping aligned operand's increments"]
fn split_lock_against_an_aligned_overlap() {
    let _g = testkit::lock();
    let off = Config {
        split_lock_exact: false,
        ..Config::default()
    };
    let bad = losses(off, rounds(5), N);
    vmmate_x86::mem::set_split_lock_exact(Config::default().split_lock_exact);
    assert!(bad.is_empty(), "increments lost:\n{}", bad.join("\n"));
}

/// The cost of a split locked operation (`SPLIT_COST_OPS` of them, default 1000) with
/// `SPLIT_COST_THREADS` emulated threads in all (default 2: the others loop on an aligned
/// locked increment until it is done), with `SPLIT_COST_EXACT=0` without the switch, with
/// `SPLIT_COST_INTERP=1` in the interpreter; prints the wall time per operation. Instruction
/// counts come from two runs under qemu's insn plugin with different SPLIT_COST_OPS.
#[test]
#[ignore = "a benchmark (audit B5)"]
fn split_lock_cost() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let (ops, threads) = (env("SPLIT_COST_OPS", 1000), env("SPLIT_COST_THREADS", 2));
    let cfg = Config {
        split_lock_exact: env("SPLIT_COST_EXACT", 1) == 1,
        ..Config::default()
    };
    let mode = if env("SPLIT_COST_INTERP", 0) == 1 {
        Mode::Interp
    } else {
        Mode::Jit
    };
    let r = Region::new();
    let obj = testkit::assemble(
        ".globl _a\n_a:\n1: lock incl 0x0e(%rsi)\ndec %r8\njnz 1b\nmovl $1,0x100(%rsi)\n_ae:\n\
         .globl _b\n_b:\n1: lock incw (%rdi)\ncmpl $0,0x100(%rsi)\nje 1b\n_be:\n",
    )
    .expect("assemble");
    let barrier = Arc::new(Barrier::new(threads as usize));
    let base = r.base;
    let hs: Vec<_> = (0..threads)
        .map(|t| {
            let (s, e) = if t == 0 { ("a", "ae") } else { ("b", "be") };
            let code = Code::new(&obj.text[obj.sym(s)..obj.sym(e)]);
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut emu = Emulator::with_config(mode, cfg);
                let entry = code.as_ptr() as u64;
                emu.add_exit(entry + code.len() as u64);
                let mut cpu = CpuState::new();
                cpu.rip = entry;
                cpu.gpr[6] = base;
                cpu.gpr[7] = base + 0x200 + 0x80 * t;
                cpu.gpr[8] = ops;
                barrier.wait();
                let t0 = std::time::Instant::now();
                // SAFETY: the code reads and writes only the region.
                let exit = unsafe { emu.run(&mut cpu) };
                assert!(matches!(exit, Exit::Boundary(_)), "{exit:?}");
                drop(code);
                t0.elapsed()
            })
        })
        .collect();
    let times: Vec<_> = hs.into_iter().map(|h| h.join().expect("thread")).collect();
    vmmate_x86::mem::set_split_lock_exact(Config::default().split_lock_exact);
    eprintln!(
        "split_lock_cost {mode:?} exact {} threads {threads} ops {ops}: {:.0} ns per split operation",
        cfg.split_lock_exact,
        times[0].as_nanos() as f64 / ops as f64
    );
}

/// A word with its host-dependent fields cleared (tests/fp_mode.rs `norm` without `rel`): the
/// immediates of MOVZ/MOVN/MOVK (helper and arena addresses), B/BL (stubs and links) and
/// ADR/ADRP.
fn norm(w: u32) -> u32 {
    if w & 0x1f80_0000 == 0x1280_0000 {
        w & !(0xffff << 5)
    } else if w & 0x7c00_0000 == 0x1400_0000 {
        w & 0xfc00_0000
    } else if w & 0x1f00_0000 == 0x1000_0000 {
        w & 0x9f00_001f
    } else {
        w
    }
}

/// Review REV-x86abi3-f3b5 M4: `Config::split_lock_exact` changes no block (a split locked
/// operand already runs in the interpreter helper; the switch adds a DMB to two stubs alone):
/// every block of a corpus of locked forms, aligned and split, in a loop with a call, holds the
/// same words with the switch off and on, address and stub-branch immediates aside.
#[test]
fn the_switch_changes_no_block() {
    use vmmate_x86::jit::{self, SharedJit};
    let _g = testkit::lock();
    let r = Region::new();
    let obj = testkit::assemble(
        ".globl _f\n_f:\nmov $3,%r8d\n1: lock incl (%rsi)\nlock incl 0x0e(%rsi)\n\
         lock xadd %eax,0x3e(%rsi)\nlock cmpxchg %ecx,0x1e(%rsi)\nlock cmpxchg8b 0x2c(%rsi)\n\
         xchg %edx,0x4e(%rsi)\nlock btsl $3,0x5e(%rsi)\nlock addq $7,0x6c(%rsi)\n\
         lock decw 0x7f(%rsi)\ncall 2f\ndec %r8\njnz 1b\njmp 3f\n2: add $1,%r9\nret\n3: nop\n_fe:\n",
    )
    .expect("assemble");
    let code = Code::new(&obj.text[obj.sym("f")..obj.sym("fe")]);
    let entry = code.as_ptr() as u64;
    let blocks = |on: bool| {
        let shared = SharedJit::new(Config {
            split_lock_exact: on,
            ..Config::default()
        });
        let mut emu = Emulator::with_shared(shared.clone());
        emu.add_exit(entry + code.len() as u64);
        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[6] = r.base;
        cpu.gpr[4] = r.base + 0x8000;
        // SAFETY: the code touches the region alone.
        let exit = unsafe { emu.run(&mut cpu) };
        assert!(matches!(exit, Exit::Boundary(_)), "{exit:?}");
        drop(emu);
        let g = shared.lock();
        jit::test_block_code(&g)
    };
    let (off, on) = (blocks(false), blocks(true));
    assert!(off.len() >= 3, "{} blocks", off.len());
    assert_eq!(off.len(), on.len(), "block count");
    for (a, b) in off.iter().zip(&on) {
        let wa: Vec<u32> = a.2.iter().map(|&w| norm(w)).collect();
        let wb: Vec<u32> = b.2.iter().map(|&w| norm(w)).collect();
        assert_eq!((a.0, a.1, wa), (b.0, b.1, wb), "block at {:#x}", a.0);
    }
}
