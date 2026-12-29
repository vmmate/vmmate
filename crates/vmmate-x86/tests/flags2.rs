//! TIER3 FLAGS2 (WP-B, Config::flags2, docs/designs/x86-flags2.md): a producer's flag record
//! written late or never, under Config::fault_flags. Every case runs in the interpreter (the
//! oracle) and in the JIT with FLAGS2 under the engine's levers:
//! - end states equal (consumers compare the producer's registers, records written on exits
//!   whose targets read a flag and before instructions that do not keep them);
//! - with a fault injected after every producer (an access through RDI = 0x10), the state at
//!   the fault equals the interpreter helper's, flags included (needs the state records of
//!   STATEMAP, WP-A);
//! - fewer host words than the record written early on the flag+load and vector-loop shapes.
//!
//! x64 cases run on macOS and Linux (qemu-aarch64); the i386 ones need the i386 window
//! (testkit::window32): on macOS only the entitled runner has it, elsewhere they skip.

use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// CF PF AF ZF SF OF.
const ARITH: u64 = 0x8d5;
/// The arithmetic flags and DF.
const FLAGS: u64 = ARITH | 0x400;

/// The lever sets FLAGS2 runs under: alone, with the engine's levers, with the XPERF switches
/// beside it, and with regions (which keep their records: FLAGS2 is off inside a region).
/// The single-block bodies run under the first two, the shapes across blocks under all.
const LEVERS: &[&str] = &[
    "fault_flags,statemap,flags2",
    "every,ic,fault_flags,statemap,flags2",
    "every,ic,fault_flags,dispatch2,avxq,statemap,flags2",
    "every,ic,fault_flags,region,statemap,flags2",
    // XPERF-FLAGINL (Config::flag_inline) beside FLAGS2
    "every,ic,fault_flags,statemap,flags2,flaginl",
    // NZCV-CARRIER: the flags in host NZCV at every block edge
    CARRIER,
    "every,ic,fault_flags,dispatch2,region,statemap,flags2,flagx,nzcv_carrier",
];

/// NZCV-CARRIER beside FLAGS2 and the engine's levers: the single-block bodies run under it too.
const CARRIER: &str = "every,ic,fault_flags,statemap,flags2,nzcv_carrier";

fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

fn asm(body: &str, bits32: bool) -> Vec<u8> {
    let src = format!(
        "{}_p:\n{}\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        body.replace("; ", "\n")
    );
    testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("assemble: {e}\n{src}"))
        .func("p")
        .to_vec()
}

/// Every body assembled in one clang run (one process per body is minutes under qemu).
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

fn window_of(bits32: bool) -> Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

/// RAX 100, RCX 7, RDX 0; RBX, RSI, RBP and RSP into the data region; RDI 0x10 for a fault
/// run (every access through it faults), else into the data region; R8-R15 values whose sums
/// and differences carry, overflow and change sign (64-bit only).
fn start(bits32: bool, fault: bool) -> CpuState {
    let w = window_of(bits32);
    let mut c = CpuState::new();
    c.gpr[0] = 100;
    c.gpr[1] = 7;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[5] = w.data + 0x4000;
    c.gpr[6] = w.data + 0x2000;
    c.gpr[7] = if fault { 0x10 } else { w.data + 0x3000 };
    if !bits32 {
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
    }
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c.bits32 = bits32 as u64;
    c
}

struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
    host_bytes: u64,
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
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "stopped at an unexpected boundary: {exit:x?}"
    );
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    let host_bytes = emu.jit_stats().map_or(0, |s| s.host_bytes);
    End {
        cpu: *cpu,
        data,
        exit,
        host_bytes,
    }
}

/// What differs between the oracle's end a and the JIT's b (empty: nothing).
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

/// Producers FLAGS2 leaves pending (and two it does not: a source that is the destination),
/// 64-bit code: register and immediate operands, small and large immediates, both sizes, and
/// operand values whose results carry, overflow and change sign.
const PRODUCERS64: &[&str] = &[
    "add %ebx,%eax",
    "add %rbx,%rax",
    "add %r9,%r8",
    "add %r11d,%r10d",
    "add $0x12345,%eax",
    "add $1,%r12",
    "sub %ecx,%eax",
    "sub $5,%rax",
    "sub %r9d,%r10d",
    "sub $0x7fffffff,%r13",
    "cmp %ecx,%eax",
    "cmp $100,%rax",
    "cmp $0x7fffffff,%eax",
    "cmp %r11,%r12",
    "cmp %r8,%r15",
    "and %ecx,%eax",
    "and $0xff00,%r13",
    "or $0x80,%eax",
    "xor %rcx,%rax",
    "xor %r14d,%r14d",
    "test %ecx,%eax",
    "test $0x10000001,%eax",
    "test %r15,%r15",
    "test %r12d,%r12d",
    "sub %eax,%eax",
    "add %r8,%r8",
];

/// i386 producers.
const PRODUCERS32: &[&str] = &[
    "add %ebx,%eax",
    "add $0x12345,%eax",
    "sub %ecx,%eax",
    "sub $5,%esi",
    "cmp %ecx,%eax",
    "cmp $100,%eax",
    "and %ecx,%eax",
    "or $0x80,%eax",
    "xor %ecx,%eax",
    "test %ecx,%eax",
    "test $0x10000001,%eax",
    "add %eax,%eax",
];

/// What runs between the producer and the consumer: nothing, the forms that keep the record
/// pending (loads, stores, LEA, PUSH/POP, MOVZX/MOVSX), and forms that make it be written
/// (a load into a register the record names, a write of RCX, a helper instruction).
const BETWEEN64: &[&str] = &[
    "",
    "mov 8(%rbp),%edx",
    "mov %edx,16(%rbp); lea 4(%rsi),%rsi",
    "push %rdx; pop %rdx",
    "movzbl 3(%rbp),%r13d; movsbq 2(%rbp),%r14",
    "addps %xmm1,%xmm0; mulsd 16(%rbp),%xmm2; paddd %xmm3,%xmm4",
    "mov 8(%rbp),%eax",
    "mov $5,%ecx",
    "cpuid",
];

const BETWEEN32: &[&str] = &[
    "",
    "mov 8(%ebp),%edx",
    "mov %edx,16(%ebp); lea 4(%esi),%esi",
    "push %edx; pop %edx",
    "addps %xmm1,%xmm0; mulsd 16(%ebp),%xmm2; paddd %xmm3,%xmm4",
    "mov 8(%ebp),%eax",
    "mov $5,%ecx",
];

const CCS: &[&str] = &[
    "o", "no", "b", "ae", "e", "ne", "be", "a", "s", "ns", "p", "np", "l", "ge", "le", "g",
];

/// Consumers: none, SETcc, CMOVcc and a Jcc whose both exits read the flags, each condition.
fn consumers(bits32: bool) -> Vec<String> {
    let (bp, r) = if bits32 {
        ("%ebp", "%esi")
    } else {
        ("%rbp", "%r13")
    };
    let mut v = vec![String::new()];
    for cc in CCS {
        v.push(format!("set{cc} %dl"));
        v.push(format!("cmov{cc} 8({bp}),{r}"));
        v.push(format!("j{cc} 1f; mov 12({bp}),%edx; 1: adc $3,%edx"));
    }
    v
}

/// Every producer, then each run between, a consumer, the run again and an end: the end state
/// (no fault: a PUSHF of the flags, then the end) or the state at a fault through RDI.
fn bodies(bits32: bool, fault: bool) -> Vec<String> {
    bodies_of(
        if bits32 { PRODUCERS32 } else { PRODUCERS64 },
        bits32,
        fault,
    )
}

/// [`bodies`] of the producers `prods`.
fn bodies_of(prods: &[&str], bits32: bool, fault: bool) -> Vec<String> {
    let betweens = if bits32 { BETWEEN32 } else { BETWEEN64 };
    let tail = match (fault, bits32) {
        (true, true) => "mov (%edi),%edx",
        (true, false) => "mov (%rdi),%edx",
        (false, true) => "pushf; pop %edi",
        (false, false) => "pushf; pop %rdi",
    };
    let cons = consumers(bits32);
    let mut v = Vec::new();
    for (pi, p) in prods.iter().enumerate() {
        for (k, b) in betweens.iter().enumerate() {
            // (with nothing between: every condition, through SETcc, CMOVcc or Jcc in turn from
            // one producer to the next, so each kind meets each consumer; after the other runs
            // one SETcc, CMOVcc and Jcc: the whole matrix is half an hour under qemu)
            for (n, c) in cons.iter().enumerate() {
                let keep = if k == 0 {
                    n == 0 || n % 3 == pi % 3
                } else {
                    n == 0 || n == 9 || n == 14 || n == 30
                };
                if !keep {
                    continue;
                }
                let parts: Vec<&str> = [*p, b, c.as_str(), b, tail]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                v.push(parts.join("; "));
            }
        }
    }
    v
}

/// Shapes across block edges and loops: records on exits whose targets read the flags (a JMP,
/// a Jcc's taken and fall-through edges, a loop's exit), a loop back edge, a JMP to code that
/// writes the flags first.
const SHAPES64: &[&str] = &[
    "cmp %ecx,%eax; mov 8(%rbp),%edx; jmp 1f; nop; 1: adc $0,%edx",
    "cmp %ecx,%eax; mov 8(%rbp),%edx; jmp 1f; nop; 1: add $1,%edx",
    "add %rbx,%rax; mov 8(%rbp),%edx; jne 1f; nop; 1: setc %dl",
    "mov $9,%ecx; 1: add $3,%eax; mov 8(%rbp),%edx; sub $1,%ecx; jnz 1b; adc $0,%edx",
    "mov $9,%ecx; 1: mov 8(%rbp,%rcx,4),%edx; cmp %edx,%eax; mov %edx,16(%rbp,%rcx,4); jb 2f; 2: dec %ecx; jnz 1b; setb %dl",
    "mov $5,%ecx; 1: cmp %ecx,%eax; mov 8(%rbp,%rcx,4),%edx; jl 1b; sbb %r13,%r13",
    "mov $5,%ecx; 1: sub $1,%ecx; mov 8(%rbp,%rcx,4),%edx; jg 1b; seto %dl",
    "test %eax,%eax; mov 8(%rbp),%edx; jz 1f; mov 12(%rbp),%edx; jmp 2f; 1: inc %edx; 2: pushf; pop %r13",
    "cmp %ecx,%eax; mov 8(%rbp),%edx; jp 1f; nop; 1: setnp %dl",
    "add $0x12345,%eax; push %rax; pop %rdx; lea 8(%rdx),%rdx; jae 1f; nop; 1: setbe %dl",
    "mov %r8,%rax; add %r9,%rax; mov 8(%rbp),%edx; cmovo %r9,%r13; inc %r14",
];

/// The same shapes in i386 code.
const SHAPES32: &[&str] = &[
    "cmp %ecx,%eax; mov 8(%ebp),%edx; jmp 1f; nop; 1: adc $0,%edx",
    "cmp %ecx,%eax; mov 8(%ebp),%edx; jmp 1f; nop; 1: add $1,%edx",
    "add %ebx,%eax; mov 8(%ebp),%edx; jne 1f; nop; 1: setc %dl",
    "mov $9,%ecx; 1: add $3,%eax; mov 8(%ebp),%edx; sub $1,%ecx; jnz 1b; adc $0,%edx",
    "mov $9,%ecx; 1: mov 8(%ebp,%ecx,4),%edx; cmp %edx,%eax; mov %edx,16(%ebp,%ecx,4); jb 2f; 2: dec %ecx; jnz 1b; setb %dl",
    "mov $5,%ecx; 1: cmp %ecx,%eax; mov 8(%ebp,%ecx,4),%edx; jl 1b; sbb %esi,%esi",
    "mov $5,%ecx; 1: sub $1,%ecx; mov 8(%ebp,%ecx,4),%edx; jg 1b; seto %dl",
    "test %eax,%eax; mov 8(%ebp),%edx; jz 1f; mov 12(%ebp),%edx; jmp 2f; 1: inc %edx; 2: pushf; pop %esi",
    "cmp %ecx,%eax; mov 8(%ebp),%edx; jp 1f; nop; 1: setnp %dl",
    "add $0x12345,%eax; push %eax; pop %edx; lea 8(%edx),%edx; jae 1f; nop; 1: setbe %dl",
];

/// Records applied at guest faults so far (statemap.rs path FAULT).
fn applied() -> u64 {
    vmmate_x86::jit::STATEMAP_APPLIED[0].load(std::sync::atomic::Ordering::Relaxed)
}

/// The end-state or fault comparison of a guest architecture: the producer matrix under the
/// first two lever sets, the shapes across blocks under all; a fault run checks that pending
/// records were applied.
fn run(bits32: bool, fault: bool) {
    let shapes = if bits32 { SHAPES32 } else { SHAPES64 };
    let b = bodies(bits32, fault);
    let s: Vec<String> = shapes
        .iter()
        .map(|s| match (fault, bits32) {
            (false, _) => s.to_string(),
            (true, true) => format!("{s}; mov (%edi),%edx"),
            (true, false) => format!("{s}; mov (%rdi),%edx"),
        })
        .collect();
    let before = applied();
    let mut bad = compare(&b, bits32, fault);
    bad.extend(compare_with(&s, bits32, fault, LEVERS));
    let n = b.len() + s.len();
    assert!(bad.is_empty(), "{} of {n}:\n{}", bad.len(), bad.join("\n"));
    if fault {
        assert!(
            applied() > before,
            "no pending record was applied at a fault"
        );
    }
}

fn compare(bodies: &[String], bits32: bool, fault: bool) -> Vec<String> {
    compare_with(bodies, bits32, fault, &[LEVERS[0], LEVERS[1], CARRIER])
}

fn compare_with(bodies: &[String], bits32: bool, fault: bool, levers: &[&str]) -> Vec<String> {
    let mut bad = Vec::new();
    // (the oracle of a fault: every instruction through the interpreter helper, which takes
    // the host fault as generated code does; the plain interpreter cannot)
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
    for (body, code) in bodies.iter().zip(asm_all(bodies, bits32)) {
        let st = start(bits32, fault);
        let i = exec(&code, &st, oracle_mode, oracle);
        if fault {
            assert!(matches!(i.exit, Exit::Fault(_)), "{body}: {:?}", i.exit);
        }
        for levers in levers {
            let j = exec(&code, &st, Mode::Jit, cfg(levers));
            let d = diff(&i, &j);
            if !d.is_empty() {
                bad.push(format!("{body} [{levers}]\n{d}"));
            }
        }
    }
    bad
}

#[test]
fn end_states_match_the_interpreter_x64() {
    let _g = setup();
    run(false, false);
}

#[test]
fn end_states_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    run(true, false);
}

#[test]
fn flags_at_a_fault_after_every_producer_x64() {
    let _g = setup();
    run(false, true);
}

#[test]
fn flags_at_a_fault_after_every_producer_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    run(true, true);
}

/// A fault through an out-of-line fault exit (Tr::finish's EXIT_FAULT stubs, which STATEMAP's
/// publish check cannot see) with a record pending: MOVAPS of a misaligned address raises #GP
/// through its stub, which writes the pending record before it leaves. RFLAGS at the fault
/// equals the interpreter helper's after every producer.
fn exit_stub_faults(bits32: bool) {
    let (prods, bp) = if bits32 {
        (PRODUCERS32, "%ebp")
    } else {
        (PRODUCERS64, "%rbp")
    };
    let b: Vec<String> = prods
        .iter()
        .flat_map(|p| {
            [
                format!("{p}; movaps 1({bp}),%xmm0"),
                format!("{p}; mov 8({bp}),%edx; movaps 17({bp}),%xmm1"),
            ]
        })
        .collect();
    let bad = compare_with(&b, bits32, true, LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

#[test]
fn flags_at_a_fault_exit_stub_x64() {
    let _g = setup();
    exit_stub_faults(false);
}

#[test]
fn flags_at_a_fault_exit_stub_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    exit_stub_faults(true);
}

/// ARM64EC boundary (Config::inline_ec): a pending record crossing into native code. A producer,
/// a load that keeps it pending, then a jump or call through a register to ARM64EC code without
/// an entry thunk (the emulator leaves as Exit::Boundary there, as tests/jit.rs
/// ec_target_without_thunk_is_a_boundary): the state at the boundary, RFLAGS included, equals
/// tier 1's without FLAGS2. x64 only: the EC byte map and native checks are the x64 emulator's
/// (an i386 guest reaches native code through WoW64 thunks, which tier 1 enters as helpers).
#[test]
fn flags_cross_the_ec_boundary_x64() {
    let _g = setup();
    let w = testkit::window();
    let page = w.data + 0x10000;
    let target = page + 0x10;
    let len = ((w.data + 0x40_0000) >> 15) as usize + 1;
    // SAFETY: a fresh anonymous mapping (the EC byte map: bit (a >> 12) of byte a >> 15),
    // unmapped below; the window's data region is ours under the testkit lock.
    let map = unsafe {
        std::ptr::write_bytes(page as *mut u8, 0, 0x20);
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { *(map as *mut u8).add((target >> 15) as usize) |= 1 << ((target >> 12) & 7) };
    let mut bodies = Vec::new();
    for p in [
        "cmp %ecx,%eax",
        "add %rbx,%rax",
        "sub $5,%r9",
        "test %r12d,%r12d",
        "xor %r14d,%r14d",
    ] {
        for xfer in ["jmp *%r11", "call *%r11"] {
            bodies.push(format!(
                "movabs ${target:#x},%r11; {p}; mov 8(%rbp),%edx; {xfer}"
            ));
        }
    }
    let run = |code: &[u8], levers: &str| {
        let mut cfg = cfg(levers);
        cfg.inline_ec = true;
        // SAFETY: the window is ours while the test holds the testkit lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(w.code + code.len() as u64);
        emu.set_ec_bitmap(map as u64);
        emu.set_native_check(move |a| a >> 12 == target >> 12);
        let mut cpu = Box::new(start(false, false));
        cpu.rip = w.code;
        // SAFETY: code, data and stack live in the window.
        let exit = unsafe { emu.run(&mut cpu) };
        (exit, cpu)
    };
    let mut bad = Vec::new();
    for (body, code) in bodies.iter().zip(asm_all(&bodies, false)) {
        let (e0, c0) = run(&code, "every,ic,fault_flags");
        assert_eq!(e0, Exit::Boundary(target), "{body}");
        for levers in LEVERS {
            let (e1, c1) = run(&code, levers);
            if e1 != e0 || c1.gpr != c0.gpr || c1.rflags() & FLAGS != c0.rflags() & FLAGS {
                bad.push(format!(
                    "{body} [{levers}]: {e1:?} rflags {:#x} (tier 1 {:#x})",
                    c1.rflags() & FLAGS,
                    c0.rflags() & FLAGS
                ));
            }
        }
    }
    // SAFETY: the mapping made above.
    unsafe { libc::munmap(map, len) };
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Host bytes of body's translation with fault_flags alone and with FLAGS2.
fn sizes(body: &str, levers: &str) -> (u64, u64) {
    let code = asm(body, false);
    let st = start(false, false);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    // (the off arm says so: it must not follow Config::default once FLAGS2 is on there)
    let off = exec(
        &code,
        &st,
        Mode::Jit,
        Config {
            flags2: false,
            ..cfg(levers)
        },
    );
    let on = exec(
        &code,
        &st,
        Mode::Jit,
        cfg(&format!("{levers},statemap,flags2")),
    );
    for (n, e) in [("off", &off), ("on", &on)] {
        let d = diff(&i, e);
        assert!(d.is_empty(), "{body} [{levers}] FLAGS2 {n}\n{d}");
    }
    (off.host_bytes, on.host_bytes)
}

/// The Octane shape (a producer, a load, a Jcc on its flags) and a vector loop's pointer
/// bumps between loads: FLAGS2 leaves out the record and the T2 detour (the measured numbers
/// go to docs/designs/x86-flags2.md). With LOOPSTEADY forced (`VMMATE_X86_LEVERS_FORCE`), a
/// kernel whose FLAGS2 arm placed a steady copy of its loop carries that second body, so its
/// bytes have no bound against the arm without FLAGS2, and the test says so instead; the end
/// states are still checked.
#[test]
fn fewer_host_words_on_flag_load_kernels() {
    use std::sync::atomic::Ordering::Relaxed;
    use vmmate_x86::jit::LOOP_STEADY;
    let _g = setup();
    let steady_forced = std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| {
        Config::default()
            .with_levers(&v)
            .is_some_and(|c| c.loop_steady)
    });
    let kernels = [
        (
            "flag_load",
            "mov $64,%ecx; xor %eax,%eax; 1: cmp %ecx,%eax; mov 8(%rbp,%rcx,4),%edx; jge 2f; add %edx,%eax; 2: sub $1,%ecx; mov 4(%rbp,%rcx,4),%edx; jnz 1b",
        ),
        (
            "vector_loop",
            "mov $16,%ecx; mov %rbp,%rsi; lea 0x800(%rbp),%rdi; 1: movups (%rsi),%xmm0; add $16,%rsi; movups (%rsi),%xmm1; addps %xmm1,%xmm0; movups %xmm0,(%rdi); add $16,%rdi; sub $1,%ecx; jnz 1b",
        ),
    ];
    let mut out = Vec::new();
    for (name, body) in kernels {
        for levers in ["fault_flags", "every,ic,fault_flags"] {
            let s0 = LOOP_STEADY.load(Relaxed);
            let (off, on) = sizes(body, levers);
            if steady_forced && LOOP_STEADY.load(Relaxed) > s0 {
                out.push(format!(
                    "{name} [{levers}]: {off} -> {on} host bytes (LOOPSTEADY forced: a steady copy, no bound)"
                ));
                continue;
            }
            out.push(format!("{name} [{levers}]: {off} -> {on} host bytes"));
            assert!(on < off, "{name} [{levers}]: {off} -> {on}");
        }
    }
    eprintln!("{}", out.join("\n"));
}
/// FLAGX (Config::flagx): the producers it leaves pending besides FLAGS2's, 64-bit
/// code: 8/16-bit CMP and TEST of registers and immediates, CMP and TEST of memory, and ADD,
/// SUB, CMP, AND and XOR from memory (RBP points into the data).
const FLAGX64: &[&str] = &[
    "cmp %cl,%al",
    "cmp $0x80,%dl",
    "cmp %r9b,%r8b",
    "cmp $0x7f,%bx",
    "cmp %cx,%ax",
    "test %cl,%al",
    "test $0x81,%dl",
    "test %r9w,%r9w",
    "cmpb $0x20,3(%rbp)",
    "cmpl $0x7fffffff,8(%rbp)",
    "cmp %eax,8(%rbp)",
    "cmpq $-1,8(%rbp)",
    "cmp %sil,2(%rbp)",
    "cmpw $7,4(%rbp)",
    "testb $0x40,1(%rbp)",
    "test %ecx,8(%rbp)",
    "cmp 8(%rbp),%eax",
    "cmp 8(%rbp),%r12",
    "add 8(%rbp),%eax",
    "sub 8(%rbp),%rax",
    "add 16(%rbp),%r9d",
    "and 8(%rbp),%ecx",
    "xor 8(%rbp),%r13",
];

/// FLAGX's i386 producers.
const FLAGX32: &[&str] = &[
    "cmp %cl,%al",
    "cmp $0x80,%dl",
    "cmp %cx,%ax",
    "test $0x81,%dl",
    "cmpb $0x20,3(%ebp)",
    "cmp %eax,8(%ebp)",
    "cmpw $7,4(%ebp)",
    "testb $0x40,1(%ebp)",
    "cmp 8(%ebp),%eax",
    "add 8(%ebp),%eax",
    "sub 16(%ebp),%esi",
];

/// A pending record, then a FLAGX producer whose own access faults (through RDI in a fault
/// run): the record before it stays whole, so the state at the fault shows the first
/// producer's flags.
const FLAGX_OWN64: &[&str] = &[
    "add %ebx,%eax; cmpb $0x20,(%rdi)",
    "cmp %ecx,%eax; cmp (%rdi),%edx",
    "sub $5,%rax; add (%rdi),%r9",
    "add %rbx,%rax; sub (%rdi),%rax",
    "add 8(%rbp),%eax; cmp (%rdi),%ecx",
    "cmp 8(%rbp),%r12; testb $1,(%rdi)",
    "add 8(%rbp),%eax; add 16(%rbp),%ecx; cmpl $3,(%rdi)",
];

const FLAGX_OWN32: &[&str] = &[
    "add %ebx,%eax; cmpb $0x20,(%edi)",
    "cmp %ecx,%eax; cmp (%edi),%edx",
    "add 8(%ebp),%eax; cmp (%edi),%ecx",
];

/// FLAGS2's lever sets with FLAGX.
const FLAGX_LEVERS: &[&str] = &[
    "fault_flags,statemap,flags2,flagx",
    "every,ic,fault_flags,statemap,flags2,flagx",
    "every,ic,fault_flags,dispatch2,avxq,statemap,flags2,flaginl,flagx",
];

/// FLAGX's producer matrix, its own-fault cases and FLAGS2's shapes under FLAGX's levers.
fn flagx_run(bits32: bool, fault: bool) {
    let (prods, own, shapes) = if bits32 {
        (FLAGX32, FLAGX_OWN32, SHAPES32)
    } else {
        (FLAGX64, FLAGX_OWN64, SHAPES64)
    };
    let tail = match (fault, bits32) {
        (false, _) => "",
        (true, true) => "; mov (%edi),%edx",
        (true, false) => "; mov (%rdi),%edx",
    };
    let mut b = bodies_of(prods, bits32, fault);
    b.extend(own.iter().map(|s| s.to_string()));
    b.extend(shapes.iter().map(|s| format!("{s}{tail}")));
    let before = applied();
    let bad = compare_with(&b, bits32, fault, FLAGX_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
    if fault {
        assert!(
            applied() > before,
            "no pending record was applied at a fault"
        );
    }
}

#[test]
fn flagx_end_states_match_the_interpreter_x64() {
    let _g = setup();
    flagx_run(false, false);
}

#[test]
fn flagx_flags_at_a_fault_x64() {
    let _g = setup();
    flagx_run(false, true);
}

#[test]
fn flagx_end_states_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    flagx_run(true, false);
}

#[test]
fn flagx_flags_at_a_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    flagx_run(true, true);
}

/// FLAGX leaves out the record of a byte compare of memory followed by loads (zlib's
/// longest_match shape) and of an ADD from memory before a load.
#[test]
fn flagx_fewer_host_words() {
    let _g = setup();
    let kernels = [
        (
            "cmp_m8",
            "mov $64,%ecx; xor %eax,%eax; 1: cmpb $0x20,(%rbp,%rcx); mov 8(%rbp,%rcx,4),%edx; je 2f; add %edx,%eax; 2: sub $1,%ecx; jnz 1b",
        ),
        (
            "add_m",
            "mov $64,%ecx; xor %eax,%eax; 1: add 8(%rbp,%rcx,4),%eax; mov 4(%rbp,%rcx,4),%edx; xor %edx,%r9d; sub $1,%ecx; jnz 1b",
        ),
    ];
    let mut out = Vec::new();
    for (name, body) in kernels {
        for levers in [
            "fault_flags,statemap,flags2",
            "every,ic,fault_flags,statemap,flags2",
        ] {
            let code = asm(body, false);
            let st = start(false, false);
            let i = exec(&code, &st, Mode::Interp, Config::default());
            let off = exec(&code, &st, Mode::Jit, cfg(levers));
            let on = exec(&code, &st, Mode::Jit, cfg(&format!("{levers},flagx")));
            for (n, e) in [("off", &off), ("on", &on)] {
                let d = diff(&i, e);
                assert!(d.is_empty(), "{name} [{levers}] FLAGX {n}\n{d}");
            }
            out.push(format!(
                "{name} [{levers}]: {} -> {} host bytes",
                off.host_bytes, on.host_bytes
            ));
            assert!(on.host_bytes < off.host_bytes, "{name} [{levers}]");
        }
    }
    eprintln!("{}", out.join("\n"));
}

/// OPT-XLATE-RMW RMWPEND (Config::rmw_pend): the producers it leaves pending besides
/// FLAGS2's and FLAGX's, 64-bit code: ADD/SUB/AND/OR/XOR of a 32/64-bit memory destination
/// with a register or an immediate, INC and DEC of registers and memory, and chains where the
/// record before is pending in either register pair (FRES/FS1 or FOP/FS2), in both (a FLAGX
/// compare from memory), or is an INC's (CF in RFLAGS).
const RMW64: &[&str] = &[
    "addl %ecx,8(%rbp)",
    "addq %r8,16(%rbp)",
    "subl $5,8(%rbp)",
    "subq %r9,24(%rbp)",
    "andl $0xff00,8(%rbp)",
    "orq %r12,16(%rbp)",
    "xorl %eax,8(%rbp)",
    "orl $0x80,12(%rbp)",
    "incl 8(%rbp)",
    "decq 16(%rbp)",
    "inc %eax",
    "dec %r9",
    "incq %r8",
    "decl %r10d",
    "add %ebx,%eax; incl 8(%rbp)",
    "cmp %ecx,%eax; decl 12(%rbp)",
    "add %r8,%r9; inc %r11",
    "subq %r9,16(%rbp); incl 8(%rbp); orl $1,12(%rbp); xorl %edx,20(%rbp)",
    "cmp 8(%rbp),%eax; addl %ecx,12(%rbp)",
    "cmp %eax,8(%rbp); addl %ecx,12(%rbp); incl 16(%rbp)",
    "inc %eax; incl 8(%rbp); dec %ecx",
    "addl %ecx,8(%rbp); addl %ecx,12(%rbp); addl %ecx,16(%rbp)",
    "orl $1,8(%rbp); xorl %edx,12(%rbp); incl 16(%rbp)",
    "orl $1,8(%rbp); xorl %edx,12(%rbp); decb 16(%rbp)",
];

/// RMWPEND's i386 producers.
const RMW32: &[&str] = &[
    "addl %ecx,8(%ebp)",
    "subl $5,8(%ebp)",
    "andl $0xff00,8(%ebp)",
    "xorl %eax,8(%ebp)",
    "incl 8(%ebp)",
    "decl 16(%ebp)",
    "inc %eax",
    "dec %esi",
    "add %ebx,%eax; incl 8(%ebp)",
    "subl %ecx,16(%ebp); incl 8(%ebp); orl $1,12(%ebp); xorl %edx,20(%ebp)",
    "cmp 8(%ebp),%eax; addl %ecx,12(%ebp)",
];

/// A pending record, then an RMWPEND producer whose own access goes through RDI (faults in a
/// fault run, at the load; [`rmw_store_faults`] makes the store fault): the state at the
/// fault shows the record before it.
const RMW_OWN64: &[&str] = &[
    "add %ebx,%eax; addl %ecx,(%rdi)",
    "cmp %ecx,%eax; incl (%rdi)",
    "addl %ecx,8(%rbp); orl $1,(%rdi)",
    "incl 8(%rbp); subq %r9,(%rdi)",
    "xorl %edx,8(%rbp); decl (%rdi)",
    "add %r8,%r9; incq (%rdi)",
    "addl %ecx,8(%rbp); incl 12(%rbp); orl $1,16(%rbp); addl %ecx,(%rdi)",
    "cmp %eax,8(%rbp); addl %ecx,12(%rbp); xorl %ecx,(%rdi)",
    "inc %eax; incl 8(%rbp); andl $3,(%rdi)",
    "orl $1,8(%rbp); xorl %edx,12(%rbp); incl (%rdi)",
    "orl $1,8(%rbp); xorl %edx,12(%rbp); incw (%rdi)",
];

const RMW_OWN32: &[&str] = &[
    "add %ebx,%eax; addl %ecx,(%edi)",
    "cmp %ecx,%eax; incl (%edi)",
    "addl %ecx,8(%ebp); incl 12(%ebp); orl $1,16(%ebp); addl %ecx,(%edi)",
];

/// RMWPEND's lever sets: on FLAGS2 alone, with FLAGX and the engine's levers, with
/// NZCV-CARRIER, and with FLAGINL.
const RMW_LEVERS: &[&str] = &[
    "fault_flags,statemap,flags2,rmw_pend",
    "every,ic,fault_flags,statemap,flags2,flagx,rmw_pend",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
    "every,ic,fault_flags,dispatch2,avxq,statemap,flags2,flaginl,flagx,rmw_pend",
];

/// RMWPEND's producer matrix, its own-fault cases and FLAGS2's shapes under its levers.
fn rmw_run(bits32: bool, fault: bool) {
    let (prods, own, shapes) = if bits32 {
        (RMW32, RMW_OWN32, SHAPES32)
    } else {
        (RMW64, RMW_OWN64, SHAPES64)
    };
    let tail = match (fault, bits32) {
        (false, _) => "",
        (true, true) => "; mov (%edi),%edx",
        (true, false) => "; mov (%rdi),%edx",
    };
    let mut b = bodies_of(prods, bits32, fault);
    b.extend(own.iter().map(|s| s.to_string()));
    b.extend(shapes.iter().map(|s| format!("{s}{tail}")));
    let before = applied();
    let bad = compare_with(&b, bits32, fault, RMW_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
    if fault {
        assert!(
            applied() > before,
            "no pending record was applied at a fault"
        );
    }
}

#[test]
fn rmw_end_states_match_the_interpreter_x64() {
    let _g = setup();
    rmw_run(false, false);
}

#[test]
fn rmw_flags_at_a_fault_x64() {
    let _g = setup();
    rmw_run(false, true);
}

#[test]
fn rmw_end_states_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    rmw_run(true, false);
}

#[test]
fn rmw_flags_at_a_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    rmw_run(true, true);
}

/// RMWPEND saves a memory destination's values after its store: the store itself faulting
/// (RDI on a read-only page, past the data exec copies) shows the record before it, and the
/// memory unchanged, in both register pairs.
#[test]
fn rmw_store_faults() {
    let _g = setup();
    let w = window_of(false);
    let ro = w.data + 0x10_0000;
    // SAFETY: a page of the test window past the data exec writes, read-only for this test.
    let set = |prot| unsafe {
        assert_eq!(libc::mprotect(ro as *mut libc::c_void, 0x4000, prot), 0);
    };
    set(libc::PROT_READ);
    let mut bad = Vec::new();
    for body in RMW_OWN64 {
        let code = asm(body, false);
        let mut st = start(false, false);
        st.gpr[7] = ro + 0x40;
        let i = exec(
            &code,
            &st,
            Mode::Jit,
            Config {
                interp_only: true,
                ..Config::default()
            },
        );
        assert!(matches!(i.exit, Exit::Fault(_)), "{body}: {:?}", i.exit);
        for levers in RMW_LEVERS {
            let j = exec(&code, &st, Mode::Jit, cfg(levers));
            let d = diff(&i, &j);
            if !d.is_empty() {
                bad.push(format!("{body} [{levers}]\n{d}"));
            }
        }
    }
    set(libc::PROT_READ | libc::PROT_WRITE);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// RMWPEND leaves out the records and the CF load/BFI/store of TRANSLATOR-GAP's RMW kernel.
#[test]
fn rmw_fewer_host_words() {
    let _g = setup();
    let body = "mov $64,%ecx; 1: addl %ecx,64(%rbp); incl 68(%rbp); orl $1,72(%rbp); xorl %edx,76(%rbp); decl 80(%rbp); sub $1,%ecx; jnz 1b";
    let code = asm(body, false);
    let st = start(false, false);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    let mut out = Vec::new();
    for levers in [
        "every,ic,fault_flags,statemap,flags2,flagx",
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier",
    ] {
        let off = exec(&code, &st, Mode::Jit, cfg(levers));
        let on = exec(&code, &st, Mode::Jit, cfg(&format!("{levers},rmw_pend")));
        for (n, e) in [("off", &off), ("on", &on)] {
            let d = diff(&i, e);
            assert!(d.is_empty(), "[{levers}] RMWPEND {n}\n{d}");
        }
        out.push(format!(
            "rmw [{levers}]: {} -> {} host bytes",
            off.host_bytes, on.host_bytes
        ));
        assert!(on.host_bytes < off.host_bytes, "{}", out.join("\n"));
    }
    eprintln!("{}", out.join("\n"));
}

/// OPT-XLATE-RMW NARROW (Config::narrow_fast): 8/16-bit register moves, ALU forms
/// whose flags a later producer replaces (no fault between), MOVZX/MOVSX from AH..BH and SETcc
/// of low bytes, against the interpreter with and without RMWPEND.
const NARROW64: &[&str] = &[
    "movb %al,%ah",
    "movb %cl,%dh",
    "movw %ax,%dx",
    "movb %ah,%bl",
    "movb %r8b,%r9b",
    "movw %r12w,%ax",
    "movzbl %ah,%ecx",
    "movsbl %ch,%edx",
    "movzwl %bx,%eax",
    "addb %cl,%al; xor %r15d,%r15d",
    "subw %dx,%bx; add $1,%r15",
    "andb $0x0f,%al; orw $0x8001,%cx; cmp %ecx,%eax",
    "xorb %r8b,%r9b; addw $0x7fff,%r10w; test %r9d,%r9d",
    "addb $0x80,%ah; subb %al,%ch; cmp $3,%ebx",
    "movb %al,%ah; addb %cl,%al; movw %ax,%dx; addw %dx,%bx; movzbl %ah,%ecx; sub $1,%r15d",
    "cmp %ecx,%eax; setb %dl",
    "test %eax,%eax; sete %r9b",
    "cmp %ecx,%eax; setg %sil",
    "cmp %r8,%r9; seto %r12b",
    "cmp %ecx,%eax; setb %dl; movzbl %dl,%eax",
    "cmp %ecx,%eax; setae %ah; setp %bl",
];

const NARROW_LEVERS: &[&str] = &[
    "fault_flags,statemap,flags2,narrow",
    "every,ic,fault_flags,statemap,flags2,flagx,narrow",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend,narrow",
];

/// NARROW's forms in 32-bit code.
const NARROW32: &[&str] = &[
    "movb %al,%ah",
    "movb %cl,%dh",
    "movw %ax,%dx",
    "movb %ah,%bl",
    "movw %si,%ax",
    "movzbl %ah,%ecx",
    "movsbl %ch,%edx",
    "addb %cl,%al; xor %esi,%esi",
    "subw %dx,%bx; add $1,%esi",
    "andb $0x0f,%al; orw $0x8001,%cx; cmp %ecx,%eax",
    "addb $0x80,%ah; subb %al,%ch; cmp $3,%ebx",
    "cmp %ecx,%eax; setb %dl",
    "test %eax,%eax; sete %bl",
    "cmp %ecx,%eax; setb %dl; movzbl %dl,%eax",
    "cmp %ecx,%eax; setae %ah; setp %bl",
];

fn narrow_run(fault: bool) {
    narrow_run_isa(false, fault);
}

fn narrow_run_isa(bits32: bool, fault: bool) {
    let (prods, tail) = match (bits32, fault) {
        (false, f) => (NARROW64, if f { "; mov (%rdi),%edx" } else { "" }),
        (true, f) => (NARROW32, if f { "; mov (%edi),%edx" } else { "" }),
    };
    let mut b = bodies_of(prods, bits32, fault);
    b.extend(prods.iter().map(|s| format!("{s}{tail}")));
    let bad = compare_with(&b, bits32, fault, NARROW_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

#[test]
fn narrow_end_states_match_the_interpreter_x64() {
    let _g = setup();
    narrow_run(false);
}

#[test]
fn narrow_flags_at_a_fault_x64() {
    let _g = setup();
    narrow_run(true);
}

#[test]
fn narrow_end_states_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    narrow_run_isa(true, false);
}

#[test]
fn narrow_flags_at_a_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    narrow_run_isa(true, true);
}

/// NARROW leaves out the zero-extensions and copies of TRANSLATOR-GAP's partial-register
/// kernel.
#[test]
fn narrow_fewer_host_words() {
    let _g = setup();
    let body = "mov $64,%r15d; 1: movb %al,%ah; addb %cl,%al; movw %ax,%dx; addw %dx,%bx; movzbl %ah,%ecx; cmp %ecx,%eax; setb %dl; sub $1,%r15d; jnz 1b";
    let code = asm(body, false);
    let st = start(false, false);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    let levers = "every,ic,fault_flags,statemap,flags2,flagx";
    let off = exec(&code, &st, Mode::Jit, cfg(levers));
    let on = exec(&code, &st, Mode::Jit, cfg(&format!("{levers},narrow")));
    for (n, e) in [("off", &off), ("on", &on)] {
        let d = diff(&i, e);
        assert!(d.is_empty(), "NARROW {n}\n{d}");
    }
    let line = format!("narrow: {} -> {} host bytes", off.host_bytes, on.host_bytes);
    assert!(on.host_bytes < off.host_bytes, "{line}");
    eprintln!("{line}");
}

/// The lever set the engine ships by default: NZCV-CARRIER with RMWPEND,
/// NARROW, FLAGSNZCV and SHLDFAST.
const SHIPPED_LEVERS: &[&str] = &[
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend,narrow,flags_nzcv,shld_fast",
    "fault_flags,statemap,flags2,nzcv_carrier,rmw_pend",
];

/// A pending INC/DEC record (CF in RFLAGS) or an RMW memory ADD/SUB straight into a register
/// ADC/SBB, the shape NZCV-CARRIER's ADC/SBB elision and carry-in from host NZCV see,
/// alone, before an edge and before a fault.
const RMW_INTO_ADC: &[&str] = &[
    "inc %rbx; adc $0,%rcx",
    "dec %ebx; sbb %edx,%ecx",
    "stc; inc %rbx; adc %rax,%rcx",
    "clc; dec %ebx; sbb $1,%ecx",
    "addl %eax,8(%rbp); adc $0,%ecx",
    "subq %rdx,16(%rbp); sbb %rax,%rcx",
    "andl $7,8(%rbp); adc $0,%ecx",
    "incl 8(%rbp); adc %eax,%ecx",
    "decq 16(%rbp); sbb $0,%rcx",
    "stc; incq 16(%rbp); adc $0,%rcx; jc 1f; nop; 1: adc $0,%edx",
    "add %eax,%ebx; incl 8(%rbp); adc $0,%ecx",
    "cmp %ecx,%eax; inc %rbx; jb 1f; nop; 1: adc $0,%edx",
];

fn rmw_into_adc_run(fault: bool) {
    let tail = if fault { "; mov (%rdi),%edx" } else { "" };
    let mut b = bodies_of(RMW_INTO_ADC, false, fault);
    b.extend(RMW_INTO_ADC.iter().map(|s| format!("{s}{tail}")));
    let bad = compare_with(&b, false, fault, SHIPPED_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

#[test]
fn rmw_into_adc_sbb_end_states_x64() {
    let _g = setup();
    rmw_into_adc_run(false);
}

#[test]
fn rmw_into_adc_sbb_flags_at_a_fault_x64() {
    let _g = setup();
    rmw_into_adc_run(true);
}

/// OPT-XLATE-RMW SHLDFAST (Config::shld_fast): SHLD/SHRD by an immediate and by CL
/// (counts 0, 1, 31, 32, 33, 63 and 64 unmasked), register and memory destinations, the count
/// register as destination and source, flags dead after them.
fn shld_bodies() -> Vec<String> {
    let ops = [
        "shldl %cl,%edx,%eax",
        "shrdl %cl,%edx,%eax",
        "shldq %cl,%rdx,%rax",
        "shrdq %cl,%rdx,%rax",
        "shldl %cl,%eax,%ecx",
        "shrdq %cl,%rcx,%rbx",
        "shrdl %cl,%eax,%eax",
        "shldl %cl,%edx,8(%rbp)",
        "shrdq %cl,%rdx,16(%rbp)",
        "shldl $3,%edx,%eax",
        "shrdl $5,%edx,%r9d",
        "shldq $63,%r8,%rax",
        "shrdq $1,%rdx,%rax",
        "shrdl $33,%edx,%eax",
        "shldl $7,%edx,8(%rbp)",
        "shrdq $40,%rdx,16(%rbp)",
    ];
    let mut b = Vec::new();
    for c in [0u32, 1, 31, 32, 33, 63, 64] {
        for op in ops {
            b.push(format!("mov ${c},%ecx; {op}; cmp %eax,%ebx"));
        }
    }
    b
}

const SHLD_LEVERS: &[&str] = &[
    "shld_fast",
    "fault_flags,statemap,flags2,shld_fast",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend,narrow,shld_fast",
];

#[test]
fn shld_fast_end_states_match_the_interpreter_x64() {
    let _g = setup();
    let b = shld_bodies();
    let bad = compare_with(&b, false, false, SHLD_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

/// SHLDFAST's 32-bit forms in 32-bit code.
fn shld_bodies32() -> Vec<String> {
    let ops = [
        "shldl %cl,%edx,%eax",
        "shrdl %cl,%edx,%eax",
        "shldl %cl,%eax,%ecx",
        "shrdl %cl,%ecx,%ebx",
        "shrdl %cl,%eax,%eax",
        "shldl %cl,%edx,8(%ebp)",
        "shldl $3,%edx,%eax",
        "shrdl $5,%edx,%esi",
        "shrdl $33,%edx,%eax",
        "shldl $7,%edx,8(%ebp)",
    ];
    let mut b = Vec::new();
    for c in [0u32, 1, 31, 32, 33] {
        for op in ops {
            b.push(format!("mov ${c},%ecx; {op}; cmp %eax,%ebx"));
        }
    }
    b
}

#[test]
fn shld_fast_end_states_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    let b = shld_bodies32();
    let bad = compare_with(&b, true, false, SHLD_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

#[test]
fn shld_fast_flags_at_a_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    let b: Vec<String> = shld_bodies32()
        .iter()
        .map(|s| format!("{s}; mov (%edi),%edx"))
        .collect();
    let bad = compare_with(&b, true, true, SHLD_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

#[test]
fn shld_fast_flags_at_a_fault_x64() {
    let _g = setup();
    let b: Vec<String> = shld_bodies()
        .iter()
        .map(|s| format!("{s}; mov (%rdi),%edx"))
        .collect();
    let bad = compare_with(&b, false, true, SHLD_LEVERS);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

/// SHLD/SHRD by CL = 0 (and 32/64, masked to 0) of a read-only memory destination store nothing:
/// no fault, end state as the interpreter's, every SHLDFAST lever set; a
/// nonzero count there faults at the store as the interpreter's does.
#[test]
fn shld_fast_count_zero_leaves_a_read_only_destination() {
    let _g = setup();
    let w = window_of(false);
    let ro = w.data + 0x10_0000;
    // SAFETY: a page of the test window past the data exec writes, read-only for this test.
    let set = |prot| unsafe {
        assert_eq!(libc::mprotect(ro as *mut libc::c_void, 0x4000, prot), 0);
    };
    set(libc::PROT_READ);
    let mut bad = Vec::new();
    for (c, faults) in [(0u64, false), (32, false), (64, false), (5, true)] {
        for op in [
            "shldl %cl,%edx,(%rdi)",
            "shrdl %cl,%edx,(%rdi)",
            "shldq %cl,%rdx,(%rdi)",
            "shrdq %cl,%rdx,(%rdi)",
        ] {
            let body = format!("{op}; cmp %eax,%ebx");
            if c == 32 && op.ends_with("q %cl,%rdx,(%rdi)") {
                continue;
            }
            let code = asm(&body, false);
            let mut st = start(false, false);
            st.gpr[7] = ro + 0x40;
            st.gpr[1] = c;
            let i = exec(
                &code,
                &st,
                Mode::Jit,
                Config {
                    interp_only: true,
                    ..Config::default()
                },
            );
            assert_eq!(
                matches!(i.exit, Exit::Fault(_)),
                faults,
                "{body} cl={c}: {:?}",
                i.exit
            );
            for levers in SHLD_LEVERS {
                let j = exec(&code, &st, Mode::Jit, cfg(levers));
                let d = diff(&i, &j);
                if !d.is_empty() {
                    bad.push(format!("{body} cl={c} [{levers}]\n{d}"));
                }
            }
        }
    }
    set(libc::PROT_READ | libc::PROT_WRITE);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// SHLDFAST leaves out the copies and the count-zero branch of TRANSLATOR-GAP's kernel.
#[test]
fn shld_fast_fewer_host_words() {
    let _g = setup();
    let body = "mov $64,%r15d; 1: shrdl $5,%edx,%eax; shldl $3,%edx,%ebx; shrdl %cl,%ebx,%eax; sub $1,%r15d; jnz 1b";
    let code = asm(body, false);
    let st = start(false, false);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    let levers = "every,ic,fault_flags,statemap,flags2,flagx";
    let off = exec(&code, &st, Mode::Jit, cfg(levers));
    let on = exec(&code, &st, Mode::Jit, cfg(&format!("{levers},shld_fast")));
    for (n, e) in [("off", &off), ("on", &on)] {
        let d = diff(&i, e);
        assert!(d.is_empty(), "SHLDFAST {n}\n{d}");
    }
    let line = format!(
        "shld_fast: {} -> {} host bytes",
        off.host_bytes, on.host_bytes
    );
    assert!(on.host_bytes < off.host_bytes, "{line}");
    eprintln!("{line}");
}

/// Kernels for host instructions per iteration (qemu's libinsn, LO and HI iterations, the
/// difference over the difference: translation cancels): RCX is the iteration count.
const BENCH: &[(&str, &str)] = &[
    // a producer, a load, a Jcc on the producer's flags (Octane's shape)
    (
        "flag_load",
        "1: mov %ecx,%r8d; and $63,%r8d; cmp %r8d,%eax; mov 8(%rbp,%r8,4),%edx; jge 2f; add %edx,%eax; 2: mov 4(%rbp,%r8,4),%r9d; sub $1,%ecx; jnz 1b",
    ),
    // pointer bumps between vector loads and stores, 16 steps per iteration
    (
        "vector_loop",
        "1: mov %rbp,%rsi; lea 0x800(%rbp),%rdi; mov $16,%edx; 2: movups (%rsi),%xmm0; add $16,%rsi; movups (%rsi),%xmm1; addps %xmm1,%xmm0; movups %xmm0,(%rdi); add $16,%rdi; sub $1,%edx; jnz 2b; sub $1,%ecx; jnz 1b",
    ),
    // a function prologue's stack adjustment before its stores, a compare before the loads
    // of a branchy loop body (i386-style code in 64-bit form)
    (
        "prologue",
        "1: push %rbp; mov %rsp,%rbp; sub $32,%rsp; mov %rcx,-8(%rbp); mov %rax,-16(%rbp); mov -8(%rbp),%rdx; add $32,%rsp; pop %rbp; test %edx,%edx; mov 8(%rbp),%r9; jz 2f; 2: sub $1,%ecx; jnz 1b",
    ),
];

/// One BENCH kernel (F2_BENCH_KERNEL) for F2_BENCH_ITERS iterations under F2_BENCH_LEVERS,
/// checked against the interpreter; run it under qemu-aarch64 with -plugin libinsn.so at two
/// iteration counts (docs/designs/x86-flags2.md has the table and the command).
#[test]
#[ignore = "a bench: qemu-aarch64 -plugin libinsn.so, F2_BENCH_KERNEL/ITERS/LEVERS"]
fn flags2_bench() {
    let _g = setup();
    let name = std::env::var("F2_BENCH_KERNEL").unwrap_or_else(|_| "flag_load".into());
    let iters: u64 = std::env::var("F2_BENCH_ITERS").map_or(1000, |v| v.parse().expect("iters"));
    let levers =
        std::env::var("F2_BENCH_LEVERS").unwrap_or_else(|_| "fault_flags,statemap,flags2".into());
    let body = BENCH
        .iter()
        .find(|k| k.0 == name)
        .unwrap_or_else(|| panic!("no kernel {name}"))
        .1;
    let code = asm(body, false);
    let mut st = start(false, false);
    st.gpr[1] = iters;
    // (an arm without the flags2 lever is FLAGS2 off, whatever Config::default says)
    let j = exec(
        &code,
        &st,
        Mode::Jit,
        Config {
            flags2: levers.split(',').any(|l| l == "flags2"),
            ..cfg(&levers)
        },
    );
    if iters <= 1000 {
        let i = exec(&code, &st, Mode::Interp, Config::default());
        let d = diff(&i, &j);
        assert!(d.is_empty(), "{name} [{levers}]\n{d}");
    }
    eprintln!(
        "flags2_bench {name} [{levers}] {iters}: {} host bytes",
        j.host_bytes
    );
}

/// A narrow (8/16-bit) or 32-bit INC/DEC faulting on its memory operand after a rotate by a
/// zero immediate (DOA-FUZZ-GRANULE-40M class C, seeds 1795944400514 and 1795944418912): the
/// rotate materialized RFLAGS without the translation knowing, and Config::rmw_pend's one-byte
/// CF save before the INC's load then cleared PF/AF/ZF/SF in it, so the fault's context
/// showed them wrong.
const NARROW_RMW_FAULT: &[&str] = &[
    "xorw $0xc610,%r11w",
    "xorw $0x10,%r11w",
    "cmp $0x7158e68a,%r11d",
    "cmp $0x7158e68a,%r11d; lahf",
    "cmp %ecx,%eax",
    "add $0x7f,%al",
    "sub $0x81,%cl",
    "test %r11w,%r11w",
    "inc %r9d",
    "dec %bl",
    "stc",
];

fn narrow_rmw_fault_bodies() -> Vec<String> {
    let betweens = [
        "",
        "rolq $0,%r14",
        "rorw $0,%si",
        "roll $0,%edx",
        "rorb $32,%cl",
    ];
    let rmws = [
        "incb (%rdi)",
        "decb (%rdi)",
        "incw (%rdi)",
        "decw 2(%rdi)",
        "incl (%rdi)",
    ];
    let mut b = Vec::new();
    for p in NARROW_RMW_FAULT {
        for m in betweens {
            for r in rmws {
                b.push(
                    [*p, m, r]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("; "),
                );
            }
        }
    }
    // the two seeds' own sequences, with the registers they used
    b.push("xorw $0xc610,%r11w; pushq %rcx; popq %rax; rorw $0,%si; incb (%rdi)".into());
    b.push("cmpl $0xe158e68a,%r11d; movl $0x46f4ffb,%ecx; lahf; rolq $0,%r14; incb (%rdi)".into());
    b
}

#[test]
fn narrow_rmw_flags_at_a_fault_x64() {
    let _g = setup();
    let b = narrow_rmw_fault_bodies();
    let mut levers = vec!["fault_flags,rmw_pend", "fault_flags,nzcv_carrier,rmw_pend"];
    levers.extend(SHIPPED_LEVERS);
    let bad = compare_with(&b, false, true, &levers);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

/// SUB of a register with itself at every width under Config::zero_idiom (a LOGIC
/// record of the zeroed register) after each producer, into each consumer, before an edge and
/// before a fault, under the shipped lever sets with ZEROIDIOM.
fn sub_self_run(bits32: bool, fault: bool) {
    let prods: &[&str] = if bits32 {
        &["sub %ebx,%ebx", "sub %dx,%dx", "sub %cl,%cl", "sub %ah,%ah"]
    } else {
        &[
            "sub %rbx,%rbx",
            "sub %esi,%esi",
            "sub %r9w,%r9w",
            "sub %r10b,%r10b",
            "sub %ah,%ah",
        ]
    };
    let b = bodies_of(prods, bits32, fault);
    let levers: Vec<String> = SHIPPED_LEVERS
        .iter()
        .map(|l| format!("{l},zeroidiom"))
        .collect();
    let levers: Vec<&str> = levers.iter().map(String::as_str).collect();
    let bad = compare_with(&b, bits32, fault, &levers);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

#[test]
fn sub_self_end_states_x64() {
    let _g = setup();
    sub_self_run(false, false);
}

#[test]
fn sub_self_flags_at_a_fault_x64() {
    let _g = setup();
    sub_self_run(false, true);
}

#[test]
fn sub_self_end_states_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    sub_self_run(true, false);
}

#[test]
fn sub_self_flags_at_a_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    sub_self_run(true, true);
}

/// The engine's default-on switches as levers (tests/zeroidiom.rs ENGINE_ALL).
const ENGINE_LEVERS: &str = "every,ic,region,unit,callinl,callinl_unit,callinl_x87,fault_flags,\
     split_lock_exact,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,shuf2,flagx,nzcv_carrier,\
     addr32fold,calllit,ringfault,t2poll,t2retfwd,mmx_lazy,mmxv,mmxwb,rmw_pend,narrow,repchunk,\
     maddkeep,simdlower,blendm,intfast,zeroidiom";

/// Counted loops ending in SUB of an immediate and a Jcc back to their head (a head
/// that reads no flag): the record is written on the fall-through exit alone (Tr::exit_record:
/// the operand is the result plus the immediate, wrapping at the width), read there by ADC,
/// PUSHF and SETC (CF, AF and OF included), and before a fault. Immediates 1, -1, 0x10 and
/// 0x80000000-ish at 32 and 64 bits, through JNZ, JA, JNS and JAE.
fn sub_exit_bodies(bits32: bool, fault: bool) -> Vec<String> {
    let (c32, c64, bx, tail) = if bits32 {
        (
            "%ecx",
            None,
            "%ebx",
            if fault {
                "; mov (%edi),%edx"
            } else {
                "; pushf; pop %edx"
            },
        )
    } else {
        (
            "%ecx",
            Some("%rcx"),
            "%rbx",
            if fault {
                "; mov (%rdi),%edx"
            } else {
                "; pushf; pop %rdx"
            },
        )
    };
    let mut v = Vec::new();
    let mut add = |c: &str, init: &str, imm: &str, jcc: &str| {
        for read in ["adc $0,%eax", "setc %al; seto %ah", "sbb %eax,%eax"] {
            v.push(format!(
                "mov {init},{c}; 1: add $1,{bx}; sub {imm},{c}; {jcc} 1b; {read}{tail}"
            ));
        }
    };
    add(c32, "$3", "$1", "jnz");
    add(c32, "$0x20", "$0x10", "jnz");
    add(c32, "$0x10", "$1", "jnz");
    add(c32, "$-3", "$-1", "jnz");
    add(c32, "$0", "$0x80000000", "jns");
    add(c32, "$0x80000000", "$0x80000000", "jnz");
    add(c32, "$5", "$1", "ja");
    add(c32, "$2", "$1", "jae");
    add(c32, "$0x7fffffff", "$-1", "jno");
    if let Some(c) = c64 {
        add(c, "$2", "$1", "jnz");
        add(c, "$-3", "$-1", "jnz");
        add(c, "$0", "$0x7fffffff", "jns");
        add(c, "$0x7fffffff80000000", "$-0x80000000", "jno");
        add(c, "$0x20", "$0x10", "jnz");
    }
    v
}

fn sub_exit_run(bits32: bool, fault: bool) {
    let b = sub_exit_bodies(bits32, fault);
    let mut levers: Vec<&str> = SHIPPED_LEVERS.to_vec();
    levers.push(ENGINE_LEVERS);
    let bad = compare_with(&b, bits32, fault, &levers);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
}

#[test]
fn sub_exit_record_end_states_x64() {
    let _g = setup();
    sub_exit_run(false, false);
}

#[test]
fn sub_exit_record_flags_at_a_fault_x64() {
    let _g = setup();
    sub_exit_run(false, true);
}

#[test]
fn sub_exit_record_end_states_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    sub_exit_run(true, false);
}

#[test]
fn sub_exit_record_flags_at_a_fault_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    sub_exit_run(true, true);
}

/// The loop body of `1: add $1,%ebx; sub $1,%ecx; jnz 1b` writes no flag record (no MOVZ of
/// a SUB record's FOP before the back edge's B.cond), and the fall-through exit does, under
/// the shipped levers, x64 and i386 words. (Under the engine's REGION the fall-through is a
/// region path, and Tr::exit_record applies to no producer there, INC/DEC/CMP/TEST included.)
#[test]
fn sub_loop_body_writes_no_record() {
    let _g = setup();
    let fop = |x: u32| x & 0x7f80_0000 == 0x5280_0000 && matches!(x >> 5 & 0xffff, 0x402 | 0x802);
    for bits32 in [false, true] {
        for (c, r) in [("%ecx", "4"), ("%rcx", "8")] {
            if bits32 && (r == "8" || testkit::skip_i386()) {
                continue;
            }
            for &lv in SHIPPED_LEVERS {
                let code = asm(
                    &format!("mov $3,%ecx; 1: add $1,%ebx; sub $1,{c}; jnz 1b; adc $0,%eax"),
                    bits32,
                );
                let w = window_of(bits32);
                // SAFETY: the window is mapped read/write for the life of the process, and
                // setup()'s lock makes this test its only user.
                unsafe {
                    std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
                    std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
                }
                // (the loop's own block: from the head, after the 5-byte MOV)
                let c0 = Config { bits32, ..cfg(lv) };
                let ws = vmmate_x86::jit::block_words(c0, w.code + 5).expect("block");
                let bc = ws
                    .iter()
                    .position(|&x| x & 0xff00_0010 == 0x5400_0000)
                    .unwrap_or_else(|| panic!("{c} {lv}: no B.cond in {ws:08x?}"));
                assert!(
                    !ws[..bc].iter().any(|&x| fop(x)),
                    "{c} bits32 {bits32} [{lv}]: the loop body writes the record: {ws:08x?}"
                );
                assert!(
                    ws[bc..].iter().any(|&x| fop(x)),
                    "{c} bits32 {bits32} [{lv}]: no record on the exit: {ws:08x?}"
                );
            }
        }
    }
}

/// RMWPEND's CF save (Config::rmw_pend, save_cf_body) writes the whole RFLAGS word: no STRB or
/// STRH to it, which a later 64-bit reload (the carrier's, a materialize) could not forward
/// from (17 ns a call on TGAP's _var_inc_call rows). INC/DEC with CF read after them,
/// after known and pending producers, under the shipped levers.
#[test]
fn incdec_cf_save_stores_the_whole_rflags_word() {
    let _g = setup();
    // ST is x28; RFLAGS at state offset 168 (STR X: imm12 21, STRH: 84, STRB: 168)
    let at = |op: u32, imm: u32| op | imm << 10 | 28 << 5;
    let (strb, strh, strx) = (
        at(0x3900_0000, 168),
        at(0x7900_0000, 84),
        at(0xf900_0000, 21),
    );
    let narrow = |x: u32| matches!(x & 0xffff_ffe0, v if v == strb || v == strh);
    let bodies = [
        "add %eax,%ebx; incl 8(%rbp); adc $0,%ecx",
        "cmp %ecx,%eax; inc %ebx; adc $0,%edx",
        "test %eax,%eax; decl 8(%rbp); setc %al",
        "sub %eax,%ebx; decq 16(%rbp); sbb %rax,%rcx",
        "incl 8(%rbp); incl 12(%rbp); adc $0,%ecx",
        "xor %eax,%ebx; incb 8(%rbp); adc $0,%ecx",
    ];
    let mut whole = 0;
    for body in bodies {
        let code = asm(body, false);
        let w = window_of(false);
        // SAFETY: the window is mapped read/write for the life of the process, and setup()'s
        // lock makes this test its only user.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        for &lv in SHIPPED_LEVERS {
            let ws = vmmate_x86::jit::block_words(cfg(lv), w.code).expect("block");
            assert!(
                !ws.iter().any(|&x| narrow(x)),
                "{body} [{lv}]: a narrow store to RFLAGS: {ws:08x?}"
            );
            whole += ws.iter().filter(|&&x| x & 0xffff_ffe0 == strx).count();
        }
    }
    assert!(whole > 0, "no CF save stored RFLAGS at all");
}
