//! DEFAULT-ON AUDIT: self-modifying code on a carried edge. A caller produces the
//! flags and leaves through an edge (a Jcc not taken on the first run, or a JMP) into a target a
//! host page away whose first instruction writes every flag, so the caller's translation may
//! skip the flags' sources (PF's FRES, AF's FS1, OF) and the carrier holds no live flag. Then
//! the target is rewritten to read them (SETcc, LAHF), by the host between runs (a plain store,
//! the smc write fault) or by the caller itself just before its producer, and the next run must
//! read the producer's flags: the target's new byte, the end flags and AH/DL equal the
//! interpreter's on the rewritten code. Producers of every flag kind and size, under the carrier
//! alone, with FLAGS2 and the edge levers, and the shipping set (tests/difforacle/allon.txt).
//!
//! Its own test binary: smc and the fault handler are process-wide.

#[path = "difforacle/allon.rs"]
mod allon;

use vmmate_x86::jit::{Config, fault, smc};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const SPAN: u64 = 0x10000;
/// The target's first word before the rewrite: `xor %edx,%edx; nop; int3` (every flag written,
/// AF undefined).
const OLD: [u8; 4] = [0x31, 0xd2, 0x90, 0xcc];
/// The rewrites: three bytes that read flags, then INT3 (the exit is at the target + 3).
const READERS: [(&str, [u8; 4]); 8] = [
    ("setb", [0x0f, 0x92, 0xc2, 0xcc]),
    ("seto", [0x0f, 0x90, 0xc2, 0xcc]),
    ("setp", [0x0f, 0x9a, 0xc2, 0xcc]),
    ("sets", [0x0f, 0x98, 0xc2, 0xcc]),
    ("setz", [0x0f, 0x94, 0xc2, 0xcc]),
    ("setl", [0x0f, 0x9c, 0xc2, 0xcc]),
    ("setbe", [0x0f, 0x96, 0xc2, 0xcc]),
    ("lahf", [0x9f, 0x90, 0x90, 0xcc]),
];
/// Producers whose six flags are all defined (CF from the start state for INC/DEC).
const PRODUCERS: [&str; 10] = [
    "cmp %rbx,%rax",
    "add %rbx,%rax",
    "sub %rbx,%rax",
    "adc %rbx,%rax",
    "sbb %rbx,%rax",
    "neg %rax",
    "inc %rax",
    "dec %rax",
    "addb %bl,%al",
    "subw %bx,%ax",
];
/// (rax, rbx) of the second run: carries, overflows, sign changes, zero, odd and even parity,
/// nibble carries.
const INPUTS: [(u64, u64); 6] = [
    (0x7fff_ffff_ffff_ffff, 1),
    (0x8000_0000_0000_0000, 1),
    (0xff, 0x01),
    (0x0f, 0x01),
    (0, 0x8000_0000_0000_0001),
    (0x1234_5678_9abc_def0, 0x1234_5678_9abc_def1),
];
const FLAGS: u64 = 0x8d5;

/// `mov %r8d,(%rsi)` when `guest`: the caller writes the target's first word (R8) itself.
fn source(producer: &str, edge: &str, guest: bool) -> String {
    format!(
        "
.globl _entry
_entry:
    {}
    {producer}
    {edge} Ltarget
    add $0, %ecx
.globl _end
_end:
    nop
.p2align 15
.globl _target
_target:
Ltarget:
    xor %edx,%edx
    nop
    int3
",
        if guest { "mov %r8d,(%rsi)" } else { "nop" }
    )
}

fn map() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own (unmapped by the case).
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            3 * SPAN as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn store(at: u64, bytes: &[u8]) {
    for (i, &c) in bytes.iter().enumerate() {
        // SAFETY: inside the case's mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn run(emu: &mut Emulator, base: u64, target: u64, rax: u64, rbx: u64, word: u32) -> CpuState {
    let mut cpu = CpuState::new();
    cpu.rip = base;
    cpu.gpr[0] = rax;
    cpu.gpr[3] = rbx;
    cpu.gpr[6] = target;
    cpu.gpr[8] = word as u64;
    cpu.set_rflags(0x202);
    // SAFETY: the code lies in the case's mapping; its only store is to the target.
    let e = unsafe { emu.run(&mut cpu) };
    assert!(
        matches!(e, Exit::Boundary(_)),
        "exit {e:x?} at {:#x}",
        cpu.rip
    );
    cpu
}

/// Inputs whose result is zero under `producer` (the first run's JNE is not taken).
fn zero_inputs(producer: &str) -> (u64, u64) {
    match producer.split(' ').next() {
        Some("add" | "adc") => (5, 5u64.wrapping_neg()),
        Some("addb") => (5, 0xfb),
        Some("neg") => (0, 0),
        Some("inc") => (u64::MAX, 0),
        Some("dec") => (1, 0),
        _ => (5, 5),
    }
}

struct Case<'a> {
    what: String,
    producer: &'static str,
    code: &'a [u8],
    target_off: u64,
    end_off: u64,
    taken_first: bool,
    guest: bool,
}

/// One case under `cfg`: a mismatch description, if any.
fn case(c: &Case, reader: &[u8; 4], rax: u64, rbx: u64, cfg: Config) -> Option<String> {
    let m = map();
    let base = m.next_multiple_of(SPAN);
    store(base, c.code);
    let (target, end) = (base + c.target_off, base + c.end_off);
    let ps = smc::page_size();
    assert_ne!(target & !(ps - 1), base & !(ps - 1));
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(end);
    emu.add_exit(target + 3);
    let old = u32::from_le_bytes(OLD);
    let new = u32::from_le_bytes(*reader);
    // the first run: the edge not taken (equal operands) or taken into the old target
    let (a1, b1) = if c.taken_first {
        (rax, rbx)
    } else {
        zero_inputs(c.producer)
    };
    let first = run(&mut emu, base, target, a1, b1, old);
    if !c.taken_first && first.rip != end {
        return Some(format!("{}: the first run took the edge", c.what));
    }
    if !c.guest {
        store(target, reader);
    }
    let got = run(&mut emu, base, target, rax, rbx, new);
    drop(emu);
    // the interpreter on the rewritten code
    store(target, reader);
    let mut interp = Emulator::with_config(Mode::Interp, Config::default());
    interp.add_exit(end);
    interp.add_exit(target + 3);
    let want = run(&mut interp, base, target, rax, rbx, new);
    drop(interp);
    // SAFETY: our mapping, no emulator left that runs it.
    unsafe { libc::munmap(m as *mut libc::c_void, 3 * SPAN as usize) };
    let key = |s: &CpuState| (s.rip - base, s.gpr[0], s.gpr[2] & 0xff, s.rflags() & FLAGS);
    (key(&got) != key(&want)).then(|| {
        format!(
            "{}: (rip, rax, dl, flags) JIT {:x?} interpreter {:x?}",
            c.what,
            key(&got),
            key(&want)
        )
    })
}

fn levers(l: &str) -> Config {
    Config::default()
        .with_levers(l)
        .unwrap_or_else(|| panic!("unknown lever in {l}"))
}

#[test]
fn rewriting_a_carried_edges_target_keeps_the_producers_flags() {
    smc::enable();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfgs = [
        ("default", Config::default()),
        ("nzcv_carrier", levers("nzcv_carrier")),
        (
            "edges+flags2+carrier",
            levers(
                "every,ic,fault_flags,dispatch2,region,statemap,flags2,flagx,flaginl,nzcv_carrier",
            ),
        ),
        ("allon", allon::config()),
    ];
    let mut bad = Vec::new();
    let mut n = 0;
    for p in PRODUCERS {
        for (edge, taken_first) in [("jne", false), ("jmp", true)] {
            for guest in [false, true] {
                let src = source(p, edge, guest);
                let obj =
                    testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}\n{src}"));
                let (e0, t0, x0) = (obj.sym("entry"), obj.sym("target"), obj.sym("end"));
                let code = &obj.text[e0..t0 + OLD.len()];
                for (rname, reader) in &READERS {
                    for (i, &(rax, rbx)) in INPUTS.iter().enumerate() {
                        for (cname, cfg) in &cfgs {
                            // (a JNE whose second run must be taken: the inputs differ)
                            let c = Case {
                                what: format!(
                                    "{p} / {edge} / {} store / {rname} / input {i} / {cname}",
                                    if guest { "guest" } else { "host" }
                                ),
                                producer: p,
                                code,
                                target_off: (t0 - e0) as u64,
                                end_off: (x0 - e0) as u64,
                                taken_first,
                                guest,
                            };
                            n += 1;
                            if let Some(d) = case(&c, reader, rax, rbx, *cfg) {
                                bad.push(d);
                            }
                        }
                    }
                }
            }
        }
    }
    eprintln!("{n} cases, {} mismatches", bad.len());
    assert!(bad.is_empty(), "{} of {n}:\n{}", bad.len(), bad.join("\n"));
}
