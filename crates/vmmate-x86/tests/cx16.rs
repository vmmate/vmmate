//! TGAP row x64 lock_cmpxchg16b:
//! CMPXCHG16B under NZCV-CARRIER keeps the other flags in the carrier's record form and sets ZF in
//! it with CMP/CCMP/RMIF (FEX's CmpPairZ) instead of a round trip through RFLAGS. The interpreter
//! (the oracle) against the JIT with flags mask 0x8d5 under Config::default (the RFLAGS path) and
//! the engine's Config (tests/difforacle/allon.rs, the levers xtajit ships on): every lazy-flags
//! producer before it, a match, a mismatch in either half, ZF into SETcc/Jcc, the other flags
//! read after (ADC, PUSHF, a load that may fault), two in one block; misaligned #GP with the
//! state at the fault; threads adding to one 128-bit counter; the words.

#[path = "difforacle/allon.rs"]
mod allon;

use vmmate_x86::jit::{self, Config};
use vmmate_x86::state::off;
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{CpuState, Emulator, Fault, Mode};

fn engine() -> Config {
    allon::config()
}

/// Flag producers before it: none (the block entry's), ADD/SUB/LOGIC at 64 and 32 bits, CMP
/// (a pending flags2 record), INC/DEC (CF kept), a shift and BT (rarer kinds), POPF (RFLAGS).
const PRE: &[&str] = &[
    "",
    "add %r8,%r9",
    "sub %r8d,%r9d",
    "cmp %r8,%r9",
    "test %r8,%r9",
    "inc %r10",
    "dec %r10d",
    "shl $3,%r11",
    "bt $5,%r8",
    "push %r12; andq $0x8d5,(%rsp); popf",
];

/// RDX:RAX against the memory at 0x40(%rsi): equal (a match), the low or the high half
/// different, both different.
const SETUP: &[&str] = &[
    "mov 0x40(%rsi),%rax; mov 0x48(%rsi),%rdx",
    "mov 0x40(%rsi),%rax; mov 0x48(%rsi),%rdx; xor $1,%rax",
    "mov 0x40(%rsi),%rax; mov 0x48(%rsi),%rdx; not %rdx",
    "",
];

/// After it: nothing (the block's end hands every flag on), ZF and CF read, ZF through a Jcc,
/// a load that may fault (fault_flags keeps the other flags live), PUSHF, the flags dead, a
/// second one in the same block.
const TAILS: &[&str] = &[
    "",
    "setz %r11b; setc %r10b; adc $0,%r12; sets %r13b",
    "jnz 1f; inc %r13; 1: mov 0x50(%rsi),%r14",
    "mov 0x50(%rsi),%r14",
    "pushf; pop %r15",
    "cmp %r8,%r9",
    "lock cmpxchg16b 0x60(%rsi); setz %r11b; pushf; pop %r15",
];

const FORMS: &[&str] = &["lock cmpxchg16b 0x40(%rsi)", "cmpxchg16b 0x40(%rsi)"];

fn diff(
    want: &Result<(Snap, Vec<u8>), Fault>,
    got: &Result<(Snap, Vec<u8>), Fault>,
    flags: u64,
) -> String {
    match (want, got) {
        (Ok(w), Ok(g)) => testkit::diff(w, g, flags),
        (Err(w), Err(g)) if w == g => String::new(),
        (w, g) => format!(
            "interpreter {:?} JIT {:?}",
            w.as_ref().err(),
            g.as_ref().err()
        ),
    }
}

#[test]
fn cmpxchg16b_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    let mut n = 0u64;
    for form in FORMS {
        for pre in PRE {
            for setup in SETUP {
                for tail in TAILS {
                    let src = [*setup, *pre, *form, *tail]
                        .iter()
                        .filter(|s| !s.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join("; ")
                        .replace("; ", "\n");
                    let obj = testkit::assemble(&format!("_p:\n{src}\n_e:\n")).expect("assemble");
                    let code = obj.func("p");
                    for seed in 0..2 {
                        let mut rng = Rng(0xc16b ^ (n << 8) ^ seed);
                        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
                        let snap = testkit::random_snap(&mut rng, data.len() as u64);
                        let case = Case {
                            name: form,
                            code,
                            data: &data,
                            snap,
                            flag_mask: 0x8d5,
                        };
                        let want = testkit::run_emulated(&case, Mode::Interp, Config::default());
                        assert!(want.is_ok(), "{src}: {:?}", want.as_ref().err());
                        for (arm, c) in [("default", Config::default()), ("engine", engine())] {
                            let got = testkit::run_emulated(&case, Mode::Jit, c);
                            let d = diff(&want, &got, 0x8d5);
                            if !d.is_empty() {
                                failures.push(format!("{src} seed {seed} {arm}:\n{d}"));
                            }
                        }
                    }
                    n += 1;
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(4)].join("\n")
    );
}

/// A misaligned m128 raises #GP in the JIT as in the interpreter, with the same state at the
/// fault (RIP at the instruction, registers, the flags of the producer before it, memory
/// unchanged), other flags live or not.
#[test]
fn cmpxchg16b_misaligned_faults_exactly() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for off in [0x48, 0x44, 0x41, 0x4f] {
        for pre in PRE {
            for tail in ["", "pushf; pop %r15", "setz %r11b"] {
                let src = [*pre, &format!("lock cmpxchg16b {off:#x}(%rsi)"), tail]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join("\n")
                    .replace("; ", "\n");
                let obj = testkit::assemble(&format!("_p:\n{src}\n_e:\n")).expect("assemble");
                let code = obj.func("p");
                let mut rng = Rng(0x9f16 ^ off as u64);
                let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
                let snap = testkit::random_snap(&mut rng, data.len() as u64);
                let case = Case {
                    name: "misaligned",
                    code,
                    data: &data,
                    snap,
                    flag_mask: 0x8d5,
                };
                let at = |mode: Mode, cfg: Config| {
                    let mut seen = None;
                    let mut emu = Emulator::with_config(mode, cfg);
                    let r = testkit::run_emulated_on_resuming(
                        &mut emu,
                        true,
                        &case,
                        mode,
                        cfg,
                        |cpu: &mut CpuState, f| {
                            seen = Some((f, Snap::from_cpu(cpu), cpu.rip));
                            false
                        },
                    );
                    let mem = (testkit::window().data, data.len());
                    // SAFETY: the window's data area, written by the run above.
                    let now =
                        unsafe { std::slice::from_raw_parts(mem.0 as *const u8, mem.1) }.to_vec();
                    (r.err(), seen, now)
                };
                let (wf, ws, wm) = at(Mode::Interp, Config::default());
                assert_eq!(wf, Some(Fault::GeneralProtection), "{src}");
                for (arm, c) in [("default", Config::default()), ("engine", engine())] {
                    let (gf, gs, gm) = at(Mode::Jit, c);
                    let (Some((_, w, wr)), Some((_, g, gr))) = (&ws, &gs) else {
                        failures.push(format!("{src} {arm}: no fault state ({gf:?})"));
                        continue;
                    };
                    if gf != wf || gm != wm {
                        failures.push(format!(
                            "{src} {arm}: fault {gf:?}, memory as the interpreter's {}",
                            gm == wm
                        ));
                    }
                    let d = testkit::diff(&(*w, Vec::new()), &(*g, Vec::new()), 0x8d5);
                    if !d.is_empty() || wr != gr {
                        failures.push(format!("{src} {arm}: rip {wr:#x}/{gr:#x}\n{d}"));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(4)].join("\n")
    );
}

/// Four threads add to one 128-bit counter with LOCK CMPXCHG16B retry loops in generated code
/// under the engine's Config (the carrier path; game_forms.rs has Config::default): no
/// increment is lost, the carry into the high quadword is atomic with the low one, and the
/// loop's own flags (ADC's carry, the Jcc on ZF) stay right.
#[test]
fn cmpxchg16b_is_atomic_between_threads_under_the_engine_config() {
    const SRC: &str = "
        .globl _f
        _f:
        1:
        mov (%rsi),%rax
        mov 8(%rsi),%rdx
        2:
        mov %rax,%rbx
        mov %rdx,%rcx
        add $1,%rbx
        adc $0,%rcx
        lock cmpxchg16b (%rsi)
        jnz 2b
        adc $0,%r9
        dec %r8
        jnz 1b
        _fe:
    ";
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = &obj.text[obj.sym("f")..obj.sym("fe")];
    // (code and counter in the test window: the engine's Config write-protects translated code
    // pages, which a heap counter beside heap code would share)
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let (base, end_at) = (w.code, w.code + code.len() as u64);
    let start = u64::MAX as u128 - 50_000;
    let line = (w.data + 15) & !15;
    // SAFETY: a 16-byte aligned slot in the window's data area.
    unsafe { (line as *mut u128).write_volatile(start) };
    let (threads, n) = (4u64, 50_000u64);
    let hs: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                let mut emu = Emulator::with_config(Mode::Jit, engine());
                emu.add_exit(end_at);
                let mut cpu = CpuState::new();
                cpu.rip = base;
                cpu.gpr[6] = line;
                cpu.gpr[8] = n;
                // SAFETY: the code reads and writes only the counter in the window.
                let exit = unsafe { emu.run(&mut cpu) };
                assert!(matches!(exit, vmmate_x86::Exit::Boundary(_)), "{exit:?}");
                // (CF after a successful CMPXCHG16B is the ADC's before it, 0 here: R9 stays 0)
                assert_eq!(cpu.gpr[9], 0, "CF changed by CMPXCHG16B");
            })
        })
        .collect();
    for h in hs {
        h.join().expect("thread");
    }
    // SAFETY: as above; the threads are done.
    let end = unsafe { (line as *const u128).read_volatile() };
    assert_eq!(end, start + (threads * n) as u128);
}

fn words(src: &str, c: Config) -> Vec<u32> {
    let obj = testkit::assemble(&format!("_p:\n{}\nret\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble");
    let code = obj.func("p");
    let w = testkit::window();
    // SAFETY: the window is mapped read/write for the life of the process; the caller holds
    // testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(code);
    jit::block_words(c, w.code).expect("block")
}

/// Under the engine's Config the hot path keeps the flags out of RFLAGS: no store to RFLAGS
/// before the CASPAL, and ZF set by CMP, CCMP, RMIF and MRS right after it.
#[test]
fn cmpxchg16b_sets_zf_in_the_carrier() {
    let _g = testkit::lock();
    let str_rflags = |w: u32| w & 0xffff_ffe0 == 0xf900_0000 | (off::RFLAGS / 8) << 10 | 28 << 5;
    let caspal = |w: u32| w & 0xffe0_fc00 == 0x4860_fc00;
    for src in [
        "lock cmpxchg16b 0x40(%rsi); jnz 1f; 1: nop",
        "add %r8,%r9; lock cmpxchg16b 0x40(%rsi); mov 0x50(%rsi),%r14",
        "cmp %r8,%r9; lock cmpxchg16b 0x40(%rsi); pushf; pop %r15",
    ] {
        let w = words(src, engine());
        let at = w.iter().position(|&x| caspal(x)).expect("caspal");
        assert!(
            !w[..at].iter().any(|&x| str_rflags(x)),
            "{src}: RFLAGS stored first"
        );
        // cmp x16, x8; ccmp x17, x1, #0, eq; rmif x7, #28, #0b1011; mrs x7, nzcv
        assert_eq!(
            w[at + 1..at + 5],
            [0xeb08_021f, 0xfa41_0220, 0xba0e_04eb, 0xd53b_4207],
            "{src}"
        );
    }
}
