//! NZCV-CARRIER: the x86 flags in host NZCV (C = NOT CF),
//! PF's source in FRES and AF's in FS1 at every tier-1 block edge. Every producer kind and size
//! crosses every kind of edge (a direct link, both arms of a block-ending Jcc, a parity Jcc, JMP,
//! CALL, RET through the ring, indirect JMP and CALL through the table or an inline cache, back
//! edges to the block's own entry) into consumers that read the carrier at the entry (Jcc,
//! SETcc, ADC's carry, LAHF, PUSHF); the end state equals the interpreter's. A second pass
//! faults right after the edge (the target's first instruction loads through RDI = 0x10): the
//! state at the fault, flags included, equals the interpreter helper's. Each case has an i386
//! arm (32-bit code in the i386 window, testkit::window32: Linux, or macOS with the entitled
//! runner; elsewhere it skips).

use vmmate_x86::jit::{Config, SharedJit, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// CF PF AF ZF SF OF and DF.
const FLAGS: u64 = 0x8d5 | 0x400;

const LEVERS: &[&str] = &[
    "nzcv_carrier",
    "fault_flags,nzcv_carrier",
    "every,ic,fault_flags,statemap,flags2,nzcv_carrier",
    "every,ic,fault_flags,dispatch2,statemap,flags2,flagx,flaginl,nzcv_carrier",
    "every,fault_flags,region,nzcv_carrier",
    "every,ic,tier2,nzcv_carrier",
    "every,fault_flags,unit:64,nzcv_carrier",
    "every,ic,fault_flags,dispatch2,call_cont,tier2,t2func_callout,nzcv_carrier",
];

/// The i386 arm's: LEVERS with tier 2 for 32-bit code (Config::tier2_i386).
const LEVERS32: &[&str] = &[
    "nzcv_carrier",
    "fault_flags,nzcv_carrier",
    "every,ic,fault_flags,statemap,flags2,nzcv_carrier",
    "every,ic,fault_flags,dispatch2,statemap,flags2,flagx,flaginl,nzcv_carrier",
    "every,fault_flags,region,nzcv_carrier",
    "every,ic,tier2,tier2_i386,nzcv_carrier",
    "every,fault_flags,unit:64,nzcv_carrier",
];

/// One guest architecture's cases.
struct Isa {
    bits32: bool,
    levers: &'static [&'static str],
    producers: &'static [&'static str],
    consumers: &'static [&'static str],
    edges: &'static [&'static str],
    /// The target's first instruction in the fault pass (a load through RDI = 0x10).
    fault: &'static str,
    back_edges: &'static [&'static str],
    hot_loops: &'static [&'static str],
}

const X64: Isa = Isa {
    bits32: false,
    levers: LEVERS,
    producers: PRODUCERS,
    consumers: CONSUMERS,
    edges: EDGES,
    fault: "mov (%rdi),%eax",
    back_edges: BACK_EDGES,
    hot_loops: HOT_LOOPS,
};

const I386: Isa = Isa {
    bits32: true,
    levers: LEVERS32,
    producers: PRODUCERS32,
    consumers: CONSUMERS32,
    edges: EDGES32,
    fault: "mov (%edi),%eax",
    back_edges: BACK_EDGES32,
    hot_loops: HOT_LOOPS32,
};

fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

fn setup() -> Option<std::sync::MutexGuard<'static, ()>> {
    if !vmmate_x86::jit::has_flagm() {
        // (every Apple core from M1 on has it: a Mac without it is a detection bug)
        if cfg!(target_os = "macos") {
            panic!("FEAT_FlagM not detected on macOS");
        }
        eprintln!("carrier: no FEAT_FlagM on this host, the switch reads as off: skipped");
        return None;
    }
    fault::install_guest_faults();
    Some(testkit::lock())
}

fn asm_all(bodies: &[String], bits32: bool) -> Vec<Vec<u8>> {
    let mut src = String::from(if bits32 { ".code32\n" } else { "" });
    for (n, b) in bodies.iter().enumerate() {
        src += &format!("_p{n}:\n{}\n", b.replace("; ", "\n"));
    }
    src += "_e:\n";
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}"));
    (0..bodies.len())
        .map(|n| o.func(&format!("p{n}")).to_vec())
        .collect()
}

fn window_of(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

/// Operand values whose sums and differences carry, overflow, change sign and give zero
/// (R8-R15 in 64-bit code only).
fn start(bits32: bool, fault: bool) -> CpuState {
    let w = window_of(bits32);
    let mut c = CpuState::new();
    c.gpr[0] = 0x80;
    c.gpr[1] = 0xff;
    c.gpr[2] = 0;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[5] = w.data + 0x4000;
    c.gpr[6] = w.data + 0x2000;
    c.gpr[7] = if fault { 0x10 } else { w.data + 0x3000 };
    c.bits32 = bits32 as u64;
    if bits32 {
        c.set_rflags(0x202);
        c.mxcsr = 0x1f80;
        return c;
    }
    c.gpr[8..16].copy_from_slice(&[
        0x7fff_ffff_ffff_ffff,
        1,
        0x8000_0000,
        0xffff_ffff,
        u64::MAX,
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
        0x8000_0000_0000_0000,
    ]);
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c
}

struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
}

fn exec(code: &[u8], st: &CpuState, mode: Mode, mut cfg: Config) -> End {
    let bits32 = st.bits32 != 0;
    let w = window_of(bits32);
    let data: Vec<u8> = (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect();
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process, and setup()'s lock
    // makes this test its only user.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    cfg.bits32 = bits32;
    let mut emu = Emulator::with_config(mode, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(st.clone());
    cpu.rip = w.code;
    // SAFETY: the snippet's code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    End {
        cpu: *cpu,
        data,
        exit,
    }
}

fn diff(a: &End, b: &End) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: oracle {:x?} JIT {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip && matches!(a.exit, Exit::Fault(_)) {
        s += &format!("  rip: oracle {:#x} JIT {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    for r in 0..if a.cpu.bits32 != 0 { 8 } else { 16 } {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
    }
    let (fa, fb) = (a.cpu.rflags() & FLAGS, b.cpu.rflags() & FLAGS);
    if fa != fb {
        s += &format!("  rflags: oracle {fa:#x} JIT {fb:#x}\n");
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} JIT {:#04x}\n",
            a.data[k], b.data[k]
        );
    }
    s
}

/// Every lazy kind (and a materialized state, a CF-only write, the carrier's own record form
/// after a block entry) at every size.
const PRODUCERS: &[&str] = &[
    "add %r9,%r8",
    "add %r11d,%r10d",
    "add %cx,%ax",
    "add %cl,%al",
    "add $1,%r12",
    "sub %r9,%r15",
    "sub $0x81,%eax",
    "cmp %r11d,%r10d",
    "cmp %cx,%ax",
    "cmp $0x7f,%al",
    "cmp %r8,%r15",
    "cmp %rax,%rax",
    "neg %rax",
    "and %ecx,%eax",
    "test %r15,%r15",
    "xor %r14d,%r14d",
    "or $0x80,%al",
    "test %cx,%ax",
    "inc %r12",
    "dec %ecx",
    "inc %al",
    "dec %r9w",
    "stc; inc %r8",
    "shl $3,%r10",
    "shr $1,%eax",
    "sar $63,%r15",
    "shl %cl,%r8d",
    "stc; adc %r9,%r8",
    "clc; sbb %ecx,%eax",
    "stc; adc $0,%al",
    "stc; adc %r9w,%r8w",
    "stc; sbb %r9,%r8",
    "stc; sbb %cx,%ax",
    "clc; sbb $0x7f,%al",
    "sar $3,%al",
    "shr $9,%cx",
    "shr $31,%r11d",
    "shl %cl,%al",
    "sar %cl,%r9w",
    "push $0x8d5; popf",
    "push $0x2; popf",
    "stc",
    "cmc",
    "bt $3,%eax",
    "imul %r9,%r8",
];

/// PRODUCERS in 32-bit code: EAX 0x80, ECX 0xff and EDX 0 with immediates that carry, overflow,
/// change sign and give zero at every size.
const PRODUCERS32: &[&str] = &[
    "add $0x7fffff80,%eax",
    "add %ecx,%eax",
    "add %cx,%ax",
    "add %cl,%al",
    "add $-0x7f,%eax",
    "sub $1,%edx",
    "sub $0x81,%eax",
    "cmp %ecx,%eax",
    "cmp %cx,%ax",
    "cmp $0x7f,%al",
    "cmp $0x80000000,%eax",
    "cmp %eax,%eax",
    "neg %eax",
    "and %ecx,%eax",
    "test %eax,%eax",
    "xor %edx,%edx",
    "or $0x80,%al",
    "test %cx,%ax",
    "inc %eax",
    "dec %ecx",
    "inc %al",
    "dec %cx",
    "stc; inc %eax",
    "shl $3,%eax",
    "shr $1,%eax",
    "sar $31,%ecx",
    "shl %cl,%eax",
    "stc; adc %ecx,%eax",
    "clc; sbb %ecx,%eax",
    "stc; adc $0,%al",
    "stc; adc %cx,%ax",
    "stc; sbb %ecx,%eax",
    "stc; sbb %cx,%ax",
    "clc; sbb $0x7f,%al",
    "sar $3,%al",
    "shr $9,%cx",
    "shr $31,%eax",
    "shl %cl,%al",
    "sar %cl,%cx",
    "push $0x8d5; popf",
    "push $0x2; popf",
    "stc",
    "cmc",
    "bt $3,%eax",
    "imul %ecx,%eax",
];

/// What the target reads first: the carrier straight from NZCV (Jcc, SETcc), CF alone (ADC),
/// AF (LAHF), every flag (PUSHF).
const CONSUMERS: &[&str] = &[
    "pushf; pop %rdx",
    "setb %dl; setp %dh; pushf; pop %rsi",
    "jo 7f; mov $1,%edx; 7: pushf; pop %rsi",
    "jbe 7f; mov $1,%edx; 7: pushf; pop %rsi",
    "jl 7f; mov $1,%edx; 7: pushf; pop %rsi",
    "jp 7f; mov $1,%edx; 7: pushf; pop %rsi",
    "adc $0,%rdx; pushf; pop %rsi",
    "lahf; mov %ah,%dl",
    "cmovs %r8,%rdx; cmovae %r9,%rsi",
];

const CONSUMERS32: &[&str] = &[
    "pushf; pop %edx",
    "setb %dl; setp %dh; pushf; pop %esi",
    "jo 7f; mov $1,%edx; 7: pushf; pop %esi",
    "jbe 7f; mov $1,%edx; 7: pushf; pop %esi",
    "jl 7f; mov $1,%edx; 7: pushf; pop %esi",
    "jp 7f; mov $1,%edx; 7: pushf; pop %esi",
    "adc $0,%edx; pushf; pop %esi",
    "lahf; mov %ah,%dl",
    "cmovs %eax,%edx; cmovae %ecx,%esi",
];

/// The edges between the producer {P} and the consumer {C}.
const EDGES: &[&str] = &[
    // both arms of a block-ending Jcc (parity among them)
    "{P}; je 1f; {C}; jmp 2f; 1: {C}; 2:",
    "{P}; jb 1f; {C}; jmp 2f; 1: {C}; 2:",
    "{P}; jp 1f; {C}; jmp 2f; 1: {C}; 2:",
    "{P}; jg 1f; {C}; jmp 2f; 1: {C}; 2:",
    // a JMP into a block entered from elsewhere too (its own entry)
    "{P}; jmp 1f; 3: {C}; jmp 2f; 1: jmp 3b; 2:",
    // CALL into a callee that reads the flags, and RET to a continuation that does
    "{P}; call 1f; jmp 2f; 1: {C}; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: {P}; ret; 2:",
    // indirect JMP and CALL (table, inline cache)
    "lea 1f(%rip),%rbx; {P}; jmp *%rbx; 1: {C}",
    "lea 1f(%rip),%rbx; {P}; call *%rbx; jmp 2f; 1: {C}; ret; 2:",
    // an indirect CALL the block goes on after (call_cont) whose continuation writes the flags
    // before it reads any: the callee still reads the caller's (seed 11000014)
    "lea 1f(%rip),%rbx; {P}; call *%rbx; test %ebx,%ebx; jmp 2f; 1: {C}; ret; 2:",
];

/// EDGES in 32-bit code (the indirect targets' addresses from a CALL's return address).
const EDGES32: &[&str] = &[
    "{P}; je 1f; {C}; jmp 2f; 1: {C}; 2:",
    "{P}; jb 1f; {C}; jmp 2f; 1: {C}; 2:",
    "{P}; jp 1f; {C}; jmp 2f; 1: {C}; 2:",
    "{P}; jg 1f; {C}; jmp 2f; 1: {C}; 2:",
    "{P}; jmp 1f; 3: {C}; jmp 2f; 1: jmp 3b; 2:",
    "{P}; call 1f; jmp 2f; 1: {C}; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: {P}; ret; 2:",
    "call 0f; 0: pop %ebx; lea 1f-0b(%ebx),%ebx; {P}; jmp *%ebx; 1: {C}",
    "call 0f; 0: pop %ebx; lea 1f-0b(%ebx),%ebx; {P}; call *%ebx; jmp 2f; 1: {C}; ret; 2:",
    "call 0f; 0: pop %ebx; lea 1f-0b(%ebx),%ebx; {P}; call *%ebx; test %ebx,%ebx; jmp 2f; 1: {C}; ret; 2:",
];

fn bodies(isa: &Isa, edges: &[&str], consumers: &[&str], fault: bool) -> Vec<String> {
    let mut v = Vec::new();
    for e in edges {
        for p in isa.producers {
            if fault {
                v.push(e.replace("{P}", p).replace("{C}", isa.fault));
                continue;
            }
            for c in consumers {
                v.push(e.replace("{P}", p).replace("{C}", c));
            }
        }
    }
    v
}

fn compare(isa: &Isa, bodies: &[String], fault: bool) -> Vec<String> {
    compare_with(isa, bodies, fault, isa.levers)
}

fn compare_with(isa: &Isa, bodies: &[String], fault: bool, levers: &[&str]) -> Vec<String> {
    let mut bad = Vec::new();
    let (oracle_mode, oracle) = if fault {
        (
            Mode::Jit,
            Config {
                interp_only: true,
                ..Config::default()
            },
        )
    } else {
        (Mode::Interp, Config::default())
    };
    for (body, code) in bodies.iter().zip(asm_all(bodies, isa.bits32)) {
        let st = start(isa.bits32, fault);
        let i = exec(&code, &st, oracle_mode, oracle);
        if fault {
            assert!(matches!(i.exit, Exit::Fault(_)), "{body}: {:?}", i.exit);
        }
        for levers in levers {
            if fault && !levers.contains("fault_flags") {
                continue;
            }
            let j = exec(&code, &st, Mode::Jit, cfg(levers));
            let d = diff(&i, &j);
            if !d.is_empty() {
                bad.push(format!("{body} [{levers}]\n{d}"));
            }
        }
    }
    bad
}

fn report(bad: Vec<String>) {
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.iter().take(12).cloned().collect::<String>()
    );
}

/// A zero rotate count (`rorl $0`) before a narrow INC/DEC of memory that faults, the flags
/// carried into the block across every edge: the flags at the fault are the producer's,
/// PF/AF included (DOA-FUZZ-GRANULE-40M class D seed 1795944417885, the RMWPEND one-byte CF
/// save after a rotate's materialization it did not record).
#[test]
fn zero_rotates_keep_the_flags_at_a_faulting_rmw() {
    let Some(_g) = setup() else { return };
    let levers: &[&str] = &[
        "fault_flags,nzcv_carrier,rmw_pend",
        "fault_flags,rmw_pend",
        "fault_flags,nzcv_carrier",
    ];
    let mut bad = Vec::new();
    for fault in [
        "incb (%rdi)",
        "rorl $0,%eax; incb (%rdi)",
        "movb %cl,%ah; rorl $0,%eax; incb (%rdi)",
        "rolq $0,%rdx; decb (%rdi)",
        "shlw $1,(%rdi)",
        "incw (%rdi)",
        "addb $1,(%rdi)",
    ] {
        let isa = Isa {
            fault,
            levers,
            ..X64
        };
        bad.extend(compare_with(
            &isa,
            &bodies(&isa, isa.edges, &[], true),
            true,
            levers,
        ));
    }
    report(bad);
}

/// OPT-XLATE-RMW FLAGSNZCV (Config::flags_nzcv): LAHF, SAHF, PUSHF and POPF
/// through the carrier, after every producer kind across every edge, alone and beside the
/// other switches of its lane.
const FLAGS_NZCV_LEVERS: &[&str] = &[
    "fault_flags,nzcv_carrier,flags_nzcv",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,flags_nzcv",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,flags_nzcv,rmw_pend,narrow",
    "every,fault_flags,unit:64,nzcv_carrier,flags_nzcv",
    "fault_flags,flags_nzcv",
    "every,ic,fault_flags,statemap,flags2,flagx,flags_nzcv,rmw_pend,narrow",
];

const FLAGS_NZCV_CONSUMERS: &[&str] = &[
    "pushf; pop %rdx",
    "lahf; mov %ah,%dl",
    "lahf; inc %rbx; sahf; adc $0,%rbx; pushf; pop %rsi",
    "mov $0xd5,%ah; sahf; pushf; pop %rsi",
    "mov $0,%ah; sahf; jo 7f; mov $1,%edx; 7: setb %dl; pushf; pop %rsi",
    "pushf; popf; pushf; pop %rsi",
    "push $0x8d5; popf; pushf; pop %rsi",
    "push $0x401; popf; setb %dl; pushf; pop %rsi",
    "pushfw; popfw; pushf; pop %rsi",
];

#[test]
fn flags_nzcv_after_every_kind_and_edge() {
    let Some(_g) = setup() else { return };
    for e in X64.edges {
        report(compare_with(
            &X64,
            &bodies(&X64, &[e], FLAGS_NZCV_CONSUMERS, false),
            false,
            FLAGS_NZCV_LEVERS,
        ));
    }
}

#[test]
fn flags_nzcv_faults_after_lahf_sahf_pushf_popf() {
    let Some(_g) = setup() else { return };
    let fault = [
        "lahf; mov (%rdi),%eax",
        "lahf; sahf; mov (%rdi),%eax",
        "pushf; mov (%rdi),%eax",
        "pushf; popf; mov (%rdi),%eax",
        "mov $0x41,%ah; sahf; mov (%rdi),%eax",
    ];
    report(compare_with(
        &X64,
        &bodies(&X64, X64.edges, &fault, false),
        true,
        FLAGS_NZCV_LEVERS,
    ));
}

/// Back edges to the block's own entry whose head reads the flags the loop's producer left
/// (CF through ADC, parity, the signed conditions), and Jcc chains (Config::nzcv_into_jcc).
const BACK_EDGES: &[&str] = &[
    "mov $4,%ecx; xor %edx,%edx; 0: adc $0,%edx; sub $1,%ecx; jnz 0b; pushf; pop %rsi",
    "mov $4,%ecx; 0: setp %dl; add %dl,%al; dec %ecx; jnz 0b; pushf; pop %rsi",
    "mov $5,%ecx; 0: setl %dl; add %edx,%esi; cmp $2,%ecx; lea -1(%rcx),%ecx; jae 0b",
    "mov $6,%ecx; 0: lahf; add %ah,%dl; sub $1,%cl; jp 0b; pushf; pop %rsi",
    "mov $3,%ecx; 0: adc $0,%edx; cmp $1,%ecx; lea -1(%rcx),%ecx; je 1f; jne 0b; 1:",
    "mov $4,%ecx; 0: setb %dl; add %edx,%esi; add $0x40000000,%r10d; dec %ecx; jnz 0b",
    "mov $3,%ecx; 0: pushf; pop %rdx; add %rdx,%rsi; test %ecx,%ecx; lea -1(%rcx),%ecx; jnz 0b",
    // a Jcc chain back to an entry that reads no flag, dead after it: the CMP's record elided
    "mov $12,%ecx; xor %eax,%eax; 0: add $1,%rsi; add $4,%al; dec %ecx; jz 2f; cmp $0x20,%al; je 0b; jb 0b; xor %edx,%edx; 2: add $3,%rdi",
];

const BACK_EDGES32: &[&str] = &[
    "mov $4,%ecx; xor %edx,%edx; 0: adc $0,%edx; sub $1,%ecx; jnz 0b; pushf; pop %esi",
    "mov $4,%ecx; 0: setp %dl; add %dl,%al; dec %ecx; jnz 0b; pushf; pop %esi",
    "mov $5,%ecx; 0: setl %dl; add %edx,%esi; cmp $2,%ecx; lea -1(%ecx),%ecx; jae 0b",
    "mov $6,%ecx; 0: lahf; add %ah,%dl; sub $1,%cl; jp 0b; pushf; pop %esi",
    "mov $3,%ecx; 0: adc $0,%edx; cmp $1,%ecx; lea -1(%ecx),%ecx; je 1f; jne 0b; 1:",
    "mov $4,%ecx; 0: setb %dl; add %edx,%esi; add $0x40000000,%ebx; dec %ecx; jnz 0b",
    "mov $3,%ecx; 0: pushf; pop %edx; add %edx,%esi; test %ecx,%ecx; lea -1(%ecx),%ecx; jnz 0b",
    "mov $12,%ecx; xor %eax,%eax; 0: add $1,%esi; add $4,%al; dec %ecx; jz 2f; cmp $0x20,%al; je 0b; jb 0b; xor %edx,%edx; 2: add $3,%edi",
];

/// Loops hot enough for tier 2's regions (their entry's save, entry CF, exits converting to
/// the carrier), a unit's joins and its back edge to the entry, the YMM loop head and x87
/// zones' express entries and self-loops (Config::x87_zone_links, part of every), with the
/// flags read across each.
const HOT_LOOPS: &[&str] = &[
    // the 64-bit loop counter of 32-bit code in 32-bit registers
    "xor %esi,%esi; xor %edi,%edi; 0: addl $1,%esi; adcl $0,%edi; cmpl $300,%esi; movl %edi,%eax; sbbl $0,%eax; jl 0b; pushf; pop %rdx",
    "mov $0xffffff00,%esi; xor %edi,%edi; 0: addl $1,%esi; adcl $0,%edi; cmpl $0x100,%esi; movl %edi,%eax; sbbl $1,%eax; jl 0b; pushf; pop %rdx",
    "mov $200,%ecx; xor %edx,%edx; 0: adc $0,%edx; sub $1,%ecx; jnz 0b; pushf; pop %rsi",
    "mov $150,%ecx; 0: add %ecx,%eax; cmp $70,%ecx; jb 1f; xor %ebx,%eax; 1: dec %ecx; jnz 0b; cmp %eax,%ebx; jmp 2f; 2: pushf; pop %rsi",
    "mov $120,%ecx; 0: adc $0,%edx; test $1,%cl; jz 1f; add %ecx,%eax; 1: setc %bl; add %ebx,%esi; dec %ecx; jnz 0b; pushf; pop %rsi",
    "mov $130,%ecx; 0: setp %dl; add %dl,%al; lea 3(%rax),%eax; sub $1,%ecx; jnz 0b; jp 1f; inc %esi; 1: pushf; pop %rsi",
    "mov $60,%ecx; fldz; 0: fld1; faddp; adc $0,%edx; sub $1,%ecx; jnz 0b; fstp %st(0); adc $0,%edx; pushf; pop %rsi",
    "mov $6,%ecx; fldz; 0: fld1; faddp; adc $0,%edx; sub $1,%cl; jp 0b; fstp %st(0); adc $0,%edx; pushf; pop %rsi",
    "mov $80,%ecx; 0: vpaddd %ymm1,%ymm0,%ymm0; adc $0,%edx; sub $1,%ecx; jnz 0b; vmovd %xmm0,%eax; pushf; pop %rsi",
    "mov $140,%ecx; 0: add $7,%dl; sub $1,%cx; jnz 0b; jbe 1f; inc %esi; 1: pushf; pop %rsi",
    "mov $140,%ecx; 0: add $7,%dl; dec %ecx; test $0xff,%cl; jnz 0b; setp %bl; pushf; pop %rsi",
];

const HOT_LOOPS32: &[&str] = &[
    // the 64-bit loop counter of 32-bit code: ADD/ADC, then CMP/SBB into JL
    "xor %esi,%esi; xor %edi,%edi; 0: addl $1,%esi; adcl $0,%edi; cmpl $300,%esi; movl %edi,%eax; sbbl $0,%eax; jl 0b; pushf; pop %edx",
    "mov $0xffffff00,%esi; xor %edi,%edi; 0: addl $1,%esi; adcl $0,%edi; cmpl $0x100,%esi; movl %edi,%eax; sbbl $1,%eax; jl 0b; pushf; pop %edx",
    "mov $200,%ecx; xor %edx,%edx; 0: adc $0,%edx; sub $1,%ecx; jnz 0b; pushf; pop %esi",
    "mov $150,%ecx; 0: add %ecx,%eax; cmp $70,%ecx; jb 1f; xor %ebx,%eax; 1: dec %ecx; jnz 0b; cmp %eax,%ebx; jmp 2f; 2: pushf; pop %esi",
    "mov $120,%ecx; 0: adc $0,%edx; test $1,%cl; jz 1f; add %ecx,%eax; 1: setc %bl; add %ebx,%esi; dec %ecx; jnz 0b; pushf; pop %esi",
    "mov $130,%ecx; 0: setp %dl; add %dl,%al; lea 3(%eax),%eax; sub $1,%ecx; jnz 0b; jp 1f; inc %esi; 1: pushf; pop %esi",
    "mov $60,%ecx; fldz; 0: fld1; faddp; adc $0,%edx; sub $1,%ecx; jnz 0b; fstp %st(0); adc $0,%edx; pushf; pop %esi",
    "mov $6,%ecx; fldz; 0: fld1; faddp; adc $0,%edx; sub $1,%cl; jp 0b; fstp %st(0); adc $0,%edx; pushf; pop %esi",
    "mov $80,%ecx; 0: vpaddd %ymm1,%ymm0,%ymm0; adc $0,%edx; sub $1,%ecx; jnz 0b; vmovd %xmm0,%eax; pushf; pop %esi",
    "mov $140,%ecx; 0: add $7,%dl; sub $1,%cx; jnz 0b; jbe 1f; inc %esi; 1: pushf; pop %esi",
    "mov $140,%ecx; 0: add $7,%dl; dec %ecx; test $0xff,%cl; jnz 0b; setp %bl; pushf; pop %esi",
];

fn every_edge(isa: &Isa) {
    for e in isa.edges {
        report(compare(
            isa,
            &bodies(isa, &[e], isa.consumers, false),
            false,
        ));
    }
}

fn faults_after_an_edge(isa: &Isa) {
    report(compare(isa, &bodies(isa, isa.edges, &[], true), true));
}

fn loops(isa: &Isa, loops: &[&str]) {
    let loops: Vec<String> = loops.iter().map(|l| l.to_string()).collect();
    report(compare(isa, &loops, false));
}

#[test]
fn every_kind_crosses_every_edge() {
    let Some(_g) = setup() else { return };
    every_edge(&X64);
}

#[test]
fn every_kind_crosses_every_edge_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    every_edge(&I386);
}

#[test]
fn faults_right_after_an_edge_see_the_carrier() {
    let Some(_g) = setup() else { return };
    faults_after_an_edge(&X64);
}

#[test]
fn faults_right_after_an_edge_see_the_carrier_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    faults_after_an_edge(&I386);
}

#[test]
fn back_edges_carry_the_flags_into_the_head() {
    let Some(_g) = setup() else { return };
    loops(&X64, X64.back_edges);
}

#[test]
fn back_edges_carry_the_flags_into_the_head_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    loops(&I386, I386.back_edges);
}

#[test]
fn hot_loops_keep_the_flags_through_regions_units_and_zones() {
    let Some(_g) = setup() else { return };
    loops(&X64, X64.hot_loops);
}

#[test]
fn hot_loops_keep_the_flags_through_regions_units_and_zones_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    loops(&I386, I386.hot_loops);
}

/// The switch off is the record contract word for word; on, it changes the code (the switch
/// reaches the translator on this host).
#[test]
fn the_switch_changes_the_code_only_when_on() {
    let Some(_g) = setup() else { return };
    switch_changes_the_code(
        &X64,
        "cmp %ecx,%eax; jb 1f; adc $0,%edx; 1: pushf; pop %rsi",
    );
}

#[test]
fn the_switch_changes_the_code_only_when_on_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    switch_changes_the_code(
        &I386,
        "cmp %ecx,%eax; jb 1f; adc $0,%edx; 1: pushf; pop %esi",
    );
}

fn switch_changes_the_code(isa: &Isa, body: &str) {
    if std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"))
    {
        eprintln!("carrier: the switch is forced on for every Config: no off arm to compare");
        return;
    }
    let code = &asm_all(&[body.into()], isa.bits32)[0];
    let st = start(isa.bits32, false);
    let bytes = |levers: &str| {
        let w = window_of(isa.bits32);
        // SAFETY: as in exec
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                bits32: isa.bits32,
                ..cfg(levers)
            },
        );
        emu.add_exit(w.code + code.len() as u64);
        let mut cpu = Box::new(st.clone());
        cpu.rip = w.code;
        // SAFETY: the snippet lives in the window
        let _ = unsafe { emu.run(&mut cpu) };
        emu.jit_stats().map_or(0, |s| s.host_bytes)
    };
    let (off, on) = (bytes("every,ic"), bytes("every,ic,nzcv_carrier"));
    assert!(
        off > 0 && on > 0 && off != on,
        "host bytes off {off} on {on}"
    );
}

/// Bignum ADC / SBB chains closed by LOOP and bit loops whose SHR / SAR / SHL sets the flags of
/// the JNZ: their edges carry an ADC, SBB or shift record into a head that reads CF. Carried
/// edges convert those kinds inline (translate::carrier_known), so the materialize helper never
/// runs for them (helper profile, every lever set); the end state equals the interpreter's. A
/// shift by CL reaches its edge as a kind known only at run time (a zero count keeps the flags):
/// its count is printed, not pinned.
#[test]
fn carried_adc_sbb_and_shift_edges_skip_the_materialize_helper() {
    let Some(_g) = setup() else { return };
    let pinned = [
        "mov $400,%ecx; clc; 0: mov (%rsi),%rax; adc %rax,(%rdi); lea 8(%rsi),%rsi; lea 8(%rdi),%rdi; loop 0b; pushf; pop %rdx",
        "mov $400,%ecx; stc; 0: mov (%rsi),%rax; sbb %rax,(%rdi); lea 8(%rsi),%rsi; lea 8(%rdi),%rdi; loop 0b; pushf; pop %rdx",
        "mov $300,%ecx; 0: adc %r9d,%r8d; loop 0b; pushf; pop %rdx",
        "mov $300,%ecx; 0: adc %r9w,%ax; loop 0b; pushf; pop %rdx",
        "mov $300,%ecx; stc; 0: sbb %r9b,%al; loop 0b; pushf; pop %rdx",
        "mov $50,%r8d; 1: mov $-1,%rax; 0: adc $0,%edx; shr $1,%rax; jnz 0b; dec %r8d; jnz 1b; pushf; pop %rsi",
        "mov $50,%r8d; 1: mov $0x4000000000000000,%rax; 0: adc $0,%edx; sar $1,%rax; jnz 0b; dec %r8d; jnz 1b; pushf; pop %rsi",
        "mov $50,%r8d; 1: mov $1,%ax; 0: adc $0,%edx; shl $1,%ax; jnz 0b; dec %r8d; jnz 1b; pushf; pop %rsi",
        "mov $40,%r8d; 1: mov $0x5b,%al; 0: adc $0,%edx; seto %bl; add %ebx,%esi; shl $3,%al; jnz 0b; dec %r8d; jnz 1b",
    ];
    let probe = "mov $3,%cl; mov $40,%r8d; 1: mov $0x5b,%al; 0: adc $0,%edx; seto %bl; add %ebx,%esi; shl %cl,%al; jnz 0b; dec %r8d; jnz 1b";
    carried_edges_skip_the_materialize_helper(&X64, &pinned, probe);
}

#[test]
fn carried_adc_sbb_and_shift_edges_skip_the_materialize_helper_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    let pinned = [
        "mov $400,%ecx; clc; 0: mov (%esi),%eax; adc %eax,(%edi); lea 4(%esi),%esi; lea 4(%edi),%edi; loop 0b; pushf; pop %edx",
        "mov $400,%ecx; stc; 0: mov (%esi),%eax; sbb %eax,(%edi); lea 4(%esi),%esi; lea 4(%edi),%edi; loop 0b; pushf; pop %edx",
        "mov $300,%ecx; 0: adc %ebx,%eax; loop 0b; pushf; pop %edx",
        "mov $300,%ecx; 0: adc %bx,%ax; loop 0b; pushf; pop %edx",
        "mov $300,%ecx; stc; 0: sbb %bl,%al; loop 0b; pushf; pop %edx",
        "mov $50,%ebp; 1: mov $-1,%eax; 0: adc $0,%edx; shr $1,%eax; jnz 0b; dec %ebp; jnz 1b; pushf; pop %esi",
        "mov $50,%ebp; 1: mov $0x40000000,%eax; 0: adc $0,%edx; sar $1,%eax; jnz 0b; dec %ebp; jnz 1b; pushf; pop %esi",
        "mov $50,%ebp; 1: mov $1,%ax; 0: adc $0,%edx; shl $1,%ax; jnz 0b; dec %ebp; jnz 1b; pushf; pop %esi",
        "mov $40,%ebp; 1: mov $0x5b,%al; 0: adc $0,%edx; seto %bl; add %ebx,%esi; shl $3,%al; jnz 0b; dec %ebp; jnz 1b",
    ];
    let probe = "mov $3,%cl; mov $40,%ebp; 1: mov $0x5b,%al; 0: adc $0,%edx; seto %bl; add %ebx,%esi; shl %cl,%al; jnz 0b; dec %ebp; jnz 1b";
    carried_edges_skip_the_materialize_helper(&I386, &pinned, probe);
}

fn carried_edges_skip_the_materialize_helper(isa: &Isa, pinned: &[&str], probe: &str) {
    vmmate_x86::jit::HELPER_PROFILE.store(true, std::sync::atomic::Ordering::Relaxed);
    let materialize = || -> std::collections::HashMap<String, u64> {
        vmmate_x86::jit::helper_profile()
            .into_iter()
            .filter(|(k, _)| k.starts_with("materialize"))
            .collect()
    };
    let loops: Vec<String> = pinned
        .iter()
        .chain([&probe])
        .map(|s| s.to_string())
        .collect();
    report(compare(isa, &loops, false));
    let carried_kind = |key: &str| {
        key.split(' ')
            .find_map(|w| w.strip_prefix("kind="))
            .and_then(|k| k.parse::<u64>().ok())
            .is_some_and(|k| (6..=10).contains(&k))
    };
    let (mut calls, mut pinned_calls) = (Vec::new(), 0);
    for (body, code) in loops.iter().zip(asm_all(&loops, isa.bits32)) {
        for levers in isa.levers {
            let before = materialize();
            exec(&code, &start(isa.bits32, false), Mode::Jit, cfg(levers));
            for (key, n) in materialize() {
                let n = n - before.get(&key).copied().unwrap_or(0);
                if n == 0 {
                    continue;
                }
                if body != probe && carried_kind(&key) {
                    pinned_calls += 1;
                }
                calls.push(format!("{n:6} {key}: {body} [{levers}]"));
            }
        }
    }
    eprintln!("carrier: materialize calls\n{}", calls.join("\n"));
    assert_eq!(
        pinned_calls, 0,
        "runs called the materialize helper for an ADC, SBB or shift record"
    );
}

/// The guest register names of size `s` (`n`: 0 EAX, 1 ECX, 2 EDX, 3 EBX).
fn reg(n: usize, s: u8) -> String {
    let base = ["a", "c", "d", "b"][n];
    match s {
        1 => format!("%{base}l"),
        2 => format!("%{base}x"),
        4 => format!("%e{base}x"),
        _ => format!("%r{base}x"),
    }
}

/// ADD / SUB / CMP / NEG / TEST / ADC / SBB (and STC / CLC) leaving CF = `cin`, then an ADC or
/// SBB at every size and operand form, then a reader of its flags: the ADC's carry-in from host
/// NZCV (a CFINV where the producer's polarity is the other one), its ADCS / SBCS read by SETcc,
/// Jcc, INC/DEC's CF and the next ADC / SBB, or its record at PUSHF. Boundary operands: all
/// ones, 0x7f.., 0x80.., 0 and 1.
fn adc_chains(bits32: bool) -> Vec<String> {
    let (di, si) = if bits32 {
        ("%edi", "%esi")
    } else {
        ("%rdi", "%rsi")
    };
    let producers: &[(&str, &str)] = &[
        ("mov $-1,%ecx; mov $CIN,%edx", "add %edx,%ecx"),
        ("mov $0,%ecx; mov $CIN,%edx", "cmp %edx,%ecx"),
        ("mov $NCIN,%ecx", "sub $1,%ecx"),
        ("mov $CIN,%ecx", "neg %ecx"),
        ("mov $-1,%ecx; mov $CIN,%edx", "test %ecx,%ecx"),
        ("mov $0xff,%ecx; mov $CIN,%edx", "add %dl,%cl"),
        ("mov $0,%ecx; mov $CIN,%edx", "cmp %dx,%cx"),
        ("mov $-1,%ecx; mov $CIN,%edx; clc", "adc %edx,%ecx"),
        ("mov $0,%ecx; mov $CIN,%edx; clc", "sbb %edx,%ecx"),
        ("mov $CIN,%ecx", "bt $0,%ecx"),
    ];
    let sizes: &[u8] = if bits32 { &[1, 2, 4] } else { &[1, 2, 4, 8] };
    let mut v = Vec::new();
    let mut idx = 0usize;
    for (setup, p) in producers {
        for cin in [0u64, 1] {
            if p.starts_with("test") && cin == 1 {
                continue;
            }
            for &s in sizes {
                let bits = 8 * s as u32;
                let max = if s == 8 { u64::MAX } else { (1u64 << bits) - 1 };
                let smin = 1u64 << (bits - 1);
                let pairs = [
                    (max, 0),
                    (smin - 1, 0),
                    (smin, max),
                    (0, 0),
                    (smin, 1),
                    (1, max),
                ];
                let sfx = ["", "b", "w", "", "l", "", "", "", "q"][s as usize];
                let (a, b) = (reg(0, s), reg(3, s));
                for op in ["adc", "sbb"] {
                    let forms = [
                        format!("{op}{sfx} {b},{a}"),
                        format!("{op}{sfx} $0,{a}"),
                        format!("{op}{sfx} $0x7f,{a}"),
                        format!("{op}{sfx} {b},({di})"),
                        format!("{op}{sfx} ({di}),{a}"),
                    ];
                    for f in forms {
                        let (x, y) = pairs[(idx / 3) % pairs.len()];
                        let tail = match idx % 10 {
                            0 => format!("pushf; pop {si}"),
                            1 => "setc %dl; xor %ecx,%ecx".into(),
                            2 => "seto %dl; xor %ecx,%ecx".into(),
                            3 => "setz %dl; xor %ecx,%ecx".into(),
                            4 => "setl %dl; xor %ecx,%ecx".into(),
                            5 => "setbe %dl; xor %ecx,%ecx".into(),
                            6 => format!("adc{sfx} {b},{a}; sbb{sfx} $1,{b}; pushf; pop {si}"),
                            7 => "dec %esi; setc %dl; xor %ecx,%ecx".into(),
                            8 => {
                                "jc 1f; or $1,%esi; 1: jo 2f; or $2,%esi; 2: js 3f; or $4,%esi; 3:"
                                    .into()
                            }
                            _ => "sets %dl; xor %ecx,%ecx".into(),
                        };
                        idx += 1;
                        let setup = setup
                            .replace("NCIN", &(1 - cin).to_string())
                            .replace("CIN", &cin.to_string());
                        let movs = if s == 8 {
                            format!("mov ${x:#x},%rax; mov ${y:#x},%rbx")
                        } else {
                            let hi = 0xa5a5_a5a5u64 & !max;
                            format!("mov ${:#x},%eax; mov ${:#x},%ebx", hi | x, hi | y)
                        };
                        v.push(format!("{movs}; {setup}; {p}; {f}; {tail}"));
                    }
                }
            }
        }
    }
    v
}

/// Faults between the producer and the ADC / SBB that takes its CF, at the ADC / SBB's own
/// memory operand (a load or the store of a memory destination) and right after it: the state
/// at the fault, flags included, equals the interpreter helper's (Config::fault_flags arms).
fn adc_faults(bits32: bool) -> Vec<String> {
    let di = if bits32 { "%edi" } else { "%rdi" };
    let mut v = Vec::new();
    for (p, op) in [
        ("mov $-1,%ecx; mov $1,%edx; add %edx,%ecx", "adc"),
        ("mov $0,%ecx; mov $1,%edx; sub %edx,%ecx", "sbb"),
        ("mov $0,%ecx; mov $1,%edx; cmp %edx,%ecx", "adc"),
        ("mov $-1,%ecx; mov $1,%edx; add %edx,%ecx", "sbb"),
        ("mov $0xff,%ecx; mov $1,%edx; add %dl,%cl", "adc"),
    ] {
        for c in [
            format!("mov ({di}),%esi; {op} $0,%ebx"),
            format!("{op} ({di}),%ebx"),
            format!("{op} %ebx,({di})"),
            format!("{op}b %bl,({di})"),
            format!("{op} %ebx,%eax; mov ({di}),%esi"),
            format!("{op} %ebx,%eax; {op} ({di}),%esi"),
            format!("{op} %ebx,%eax; {op} $0,%esi; mov ({di}),%esi"),
        ] {
            v.push(format!(
                "mov $0x7fffffff,%eax; mov $0x80000000,%ebx; {p}; {c}"
            ));
        }
    }
    v
}

#[test]
fn adc_sbb_take_the_carry_from_nzcv() {
    let Some(_g) = setup() else { return };
    report(compare(&X64, &adc_chains(false), false));
    report(compare(&X64, &adc_faults(false), true));
}

#[test]
fn adc_sbb_take_the_carry_from_nzcv_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    report(compare(&I386, &adc_chains(true), false));
    report(compare(&I386, &adc_faults(true), true));
}

/// ADC / SBB after a producer whose CF has no NZCV form (STC, CLC, BT, shifts): the carry is
/// known only as a condition, so `Tr::adc_sbb_nzcv` moves it into C with `cset; cmp` (ADC:
/// C = CF, SBB: NOT C = CF) before ADC / ADCS / SBC / SBCS. Register and immediate sources at
/// 8 and 32 bits, carry-in 0 and 1, the next ADC / SBB and SETC reading the result's NZCV.
fn adc_after_a_condition_carry() -> Vec<String> {
    let producers = [
        "stc",
        "clc",
        "bt $0,%ecx",
        "bt $1,%ecx",
        "shr $1,%ecx",
        "shl $1,%ecx",
        "sar $1,%ecx",
    ];
    let consumers = [
        "adc %edx,%ebx",
        "sbb %edx,%ebx",
        "adc $0,%ebx; setc %al",
        "sbb $0,%ebx; setc %al",
        "adc $0,%bl",
        "sbb $0x7f,%bl",
        "adc %edx,%ebx; sbb %edx,%esi",
        "sbb %edx,%ebx; adc $0,%esi; setc %al",
    ];
    let mut v = Vec::new();
    for p in producers {
        for x in [0u32, 1, 2, 3, 0x8000_0001, 0xffff_ffff] {
            for c in consumers {
                v.push(format!(
                    "mov ${x:#x},%ecx; mov $-1,%ebx; mov $1,%edx; mov $0x7fffffff,%esi; {p}; {c}"
                ));
            }
        }
    }
    v
}

#[test]
fn adc_sbb_take_a_carry_known_only_as_a_condition() {
    let Some(_g) = setup() else { return };
    report(compare(&X64, &adc_after_a_condition_carry(), false));
}

#[test]
fn adc_sbb_take_a_carry_known_only_as_a_condition_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    report(compare(&I386, &adc_after_a_condition_carry(), false));
}

/// Host words of the block at the window's start (translation only: i386 code needs no i386
/// window for it).
fn words_of(body: &str, bits32: bool, carrier: bool) -> usize {
    let code = &asm_all(&[body.into()], bits32)[0];
    let w = testkit::window();
    // SAFETY: as in exec
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let cfg = Config {
        bits32,
        nzcv_carrier: carrier,
        ..Config::default()
    };
    vmmate_x86::jit::block_words(cfg, w.code)
        .expect("block")
        .len()
}

/// The 64-bit loop counter of 32-bit code (`addl $1; adcl $0`, then `cmpl;
/// sbbl` into JL): fewer words with the carrier on than off, both printed for the dump.
#[test]
fn the_64_bit_counter_loop_is_shorter() {
    let Some(_g) = setup() else { return };
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));
    let body =
        "0: addl $1,%esi; adcl $0,%edi; cmpl $0x100,%esi; movl %edi,%eax; sbbl $1,%eax; jl 0b; ret";
    for bits32 in [true, false] {
        let (on, off) = (words_of(body, bits32, true), words_of(body, bits32, false));
        eprintln!("64-bit counter loop (bits32 {bits32}): carrier on {on} words, off {off}");
        if !forced {
            assert!(on < off, "bits32 {bits32}: on {on} words, off {off}");
        }
    }
}

/// The long long add of 32-bit code (`addl $1,%ecx; adcl $0,%ebx`) is ADDS + ADC with
/// the carrier on, a CFINV more where the polarities differ (ADD then SBB, CMP then ADC), and
/// today's 11 words with it off (ADDS, its record, CSET, the zero, two ADDs, the write).
#[test]
fn the_long_long_add_is_adds_and_adc() {
    let Some(_g) = setup() else { return };
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));
    for bits32 in [true, false] {
        let rest = "xorl %eax,%eax; ret";
        for (pair, on, off) in [
            ("addl $1,%ecx; adcl $0,%ebx", 2, 11),
            ("subl $1,%ecx; sbbl $0,%ebx", 2, 11),
            ("addl $1,%ecx; sbbl $0,%ebx", 3, 11),
            ("cmpl $1,%ecx; adcl $0,%ebx", 3, 10),
        ] {
            let body = format!("{pair}; {rest}");
            let d = |carrier| words_of(&body, bits32, carrier) - words_of(rest, bits32, carrier);
            assert_eq!(d(true), on, "{pair} (bits32 {bits32}), carrier on");
            if !forced {
                assert_eq!(d(false), off, "{pair} (bits32 {bits32}), carrier off");
            }
        }
    }
}

/// fundprobe's adc-mode timing loops (fundprobe64.exe's adc_chain, x64:
/// unsigned __int128, so ADD/ADC and SUB/SBB in every loop; fundprobe32.exe's the same in 32-bit
/// limbs): the memory and register forms of the add and sub chains.
const FUND_LOOPS: &[&str] = &[
    "0: movzbl %r8b,%r10d; shll $4,%r10d; addq (%r10,%r9),%rax; adcq 8(%r10,%r9),%rcx; incl %r8d; cmpl %r8d,%edx; jne 0b",
    "0: movzbl %r8b,%r10d; shll $4,%r10d; subq (%r10,%r9),%rax; sbbq 8(%r10,%r9),%rcx; incl %r8d; cmpl %r8d,%edx; jne 0b",
    "0: movzbl %r8b,%r10d; shll $4,%r10d; movq (%r10,%r9),%r11; movq 8(%r10,%r9),%r10; addq %r11,%rax; adcq %r10,%rcx; incl %r8d; cmpl %r8d,%edx; jne 0b",
    "0: movzbl %r8b,%r10d; shll $4,%r10d; movq (%r10,%r9),%r11; movq 8(%r10,%r9),%r10; subq %r11,%rax; sbbq %r10,%rcx; incl %r8d; cmpl %r8d,%edx; jne 0b",
];

/// FUND_LOOPS in 32-bit code (fundprobe32.exe, the table's address in EBP here).
const FUND_LOOPS32: &[&str] = &[
    "0: movzbl %bl,%esi; shll $3,%esi; addl (%ebp,%esi),%eax; adcl 4(%ebp,%esi),%edx; incl %ebx; cmpl %ebx,%ecx; jne 0b",
    "0: movzbl %bl,%esi; shll $3,%esi; subl (%ebp,%esi),%eax; sbbl 4(%ebp,%esi),%edx; incl %ebx; cmpl %ebx,%ecx; jne 0b",
    "0: movzbl %bl,%esi; shll $3,%esi; movl 4(%ebp,%esi),%edi; movl (%ebp,%esi),%esi; addl %esi,%eax; adcl %edi,%edx; incl %ebx; cmpl %ebx,%ecx; jne 0b",
    "0: movzbl %bl,%esi; shll $3,%esi; movl 4(%ebp,%esi),%edi; movl (%ebp,%esi),%esi; subl %esi,%eax; sbbl %edi,%edx; incl %ebx; cmpl %ebx,%ecx; jne 0b",
];

/// The engine's tier-1 levers for the fund loops' word counts (xtajit's defaults that shape
/// these loops' code).
const FUND_LEVERS: &str = "every,ic,fault_flags,dispatch2,statemap,flags2,flagx,flaginl";

/// Words of a loop's iteration in `w`: from the target of its first backward B.cond to that
/// B.cond (the code one trip around the loop runs).
fn loop_words(w: &[u32]) -> usize {
    w.iter()
        .find_map(|&x| {
            if x & 0xff00_0010 != 0x5400_0000 {
                return None;
            }
            let off = ((x as i32) << 8 >> 13) as isize;
            (off <= 0).then(|| (-off) as usize + 1)
        })
        .unwrap_or_else(|| panic!("no backward B.cond in {w:08x?}"))
}

/// Tier-1 words of `body` at the start of its architecture's window under `levers` (i386:
/// the window below 4 GiB, so that the loop's back edge is one to the block's own entry).
fn block_words_of(body: &str, bits32: bool, levers: &str) -> Vec<u32> {
    let code = &asm_all(&[body.into()], bits32)[0];
    let w = window_of(bits32);
    // SAFETY: as in exec
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let cfg = Config {
        bits32,
        ..cfg(levers)
    };
    vmmate_x86::jit::block_words(cfg, w.code).expect("block")
}

/// [block_words_of] through a SharedJit, whose look-ahead (Jit::live_in) decodes the window
/// (a bare Jit takes writable memory it does not track as reading every flag).
fn shared_block_words_of(body: &str, bits32: bool, levers: &str) -> Vec<u32> {
    let code = &asm_all(&[body.into()], bits32)[0];
    let w = window_of(bits32);
    // SAFETY: as in exec
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let j = SharedJit::new(Config {
        bits32,
        ..cfg(levers)
    });
    let mut g = j.lock();
    vmmate_x86::jit::test_translate_code(&mut g, w.code)
        .expect("block")
        .0
}

/// The words of the tier-2 region `body` (a loop at the window's start) tiers up into, run
/// for 4096 iterations under `levers` with tier 2 on; the end state is the interpreter's.
fn region_words_of(isa: &Isa, body: &str, levers: &str) -> Vec<u32> {
    let code = &asm_all(&[body.into()], isa.bits32)[0];
    let mut st = start(isa.bits32, false);
    let w = window_of(isa.bits32);
    if isa.bits32 {
        (st.gpr[3], st.gpr[1], st.gpr[5]) = (0, 4096, w.data);
    } else {
        (st.gpr[8], st.gpr[2], st.gpr[9]) = (0, 4096, w.data);
    }
    let lv = format!(
        "{levers},tier2{}",
        if isa.bits32 { ",tier2_i386" } else { "" }
    );
    let oracle = exec(code, &st, Mode::Interp, Config::default());
    let before = vmmate_x86::jit::tier2_log().len();
    // (exec's run, with the emulator kept until the region's words are read)
    // SAFETY: as in exec
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len()) };
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            bits32: isa.bits32,
            ..cfg(&lv)
        },
    );
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(st.clone());
    cpu.rip = w.code;
    // SAFETY: the snippet's code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, oracle.data.len()) };
    let jit = End {
        cpu: *cpu,
        data: data.to_vec(),
        exit,
    };
    let d = diff(&oracle, &jit);
    assert!(d.is_empty(), "{body} ({lv}):\n{d}");
    let log = vmmate_x86::jit::tier2_log();
    let line = log
        .iter()
        .skip(before)
        .rev()
        .find_map(|l| l.split(": installed at ").nth(1))
        .unwrap_or_else(|| panic!("{body} ({lv}): no region: {log:#?}"));
    let host = u64::from_str_radix(line.split(':').next().unwrap().trim_start_matches("0x"), 16)
        .expect("host");
    let n: usize = line
        .split(", ")
        .find(|x| x.ends_with(" host words"))
        .and_then(|x| x.split(' ').next()?.parse().ok())
        .expect("words");
    // SAFETY: the region just installed, in the code cache `emu` keeps mapped.
    let words = unsafe { std::slice::from_raw_parts(host as *const u32, n) }.to_vec();
    drop(emu);
    words
}

/// OPT-FUND-ADCQ2: the carrier adds no word to an iteration of fundprobe's adc loops,
/// as tier-1 blocks or tier-2 regions; tier 1's add/adc is ADDS + ADC with the carrier on (the
/// carry-in from host NZCV) against ADDS, its record, CSET and two ADDs with it off. Tier 2
/// keeps the loop in registers in both arms (the same words): the carrier's only words are the
/// region exit's conversion, run once per call.
fn fund_loops_are_no_longer(isa: &Isa, loops: &[&str]) {
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));
    for body in loops {
        let t1 = |on: bool| {
            let lv = format!("{FUND_LEVERS}{}", if on { ",nzcv_carrier" } else { "" });
            loop_words(&block_words_of(body, isa.bits32, &lv))
        };
        let (on, off) = (t1(true), t1(false));
        let r = |on: bool| {
            let lv = format!("{FUND_LEVERS}{}", if on { ",nzcv_carrier" } else { "" });
            loop_words(&region_words_of(isa, body, &lv))
        };
        let (r_on, r_off) = (r(true), r(false));
        eprintln!(
            "fund loop (bits32 {}): tier 1 on {on} off {off} words per iteration, tier 2 on {r_on} off {r_off}: {body}",
            isa.bits32
        );
        if !forced {
            assert!(on < off, "{body}: tier 1 on {on}, off {off}");
            assert!(r_on <= r_off, "{body}: tier 2 on {r_on}, off {r_off}");
        }
    }
}

#[test]
fn fund_adc_loops_are_no_longer_with_the_carrier() {
    let Some(_g) = setup() else { return };
    fund_loops_are_no_longer(&X64, FUND_LOOPS);
}

#[test]
fn fund_adc_loops_are_no_longer_with_the_carrier_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    fund_loops_are_no_longer(&I386, FUND_LOOPS32);
}

/// OPT-FUND-ADCQ3: fundprobe32's 64-bit loop counter (`addl $1; adcl $0`, then
/// `cmpl; movl; sbbl` into JL) tiers up with the carrier: its SBB keeps its first operand for
/// the exit's record, and the SBB's carry-in is the CMP itself (SUBS: host C = NOT CF), so an
/// iteration is the safe point, the two adds, ADDS, ADC, the move, CMP, the copy, SBCS, B.LT.
#[test]
fn the_64_bit_counter_loop_tiers_up_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    let body = "xorl %ecx,%ecx; xorl %esi,%esi; movl $4096,%ebx; xorl %edi,%edi; 0: addl %ecx,%eax; addl %esi,%ebp; addl $0x1,%ecx; adcl $0x0,%esi; cmpl %ebx,%ecx; movl %esi,%edx; sbbl %edi,%edx; jl 0b";
    let n = loop_words(&region_words_of(
        &I386,
        body,
        &format!("{FUND_LEVERS},nzcv_carrier"),
    ));
    eprintln!("64-bit counter loop, tier 2 with the carrier: {n} words per iteration");
    assert!(n <= 11, "{n} words per iteration");
}

/// CARRIER_REC (Config::carrier_rec): LEVERS' FLAGS2 arms with the carrier form written at once.
const LEVERS_REC: &[&str] = &[
    "every,ic,fault_flags,statemap,flags2,nzcv_carrier,carrier_rec",
    "every,ic,fault_flags,dispatch2,statemap,flags2,flagx,flaginl,nzcv_carrier,carrier_rec",
];

/// Epilogues between a producer {P} and a RET whose continuation reads the flags ({C}): the
/// RET alone, a POP of a register the producer does not name, of one it names, and the stack
/// adjustment as the producer (its immediate with bit 4, AF's, clear and set).
const EPILOGUES: &[&str] = &[
    "call 1f; {C}; jmp 2f; 1: {P}; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %rbx; {P}; pop %rbx; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %rax; push %r8; {P}; mov %rdx,%rcx; pop %r8; pop %rax; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %rbx; sub $0x28,%rsp; {P}; mov %rax,(%rsp); add $0x28,%rsp; pop %rbx; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %rbx; sub $0x38,%rsp; {P}; add $0x38,%rsp; lea (%rax),%rcx; pop %rbx; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %rbx; {P}; sub $-0x18,%rsp; ret; 2:",
];

/// EPILOGUES in 32-bit code.
const EPILOGUES32: &[&str] = &[
    "call 1f; {C}; jmp 2f; 1: {P}; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %ebx; {P}; pop %ebx; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %eax; push %ecx; {P}; mov %edx,%ebx; pop %ecx; pop %eax; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %ebx; sub $0x28,%esp; {P}; mov %eax,(%esp); add $0x28,%esp; pop %ebx; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %ebx; sub $0x38,%esp; {P}; add $0x38,%esp; lea (%eax),%ecx; pop %ebx; ret; 2:",
    "call 1f; {C}; jmp 2f; 1: push %ebx; {P}; sub $-0x1c,%esp; ret; 2:",
];

/// The same epilogues with a faulting load where the carrier form is kept ({C} the fault):
/// after the POP of a register the producer names, after the stack adjustment's POP.
const EPILOGUE_FAULTS: &[&str] = &[
    "call 1f; jmp 2f; 1: push %rax; push %r8; {P}; pop %r8; {C}; pop %rax; ret; 2:",
    "call 1f; jmp 2f; 1: push %rbx; sub $0x28,%rsp; {P}; add $0x28,%rsp; pop %rbx; {C}; ret; 2:",
    "call 1f; jmp 2f; 1: push %rbx; {P}; add $0x18,%rsp; {C}; sub $0x18,%rsp; pop %rbx; ret; 2:",
];

const EPILOGUE_FAULTS32: &[&str] = &[
    "call 1f; jmp 2f; 1: push %eax; push %ecx; {P}; pop %ecx; {C}; pop %eax; ret; 2:",
    "call 1f; jmp 2f; 1: push %ebx; sub $0x28,%esp; {P}; add $0x28,%esp; pop %ebx; {C}; ret; 2:",
    "call 1f; jmp 2f; 1: push %ebx; {P}; add $0x18,%esp; {C}; sub $0x18,%esp; pop %ebx; ret; 2:",
];

fn rec_isa(isa: &Isa) -> Isa {
    Isa {
        levers: LEVERS_REC,
        ..*isa
    }
}

fn carried_epilogues(isa: &Isa, epilogues: &[&str], faults: &[&str]) {
    let isa = rec_isa(isa);
    let mut bad = compare(&isa, &bodies(&isa, epilogues, isa.consumers, false), false);
    bad.extend(compare(&isa, &bodies(&isa, faults, &[], true), true));
    report(bad);
}

/// CARRIER_REC: every producer's flags reach the RET's continuation exact through every
/// epilogue, and a fault where the carrier form is kept sees them exact too.
#[test]
fn carried_epilogues_keep_the_flags_exact() {
    let Some(_g) = setup() else { return };
    carried_epilogues(&X64, EPILOGUES, EPILOGUE_FAULTS);
}

#[test]
fn carried_epilogues_keep_the_flags_exact_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    carried_epilogues(&I386, EPILOGUES32, EPILOGUE_FAULTS32);
}

/// CARRIER_REC: the epilogue blocks' hot path (up to the host RET of a predicted return; the
/// exit stubs after it are cold) is shorter than with the carrier alone, and no longer than
/// with the carrier off (the words printed for the dump).
fn carried_blocks_are_shorter(bits32: bool, blocks: &[&str]) {
    let forced = |lever: &str| {
        std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == lever))
    };
    let hot = |w: Vec<u32>| {
        1 + w
            .iter()
            .position(|&x| x & 0xffff_fc1f == 0xd65f_0000)
            .unwrap_or_else(|| panic!("no host RET in {w:08x?}"))
    };
    for body in blocks {
        let n = |extra: &str| {
            hot(block_words_of(
                body,
                bits32,
                &format!("{FUND_LEVERS}{extra}"),
            ))
        };
        let (off, on, rec) = (n(""), n(",nzcv_carrier"), n(",nzcv_carrier,carrier_rec"));
        eprintln!(
            "carried block (bits32 {bits32}): hot words off {off} carrier {on} carrier_rec {rec}: {body}"
        );
        if !forced("carrier_rec") {
            assert!(rec < on, "{body}: carrier_rec {rec}, carrier {on}");
        }
        if !forced("nzcv_carrier") {
            assert!(rec <= off, "{body}: carrier_rec {rec}, off {off}");
        }
    }
}

/// CARRIER_REC: a block whose entry flags only a fault reads keeps the carrier as the carrier
/// form (Tr::carried_entry): a fault in its first instructions, before the one that writes
/// every flag, sees every producer's flags exact through every edge.
fn carried_entries(isa: &Isa, faults: &[&'static str]) {
    let mut bad = Vec::new();
    for &fault in faults {
        let isa = Isa {
            fault,
            ..rec_isa(isa)
        };
        bad.extend(compare(&isa, &bodies(&isa, isa.edges, &[], true), true));
    }
    report(bad);
}

#[test]
fn carried_entries_keep_the_flags_exact_at_a_fault() {
    let Some(_g) = setup() else { return };
    carried_entries(
        &X64,
        &[
            "addl (%rdi),%eax",
            "cmpq (%rdi),%rax",
            "movl (%rdi),%ecx; addl %ecx,%eax",
            "movq %rax,%rcx; testl (%rdi),%ecx",
            "addl %eax,(%rdi)",
        ],
    );
}

#[test]
fn carried_entries_keep_the_flags_exact_at_a_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    carried_entries(
        &I386,
        &[
            "addl (%edi),%eax",
            "cmpl (%edi),%eax",
            "movl (%edi),%ecx; addl %ecx,%eax",
            "movl %eax,%ecx; testl (%edi),%ecx",
            "addl %eax,(%edi)",
        ],
    );
}

/// CARRIER_REC: a loop whose head starts with a load and an ADD no longer saves the carrier
/// at its entry on every iteration.
#[test]
fn carried_entries_skip_the_save() {
    let Some(_g) = setup() else { return };
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| v.contains("carrier"));
    for body in [
        "0: addl (%rsi),%eax; addq $4,%rsi; decl %ecx; jnz 0b",
        "0: movzbl (%rsi),%eax; cmpl %edx,%eax; jae 1f; incq %rsi; jmp 0b; 1:",
    ] {
        let n = |x: &str| block_words_of(body, false, &format!("{FUND_LEVERS}{x}")).len();
        let (on, rec) = (n(",nzcv_carrier"), n(",nzcv_carrier,carrier_rec"));
        eprintln!("carried entry block: words carrier {on} carrier_rec {rec}: {body}");
        if !forced {
            assert_eq!(rec + 2, on, "{body}");
        }
    }
}

#[test]
fn carried_epilogue_blocks_are_shorter() {
    let Some(_g) = setup() else { return };
    carried_blocks_are_shorter(
        false,
        &[
            "addl %ecx,%eax; ret",
            "subq $8,%rsp; ret",
            "addq $0x28,%rsp; popq %rbx; ret",
            "addq $0x38,%rsp; popq %rbx; popq %rsi; ret",
            "cmpl %ecx,%eax; movl %edx,%eax; ret",
        ],
    );
}

#[test]
fn carried_epilogue_blocks_are_shorter_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    carried_blocks_are_shorter(
        true,
        &[
            "addl %ecx,%eax; ret",
            "subl $8,%esp; ret",
            "addl $0x28,%esp; popl %ebx; ret",
            "addl $0x38,%esp; popl %ebx; popl %esi; ret",
            "cmpl %ecx,%eax; movl %edx,%eax; ret",
        ],
    );
}

/// Seed 1795990564974 (family rep): a loop whose x87 tails are emitted inline in
/// the middle of the block (Tr::x87_tails_if_far) right after an RMWPEND `decq (%rsp)`: the
/// tails' helper calls wrote its pending record on their own path and the main path went on
/// without it, so the carrier at the loop's Jcc took a stale record (the loop ran ~2.7e9
/// times). The six levers it needs, then the shipping set.
#[test]
fn x87_tails_keep_a_pending_rmw_record() {
    let Some(_g) = setup() else { return };
    let levers: &[&str] = &[
        "fault_flags,nzcv_carrier,rmw_pend,flaginl,flags2,statemap",
        "fault_flags,nzcv_carrier,rmw_pend,flaginl,flags2,statemap,carrier_rec",
    ];
    let isa = Isa { levers, ..X64 };
    let body = "pushq $3; 2: pushq $1; 1: comisd %xmm15,%xmm0; setle %sil; lea -256161(%r8),%r9; movl 0x30(%rdi),%r9d; andw %di,0x58(%rdi); movw $9155,%ax; imull %ecx; testw %r13w,%r12w; je 3f; stmxcsr 0xf8(%rdi); fld1; fldl 0xb0(%rdi); fabs; faddp; fstps 0x88(%rdi); ldmxcsr 0xf8(%rdi); movl $0,0xf8(%rdi); stmxcsr 0xf8(%rdi); fldz; fldl 0xd8(%rdi); frndint; faddp; fstps 0xb8(%rdi); ldmxcsr 0xf8(%rdi); movl $0,0xf8(%rdi); decq %r14; lea 0x19(%rdi),%r11; mull 40(%r11); lock xaddw %r10w,0x60(%rdi); xorq 0x10(%rdi),%r12; shufps $122,%xmm10,%xmm11; pminsd 0xe0(%rdi),%xmm15; cmovlq %r10,%rdx; lea 0x50(%rdi),%r13; lock xaddl %ecx,(%r13); testl %r14d,0x20(%rdi); movss 0xa4(%rdi),%xmm0; lea 0x83(%rdi),%r9; cmpl (%r9),%eax; stmxcsr 0xf8(%rdi); fildl 0xe8(%rdi); fmull 0x80(%rdi); fistpl 0xc8(%rdi); ldmxcsr 0xf8(%rdi); movl $0,0xf8(%rdi); decq (%rsp); jnz 1b; 3: lea 8(%rsp),%rsp; decq (%rsp); jnz 2b; lea 8(%rsp),%rsp";
    report(compare_with(&isa, &[body.to_string()], false, levers));
}

/// Row E: a Jcc the block goes on after (FALLSB) whose taken
/// target reads the flags takes the carrier on that edge from host NZCV as its producer left it
/// (CMP/SUB: no word; TEST/AND: one CFINV), not by comparing the record's registers again (the
/// fall-through's RET takes it from the ADD before it).
#[test]
fn jcc_edges_take_the_carrier_from_host_nzcv() {
    let Some(_g) = setup() else { return };
    // CMP/CMN (shifted register or immediate, either width) with Rd = ZR
    let cmp = |x: u32| {
        x & 0x1f == 0x1f && matches!(x & 0x7f20_0000, 0x6b00_0000 | 0x2b00_0000)
            || x & 0x1f == 0x1f && matches!(x & 0x7f80_0000, 0x7100_0000 | 0x3100_0000)
    };
    let mut bad = Vec::new();
    for body in [
        "cmp %ecx,%eax; jne 1f; mov %eax,8(%rbp); add %edx,%ebx; ret; 1: adc $0,%ebx",
        "cmpl $0,8(%rbp); jne 1f; mov %eax,8(%rbp); add %edx,%ebx; ret; 1: adc $0,%ebx",
        "sub %ecx,%eax; jb 1f; mov %eax,8(%rbp); add %edx,%ebx; ret; 1: adc $0,%ebx",
        "test %eax,%eax; je 1f; mov %eax,8(%rbp); add %edx,%ebx; ret; 1: adc $0,%ebx",
        "and %ecx,%eax; js 1f; mov %eax,8(%rbp); add %edx,%ebx; ret; 1: adc $0,%ebx",
    ] {
        for lv in [
            "fault_flags,nzcv_carrier,fallsb,fallsb_f2",
            "every,ic,fault_flags,statemap,flags2,nzcv_carrier,fallsb,fallsb_f2,rmw_pend,narrow,flags_nzcv",
        ] {
            let ws = block_words_of(body, false, lv);
            let n = ws.iter().filter(|&&x| cmp(x)).count();
            if n != 0 {
                bad.push(format!("{body} [{lv}]: {n} compares: {ws:08x?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Plain block-ending Jcc with one flag-live edge (non-FALLSB, e.g. `testb $0xf,%al; je`):
/// the live edge converts the carrier from host NZCV instead of comparing the lazy record again,
/// and matches the interpreter across both taken-live and fall-through-live shapes (including
/// `exit_record` CMP/TEST/SUB/DEC).
#[test]
fn plain_jcc_edges_take_the_carrier_from_host_nzcv() {
    let Some(_g) = setup() else { return };
    // CMP/CMN (shifted register or immediate, either width) with Rd = ZR
    let cmp = |x: u32| {
        x & 0x1f == 0x1f && matches!(x & 0x7f20_0000, 0x6b00_0000 | 0x2b00_0000)
            || x & 0x1f == 0x1f && matches!(x & 0x7f80_0000, 0x7100_0000 | 0x3100_0000)
    };
    let levers = [
        "fault_flags,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv",
    ];
    let mut bad = Vec::new();
    for body in [
        // taken edge live (sub-branch 2)
        "test %eax,%eax; je 1f; add %edx,%eax; ret; 1: adc $0,%ebx",
        "cmp %ecx,%eax; jne 1f; add %edx,%eax; ret; 1: adc $0,%ebx",
        "cmpl $0,8(%rbp); jne 1f; add %edx,%eax; ret; 1: adc $0,%ebx",
        "sub %ecx,%eax; jb 1f; add %edx,%eax; ret; 1: adc $0,%ebx",
        "and %ecx,%eax; js 1f; add %edx,%eax; ret; 1: adc $0,%ebx",
        "testb $0xf,%al; je 1f; add %edx,%eax; ret; 1: adc $0,%ebx",
        // fall-through edge live (sub-branch 1 under flags2, sub-branch 2 / exit_record otherwise)
        "sub %ecx,%eax; jb 1f; adc $0,%ebx; ret; 1: add %edx,%eax; ret",
        "and %ecx,%eax; js 1f; adc $0,%ebx; ret; 1: add %edx,%eax; ret",
        "test %eax,%eax; je 1f; adc $0,%ebx; ret; 1: add %edx,%eax; ret",
    ] {
        for lv in levers {
            let ws = shared_block_words_of(body, false, lv);
            let n = ws.iter().filter(|&&x| cmp(x)).count();
            if n != 0 {
                bad.push(format!("{body} [{lv}]: {n} compares: {ws:08x?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    // Differential check against Mode::Interp for one-live-edge Jccs (taken-live and
    // fall-through-live, both branch directions, plus exit_record INC/DEC with live CF).
    let diff_bodies: Vec<String> = [
        "test %eax,%eax; jne 1f; add %edx,%eax; jmp 2f; 1: adc $0,%edx; pushf; pop %rsi; 2:",
        "test %eax,%eax; je 1f; add %edx,%eax; jmp 2f; 1: adc $0,%edx; pushf; pop %rsi; 2:",
        "cmp %ecx,%eax; jne 1f; add %edx,%eax; jmp 2f; 1: adc $0,%edx; pushf; pop %rsi; 2:",
        "sub %ecx,%eax; jb 1f; add %edx,%eax; jmp 2f; 1: adc $0,%edx; pushf; pop %rsi; 2:",
        "and %ecx,%eax; jns 1f; add %edx,%eax; jmp 2f; 1: adc $0,%edx; pushf; pop %rsi; 2:",
        "testb $0xf,%al; je 1f; add %edx,%eax; jmp 2f; 1: adc $0,%edx; pushf; pop %rsi; 2:",
        "testb $0x80,%al; jne 1f; add %edx,%eax; jmp 2f; 1: adc $0,%edx; pushf; pop %rsi; 2:",
        "sub %ecx,%eax; jae 1f; adc $0,%edx; pushf; pop %rsi; jmp 2f; 1: add %edx,%eax; 2:",
        "and %ecx,%eax; js 1f; adc $0,%edx; pushf; pop %rsi; jmp 2f; 1: add %edx,%eax; 2:",
        "test %eax,%eax; je 1f; adc $0,%edx; pushf; pop %rsi; jmp 2f; 1: add %edx,%eax; 2:",
        "sub $1,%eax; je 1f; adc $0,%edx; pushf; pop %rsi; jmp 2f; 1: add %edx,%eax; 2:",
        "stc; dec %ecx; je 1f; adc $0,%edx; pushf; pop %rsi; jmp 2f; 1: add %edx,%eax; 2:",
        "cmp %ecx,%eax; jne 1f; adc $0,%edx; pushf; pop %rsi; jmp 2f; 1: add %edx,%eax; 2:",
        "cmp %ecx,%eax; je 1f; adc $0,%edx; pushf; pop %rsi; jmp 2f; 1: add %edx,%eax; 2:",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    report(compare_with(&X64, &diff_bodies, false, &levers));
}

/// A fault in PUSHF's own store after the carrier's record form
/// (Tr::carrier_save) rebuilds the producer's flags, and the YMM upper halves (YWB) and MMX
/// values (MMXR) left unstored before it, as the interpreter has them.
#[test]
fn pushf_store_faults_keep_flags_ymm_and_mm() {
    let Some(_g) = setup() else { return };
    let levers: &[&str] = &[
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,flags_nzcv",
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,flags_nzcv,avxq,ywb",
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,flags_nzcv,mmx_lazy,mmxv,mmxwb,mmxwarm,mmxr",
        "every,ic,fault_flags,statemap_shadow,nzcv_carrier,flags_nzcv,avxq,ywb,mmx_lazy,mmxv,mmxwb,mmxwarm,mmxr",
    ];
    let mut bad = Vec::new();
    for (bits32, sets) in [
        (
            false,
            ["", "vaddps %ymm1,%ymm2,%ymm3; ", "paddd %mm1,%mm2; "],
        ),
        (
            true,
            ["", "vaddps %ymm1,%ymm2,%ymm3; ", "paddd %mm1,%mm2; "],
        ),
    ] {
        if bits32 && testkit::skip_i386() {
            continue;
        }
        let (di, sp) = if bits32 {
            ("%edi", "%esp")
        } else {
            ("%rdi", "%rsp")
        };
        let mut bodies = Vec::new();
        for set in sets {
            for p in [
                "add %ecx,%eax",
                "sub $0x81,%eax",
                "cmp %ecx,%eax",
                "and %ecx,%eax",
                "stc",
            ] {
                bodies.push(format!("lea 8({di}),{sp}; {set}{p}; pushf"));
                bodies.push(format!("lea 8({di}),{sp}; {set}{p}; lahf; pushf"));
            }
        }
        for (body, code) in bodies.iter().zip(asm_all(&bodies, bits32)) {
            let mut st = start(bits32, true);
            for k in 0..16 {
                st.xmm[k] = [0x3f80_0000_4000_0000 + k as u64, 0x4040_0000_3f00_0000];
                st.ymmh[k] = [0x4080_0000_3e80_0000 << (k & 1), 0x3fc0_0000_4120_0000];
            }
            for n in 0..8u8 {
                vmmate_x86::x87::mmx_set(&mut st, n, 0x0101_0101_0202_0202 * (n as u64 + 1));
            }
            let oracle = Config {
                interp_only: true,
                ..Config::default()
            };
            let i = exec(&code, &st, Mode::Jit, oracle);
            assert!(matches!(i.exit, Exit::Fault(_)), "{body}: {:?}", i.exit);
            for lv in levers {
                let j = exec(&code, &st, Mode::Jit, cfg(lv));
                let mut d = diff(&i, &j);
                for r in 0..16 {
                    if i.cpu.xmm[r] != j.cpu.xmm[r] || i.cpu.ymmh[r] != j.cpu.ymmh[r] {
                        d += &format!(
                            "  ymm{r}: oracle {:x?}{:x?} JIT {:x?}{:x?}\n",
                            i.cpu.ymmh[r], i.cpu.xmm[r], j.cpu.ymmh[r], j.cpu.xmm[r]
                        );
                    }
                }
                for n in 0..8u8 {
                    let (a, b) = (
                        vmmate_x86::x87::mmx_get(&i.cpu, n),
                        vmmate_x86::x87::mmx_get(&j.cpu, n),
                    );
                    if a != b {
                        d += &format!("  mm{n}: oracle {a:#x} JIT {b:#x}\n");
                    }
                }
                if !d.is_empty() {
                    bad.push(format!("{body} [bits32 {bits32}, {lv}]\n{d}"));
                }
            }
        }
    }
    report(bad);
}

/// Approach B: flag-transparent x87/FPU ops preserve `Tr::known` across both
/// native fast paths (`translate/x87.rs`) and interpreter helpers (`helper_inst_body`), so
/// `carrier_out` at the block exit emits `carrier_known` directly with 0 `carrier_dynamic` words
/// and 0 `helper_materialize` calls (e.g. an ALU producer followed by `flds; ret $8`).
fn x87_keeps_known_carrier_static_for(isa: &Isa) {
    let sp = if isa.bits32 { "%esp" } else { "%rsp" };
    let si = if isa.bits32 { "%esi" } else { "%rsi" };
    // carrier_dynamic entry `cmp x13, #NZCV_OP` and fallback `tst x13, #0xff`
    const CMP_FOP_NZCV: u32 = 0xf120_2dbf;
    const TST_FOP_FF: u32 = 0xf240_1dbf;
    let levers = [
        "fault_flags,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv,x87_neon_fcomi",
    ];
    let blocks = [
        format!("addl %ecx,%eax; flds ({sp}); ret $8"),
        format!("decl %eax; flds ({sp}); ret $8"),
        format!("incl %eax; fstps ({sp}); ret $8"),
        format!("shll $3,%eax; flds ({sp}); ret $8"),
        "subl %ecx,%eax; faddp; ret $8".to_string(),
        "cmpl %ecx,%eax; fxch %st(1); ret $8".to_string(),
        format!("testl %ecx,%eax; fldcw ({si}); ret $8"),
        format!("addl %ecx,%eax; fnstsw ({si}); ret $8"),
        "addl %ecx,%eax; fwait; ret $8".to_string(),
        format!("addl %ecx,%eax; fnsave ({si}); ret $8"),
        "addl %ecx,%eax; fnclex; ret $8".to_string(),
        "addl %ecx,%eax; fninit; ret $8".to_string(),
        "addl %ecx,%eax; fcmovb %st(1),%st; ret $8".to_string(),
        format!("addl %ecx,%eax; flds ({sp}); jmp 1f; 1: adc $0,%edx"),
    ];
    let mut bad = Vec::new();
    for body in &blocks {
        for lv in levers {
            let ws = shared_block_words_of(body, isa.bits32, lv);
            let dyn_n = ws
                .iter()
                .filter(|&&w| w == CMP_FOP_NZCV || w == TST_FOP_FF)
                .count();
            if dyn_n != 0 {
                bad.push(format!(
                    "{body} [bits32={} {lv}]: {dyn_n} carrier_dynamic/materialize words (total {}w)",
                    isa.bits32,
                    ws.len()
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    // Runtime verification: 0 helper_materialize calls and exact interpreter match for
    // `add/dec/inc/shl; x87; ret $8`.
    vmmate_x86::jit::HELPER_PROFILE.store(true, std::sync::atomic::Ordering::Relaxed);
    let materialize = || -> u64 {
        vmmate_x86::jit::helper_profile()
            .into_iter()
            .filter(|(k, _)| k.starts_with("materialize"))
            .map(|(_, n)| n)
            .sum()
    };
    let sub_sp = if isa.bits32 {
        "pushl $0; pushl $0"
    } else {
        "sub $16,%rsp"
    };
    let pop_fl = if isa.bits32 {
        "pushf; pop %edi"
    } else {
        "pushf; pop %rdi"
    };
    let run_bodies: Vec<String> = [
        format!(
            "{sub_sp}; call 1f; {pop_fl}; fstp %st(0); jmp 2f; \
             1: addl %ecx,%eax; flds 8({sp}); ret $8; 2:"
        ),
        format!(
            "{sub_sp}; call 1f; {pop_fl}; fstp %st(0); jmp 2f; \
             1: decl %eax; flds 8({sp}); ret $8; 2:"
        ),
        format!(
            "{sub_sp}; call 1f; {pop_fl}; fstp %st(0); jmp 2f; \
             1: incl %eax; flds 8({sp}); ret $8; 2:"
        ),
        format!(
            "{sub_sp}; call 1f; {pop_fl}; fstp %st(0); jmp 2f; \
             1: shll $3,%eax; flds 8({sp}); ret $8; 2:"
        ),
        format!(
            "{sub_sp}; call 1f; {pop_fl}; jmp 2f; \
             1: addl %ecx,%eax; fwait; ret $8; 2:"
        ),
        // helper_inst_body flag-transparent x87 ops: fnsave/frstor, fnclex, fninit, fcmovcc reader
        format!(
            "{sub_sp}; call 1f; {pop_fl}; jmp 2f; \
             1: addl %ecx,%eax; fnsave 0x40({si}); frstor 0x40({si}); ret $8; 2:"
        ),
        format!(
            "{sub_sp}; call 1f; {pop_fl}; jmp 2f; \
             1: decl %eax; fnclex; ret $8; 2:"
        ),
        format!(
            "{sub_sp}; call 1f; {pop_fl}; jmp 2f; \
             1: incl %eax; fninit; ret $8; 2:"
        ),
        format!(
            "fld1; fldz; {sub_sp}; call 1f; {pop_fl}; fstp %st(0); fstp %st(0); jmp 2f; \
             1: addl %ecx,%eax; fcmovb %st(1),%st; ret $8; 2:"
        ),
    ]
    .into_iter()
    .collect();
    report(compare_with(isa, &run_bodies, false, &levers));
    for (body, code) in run_bodies.iter().zip(asm_all(&run_bodies, isa.bits32)) {
        for lv in levers {
            let before = materialize();
            let mut st = start(isa.bits32, false);
            st.gpr[0] = 0x7fff_fffe;
            st.gpr[1] = 5;
            exec(&code, &st, Mode::Jit, cfg(lv));
            let after = materialize();
            assert_eq!(
                after - before,
                0,
                "{body} [bits32={} {lv}]: called helper_materialize {} times",
                isa.bits32,
                after - before
            );
        }
    }
}

#[test]
fn x87_keeps_known_carrier_static() {
    let Some(_g) = setup() else { return };
    x87_keeps_known_carrier_static_for(&X64);
}

#[test]
fn x87_keeps_known_carrier_static_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    x87_keeps_known_carrier_static_for(&I386);
}

/// Translation-only i386 (`bits32: true`) word pin: runs unconditionally even without the
/// entitled <4 GiB i386 execution window (`words_of` comment, line 1013).
#[test]
fn x87_keeps_known_carrier_words_i386() {
    let Some(_g) = setup() else { return };
    const CMP_FOP_NZCV: u32 = 0xf120_2dbf;
    const TST_FOP_FF: u32 = 0xf240_1dbf;
    let levers = [
        "fault_flags,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv,x87_neon_fcomi",
    ];
    let blocks = [
        "addl %ecx,%eax; flds (%esp); ret $8",
        "decl %eax; flds (%esp); ret $8",
        "incl %eax; fstps (%esp); ret $8",
        "shll $3,%eax; flds (%esp); ret $8",
        "subl %ecx,%eax; faddp; ret $8",
        "cmpl %ecx,%eax; fxch %st(1); ret $8",
        "testl %ecx,%eax; fldcw (%esi); ret $8",
        "addl %ecx,%eax; fnstsw (%esi); ret $8",
        "addl %ecx,%eax; fwait; ret $8",
        "addl %ecx,%eax; fnsave (%esi); ret $8",
        "addl %ecx,%eax; fnclex; ret $8",
        "addl %ecx,%eax; fninit; ret $8",
        "addl %ecx,%eax; fcmovb %st(1),%st; ret $8",
    ];
    let w = window_of(false);
    let mut bad = Vec::new();
    for (body, code) in blocks.iter().zip(asm_all(
        &blocks.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        true,
    )) {
        // SAFETY: as in shared_block_words_of
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        for lv in levers {
            let j = SharedJit::new(Config {
                bits32: true,
                ..cfg(lv)
            });
            let mut g = j.lock();
            let ws = vmmate_x86::jit::test_translate_code(&mut g, w.code)
                .expect("i386 block")
                .0;
            let dyn_n = ws
                .iter()
                .filter(|&&x| x == CMP_FOP_NZCV || x == TST_FOP_FF)
                .count();
            if dyn_n != 0 {
                bad.push(format!(
                    "{body} [i386 {lv}]: {dyn_n} dynamic/materialize words"
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Differential coverage for Approach B across CW 0x37f and 0x26f, default levers and
/// `x87_neon_fcomi`, covering add/inc/dec/shl/sub/cmp/test -> x87 ops -> Jcc/SETcc/ADC/PUSHF/exit,
/// plus FCOMI/FUCOMI(P) (must overwrite flags even when `x87_neon_fcomi` is off) and FCMOVcc
/// (must read and preserve prior flags).
fn x87_keeps_known_differential_for(isa: &Isa) {
    let si = if isa.bits32 { "%esi" } else { "%rsi" };
    let sp = if isa.bits32 { "%esp" } else { "%rsp" };
    let pop_fl = if isa.bits32 {
        "pushf; pop %edi"
    } else {
        "pushf; pop %rdi"
    };
    let sub_sp = if isa.bits32 {
        "pushl $0; pushl $0"
    } else {
        "sub $16,%rsp"
    };
    let levers = [
        "",
        "fault_flags,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv,x87_neon_fcomi",
    ];
    let mut bodies = Vec::new();
    let producers = [
        "mov $0x7fffffff,%eax; mov $3,%ecx; addl %ecx,%eax",
        "mov $0xffffffff,%eax; mov $1,%ecx; addl %ecx,%eax",
        "stc; mov $0x80000000,%eax; decl %eax",
        "clc; mov $0x7fffffff,%eax; incl %eax",
        "mov $0x50000000,%eax; shll $3,%eax",
        "mov $5,%eax; mov $9,%ecx; subl %ecx,%eax",
        "mov $0x80,%eax; mov $0x7f,%ecx; cmpl %ecx,%eax",
        "mov $0x80,%eax; mov $0x80,%ecx; testl %ecx,%eax",
    ];
    let x87_ops = [
        format!("flds 16({si}); fstp %st(0)"),
        format!("fld1; fstps 4({si})"),
        "fld1; fld1; faddp; fstp %st(0)".to_string(),
        "fld1; fldz; fxch %st(1); fstp %st(0); fstp %st(0)".to_string(),
        format!("fldcw ({si})"),
        format!("fnstsw 8({si})"),
        "fnstsw %ax".to_string(),
        "fwait".to_string(),
        format!("fnsave 0x40({si})"),
    ];
    for cw in [0x037fu32, 0x026f] {
        for p in &producers {
            for x in &x87_ops {
                bodies.push(format!(
                    "movw ${cw:#x},({si}); movl $0x3fc00000,16({si}); fldcw ({si}); \
                     {p}; {x}; setb %dl; setl %bl; seto %ch; adcl $0,%edx; \
                     je 1f; xor $1,%edx; 1: {pop_fl}"
                ));
            }
            // Block exit (`ret $8`) after x87 op with live flags
            bodies.push(format!(
                "movw ${cw:#x},({si}); fldcw ({si}); {sub_sp}; call 1f; {pop_fl}; \
                 fstp %st(0); jmp 2f; 1: {p}; flds 8({sp}); ret $8; 2:"
            ));
        }
        // Negative cases: FCOMI / FUCOMI / FCOMIP / FUCOMIP after ADD/DEC must overwrite flags
        // (both ordered <, >, = and unordered QNaN; both x87_neon_fcomi off and on).
        for (a_bits, b_bits) in [
            (0x3f80_0000u32, 0x4000_0000u32), // 1.0 < 2.0
            (0x4000_0000u32, 0x3f80_0000u32), // 2.0 > 1.0
            (0x3f80_0000u32, 0x3f80_0000u32), // 1.0 == 1.0
            (0x7fc0_0000u32, 0x3f80_0000u32), // QNaN vs 1.0 (unordered)
        ] {
            for op in ["fcomi", "fucomi", "fcomip", "fucomip"] {
                let pop2 = if op.ends_with('p') {
                    "fstp %st(0)"
                } else {
                    "fstp %st(0); fstp %st(0)"
                };
                bodies.push(format!(
                    "movw ${cw:#x},({si}); fldcw ({si}); \
                     movl ${b_bits:#x},16({si}); movl ${a_bits:#x},20({si}); \
                     flds 16({si}); flds 20({si}); \
                     mov $0x7fffffff,%eax; mov $5,%ecx; addl %ecx,%eax; \
                     {op} %st(1),%st; setb %dl; sete %bl; setp %ch; {pop_fl}; {pop2}"
                ));
                // Also across a `ret $8` edge so carrier_out is tested after FCOMI!
                bodies.push(format!(
                    "movw ${cw:#x},({si}); fldcw ({si}); \
                     movl ${b_bits:#x},16({si}); movl ${a_bits:#x},20({si}); \
                     flds 16({si}); flds 20({si}); \
                     {sub_sp}; call 1f; {pop_fl}; {pop2}; jmp 2f; \
                     1: mov $0x7fffffff,%eax; mov $5,%ecx; addl %ecx,%eax; \
                     {op} %st(1),%st; ret $8; 2:"
                ));
            }
        }
        // Negative/reader case: FCMOVcc reads prior producer flags and leaves them intact
        for fcmov in [
            "fcmovb", "fcmove", "fcmovbe", "fcmovu", "fcmovnb", "fcmovne",
        ] {
            for p in [
                "mov $0xffffffff,%eax; mov $1,%ecx; addl %ecx,%eax",
                "mov $5,%eax; mov $9,%ecx; subl %ecx,%eax",
                "mov $7,%eax; mov $7,%ecx; cmpl %ecx,%eax",
            ] {
                bodies.push(format!(
                    "movw ${cw:#x},({si}); fldcw ({si}); \
                     fld1; fldz; {p}; {fcmov} %st(1),%st; \
                     fstps 24({si}); fstp %st(0); setb %dl; adcl $0,%edx; {pop_fl}"
                ));
            }
        }
    }
    report(compare_with(isa, &bodies, false, &levers));
}

#[test]
fn x87_keeps_known_differential() {
    let Some(_g) = setup() else { return };
    x87_keeps_known_differential_for(&X64);
}

#[test]
fn x87_keeps_known_differential_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    x87_keeps_known_differential_for(&I386);
}

/// Faulting x87 memory operand (`flds (%rdi)` / `fstps (%rdi)` with unmapped RDI = 0x10) after
/// flag producers: exact EFLAGS must be recovered at the fault under plain, `nzcv_carrier`,
/// `flags2`/`statemap`, and `statemap_shadow`.
fn x87_keeps_known_fault_for(isa: &Isa) {
    let di = if isa.bits32 { "%edi" } else { "%rdi" };
    let si = if isa.bits32 { "%esi" } else { "%rsi" };
    let sub_sp = if isa.bits32 {
        "pushl $0; pushl $0"
    } else {
        "sub $16,%rsp"
    };
    let levers = [
        "",
        "fault_flags,nzcv_carrier",
        "fault_flags,statemap,statemap_shadow,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv,x87_neon_fcomi",
    ];
    let producers = [
        "mov $0x7fffffff,%eax; mov $3,%ecx; addl %ecx,%eax",
        "mov $0xffffffff,%eax; mov $1,%ecx; addl %ecx,%eax",
        "stc; mov $0x80000000,%eax; decl %eax",
        "clc; mov $0x7fffffff,%eax; incl %eax",
        "mov $0x50000000,%eax; shll $3,%eax",
        "mov $5,%eax; mov $9,%ecx; subl %ecx,%eax",
        "mov $0x80,%eax; mov $0x7f,%ecx; cmpl %ecx,%eax",
        "mov $0x80,%eax; mov $0x80,%ecx; testl %ecx,%eax",
    ];
    let mut bodies = Vec::new();
    for p in producers {
        // Faulting x87 memory operand itself
        bodies.push(format!("{p}; flds ({di}); ret"));
        bodies.push(format!("fld1; {p}; fstps ({di}); ret"));
        bodies.push(format!("{p}; flds ({di}); adc $0,%edx"));
        // Fault AFTER a kept-known x87 op: same block, jmp, and cross-block ret edge
        bodies.push(format!(
            "movl $0x3fc00000,({si}); {p}; flds ({si}); mov ({di}),%eax"
        ));
        bodies.push(format!(
            "movl $0x3fc00000,({si}); {p}; flds ({si}); jmp 1f; 1: mov ({di}),%eax"
        ));
        bodies.push(format!(
            "movl $0x3fc00000,({si}); {sub_sp}; call 1f; mov ({di}),%eax; jmp 2f; \
             1: {p}; flds ({si}); ret $8; 2:"
        ));
    }
    report(compare_with(isa, &bodies, true, &levers));
}

/// A flag producer before a screened x87 run (`Config::x87_screen_run`, `x87_t1`)
/// must keep `Tr::known` identically across both passes, so `X87_SCREEN_RETRIES` does not rise
/// and the post-run carrier exit calls `helper_materialize` 0 times.
#[test]
fn x87_keeps_known_screened_run_no_retries() {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(_g) = setup() else { return };
    let levers = [
        "fault_flags,nzcv_carrier,x87_t1",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv,x87_t1",
    ];
    let bodies: Vec<String> = [
        "sub $16,%rsp; call 1f; pushf; pop %rdi; jmp 2f; \
         1: mov $0x7fffffff,%eax; mov $3,%ecx; addl %ecx,%eax; \
         fld1; fld1; faddp; fld1; fmulp; fstp %st(0); ret $8; 2:",
        "sub $16,%rsp; call 1f; pushf; pop %rdi; jmp 2f; \
         1: stc; mov $0x80000000,%eax; decl %eax; \
         fld1; fld1; faddp; fld1; fmulp; fstp %st(0); ret $8; 2:",
        "sub $16,%rsp; call 1f; pushf; pop %rdi; jmp 2f; \
         1: mov $0x50000000,%eax; shll $3,%eax; \
         fld1; fld1; faddp; fld1; fmulp; fstp %st(0); ret $8; 2:",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let runs0 = vmmate_x86::jit::X87_SCREEN_RUNS.load(Relaxed);
    let retries0 = vmmate_x86::jit::X87_SCREEN_RETRIES.load(Relaxed);
    report(compare_with(&X64, &bodies, false, &levers));
    let runs1 = vmmate_x86::jit::X87_SCREEN_RUNS.load(Relaxed);
    let retries1 = vmmate_x86::jit::X87_SCREEN_RETRIES.load(Relaxed);
    assert!(
        runs1 > runs0,
        "expected screened x87 runs to form (before={runs0}, after={runs1})"
    );
    assert_eq!(
        retries1, retries0,
        "X87_SCREEN_RETRIES rose across screened x87 runs after flag producers ({retries0} -> {retries1})"
    );
}

#[test]
fn x87_keeps_known_fault() {
    let Some(_g) = setup() else { return };
    x87_keeps_known_fault_for(&X64);
}

#[test]
fn x87_keeps_known_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    x87_keeps_known_fault_for(&I386);
}

/// Self-loop Jcc whose head writes all flags (`!entry_live`) and whose fall-through exit reads
/// flags: the exit slot takes the carrier from host NZCV instead of comparing the lazy record
/// again, and matches the interpreter across multi-iteration exits (including `exit_record`
/// CMP/TEST/SUB/DEC with live CF and a faulting post-exit target).
#[test]
fn self_loop_jcc_exit_takes_the_carrier_from_host_nzcv() {
    let Some(_g) = setup() else { return };
    // CMP/CMN (shifted register or immediate, either width) with Rd = ZR
    let cmp = |x: u32| {
        x & 0x1f == 0x1f && matches!(x & 0x7f20_0000, 0x6b00_0000 | 0x2b00_0000)
            || x & 0x1f == 0x1f && matches!(x & 0x7f80_0000, 0x7100_0000 | 0x3100_0000)
    };
    let back_bcond = |w: &[u32]| {
        w.iter()
            .position(|&x| x & 0xff00_0010 == 0x5400_0000 && ((x as i32) << 8 >> 13) <= 0)
            .unwrap_or_else(|| panic!("no backward B.cond in {w:08x?}"))
    };
    let levers = [
        "fault_flags,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv",
    ];
    let mut bad = Vec::new();
    for body in [
        "1: add %edx,%edi; test %ecx,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: add %edx,%edi; cmp %esi,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: add %edx,%edi; cmpl $0,8(%rbp); jne 1b; adc $0,%ebx; ret",
        "1: add %edx,%edi; sub %esi,%ecx; jb 1b; adc $0,%ebx; ret",
        "1: add %edx,%edi; and %esi,%ecx; js 1b; adc $0,%ebx; ret",
        "1: add %edx,%edi; add %esi,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: add %edx,%edi; testb $0xf,%cl; je 1b; adc $0,%ebx; ret",
        "1: add %edx,%edi; sub %esi,%ecx; jne 1b; pushf; pop %rsi; ret",
    ] {
        for lv in levers {
            let ws = shared_block_words_of(body, false, lv);
            let bc = back_bcond(&ws);
            let n = ws[bc + 1..].iter().filter(|&&x| cmp(x)).count();
            if n != 0 {
                bad.push(format!("{body} [{lv}]: {n} exit compares: {ws:08x?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    let diff_bodies: Vec<String> = [
        "mov $5,%ecx; mov $3,%edx; 1: add %edx,%edi; lea -1(%rcx),%ecx; test %ecx,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov $1,%esi; mov $3,%edx; 1: add %edx,%edi; lea -1(%rcx),%ecx; cmp %esi,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov $2,%esi; mov $3,%edx; 1: add %edx,%edi; lea -1(%rcx),%ecx; cmp %esi,%ecx; jae 1b; adc $0,%ebx; pushf; pop %rsi",
        "movl $4,8(%rbp); mov $3,%edx; 1: add %edx,%edi; subl $1,8(%rbp); cmpl $0,8(%rbp); jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov $2,%esi; mov $3,%edx; 1: add %edx,%edi; sub %esi,%ecx; jae 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $0x1e,%ecx; mov $0x1f,%esi; 1: add $1,%edi; shr $1,%ecx; and %esi,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $0xfffffffc,%ecx; mov $1,%esi; 1: add $3,%edi; add %esi,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $0x18,%ecx; 1: add $1,%edi; shr $1,%ecx; testb $0xf,%cl; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $0x80,%ecx; 1: add $1,%edi; shr $1,%ecx; testb $0xf,%cl; je 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $4,%ecx; xor %edi,%edi; 1: add $0x80000000,%edi; dec %ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $3,%ecx; xor %edi,%edi; 1: add $0x80000000,%edi; dec %ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $4,%ecx; 1: add $3,%edi; sub $1,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    report(compare_with(&X64, &diff_bodies, false, &levers));

    let fault_bodies: Vec<String> = [
        "mov $4,%ecx; mov $3,%edx; 1: add %edx,%eax; lea -1(%rcx),%ecx; test %ecx,%ecx; jne 1b; mov (%rdi),%eax",
        "mov $4,%ecx; mov $1,%esi; mov $3,%edx; 1: add %edx,%eax; lea -1(%rcx),%ecx; cmp %esi,%ecx; jne 1b; mov (%rdi),%eax",
        "mov $5,%ecx; mov $2,%esi; mov $3,%edx; 1: add %edx,%eax; sub %esi,%ecx; jae 1b; mov (%rdi),%eax",
        "mov $0x18,%ecx; 1: add $1,%eax; shr $1,%ecx; testb $0xf,%cl; jne 1b; mov (%rdi),%eax",
        "mov $4,%ecx; xor %eax,%eax; 1: add $0x80000000,%eax; dec %ecx; jne 1b; mov (%rdi),%eax",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    report(compare_with(&X64, &fault_bodies, true, &levers));
}

/// LOOPSTEADY's exits (`steady_edge`) and back-edge-to-entry (`steady_entry`,
/// both the hot Arm 3 back edge for non-`f2` producers like ADC/SBB and 8/16-bit and Arm 2's
/// PENDING stub) take the carrier from host NZCV instead of re-comparing the lazy record.
#[test]
fn steady_edge_and_entry_take_the_carrier_from_host_nzcv() {
    let Some(_g) = setup() else { return };
    // CMP/CMN (shifted register or immediate) or ADCS/SBCS with Rd = ZR
    let re_cmp = |x: u32| {
        x & 0x1f == 0x1f
            && (matches!(x & 0x7f20_0000, 0x6b00_0000 | 0x2b00_0000)
                || matches!(x & 0x7f80_0000, 0x7100_0000 | 0x3100_0000)
                || (x & 0x3fe0_fc00) == 0x3a00_0000)
    };
    let bcond_target = |w: &[u32], k: usize| -> Option<usize> {
        let x = w[k];
        if x & 0xff00_0010 != 0x5400_0000 {
            return None;
        }
        let off = ((x as i32) << 8 >> 13) as isize;
        usize::try_from(k as isize + off).ok()
    };
    let levers = [
        "fault_flags,statemap,flags2,nzcv_carrier,loop_steady",
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend,narrow,flags_nzcv,loop_steady",
    ];
    let mut bad = Vec::new();
    // Arm 1 + Arm 2 (steady copy formed): exits and cold PENDING stub's steady_entry
    for body in [
        "1: mov (%rdi),%edx; add %edx,%eax; sub $1,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; add $-1,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; lea -1(%rcx),%ecx; cmp $0,%ecx; jg 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; lea -1(%rcx),%ecx; test %ecx,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; lea -1(%rcx),%ecx; and $0xff,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; sub $1,%ecx; lea 4(%rdi),%rdi; jne 1b; adc $0,%ebx; ret",
    ] {
        for lv in levers {
            let ws = shared_block_words_of(body, false, lv);
            let back_bc = (0..ws.len())
                .find(|&k| bcond_target(&ws, k).is_some_and(|t| t < k))
                .unwrap_or_else(|| panic!("no backward B.cond in {body} [{lv}]: {ws:08x?}"));
            let head = bcond_target(&ws, back_bc).unwrap();
            let fwd_bc = (0..head)
                .find(|&k| bcond_target(&ws, k) == Some(head))
                .unwrap_or_else(|| panic!("no Arm 1 B.cond to {head} in {body} [{lv}]: {ws:08x?}"));
            let n1 = ws[fwd_bc + 1..head].iter().filter(|&&x| re_cmp(x)).count();
            let n2 = ws[back_bc + 1..].iter().filter(|&&x| re_cmp(x)).count();
            if n1 != 0 || n2 != 0 {
                bad.push(format!(
                    "{body} [{lv}]: Arm1={n1} Arm2+stub={n2} compares: {ws:08x?}"
                ));
            }
        }
    }
    // Arm 3 (no steady copy: hot back edge steady_entry + exit; or Arm 1/2 when rmw_pend/flagx
    // keeps the record pending): ADC, SBB, 8/16-bit producers (DEC, INC and the flagx CMPB/TESTB
    // copies keep main's Z2 rule, which compares again on those arms)
    for body in [
        "1: mov (%rdi),%edx; add %edx,%eax; adc $-1,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; sbb $1,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; subb $1,%cl; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; add %edx,%eax; addw $-1,%cx; jne 1b; adc $0,%ebx; ret",
    ] {
        for lv in levers {
            let ws = shared_block_words_of(body, false, lv);
            // With flagx, cmpb/testb can form a steady copy (Arm 1/2); otherwise Arm 3 has `B 0`.
            if let Some(b0) = (0..ws.len())
                .find(|&k| ws[k] >> 26 == 0b000101 && ((ws[k] as i32) << 6 >> 6) == -(k as i32))
                && let Some(skip) = (0..b0)
                    .rev()
                    .find(|&k| bcond_target(&ws, k) == Some(b0 + 1))
            {
                let n = ws[skip + 1..].iter().filter(|&&x| re_cmp(x)).count();
                if n != 0 {
                    bad.push(format!("{body} [{lv}]: Arm3 {n} compares: {ws:08x?}"));
                }
            } else {
                let back_bc = (0..ws.len())
                    .find(|&k| bcond_target(&ws, k).is_some_and(|t| t < k))
                    .unwrap_or_else(|| panic!("no steady edge in {body} [{lv}]: {ws:08x?}"));
                let head = bcond_target(&ws, back_bc).unwrap();
                let fwd_bc = (0..head)
                    .find(|&k| bcond_target(&ws, k) == Some(head))
                    .unwrap_or_else(|| panic!("no Arm 1 B.cond in {body} [{lv}]: {ws:08x?}"));
                let n1 = ws[fwd_bc + 1..head].iter().filter(|&&x| re_cmp(x)).count();
                let n2 = ws[back_bc + 1..].iter().filter(|&&x| re_cmp(x)).count();
                if n1 != 0 || n2 != 0 {
                    bad.push(format!(
                        "{body} [{lv}]: Arm1={n1} Arm2+stub={n2} compares: {ws:08x?}"
                    ));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    let diff_bodies: Vec<String> = [
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; sub $1,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; add $-1,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; sub $1,%ecx; lea 4(%rdi),%rdi; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; lea -1(%rcx),%ecx; cmp $0,%ecx; jg 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; lea -1(%rcx),%ecx; test %ecx,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "stc; mov $6,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add $0x80000000,%eax; dec %ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "stc; mov $6,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; lea (%rax,%rdx),%eax; dec %ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "stc; mov $6,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add $0x80000000,%eax; lea -2(%rcx),%ecx; inc %ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add $0x80000000,%eax; sbb $1,%ecx; jg 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add $0x80000000,%eax; adc $-2,%ecx; jg 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; subb $1,%cl; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; addw $-1,%cx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $5,%ecx; mov %rbp,%rdi; 1: mov (%rdi),%edx; add %edx,%eax; lea -1(%rcx),%ecx; testb $0xf,%cl; jne 1b; adc $0,%ebx; pushf; pop %rsi",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    report(compare_with(&X64, &diff_bodies, false, &levers));

    // Head faults on iteration 2 (iter 0 exits setup block to `1:`, iter 1 takes `steady_entry`,
    // iter 2 faults at `1:` right after the back edge) plus post-exit faults.
    let fault_bodies: Vec<String> = [
        "mov $5,%ecx; mov $0x80000000,%eax; mov %rdi,%r12; mov %rbp,%r11; mov %rbp,%rdi; 1: mov (%rdi),%edx; mov %r11,%rdi; mov %r12,%r11; add $0x80000000,%eax; sbb $1,%ecx; jg 1b; adc $0,%ebx",
        "mov $6,%ecx; mov $0x80000000,%eax; mov %rdi,%r12; mov %rbp,%r11; mov %rbp,%rdi; 1: mov (%rdi),%edx; mov %r11,%rdi; mov %r12,%r11; add $0x80000000,%eax; adc $-2,%ecx; jg 1b; adc $0,%ebx",
        "mov $5,%ecx; mov %rdi,%r12; mov %rbp,%r11; mov %rbp,%rdi; 1: mov (%rdi),%edx; mov %r11,%rdi; mov %r12,%r11; add %edx,%eax; subb $1,%cl; jne 1b; adc $0,%ebx",
        "stc; mov $5,%ecx; mov %rdi,%r12; mov %rbp,%r11; mov %rbp,%rdi; 1: mov (%rdi),%edx; mov %r11,%rdi; mov %r12,%r11; lea (%rax,%rdx),%eax; dec %ecx; jne 1b; adc $0,%ebx",
        "mov $3,%ecx; mov %rbp,%rsi; 1: mov (%rsi),%edx; add %edx,%eax; sub $1,%ecx; jne 1b; mov (%rdi),%eax",
        "mov $3,%ecx; mov %rbp,%rsi; 1: mov (%rsi),%edx; add %edx,%eax; add $-1,%ecx; jne 1b; mov (%rdi),%eax",
        "stc; mov $4,%ecx; mov %rbp,%rsi; 1: mov (%rsi),%edx; add $0x80000000,%eax; dec %ecx; jne 1b; mov (%rdi),%eax",
        "mov $3,%ecx; mov %rbp,%rsi; 1: mov (%rsi),%edx; add $0x80000000,%eax; sbb $1,%ecx; jg 1b; mov (%rdi),%eax",
        "mov $3,%ecx; mov %rbp,%rsi; 1: mov (%rsi),%edx; add %edx,%eax; subb $1,%cl; jne 1b; mov (%rdi),%eax",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    report(compare_with(&X64, &fault_bodies, true, &levers));
}

/// A multi-block unit loop's `Taken::Join(0)` back edge (`unit_branch`)
/// converts the carrier from host NZCV instead of re-comparing the lazy record, and matches the
/// interpreter when the loop head reads CF first (`adc $0,%r10d`) and when it faults right after
/// `Join(0)` (iteration 2).
#[test]
fn unit_join0_back_edge_takes_the_carrier_from_host_nzcv() {
    let Some(_g) = setup() else { return };
    use std::sync::atomic::Ordering::Relaxed;
    let re_cmp = |x: u32| {
        x & 0x1f == 0x1f
            && (matches!(x & 0x7f20_0000, 0x6b00_0000 | 0x2b00_0000)
                || matches!(x & 0x7f80_0000, 0x7100_0000 | 0x3100_0000)
                || (x & 0x3fe0_fc00) == 0x3a00_0000)
    };
    let bcond_target = |w: &[u32], k: usize| -> Option<usize> {
        let x = w[k];
        if x & 0xff00_0010 != 0x5400_0000 {
            return None;
        }
        let off = ((x as i32) << 8 >> 13) as isize;
        usize::try_from(k as isize + off).ok()
    };
    let levers = [
        "fault_flags,nzcv_carrier,unit:64",
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend,narrow,flags_nzcv,unit:64",
    ];
    let mut bad = Vec::new();
    for body in [
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: sub $1,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: add $-1,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: cmp %esi,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: test %ecx,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: subb $1,%cl; jne 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: lea -2(%rcx),%ecx; inc %ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx; ret",
    ] {
        for lv in levers {
            let u0 = vmmate_x86::jit::UNITS_FORMED.load(Relaxed);
            let ws = shared_block_words_of(body, false, lv);
            assert!(
                vmmate_x86::jit::UNITS_FORMED.load(Relaxed) > u0,
                "{body} [{lv}]: no unit formed"
            );
            let b0 = (0..ws.len())
                .find(|&k| ws[k] >> 26 == 0b000101 && ((ws[k] as i32) << 6 >> 6) == -(k as i32))
                .unwrap_or_else(|| panic!("no B 0 in {body} [{lv}]: {ws:08x?}"));
            let skip = (0..b0)
                .rev()
                .find(|&k| bcond_target(&ws, k) == Some(b0 + 1))
                .unwrap_or_else(|| panic!("no skip B.cond for B 0 in {body} [{lv}]: {ws:08x?}"));
            let n = ws[skip + 1..b0].iter().filter(|&&x| re_cmp(x)).count();
            if n != 0 {
                bad.push(format!("{body} [{lv}]: Join(0) {n} compares: {ws:08x?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    // Loop head reads CF first (`adc $0,%r10d`), entered via an indirect jump so `1:` is segment 0
    // (`Join(0)`) of its own unit rather than a mid-unit `Join(1)`.
    let diff_bodies: Vec<String> = [
        "mov $6,%ecx; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: sub $1,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $6,%ecx; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: add $-1,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $6,%ecx; mov $1,%esi; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: lea -1(%rcx),%ecx; cmp %esi,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $6,%ecx; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: lea -1(%rcx),%ecx; test %ecx,%ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $6,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $6,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx; pushf; pop %rsi",
        "mov $6,%ecx; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: subb $1,%cl; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "stc; mov $6,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
        "stc; mov $6,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: lea -2(%rcx),%ecx; inc %ecx; jne 1b; adc $0,%ebx; pushf; pop %rsi",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let u0 = vmmate_x86::jit::UNITS_FORMED.load(Relaxed);
    report(compare_with(&X64, &diff_bodies, false, &levers));
    assert!(
        vmmate_x86::jit::UNITS_FORMED.load(Relaxed) > u0,
        "diff_bodies formed no unit"
    );

    // Fault on iteration 1 right after Join(0): indirect jump enters the unit at `1:`, iter 0
    // loads from RBP and sets RDI = 0x10 then takes Join(0), iter 1 faults at `mov (%rdi),%edx`.
    let fault_bodies: Vec<String> = [
        "mov $5,%ecx; mov %rdi,%r11; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $3,%eax; 2: sub $1,%ecx; jne 1b; adc $0,%ebx",
        "mov $5,%ecx; mov %rdi,%r11; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $3,%eax; 2: add $-1,%ecx; jne 1b; adc $0,%ebx",
        "mov $5,%ecx; mov %rdi,%r11; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $3,%eax; 2: lea -1(%rcx),%ecx; test %ecx,%ecx; jne 1b; adc $0,%ebx",
        "mov $5,%ecx; mov $0x80000000,%eax; mov %rdi,%r11; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx",
        "mov $5,%ecx; mov $0x80000000,%eax; mov %rdi,%r11; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx",
        "mov $5,%ecx; mov $0x80000000,%eax; mov %rdi,%r11; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx",
        "mov $5,%ecx; mov %rdi,%r11; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $3,%eax; 2: subb $1,%cl; jne 1b; adc $0,%ebx",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let u0 = vmmate_x86::jit::UNITS_FORMED.load(Relaxed);
    report(compare_with(&X64, &fault_bodies, true, &levers));
    assert!(
        vmmate_x86::jit::UNITS_FORMED.load(Relaxed) > u0,
        "fault_bodies formed no unit"
    );
}
