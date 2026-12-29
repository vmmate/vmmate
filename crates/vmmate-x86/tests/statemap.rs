//! TIER3 STATEMAP (WP-A, jit/statemap.rs): the state records are found and applied on the
//! raising paths, and translations with records keep the construction rule.
//!
//! `Config::statemap_shadow` (a test hook under `fault_flags`) gives every instruction whose
//! lazy record is a known producer's a pending record naming the same values; the fault paths
//! then rebuild the flags from the record instead of the stored lazy registers. So:
//! - every guest page fault after a flag producer, in each faulting form, ends in the same state
//!   as the interpreter and as the JIT without records, and the fault path's applied counter
//!   moves (a fault path that skipped the record would leave it still);
//! - a store into its own block (the smc self-write exit) applies the store's record;
//! - the publish check holds every translation of these corpora to the construction rule (a
//!   debug build stops at a broken one), and no translation was retried without records.
//!
//! Its own test binary: the guest-fault handlers are process-wide.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{
    Config, JitThread, STATEMAP_APPLIED, STATEMAP_CHECKED, STATEMAP_EAGER, STATEMAP_RETRIES,
    SharedJit, fault, smc,
};
use vmmate_x86::state::reg;
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

/// statemap.rs `path`: FAULT, SMC.
const FAULT: usize = 0;
const SMC: usize = 3;

fn applied(path: usize) -> u64 {
    STATEMAP_APPLIED[path].load(Ordering::Relaxed)
}

fn shadow() -> Config {
    Config {
        fault_flags: true,
        statemap: true,
        statemap_shadow: true,
        // (the eager retranslation path, as before XPERF-XLATECUT: the switch's own test is
        // a_jcc_after_a_producer_is_the_same_with_xlate_jcc_on_and_off)
        xlate_jcc: false,
        ..Config::default()
    }
}

/// Bodies where a Jcc follows the producer and only one of its edges reads the flags before
/// a fault (XPERF-XLATECUT): the fall-through, then the taken edge (DX:
/// the faulting base register, %rdx or %edx).
const JCC_EDGES: &[&str] = &[
    "jz 1f; adc $0, %ecx; mov (DX), %esi; 1: mov (DX), %edi; nop",
    "jc 1f; mov $1, %ecx; mov (DX), %esi; 1: adc $0, %ecx; mov (DX), %edi; nop",
];

/// Config::xlate_jcc on and off against the interpreter over `body(producer, edges)` (x64 or
/// i386): the same exit, registers and flags at the fault; returns the mismatches and the
/// eager retranslations each arm made. Besides the random starts, one start per producer has
/// EAX = EBX = 0 (ZF after most producers: body 0's taken edge) and one EAX = 0xffff_ffff,
/// EBX = 1 (CF after ADD: body 1's taken edge); every body's two edges must both run (the
/// fault's rip tells which).
fn jcc_differential(
    producers: &[&str],
    dx: &str,
    base: u64,
    code: impl Fn(&str) -> Vec<u8>,
    go: impl Fn(&[u8], &CpuState, Config) -> (Exit, CpuState),
    start: impl Fn(&mut Rng) -> CpuState,
) -> (Vec<String>, [u64; 2]) {
    let mut rng = Rng(0x7cc0_5eed);
    let (mut failures, mut eager) = (Vec::new(), [0u64; 2]);
    // (per body: the taken edge ran, the fall-through ran; the taken edge faults at the last
    // MOV, 3 bytes before the end with the NOP)
    let mut edges = [[false; 2]; 2];
    for p in producers {
        for (b, e) in JCC_EDGES.iter().enumerate() {
            let code = code(&format!("add %esi, %edi; {p}; {}", e.replace("DX", dx)));
            for k in 0..5 {
                let mut s = start(&mut rng);
                match k {
                    3 => (s.gpr[reg::RAX], s.gpr[reg::RBX]) = (0, 0),
                    4 => (s.gpr[reg::RAX], s.gpr[reg::RBX]) = (0xffff_ffff, 1),
                    _ => {}
                }
                let (ei, ci) = go(
                    &code,
                    &s,
                    Config {
                        interp_only: true,
                        ..Config::default()
                    },
                );
                assert_eq!(ei, Exit::Fault(Fault::PageFault), "{p}; {e}: interpreter");
                edges[b][usize::from(ci.rip == base + code.len() as u64 - 3)] = true;
                for (k, on) in [false, true].into_iter().enumerate() {
                    let e0 = STATEMAP_EAGER.load(Ordering::Relaxed);
                    let (ej, cj) = go(
                        &code,
                        &s,
                        Config {
                            xlate_jcc: on,
                            ..shadow()
                        },
                    );
                    eager[k] += STATEMAP_EAGER.load(Ordering::Relaxed) - e0;
                    if ej != ei
                        || cj.rip != ci.rip
                        || cj.gpr != ci.gpr
                        || cj.rflags() != ci.rflags()
                    {
                        failures.push(format!(
                            "{p}; {e} (xlate_jcc {on}): {ej:?} rip {:#x} rflags {:#x} vs interpreter rip {:#x} rflags {:#x}",
                            cj.rip,
                            cj.rflags(),
                            ci.rip,
                            ci.rflags()
                        ));
                    }
                }
            }
        }
    }
    for (b, e) in edges.iter().enumerate() {
        assert_eq!(e, &[true; 2], "body {b}: [fall-through, taken] ran");
    }
    (failures, eager)
}

#[test]
fn a_jcc_after_a_producer_is_the_same_with_xlate_jcc_on_and_off() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let r0 = STATEMAP_RETRIES.load(Ordering::Relaxed);
    let (failures, eager) = jcc_differential(
        PRODUCERS,
        "%rdx",
        w.code,
        code_of,
        |c, s, cfg| run(c, s, Mode::Jit, cfg),
        |rng| {
            let mut s = CpuState::new();
            for k in 0..16 {
                s.gpr[k] = match rng.below(3) {
                    0 => rng.u64(),
                    1 => rng.below(4) | (rng.u64() << 62),
                    _ => 0x7fff_ffff + rng.below(3),
                };
            }
            s.gpr[reg::RSP] = w.data + 0x8000;
            s.gpr[reg::RDX] = 0x10;
            s.set_rflags(rng.u64() & 0x8d5 | 2);
            s
        },
    );
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
    // (off retranslates eagerly; the switch makes on the first pass what that would. Under
    // VMMATE_X86_LEVERS_FORCE's fallsb the Jcc does not end its block: its B.cond skips only the
    // taken edge's slot, past no state point, so neither arm retranslates)
    let fallsb = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "fallsb"));
    assert!(
        eager[0] > 0 || fallsb,
        "the off arm made no eager retranslation"
    );
    assert!(
        eager[1] <= eager[0],
        "eager retranslations off {} on {}",
        eager[0],
        eager[1]
    );
    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        r0,
        "a translation broke the rule"
    );
}

fn code_of(body: &str) -> Vec<u8> {
    let o = testkit::assemble(&format!(
        ".globl _t\n_t:\n{}\n.globl _end\n_end:\n",
        body.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{body}: {e}"));
    o.text[o.sym("t")..o.sym("end")].to_vec()
}

/// Run `code` from the testkit window on `start` until it leaves at its end or faults.
fn run(code: &[u8], start: &CpuState, mode: Mode, cfg: Config) -> (Exit, CpuState) {
    let w = testkit::window();
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut c = start.clone();
    c.rip = w.code;
    // SAFETY: code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut c) };
    (exit, c)
}

/// Flag producers the shadow records cover (kinds ADD..SBB), at every operand size.
const PRODUCERS: &[&str] = &[
    "add %ebx, %eax",
    "sub %ebx, %eax",
    "cmp %ebx, %eax",
    "adc %ebx, %eax",
    "sbb %ebx, %eax",
    "and %ebx, %eax",
    "or %ebx, %eax",
    "xor %ebx, %eax",
    "test %ebx, %eax",
    "inc %eax",
    "dec %eax",
    "neg %eax",
    "addb %bl, %al",
    "subw %bx, %ax",
    "add %rbx, %rax",
    "cmp $7, %rax",
    "incb %al",
    "dec %rax",
];

/// Instructions that fault at the unmapped address in RDX (after the producer, so its flags
/// are what the fault reports), loads, stores, read-modify-writes and the stack forms.
const FAULTING: &[&str] = &[
    "mov (%rdx), %ecx",
    "mov %ecx, (%rdx)",
    "add %ecx, (%rdx)",
    "adcl $1, (%rdx)",
    "incl (%rdx)",
    "push (%rdx)",
    "pop (%rdx)",
    "xchg %ecx, (%rdx)",
    "cmpl $3, (%rdx)",
    "movzbl 1(%rdx), %ecx",
    "movdqu (%rdx), %xmm1",
    "lock addl %ecx, (%rdx)",
];

#[test]
fn faults_after_every_producer_rebuild_the_flags_from_the_record() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let mut rng = Rng(0x5747_e3a9);
    let before = applied(FAULT);
    let mut failures = Vec::new();
    for p in PRODUCERS {
        for f in FAULTING {
            // (a second producer first: the record names the last one)
            let code = code_of(&format!("add %esi, %edi; {p}; {f}; nop"));
            for _ in 0..3 {
                let mut s = CpuState::new();
                for k in 0..16 {
                    s.gpr[k] = match rng.below(3) {
                        0 => rng.u64(),
                        1 => rng.below(4) | (rng.u64() << 62),
                        _ => 0x7fff_ffff + rng.below(3),
                    };
                }
                s.gpr[reg::RSP] = w.data + 0x8000;
                s.gpr[reg::RDX] = 0x10;
                s.set_rflags(rng.u64() & 0x8d5 | 2);
                // (the reference: every instruction through the interpreter helper, whose
                // faults the handler takes as the guest's)
                let helper = Config {
                    interp_only: true,
                    ..Config::default()
                };
                let (ei, ci) = run(&code, &s, Mode::Jit, helper);
                let plain = Config {
                    fault_flags: true,
                    ..Config::default()
                };
                let (ep, cp) = run(&code, &s, Mode::Jit, plain);
                let (es, cs) = run(&code, &s, Mode::Jit, shadow());
                assert_eq!(ei, Exit::Fault(Fault::PageFault), "{p}; {f}: interpreter");
                for (what, e, c) in [("fault_flags", ep, &cp), ("statemap shadow", es, &cs)] {
                    if e != ei
                        || c.rip != ci.rip
                        || c.gpr != ci.gpr
                        || c.rflags() != ci.rflags()
                        || c.xmm != ci.xmm
                    {
                        failures.push(format!(
                            "{p}; {f} ({what}): {e:?} rip {:#x} rflags {:#x} vs interpreter {ei:?} rip {:#x} rflags {:#x}",
                            c.rip,
                            c.rflags(),
                            ci.rip,
                            ci.rflags()
                        ));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
    // every producer above has a record at its faulting instruction
    // (but XCHG and LOCK ADD without Config::lock_faultsplit: the branch to their misaligned
    // slow path goes past its state point, which makes them canonical at their start,
    // Tr::sm_eager, so their faults have no record to apply; with it, the default, nothing
    // branches there, the alignment fault resumes in it, and their faults apply theirs too)
    let canonical = if Config::default().lock_faultsplit {
        0
    } else {
        2
    };
    assert_eq!(
        applied(FAULT) - before,
        (3 * PRODUCERS.len() * (FAULTING.len() - canonical)) as u64,
        "records applied"
    );
    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        0,
        "a translation broke the rule"
    );
}

/// The same faults without the test hook: STATEMAP on alone makes no record (no producer of
/// non-canonical state yet), so nothing is applied.
#[test]
fn statemap_alone_applies_nothing() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let code = code_of("add %ebx, %eax; mov (%rdx), %ecx; nop");
    let mut s = CpuState::new();
    s.gpr[reg::RSP] = w.data + 0x8000;
    s.gpr[reg::RDX] = 0x10;
    let cfg = Config {
        fault_flags: true,
        statemap: true,
        ..Config::default()
    };
    let before = applied(FAULT);
    let (e, _) = run(&code, &s, Mode::Jit, cfg);
    assert_eq!(e, Exit::Fault(Fault::PageFault));
    assert_eq!(applied(FAULT), before);
}

fn map() -> u64 {
    let ps = smc::page_size() as usize;
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// A store into its own block after a flag producer (smc_fault's self-write exit): the store's
/// record is applied there, and the run ends as the interpreter's.
#[test]
fn a_self_write_applies_the_stores_record() {
    smc::enable();
    fault::install_guest_faults();
    let m = map();
    let mut stack = [0u64; 64];
    let code = code_of("add %ebx, %eax; movb %bl, 1f+1(%rip); 1: mov $1, %ecx; adc $0, %ecx; nop");
    let mut ends = Vec::new();
    for (k, cfg) in [Config::default(), shadow()].into_iter().enumerate() {
        for (i, &c) in code.iter().enumerate() {
            // SAFETY: inside our mapping (written before any translation of it).
            unsafe { std::ptr::write_volatile((m + i as u64) as *mut u8, c) };
        }
        let end = m + code.len() as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = m;
        cpu.gpr[reg::RSP] = stack.as_mut_ptr() as u64 + 8 * 56;
        cpu.gpr[reg::RAX] = 0xffff_fff0;
        cpu.gpr[reg::RBX] = 0x29;
        let before = applied(SMC);
        // SAFETY: the code and stack above are ours.
        let exit = unsafe { th.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(end), "config {k}");
        if k == 1 {
            assert!(applied(SMC) > before, "the self-write applied no record");
        }
        ends.push((cpu.gpr, cpu.rflags()));
    }
    assert_eq!(ends[0], ends[1]);
    // the patched immediate (0x29), plus the carry of the ADD
    assert_eq!(ends[1].0[reg::RCX], 0x2a);
}

// ---- i386 guests (WoW64): the same faults and self-write from the i386 window ----

/// The i386 window's code region (runs where the window below 4 GiB can be mapped, on macOS in
/// the signed runner).
fn code32(body: &str) -> Vec<u8> {
    testkit::assemble(&format!(
        ".code32\n_p:\n{}\n_e:\n",
        body.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{body}: {e}"))
    .func("p")
    .to_vec()
}

/// Run i386 `code` from the i386 window on `start` (bits32) until it leaves at its end or faults.
fn run32(code: &[u8], start: &CpuState, mut cfg: Config) -> (Exit, CpuState) {
    let w = testkit::window32();
    // SAFETY: the i386 window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    cfg.bits32 = true;
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut c = start.clone();
    c.bits32 = 1;
    c.rip = w.code;
    // SAFETY: code, data and stack live in the i386 window.
    let exit = unsafe { emu.run(&mut c) };
    (exit, c)
}

const PRODUCERS32: &[&str] = &[
    "add %ebx, %eax",
    "sub %ebx, %eax",
    "cmp %ebx, %eax",
    "adc %ebx, %eax",
    "sbb %ebx, %eax",
    "and %ebx, %eax",
    "or %ebx, %eax",
    "xor %ebx, %eax",
    "test %ebx, %eax",
    "inc %eax",
    "dec %eax",
    "neg %eax",
    "addb %bl, %al",
    "subw %bx, %ax",
    "cmp $7, %eax",
    "incb %al",
];

const FAULTING32: &[&str] = &[
    "mov (%edx), %ecx",
    "mov %ecx, (%edx)",
    "add %ecx, (%edx)",
    "adcl $1, (%edx)",
    "incl (%edx)",
    "push (%edx)",
    "pop (%edx)",
    "xchg %ecx, (%edx)",
    "cmpl $3, (%edx)",
    "movzbl 1(%edx), %ecx",
    "movdqu (%edx), %xmm1",
    "lock addl %ecx, (%edx)",
];

/// i386: Config::xlate_jcc on and off end as the interpreter.
#[test]
fn i386_a_jcc_after_a_producer_is_the_same_with_xlate_jcc_on_and_off() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    let r0 = STATEMAP_RETRIES.load(Ordering::Relaxed);
    let (failures, eager) = jcc_differential(PRODUCERS32, "%edx", w.code, code32, run32, |rng| {
        let mut s = CpuState::new();
        for k in 0..8 {
            s.gpr[k] = match rng.below(3) {
                0 => rng.u64() & 0xffff_ffff,
                1 => rng.below(4) | (rng.below(4) << 30),
                _ => 0x7fff_ffff + rng.below(3),
            };
        }
        s.gpr[reg::RSP] = w.data + 0x8000;
        s.gpr[reg::RDX] = 0x10;
        s.set_rflags(rng.u64() & 0x8d5 | 2);
        s
    });
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(eager[0] > 0, "the off arm made no eager retranslation");
    assert!(
        eager[1] <= eager[0],
        "eager retranslations off {} on {}",
        eager[0],
        eager[1]
    );
    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        r0,
        "a translation broke the rule"
    );
}

/// i386: every guest page fault after a flag producer ends as the interpreter helper's, with
/// the record applied.
#[test]
fn i386_faults_after_every_producer_rebuild_the_flags_from_the_record() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    let mut rng = Rng(0x1386_e3a9);
    let before = applied(FAULT);
    let mut failures = Vec::new();
    for p in PRODUCERS32 {
        for f in FAULTING32 {
            let code = code32(&format!("add %esi, %edi; {p}; {f}; nop"));
            for _ in 0..3 {
                let mut s = CpuState::new();
                for k in 0..8 {
                    s.gpr[k] = match rng.below(3) {
                        0 => rng.u64() & 0xffff_ffff,
                        1 => rng.below(4) | (rng.below(4) << 30),
                        _ => 0x7fff_ffff + rng.below(3),
                    };
                }
                s.gpr[reg::RSP] = w.data + 0x8000;
                s.gpr[reg::RDX] = 0x10;
                s.set_rflags(rng.u64() & 0x8d5 | 2);
                let helper = Config {
                    interp_only: true,
                    ..Config::default()
                };
                let (ei, ci) = run32(&code, &s, helper);
                let plain = Config {
                    fault_flags: true,
                    ..Config::default()
                };
                let (ep, cp) = run32(&code, &s, plain);
                let (es, cs) = run32(&code, &s, shadow());
                assert_eq!(ei, Exit::Fault(Fault::PageFault), "{p}; {f}: interpreter");
                for (what, e, c) in [("fault_flags", ep, &cp), ("statemap shadow", es, &cs)] {
                    if e != ei
                        || c.rip != ci.rip
                        || c.gpr[..8] != ci.gpr[..8]
                        || c.rflags() != ci.rflags()
                        || c.xmm[..8] != ci.xmm[..8]
                    {
                        failures.push(format!(
                            "{p}; {f} ({what}): {e:?} rip {:#x} rflags {:#x} vs interpreter {ei:?} rip {:#x} rflags {:#x}",
                            c.rip,
                            c.rflags(),
                            ci.rip,
                            ci.rflags()
                        ));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
    // (but XCHG and LOCK ADD without Config::lock_faultsplit, as in the x86-64 test above)
    let canonical = if Config::default().lock_faultsplit {
        0
    } else {
        2
    };
    assert_eq!(
        applied(FAULT) - before,
        (3 * PRODUCERS32.len() * (FAULTING32.len() - canonical)) as u64,
        "records applied"
    );
    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        0,
        "a translation broke the rule"
    );
}

/// i386: a store into its own block after a flag producer (the self-write exit) applies the
/// store's record, from a page in the low 4 GiB.
#[test]
fn i386_a_self_write_applies_the_stores_record() {
    if testkit::skip_i386() {
        return;
    }
    smc::enable();
    fault::install_guest_faults();
    let ps = smc::page_size() as usize;
    let m = testkit::map_fixed(0x3e00_0000, ps).expect("the low page is taken");
    let w = testkit::window32();
    // (absolute: i386 has no RIP-relative form) the MOV ECX's address: after ADD (2 bytes) and the store (6 bytes)
    let imm = m + 8;
    let code = code32(&format!(
        "add %ebx, %eax; movb %bl, {:#x}; mov $1, %ecx; adc $0, %ecx; nop",
        imm + 1
    ));
    assert_eq!(code[8], 0xb9, "layout");
    let mut ends = Vec::new();
    for (k, mut cfg) in [Config::default(), shadow()].into_iter().enumerate() {
        cfg.bits32 = true;
        for (i, &c) in code.iter().enumerate() {
            // SAFETY: inside our mapping (written before any translation of it).
            unsafe { std::ptr::write_volatile((m + i as u64) as *mut u8, c) };
        }
        let end = m + code.len() as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.bits32 = 1;
        cpu.rip = m;
        cpu.gpr[reg::RSP] = w.data + 0x8000;
        cpu.gpr[reg::RAX] = 0xffff_fff0;
        cpu.gpr[reg::RBX] = 0x29;
        let before = applied(SMC);
        // SAFETY: the code and stack above are ours.
        let exit = unsafe { th.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(end), "config {k}");
        if k == 1 {
            assert!(applied(SMC) > before, "the self-write applied no record");
        }
        ends.push((cpu.gpr, cpu.rflags()));
    }
    assert_eq!(ends[0], ends[1]);
    assert_eq!(ends[1].0[reg::RCX], 0x2a);
}

// ---- the ARM64EC boundary: native calls out of STATEMAP blocks ----

/// The arithmetic flags of a 32-bit ADD.
fn add32_flags(a: u64, b: u64) -> u64 {
    let (a, b) = (a as u32, b as u32);
    let r = a.wrapping_add(b);
    u64::from(r < a)
        | u64::from((r as u8).count_ones().is_multiple_of(2)) << 2
        | u64::from((a ^ b ^ r) & 0x10 != 0) << 4
        | u64::from(r == 0) << 6
        | u64::from(r >> 31) << 7
        | u64::from(((a ^ r) & (b ^ r)) >> 31 != 0) << 11
}

// A native ARM64EC callee and its entry thunk (as tests/native_fpcr.rs: ec_call enters the
// thunk with x9 = the function, x30 = the guest return address; the thunk returns through
// `CpuState::resume`). vmm_sm_sum: RAX (x8) = RCX (x0) + RDX (x1); it clobbers NZCV and v16-v31,
// which AAPCS64 lets any native callee do.
macro_rules! ec_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!($p, "vmm_sm_block:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_sm_sum) + 1"),
            concat!(".globl ", $p, "vmm_sm_sum"),
            $alt,
            concat!($p, "vmm_sm_sum:"),
            "add x8, x0, x1",
            "cmn x8, #1",
            "movi v16.16b, #0x5a",
            "movi v24.16b, #0x5a",
            "movi v27.16b, #0x5a",
            "movi v31.16b, #0x5a",
            "ret",
            resume = const std::mem::offset_of!(CpuState, resume),
        );
    };
}
#[cfg(target_os = "macos")]
ec_code!("_", ".alt_entry _vmm_sm_sum");
#[cfg(not(target_os = "macos"))]
ec_code!("", "");

unsafe extern "C" {
    fn vmm_sm_sum();
}

/// x64 (ARM64EC): a native call out of a STATEMAP block and back, twice (the second return
/// stays in generated code), then a producer and a load that faults or not. The state across
/// the call (the callee's result, the registers and XMM the callee leaves alone, the flags
/// after it) and at the fault is the same with records as without, the fault applies its
/// record, and no translation around the call broke the rule.
#[test]
fn x64_native_calls_out_of_a_statemap_block_keep_the_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let f = vmm_sm_sum as *const () as u64;
    if f >> 47 != 0 {
        eprintln!(
            "SKIP x64_native_calls_out_of_a_statemap_block_keep_the_state: the callee at {f:#x} lies outside the EC bitmap's 47-bit space (a PIE loaded high, as in Docker at 0xaaaa...)"
        );
        return;
    }
    let code = code_of(&format!(
        "mov $2, %r12d; \
         0: add %esi, %edi; movabs ${f:#x}, %rax; call *%rax; add %ebx, %eax; \
         mov %eax, %r13d; dec %r12d; jnz 0b; \
         add %ebx, %eax; mov (%r8), %ecx; nop"
    ));
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    // the EC code map (bit (a >> 12) & 7 of byte a >> 15): the callee's page
    let len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
    let end = w.code + code.len() as u64;
    let mut rng = Rng(0xec5_7a7e);
    let mut failures = Vec::new();
    let before = applied(FAULT);
    let mut faults = 0;
    for round in 0..24 {
        let mut s = CpuState::new();
        for k in 0..16 {
            s.gpr[k] = rng.u64();
        }
        for x in &mut s.xmm[..16] {
            *x = [rng.u64(), rng.u64()];
        }
        s.gpr[reg::RSP] = w.data + 0x8000;
        let faulting = round % 2 == 0;
        s.gpr[8] = if faulting { 0x10 } else { w.data + 0x100 };
        s.set_rflags(rng.u64() & 0x8d5 | 2);
        let mut ends = Vec::new();
        for cfg in [
            Config {
                inline_ec: true,
                fault_flags: true,
                ..Config::default()
            },
            Config {
                inline_ec: true,
                ..shadow()
            },
        ] {
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(end);
            emu.set_ec_bitmap(map as u64);
            let mut c = Box::new(s.clone());
            c.rip = w.code;
            // SAFETY: code, data and stack live in the window; the callee is this binary's.
            let e = unsafe { emu.run(&mut c) };
            ends.push((e, c));
        }
        let (rcx, rdx, rbx) = (s.gpr[1], s.gpr[2], s.gpr[3]);
        let sum = rcx.wrapping_add(rdx) as u32 as u64;
        let r13 = (sum as u32).wrapping_add(rbx as u32) as u64;
        let want_exit = if faulting {
            Exit::Fault(Fault::PageFault)
        } else {
            Exit::Boundary(end)
        };
        for (k, (e, c)) in ends.iter().enumerate() {
            let what = if k == 0 {
                "no records"
            } else {
                "statemap shadow"
            };
            let bad = *e != want_exit
                || c.gpr[13] != r13
                || c.gpr[reg::RAX] & 0xffff_ffff != (r13 as u32).wrapping_add(rbx as u32) as u64
                || c.rflags() & 0x8d5 != add32_flags(r13, rbx)
                || [3, 6, 14, 15].iter().any(|&r| c.gpr[r] != s.gpr[r])
                || c.xmm[..16] != s.xmm[..16];
            if bad {
                failures.push(format!(
                    "round {round} ({what}): {e:?} r13 {:#x} (want {r13:#x}) rflags {:#x} (want {:#x})",
                    c.gpr[13],
                    c.rflags() & 0x8d5,
                    add32_flags(r13, rbx)
                ));
            }
        }
        let (a, b) = (&ends[0].1, &ends[1].1);
        if a.rip != b.rip || a.gpr != b.gpr || a.rflags() != b.rflags() || a.xmm != b.xmm {
            failures.push(format!("round {round}: the two configurations end apart"));
        }
        faults += usize::from(faulting);
    }
    // SAFETY: the mapping made above, which no emulator reads any more.
    unsafe { libc::munmap(map, len) };
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        applied(FAULT) - before >= faults as u64,
        "records applied at {} of {faults} faults after the native calls",
        applied(FAULT) - before
    );
    assert_eq!(STATEMAP_RETRIES.load(Ordering::Relaxed), 0);
}

static SEEN: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The native stand-in bound at `Lf`: records EBX, ESI, EDI and the arithmetic flags it is
/// called with, and returns ECX + EDX.
unsafe extern "C" fn sum32(
    st: *mut CpuState,
    _: u64,
    ecx: u64,
    edx: u64,
    _: u64,
) -> vmmate_x86::jit::native::NativeRet {
    // SAFETY: the stub passes the guest state, valid for the call.
    let s = unsafe { &*st };
    for (k, v) in [s.gpr[3], s.gpr[6], s.gpr[7], s.rflags() & 0x8d5]
        .into_iter()
        .enumerate()
    {
        SEEN[k].store(v, Ordering::Relaxed);
    }
    vmmate_x86::jit::native::NativeRet::ret(ecx.wrapping_add(edx) as u32, 0)
}

/// i386 (the ncall stub, a T1 binding at a direct call): a native call out of a STATEMAP block
/// sees the guest state of the call (the flags the producer before it left), its result
/// comes back, and a fault after it applies its record; the same with records as without.
#[test]
fn i386_native_calls_out_of_a_statemap_block_keep_the_state() {
    if testkit::skip_i386() {
        return;
    }
    use vmmate_x86::jit::native::{Intrinsic, NativeBind, WINDOW_PRE};
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code32(
        "add %esi, %edi; call Lf; add %ebx, %eax; \
         add %esi, %edi; call Lf; add %ebx, %eax; \
         mov (%ebp), %ecx; jmp 7f; \
         .p2align 6; nop; nop; nop; nop; nop; Lf: mov $3, %eax; ret; 7: nop",
    );
    let w = testkit::window32();
    let f = code
        .windows(6)
        .position(|b| b == [0xb8, 3, 0, 0, 0, 0xc3])
        .expect("Lf") as u64;
    let end = w.code + code.len() as u64;
    let mut rng = Rng(0x1386_ec00);
    let mut failures = Vec::new();
    let before = applied(FAULT);
    let mut faults = 0;
    for round in 0..24 {
        let mut s = CpuState::new();
        for k in 0..8 {
            s.gpr[k] = rng.u64() & 0xffff_ffff;
        }
        s.gpr[reg::RSP] = w.data + 0x8000;
        let faulting = round % 2 == 0;
        s.gpr[reg::RBP] = if faulting { 0x10 } else { w.data + 0x100 };
        s.set_rflags(rng.u64() & 0x8d5 | 2);
        let mut ends = Vec::new();
        for mut cfg in [
            Config {
                fault_flags: true,
                ..Config::default()
            },
            shadow(),
        ] {
            cfg.bits32 = true;
            // SAFETY: the i386 window is ours while the testkit lock is held.
            let mem = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
            mem.fill(0xcc);
            mem[..code.len()].copy_from_slice(&code);
            let lo = (f - WINDOW_PRE) as usize;
            let head = u128::from_le_bytes(mem[lo..lo + 16].try_into().unwrap());
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(end);
            assert!(emu.bind_native(
                w.code + f,
                NativeBind {
                    f: Some(sum32),
                    ctx: 0,
                    intrinsic: Intrinsic::None,
                    leaf: false,
                    head,
                    keep: u128::MAX,
                    aux: 0,
                    thunk: 0,
                    thunk_expect: 0,
                    stable_id: 0,
                }
            ));
            for v in &SEEN {
                v.store(u64::MAX, Ordering::Relaxed);
            }
            let mut c = s.clone();
            c.bits32 = 1;
            c.rip = w.code;
            // SAFETY: the code and the stack live in the i386 window; sum32 is ours.
            let e = unsafe { emu.run(&mut c) };
            let seen: Vec<u64> = SEEN.iter().map(|v| v.load(Ordering::Relaxed)).collect();
            ends.push((e, c, seen));
        }
        let (ecx, edx, ebx, esi, edi) = (s.gpr[1], s.gpr[2], s.gpr[3], s.gpr[6], s.gpr[7]);
        let edi1 = (edi as u32).wrapping_add(esi as u32) as u64;
        let edi2 = (edi1 as u32).wrapping_add(esi as u32) as u64;
        let sum = (ecx as u32).wrapping_add(edx as u32) as u64;
        let want_seen = vec![ebx, esi, edi2, add32_flags(edi1, esi)];
        let want_exit = if faulting {
            Exit::Fault(Fault::PageFault)
        } else {
            Exit::Boundary(end)
        };
        for (k, (e, c, seen)) in ends.iter().enumerate() {
            let what = if k == 0 {
                "no records"
            } else {
                "statemap shadow"
            };
            if *e != want_exit
                || *seen != want_seen
                || c.gpr[reg::RAX] != (sum as u32).wrapping_add(ebx as u32) as u64
                || c.gpr[7] != edi2
                || c.rflags() & 0x8d5 != add32_flags(sum, ebx)
            {
                failures.push(format!(
                    "round {round} ({what}): {e:?} seen {seen:x?} (want {want_seen:x?}) eax {:#x} rflags {:#x}",
                    c.gpr[reg::RAX],
                    c.rflags() & 0x8d5
                ));
            }
        }
        let (a, b) = (&ends[0].1, &ends[1].1);
        if a.rip != b.rip || a.gpr[..8] != b.gpr[..8] || a.rflags() != b.rflags() {
            failures.push(format!("round {round}: the two configurations end apart"));
        }
        faults += usize::from(faulting);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        applied(FAULT) - before >= faults as u64,
        "records applied at {} of {faults} faults after the native calls",
        applied(FAULT) - before
    );
    assert_eq!(STATEMAP_RETRIES.load(Ordering::Relaxed), 0);
}

/// Direct and indirect calls, indirect jumps and returns after flag producers (the table probe
/// and the inline caches), then a fault: the same as the interpreter helper with records, and
/// every translation keeps the construction rule (records made canonical before each transfer).
fn transfers(bits32: bool) {
    let x64 = "add %esi, %edi; call 1f; add %ebx, %eax; lea 2f(%rip), %rcx; cmp %ebx, %eax; \
               jmp *%rcx; 1: sub %ebx, %eax; ret; \
               2: lea 1b(%rip), %rcx; add %esi, %eax; call *%rcx; \
               lea 3f(%rip), %rcx; push %rcx; xor %ebx, %eax; ret; \
               3: add %esi, %eax; mov (%rdx), %ecx; nop";
    let x86 = "add %esi, %edi; call 1f; add %ebx, %eax; call 0f; 0: pop %ecx; \
               add $(2f-0b), %ecx; cmp %ebx, %eax; jmp *%ecx; 1: sub %ebx, %eax; ret; \
               2: sub $(2b-1b), %ecx; add %esi, %eax; call *%ecx; \
               add $(3f-1b), %ecx; push %ecx; xor %ebx, %eax; ret; \
               3: add %esi, %eax; mov (%edx), %ecx; nop";
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    };
    let mut rng = Rng(0x7a45_0000 + u64::from(bits32));
    let before = applied(FAULT);
    let mut failures = Vec::new();
    for round in 0..16 {
        let mut s = CpuState::new();
        for k in 0..16 {
            s.gpr[k] = rng.u64() & if bits32 { 0xffff_ffff } else { u64::MAX };
        }
        s.gpr[reg::RSP] = w.data + 0x8000;
        s.gpr[reg::RDX] = 0x10;
        s.set_rflags(rng.u64() & 0x8d5 | 2);
        let go = |cfg: Config| {
            if bits32 {
                run32(&code32(x86), &s, cfg)
            } else {
                run(&code_of(x64), &s, Mode::Jit, cfg)
            }
        };
        let (ei, ci) = go(Config {
            interp_only: true,
            ..Config::default()
        });
        assert_eq!(
            ei,
            Exit::Fault(Fault::PageFault),
            "round {round}: interpreter"
        );
        let ic = Config {
            ic_calls: true,
            ic_jumps: true,
            ..shadow()
        };
        for (what, cfg) in [
            ("statemap shadow", shadow()),
            ("shadow with inline caches", ic),
        ] {
            let (e, c) = go(cfg);
            let n = if bits32 { 8 } else { 16 };
            if e != ei || c.rip != ci.rip || c.gpr[..n] != ci.gpr[..n] || c.rflags() != ci.rflags()
            {
                failures.push(format!(
                    "round {round} ({what}): {e:?} rip {:#x} rflags {:#x} vs {ei:?} rip {:#x} rflags {:#x}",
                    c.rip,
                    c.rflags(),
                    ci.rip,
                    ci.rflags()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        applied(FAULT) - before >= 32,
        "records applied at {} faults",
        applied(FAULT) - before
    );
    assert_eq!(STATEMAP_RETRIES.load(Ordering::Relaxed), 0);
}

#[test]
fn x64_calls_jumps_and_returns_after_producers_keep_the_rule() {
    transfers(false);
}

#[test]
fn i386_calls_jumps_and_returns_after_producers_keep_the_rule() {
    if testkit::skip_i386() {
        return;
    }
    transfers(true);
}

/// The check mode (VMMATE_X86_STATEMAP_CHECK, run over the translation corpus by
/// scripts/x86-linux-jit-tests.py) on this file's corpus, x64 then i386: every block is
/// translated with STATEMAP off and on, and under fault_flags without records and with a record
/// at every producer; the codes are the same word for word (else it panics).
#[test]
fn statemap_makes_no_code_in_any_block() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    vmmate_x86::jit::set_statemap_check(Some(true));
    let before = STATEMAP_CHECKED.load(Ordering::Relaxed);
    let mut s = CpuState::new();
    s.gpr[reg::RSP] = w.data + 0x8000;
    s.gpr[reg::RDX] = 0x10;
    for p in PRODUCERS {
        for f in FAULTING {
            let code = code_of(&format!("add %esi, %edi; {p}; {f}; nop"));
            run(&code, &s, Mode::Jit, Config::default());
        }
    }
    if !testkit::skip_i386() {
        let w = testkit::window32();
        s.gpr[reg::RSP] = w.data + 0x8000;
        for p in PRODUCERS32 {
            for f in FAULTING32 {
                let code = code32(&format!("add %esi, %edi; {p}; {f}; nop"));
                run32(&code, &s, Config::default());
            }
        }
    }
    vmmate_x86::jit::set_statemap_check(None);
    let n = STATEMAP_CHECKED.load(Ordering::Relaxed) - before;
    assert!(
        n >= (PRODUCERS.len() * FAULTING.len()) as u64,
        "{n} blocks checked"
    );
    assert_eq!(STATEMAP_RETRIES.load(Ordering::Relaxed), 0);
}

#[test]
fn statemap_check_with_mmx_levers_keeps_code_identity() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            vmmate_x86::jit::set_statemap_check(None);
        }
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let _reset = Reset;
    vmmate_x86::jit::set_statemap_check(Some(true));
    let before = STATEMAP_CHECKED.load(Ordering::Relaxed);
    let mut s = CpuState::new();
    s.gpr[reg::RSP] = w.data + 0x8000;
    s.gpr[reg::RDI] = w.data + 0x100;
    let code = code_of("paddd %mm1, %mm2; mov (%rdi), %eax; nop");
    let cfg = Config {
        fault_flags: true,
        mmx_lazy: true,
        mmxv: true,
        mmxwb: true,
        mmxr: true,
        ..Config::default()
    };
    let (exit, _) = run(&code, &s, Mode::Jit, cfg);
    assert_eq!(exit, Exit::Boundary(w.code + code.len() as u64));
    assert!(STATEMAP_CHECKED.load(Ordering::Relaxed) > before);
}

/// Two pages, the lower one a guard (PROT_NONE): the upper one's start is a stack top whose
/// next push faults (a PAGE_GUARD page or a stack that must grow, as Wine sees both: an access
/// violation at the guard). `low`: below 4 GiB (i386).
fn guard_pages(low: bool) -> u64 {
    let ps = smc::page_size() as usize;
    let m = if low {
        testkit::map_fixed(0x3e20_0000, 2 * ps).expect("the low guard pages are taken")
            as *mut libc::c_void
    } else {
        // SAFETY: a fresh anonymous mapping of our own, kept for the process.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 * ps,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p
    };
    // SAFETY: the lower page of that mapping.
    assert_eq!(unsafe { libc::mprotect(m, ps, libc::PROT_NONE) }, 0);
    m as u64 + ps as u64
}

/// Stack accesses into a guard page after every producer (pushes, PUSHF, CALL's return address,
/// a store below RSP): the fault, its address and the flags are the interpreter helper's, with
/// the record applied at each.
fn guard_faults(bits32: bool) {
    static TOPS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let top = {
        let t = TOPS.get_or_init(|| (guard_pages(false), 0));
        if bits32 {
            static LOW: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
            *LOW.get_or_init(|| guard_pages(true))
        } else {
            t.0
        }
    };
    let forms64 = [
        "push %rcx",
        "pushfq",
        "call 1f; 1: nop",
        "mov %ecx, -8(%rsp)",
    ];
    let forms32 = [
        "push %ecx",
        "pushfl",
        "call 1f; 1: nop",
        "mov %ecx, -4(%esp)",
    ];
    let mut rng = Rng(0x6a7d_0000 + u64::from(bits32));
    let before = applied(FAULT);
    let mut failures = Vec::new();
    let mut per_form = [0u64; 4];
    let producers: &[&str] = if bits32 { PRODUCERS32 } else { PRODUCERS };
    for p in producers {
        for (fi, f) in (if bits32 { forms32 } else { forms64 })
            .into_iter()
            .enumerate()
        {
            let body = format!("add %esi, %edi; {p}; {f}; nop");
            let mut s = CpuState::new();
            for k in 0..16 {
                s.gpr[k] = rng.u64() & if bits32 { 0xffff_ffff } else { u64::MAX };
            }
            s.gpr[reg::RSP] = top;
            s.set_rflags(rng.u64() & 0x8d5 | 2);
            let go = |cfg: Config| {
                if bits32 {
                    run32(&code32(&body), &s, cfg)
                } else {
                    run(&code_of(&body), &s, Mode::Jit, cfg)
                }
            };
            let (ei, ci) = go(Config {
                interp_only: true,
                ..Config::default()
            });
            assert_eq!(ei, Exit::Fault(Fault::PageFault), "{p}; {f}: interpreter");
            let was = applied(FAULT);
            let (es, cs) = go(shadow());
            per_form[fi] += applied(FAULT) - was;
            let n = if bits32 { 8 } else { 16 };
            if es != ei
                || cs.rip != ci.rip
                || cs.gpr[..n] != ci.gpr[..n]
                || cs.rflags() != ci.rflags()
                || cs.fault_addr != ci.fault_addr
            {
                failures.push(format!(
                    "{p}; {f}: {es:?} rip {:#x} rflags {:#x} at {:#x} vs {ei:?} rip {:#x} rflags {:#x} at {:#x}",
                    cs.rip,
                    cs.rflags(),
                    cs.fault_addr,
                    ci.rip,
                    ci.rflags(),
                    ci.fault_addr
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let _ = before;
    // (PUSHF runs through the interpreter helper, which the state reaches canonical: its fault
    // has no record to apply)
    let n = producers.len() as u64;
    assert_eq!(
        per_form,
        [n, 0, n, n],
        "records applied at guard faults, per form"
    );
    assert_eq!(STATEMAP_RETRIES.load(Ordering::Relaxed), 0);
}

#[test]
fn x64_stack_faults_at_a_guard_page_apply_the_record() {
    guard_faults(false);
}

#[test]
fn i386_stack_faults_at_a_guard_page_apply_the_record() {
    if testkit::skip_i386() {
        return;
    }
    guard_faults(true);
}

/// A block that ends before an instruction tier 1 stops at (OUT, privileged: the dispatcher
/// raises it) after a producer: its fall-through exit runs under the producer's record (the
/// shape Linux hosts reached by running a native callee above 2^47 as x86 code.
/// The exit keeps the construction rule and the flags at the raise are the
/// interpreter's.
#[test]
fn a_block_that_stops_before_a_privileged_instruction_keeps_the_rule() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let mut rng = Rng(0x0e7_5700);
    let retries = STATEMAP_RETRIES.load(Ordering::Relaxed);
    let mut failures = Vec::new();
    for body in [
        "add %esi, %edi; push %rax; out %eax, $2",
        "add %ecx, 8(%rbx); push %rax; out %eax, $2",
        "sub %esi, %edi; hlt",
        "add %esi, %edi; nop; cli",
    ] {
        let code = code_of(body);
        for round in 0..4 {
            let mut s = CpuState::new();
            for k in 0..16 {
                s.gpr[k] = rng.u64();
            }
            s.gpr[reg::RSP] = w.data + 0x8000;
            s.gpr[reg::RBX] = w.data + 0x100;
            s.set_rflags(rng.u64() & 0x8d5 | 2);
            let m = rng.u64() as u32;
            // SAFETY: the window's data, ours under the lock (each run starts from the same word)
            let reset = || unsafe { ((w.data + 0x108) as *mut u32).write(m) };
            reset();
            let (ei, ci) = run(
                &code,
                &s,
                Mode::Jit,
                Config {
                    interp_only: true,
                    ..Config::default()
                },
            );
            for (name, cfg) in [
                (
                    "fault_flags",
                    Config {
                        fault_flags: true,
                        ..Config::default()
                    },
                ),
                ("shadow", shadow()),
                (
                    "flags2",
                    Config {
                        fault_flags: true,
                        statemap: true,
                        flags2: true,
                        ..Config::default()
                    },
                ),
            ] {
                reset();
                let (e, c) = run(&code, &s, Mode::Jit, cfg);
                if e != ei
                    || c.gpr != ci.gpr
                    || c.rip != ci.rip
                    || c.rflags() & 0x8d5 != ci.rflags() & 0x8d5
                {
                    failures.push(format!(
                        "{body} round {round} {name}: {e:?} rip {:#x} rflags {:#x} vs {ei:?} rip {:#x} rflags {:#x}",
                        c.rip,
                        c.rflags(),
                        ci.rip,
                        ci.rflags()
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        retries,
        "a translation broke the construction rule and was retried without records"
    );
}
